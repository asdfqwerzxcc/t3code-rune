//! Provider routing between the read-only GitHub (`gh`) and GitLab (`glab`) backends.
//!
//! The shim speaks one set of forge RPC names (`github_pr_list`, `github_issue_detail`, ...). This
//! module resolves each project's own Git remote to its provider and sends the request to the
//! matching read-only backend, keeping a mixed workspace's results together and never guessing a
//! provider for a project whose remote is unknown.

use std::path::Path;

use serde_json::{Value, json};

use crate::github;
use crate::gitlab;
use crate::projects::Project;

#[derive(Clone, Debug)]
pub enum Forge {
    GitHub(github::GitHubRemote),
    GitLab(gitlab::GitLabRemote),
}

/// The provider for a checkout: its `origin` when that remote is recognized, otherwise the first
/// GitHub remote (the behavior HelmR already had), otherwise the first GitLab remote. Unlabelled
/// hosts count as GitLab only when `glab auth status` reports a login for them.
fn resolve_remotes(
    remotes: Vec<(String, String)>,
    auth: &dyn Fn() -> Vec<String>,
) -> Option<Forge> {
    let mut parsed: Vec<(String, Option<Forge>, Option<gitlab::RemoteCandidate>)> = Vec::new();
    for (name, url) in remotes {
        let github = github::parse_github_remote(&url).map(|repository| {
            Forge::GitHub(github::GitHubRemote { name: name.clone(), repository })
        });
        let labelled = gitlab::parse_gitlab_remote(&url).map(Forge::GitLab);
        let candidate = if github.is_none() && labelled.is_none() {
            gitlab::parse_remote_candidate(&url)
        } else {
            None
        };
        parsed.push((name, github.or(labelled), candidate));
    }
    // A recognised origin wins outright, without consulting glab auth state.
    if let Some((_, Some(forge), _)) = parsed.iter().find(|(name, _, _)| name == "origin") {
        return Some(forge.clone());
    }
    let mut authenticated: Option<Vec<String>> = None;
    if let Some((_, None, Some(candidate))) = parsed.iter().find(|(name, _, _)| name == "origin") {
        let known = authenticated.get_or_insert_with(auth);
        if let Some(remote) = gitlab::refine_unknown_remote(candidate, known) {
            return Some(Forge::GitLab(remote));
        }
    }
    if let Some(github) = parsed.iter().find_map(|(_, forge, _)| match forge {
        Some(Forge::GitHub(remote)) => Some(Forge::GitHub(remote.clone())),
        _ => None,
    }) {
        return Some(github);
    }
    if let Some(forge) = parsed.iter().find_map(|(_, forge, _)| forge.clone()) {
        return Some(forge);
    }
    if parsed.iter().any(|(_, _, candidate)| candidate.is_some()) {
        let known = authenticated.get_or_insert_with(auth);
        for (_, _, candidate) in &parsed {
            if let Some(candidate) = candidate
                && let Some(remote) = gitlab::refine_unknown_remote(candidate, known)
            {
                return Some(Forge::GitLab(remote));
            }
        }
    }
    None
}

pub fn resolve(root: &Path) -> Result<Option<Forge>, String> {
    Ok(resolve_remotes(gitlab::git_remotes(root)?, &gitlab::authenticated_hosts))
}

/// Hot-path identity: local remotes plus cached auth state only. It never runs `glab` itself;
/// an unlabelled host is refined once the background auth refresh fills the cache.
pub fn repository_identity_for(root: &Path) -> Option<Value> {
    let remotes = gitlab::git_remotes(root).ok()?;
    let forge = resolve_remotes(remotes, &gitlab::cached_authenticated_hosts)?;
    match forge {
        Forge::GitHub(_) => github::repository_identity_for(root),
        Forge::GitLab(remote) => Some(gitlab::repository_identity_for(root, &remote)),
    }
}

pub(crate) fn selected_projects(projects: &[Project], request: &Value) -> Vec<Project> {
    let string_list = |value: Option<&Value>| -> Vec<String> {
        value
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let requested_ids = string_list(request.get("projectIds"));
    let single = request
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let excluded = string_list(request.get("excludeProjectIds"));
    let host_filter = request
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_lowercase);
    projects
        .iter()
        .filter(|project| project.archived_at.is_none())
        .filter(|project| {
            if !requested_ids.is_empty() {
                requested_ids.iter().any(|id| id == &project.id)
            } else if let Some(id) = &single {
                &project.id == id
            } else {
                !excluded.iter().any(|id| id == &project.id)
            }
        })
        .filter(|project| match &host_filter {
            Some(wanted) => resolve(&project.root_path()).ok().flatten().is_some_and(|forge| {
                let host = match forge {
                    Forge::GitHub(_) => "github.com".to_string(),
                    Forge::GitLab(remote) => remote.host,
                };
                host.eq_ignore_ascii_case(wanted)
            }),
            None => true,
        })
        .cloned()
        .collect()
}

fn is_gitlab(project: &Project) -> bool {
    matches!(resolve(&project.root_path()), Ok(Some(Forge::GitLab(_))))
}

fn gitlab_request(request: &Value) -> Value {
    let mut request = request.clone();
    if let Some(kind) = request.get("type").and_then(Value::as_str).map(str::to_string)
        && let Some(rest) = kind.strip_prefix("github_")
    {
        request["type"] = json!(format!("gitlab_{rest}"));
    }
    request
}

fn merge_replies(mut first: Value, second: Value) -> Value {
    let mut results = first["results"].as_array().cloned().unwrap_or_default();
    if let Some(more) = second["results"].as_array() {
        results.extend(more.iter().cloned());
    }
    let mut errors = first["errors"].as_array().cloned().unwrap_or_default();
    if let Some(more) = second["errors"].as_array() {
        errors.extend(more.iter().cloned());
    }
    first["results"] = Value::Array(results);
    first["errors"] = Value::Array(errors);
    first["provider"] = json!("mixed");
    first
}

fn target_is_gitlab(projects: &[Project], request: &Value) -> bool {
    if let Some(id) = request.get("projectId").and_then(Value::as_str).filter(|id| !id.is_empty()) {
        return projects.iter().find(|project| project.id == id).is_some_and(is_gitlab);
    }
    if let Some(repository) =
        request.get("repository").and_then(Value::as_str).filter(|name| !name.is_empty())
    {
        for project in projects.iter().filter(|project| project.archived_at.is_none()) {
            if let Ok(Some(Forge::GitLab(remote))) = resolve(&project.root_path())
                && remote.project.eq_ignore_ascii_case(repository)
            {
                return true;
            }
        }
        return false;
    }
    let active: Vec<&Project> = projects.iter().filter(|p| p.archived_at.is_none()).collect();
    !active.is_empty() && active.iter().all(|project| is_gitlab(project))
}

/// The host entry point for every read-only forge RPC. Pure routing: each backend keeps its own
/// project resolution, honest errors, and process bounds.
pub fn handle(projects: &[Project], request: &Value) -> Value {
    let kind = request.get("type").and_then(Value::as_str).unwrap_or("");
    let is_list = matches!(kind, "github_pr_list" | "github_issue_list");
    if is_list {
        let host_filtered =
            request.get("host").and_then(Value::as_str).is_some_and(|host| !host.trim().is_empty());
        let selected = selected_projects(projects, request);
        if selected.is_empty() && host_filtered {
            return json!({ "ok": true, "type": "forge_result", "results": [], "errors": [] });
        }
        let gitlab_ids: Vec<Value> = selected
            .iter()
            .filter(|project| is_gitlab(project))
            .map(|project| json!(project.id))
            .collect();
        let github_ids: Vec<Value> = selected
            .iter()
            .filter(|project| !is_gitlab(project))
            .map(|project| json!(project.id))
            .collect();
        if gitlab_ids.is_empty() && !host_filtered {
            return github::handle(projects, request);
        }
        if github_ids.is_empty() && gitlab_ids.is_empty() {
            return json!({ "ok": true, "type": "forge_result", "results": [], "errors": [] });
        }
        if github_ids.is_empty() {
            return gitlab::handle(projects, &gitlab_request(request));
        }
        let mut github_req = request.clone();
        github_req["projectIds"] = Value::Array(github_ids);
        if let Some(object) = github_req.as_object_mut() {
            object.remove("projectId");
        }
        if gitlab_ids.is_empty() {
            return github::handle(projects, &github_req);
        }
        let mut gitlab_req = gitlab_request(request);
        gitlab_req["projectIds"] = Value::Array(gitlab_ids);
        if let Some(object) = gitlab_req.as_object_mut() {
            object.remove("projectId");
        }
        let github_reply = github::handle(projects, &github_req);
        let gitlab_reply = gitlab::handle(projects, &gitlab_req);
        return merge_replies(github_reply, gitlab_reply);
    }
    if let Some(id) = request.get("projectId").and_then(Value::as_str).filter(|id| !id.is_empty())
        && !projects.iter().any(|project| project.id == id)
    {
        return json!({
            "ok": false,
            "reason": "not-found",
            "message": format!("No project with this id was found: {id}"),
        });
    }
    if target_is_gitlab(projects, request) {
        gitlab::handle(projects, &gitlab_request(request))
    } else {
        github::handle(projects, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_support;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helmr-forge-{name}-{}-{}",
            std::process::id(),
            crate::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let (ok, err) = git_support::run_git(dir, args, true).unwrap();
        assert!(ok, "git {args:?} failed: {err}");
    }

    fn project(id: &str, root: &Path) -> Project {
        Project {
            id: id.into(),
            title: id.into(),
            workspace_root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            archived_at: None,
            default_thread_env_mode: None,
            default_provider: None,
            default_model: None,
            default_runtime_mode: None,
        }
    }

    fn repo(name: &str, remote: Option<&str>) -> (PathBuf, Project) {
        let dir = scratch(name);
        git(&dir, &["init"]);
        if let Some(url) = remote {
            git(&dir, &["remote", "add", "origin", url]);
        }
        (dir.clone(), project(name, &dir))
    }

    #[test]
    fn origin_picks_the_provider_and_gitlab_identity_reaches_the_ui_shape() {
        let (dir, _) = repo("origin", Some("git@gitlab.example.com:team/app.git"));
        let identity = repository_identity_for(&dir).unwrap();
        assert_eq!(identity["provider"], "gitlab");
        assert_eq!(identity["canonicalKey"], "gitlab.example.com/team/app");
        assert_eq!(identity["webUrl"], "https://gitlab.example.com/team/app");
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, _) = repo("gh", Some("https://github.com/owner/repo.git"));
        let identity = repository_identity_for(&dir).unwrap();
        assert_eq!(identity["provider"], "github");
        assert_eq!(identity["canonicalKey"], "github.com/owner/repo");
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, _) = repo("local", None);
        assert!(repository_identity_for(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mixed_workspace_lists_route_each_project_to_its_own_provider() {
        let (gh_dir, gh_project) = repo("mixed-gh", None);
        let (gl_dir, gl_project) =
            repo("mixed-gl", Some("https://gitlab.example.com/acme/atlas.git"));
        // The local project needs no CLI at all; the GitLab project is attempted only through glab.
        let reply = handle(
            &[gh_project.clone(), gl_project.clone()],
            &json!({"type": "github_pr_list", "state": "open"}),
        );
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["provider"], "mixed");
        let errors = reply["errors"].as_array().unwrap();
        let github_error = errors
            .iter()
            .find(|error| error["projectId"] == "mixed-gh")
            .expect("github project error");
        assert_ne!(github_error["reason"], "no-gitlab-remote");
        let gitlab_error = errors
            .iter()
            .find(|error| error["projectId"] == "mixed-gl")
            .expect("gitlab project error");
        assert_ne!(gitlab_error["reason"], "no-github-remote");
        assert_eq!(gitlab_error["provider"], "gitlab");
        assert_eq!(gitlab_error["host"], "gitlab.example.com");

        // A host filter narrows the selection to projects on that host only.
        let filtered = selected_projects(
            &[gh_project.clone(), gl_project.clone()],
            &json!({ "host": "gitlab.example.com" }),
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "mixed-gl");

        // A GitLab-only selection never touches the GitHub backend.
        let only = handle(
            &[gh_project, gl_project],
            &json!({"type": "github_issue_list", "projectId": "mixed-gl"}),
        );
        assert_eq!(only["ok"], true);
        assert_eq!(only["provider"], "gitlab");
        let _ = std::fs::remove_dir_all(&gh_dir);
        let _ = std::fs::remove_dir_all(&gl_dir);
    }

    #[test]
    fn github_host_filter_excludes_gitlab_and_local_projects() {
        let (gh_dir, gh_project) = repo("host-gh", Some("https://github.com/acme/atlas.git"));
        let (gl_dir, gl_project) =
            repo("host-gl", Some("https://gitlab.example.com/acme/atlas.git"));
        let (local_dir, local_project) = repo("host-local", None);
        let previous = std::env::var("HELMR_GH_BIN").ok();
        unsafe { std::env::set_var("HELMR_GH_BIN", "helmr-gh-definitely-missing") };
        let reply = handle(
            &[gh_project.clone(), gl_project.clone(), local_project.clone()],
            &json!({"type": "github_pr_list", "state": "open", "host": "github.com"}),
        );
        match previous {
            Some(value) => unsafe { std::env::set_var("HELMR_GH_BIN", value) },
            None => unsafe { std::env::remove_var("HELMR_GH_BIN") },
        }
        assert_eq!(reply["ok"], true, "{reply}");
        let errors = reply["errors"].as_array().unwrap();
        assert!(
            errors.iter().all(|error| error["projectId"] == "host-gh"),
            "only the github project may be attempted: {reply}"
        );
        assert_eq!(errors[0]["reason"], "cli-missing");
        assert!(errors.iter().all(|error| error["reason"] != "no-github-remote"));
        assert_eq!(reply["results"].as_array().unwrap().len(), 0);

        let empty = handle(
            &[gh_project, gl_project, local_project],
            &json!({"type": "github_issue_list", "host": "gitlab.example.org"}),
        );
        assert_eq!(empty["ok"], true);
        assert_eq!(empty["results"], json!([]));
        assert_eq!(empty["errors"], json!([]));
        let _ = std::fs::remove_dir_all(&gh_dir);
        let _ = std::fs::remove_dir_all(&gl_dir);
        let _ = std::fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn unknown_project_id_returns_not_found_without_calling_a_cli() {
        let (dir, gh_project) = repo("unknown-id", Some("https://github.com/acme/atlas.git"));
        let reply = handle(
            &[gh_project],
            &json!({"type": "github_pr_view", "projectId": "does-not-exist", "number": 1}),
        );
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["reason"], "not-found");
        assert!(reply["message"].as_str().unwrap_or("").contains("does-not-exist"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recognised_origin_never_spawns_an_auth_probe_and_probe_is_lazy() {
        let auth_that_panics = || -> Vec<String> { panic!("auth status must not run") };
        let remotes = vec![
            ("origin".to_string(), "https://github.com/acme/atlas.git".to_string()),
            ("gitlab".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
        ];
        let forge = resolve_remotes(remotes, &auth_that_panics);
        assert!(matches!(forge, Some(Forge::GitHub(_))));

        let labelled = vec![
            ("origin".to_string(), "https://gitlab.example.com/acme/tool.git".to_string()),
            ("mirror".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
        ];
        assert!(matches!(resolve_remotes(labelled, &auth_that_panics), Some(Forge::GitLab(_))));

        let calls = std::cell::Cell::new(0usize);
        let auth = || -> Vec<String> {
            calls.set(calls.get() + 1);
            vec!["git.acme.dev".to_string()]
        };
        let unlabelled = vec![
            ("origin".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
            ("mirror".to_string(), "https://github.com/acme/atlas.git".to_string()),
        ];
        match resolve_remotes(unlabelled, &auth) {
            Some(Forge::GitLab(remote)) => assert_eq!(remote.host, "git.acme.dev"),
            _ => panic!("an authenticated unlabelled origin must win"),
        }
        assert_eq!(calls.get(), 1, "one cached auth probe resolves the origin");

        let calls = std::cell::Cell::new(0usize);
        let empty_auth = || -> Vec<String> {
            calls.set(calls.get() + 1);
            Vec::new()
        };
        let fallback = vec![
            ("origin".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
            ("upstream".to_string(), "https://gitlab.example.com/acme/tool.git".to_string()),
        ];
        match resolve_remotes(fallback, &empty_auth) {
            Some(Forge::GitLab(remote)) => assert_eq!(remote.host, "gitlab.example.com"),
            _ => panic!("labelled remote is the fallback when the origin is not authenticated"),
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn hot_identity_path_takes_cache_only_and_never_forces_a_probe() {
        let remotes = |url: &str| vec![("origin".to_string(), url.to_string())];
        let no_cache = || -> Vec<String> { Vec::new() };
        assert!(
            resolve_remotes(remotes("https://git.acme.dev/acme/tool.git"), &no_cache).is_none()
        );
        let auth = vec!["git.acme.dev".to_string()];
        match resolve_remotes(remotes("https://git.acme.dev/acme/tool.git"), &|| auth.clone()) {
            Some(Forge::GitLab(remote)) => assert_eq!(remote.host, "git.acme.dev"),
            _ => panic!("a cached authenticated host must refine locally"),
        }
        // Recognised origins never consult the cache at all.
        let panic_cache = || -> Vec<String> { panic!("cache must not be consulted") };
        assert!(matches!(
            resolve_remotes(remotes("https://github.com/acme/atlas.git"), &panic_cache),
            Some(Forge::GitHub(_))
        ));
    }
}
