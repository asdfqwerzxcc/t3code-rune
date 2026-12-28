//! Provider routing between the read-only GitHub (`gh`) and GitLab (`glab`) backends.
//!
//! The shim speaks one set of forge RPC names (`github_pr_list`, `github_issue_detail`, ...). This
//! module resolves each project's own Git remote to its provider and sends the request to the
//! matching read-only backend, keeping a mixed workspace's results together and never guessing a
//! provider for a project whose remote is unknown.

use std::path::Path;
use std::time::Instant;

use serde_json::{Value, json};

use crate::github;
use crate::gitlab;
use crate::projects::Project;

#[derive(Clone, Debug)]
pub enum Forge {
    GitHub(github::GitHubRemote),
    GitLab(gitlab::GitLabRemote),
}

/// Outcome of resolving one checkout's provider. An unlabelled candidate whose host cannot be
/// confirmed stays unresolved instead of falling through to the GitHub backend.
#[derive(Clone, Debug)]
pub(crate) enum Resolution {
    Forge(Forge),
    Unresolved { host: String, project: String, failure: Option<gitlab::GlabFailure> },
    None,
}

/// The provider for a checkout: its `origin` when that remote is recognized, otherwise the first
/// GitHub remote (the behavior HelmR already had), otherwise the first GitLab remote. Unlabelled
/// hosts count as GitLab only when `glab auth status` reports a login for them; an unresolved
/// origin candidate surfaces its auth/probe failure rather than being misrouted to GitHub.
fn resolve_remotes(
    remotes: Vec<(String, String)>,
    auth: &dyn Fn() -> gitlab::AuthLookup,
) -> Resolution {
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
        return Resolution::Forge(forge.clone());
    }
    let mut lookup: Option<gitlab::AuthLookup> = None;
    let origin_candidate = parsed.iter().find_map(|(name, forge, candidate)| {
        (name == "origin" && forge.is_none()).then(|| candidate.clone()).flatten()
    });
    if let Some(candidate) = &origin_candidate {
        let known = lookup.get_or_insert_with(auth);
        if let Some(remote) = gitlab::refine_unknown_remote(candidate, &known.hosts) {
            return Resolution::Forge(Forge::GitLab(remote));
        }
    }
    if let Some(candidate) = origin_candidate {
        // Preserve the existing recognised-remote fallback (GitHub first, then a labelled GitLab
        // remote) when there is no positive GitLab evidence for the unlabelled origin. Only an
        // origin with no recognised fallback surfaces its classified unknown/auth/offline error.
        if let Some(github) = parsed.iter().find_map(|(_, forge, _)| match forge {
            Some(Forge::GitHub(remote)) => Some(Forge::GitHub(remote.clone())),
            _ => None,
        }) {
            return Resolution::Forge(github);
        }
        if let Some(forge) = parsed.iter().find_map(|(_, forge, _)| forge.clone()) {
            return Resolution::Forge(forge);
        }
        return Resolution::Unresolved {
            host: candidate.host,
            project: candidate.project,
            failure: lookup.and_then(|lookup| lookup.failure),
        };
    }
    if let Some(github) = parsed.iter().find_map(|(_, forge, _)| match forge {
        Some(Forge::GitHub(remote)) => Some(Forge::GitHub(remote.clone())),
        _ => None,
    }) {
        return Resolution::Forge(github);
    }
    if let Some(forge) = parsed.iter().find_map(|(_, forge, _)| forge.clone()) {
        return Resolution::Forge(forge);
    }
    let candidates: Vec<&gitlab::RemoteCandidate> =
        parsed.iter().filter_map(|(_, _, candidate)| candidate.as_ref()).collect();
    if let Some(first) = candidates.first() {
        let known = lookup.get_or_insert_with(auth);
        for candidate in &candidates {
            if let Some(remote) = gitlab::refine_unknown_remote(candidate, &known.hosts) {
                return Resolution::Forge(Forge::GitLab(remote));
            }
        }
        return Resolution::Unresolved {
            host: first.host.clone(),
            project: first.project.clone(),
            failure: known.failure.clone(),
        };
    }
    Resolution::None
}

fn candidate_remote_host(remotes: &[(String, String)]) -> Option<String> {
    let candidate = |url: &str| {
        if github::parse_github_remote(url).is_some() || gitlab::parse_gitlab_remote(url).is_some()
        {
            return None;
        }
        gitlab::parse_remote_candidate(url).map(|candidate| candidate.host)
    };
    if let Some((_, url)) = remotes.iter().find(|(name, _)| name == "origin") {
        return candidate(url);
    }
    if remotes.iter().any(|(_, url)| {
        github::parse_github_remote(url).is_some() || gitlab::parse_gitlab_remote(url).is_some()
    }) {
        return None;
    }
    remotes.iter().find_map(|(_, url)| candidate(url))
}

fn resolve_project(root: &Path, deadline: Instant) -> Result<Resolution, String> {
    let remotes = gitlab::git_remotes(root)?;
    let candidate = candidate_remote_host(&remotes);
    let auth = || gitlab::authenticated_hosts_for_until(candidate.as_deref(), Some(deadline));
    Ok(resolve_remotes(remotes, &auth))
}

/// Hot-path identity: local remotes plus cached auth state only. It never runs `glab` itself;
/// an unlabelled host is refined once the background auth refresh fills the cache.
pub fn repository_identity_for(root: &Path) -> Option<Value> {
    let remotes = gitlab::git_remotes(root).ok()?;
    let cached =
        || gitlab::AuthLookup { hosts: gitlab::cached_authenticated_hosts(), failure: None };
    let forge = match resolve_remotes(remotes, &cached) {
        Resolution::Forge(forge) => forge,
        Resolution::Unresolved { .. } | Resolution::None => return None,
    };
    match forge {
        Forge::GitHub(_) => github::repository_identity_for(root),
        Forge::GitLab(remote) => Some(gitlab::repository_identity_for(root, &remote)),
    }
}

pub(crate) fn selected_projects(projects: &[Project], request: &Value) -> Vec<Project> {
    selected_projects_until(projects, request, Instant::now() + gitlab::FORGE_DEADLINE)
}

pub(crate) fn selected_projects_until(
    projects: &[Project],
    request: &Value,
    deadline: Instant,
) -> Vec<Project> {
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
            Some(wanted) => resolve_project(&project.root_path(), deadline)
                .ok()
                .and_then(|resolution| match resolution {
                    Resolution::Forge(Forge::GitHub(_)) => Some("github.com".to_string()),
                    Resolution::Forge(Forge::GitLab(remote)) => Some(remote.host),
                    Resolution::Unresolved { host, .. } => Some(host),
                    Resolution::None => None,
                })
                .is_some_and(|host| host.eq_ignore_ascii_case(wanted)),
            None => true,
        })
        .cloned()
        .collect()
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

fn subset_request(request: &Value, ids: &[Value]) -> Value {
    let mut subset = request.clone();
    subset["projectIds"] = Value::Array(ids.to_vec());
    if let Some(object) = subset.as_object_mut() {
        object.remove("projectId");
    }
    subset
}

fn unresolved_reason(host: &str, failure: Option<&gitlab::GlabFailure>) -> (String, String) {
    match failure {
        Some(failure) => (failure.reason.clone(), failure.message.clone()),
        None => (
            "unknown-provider".to_string(),
            format!(
                "The remote host `{host}` is not a recognised GitHub host and the GitLab CLI (glab) is not signed in for it. Run `glab auth login`."
            ),
        ),
    }
}

fn unresolved_response(
    project: &Project,
    host: &str,
    failure: Option<&gitlab::GlabFailure>,
) -> Value {
    let (reason, message) = unresolved_reason(host, failure);
    json!({
        "ok": false,
        "reason": reason,
        "message": message,
        "projectId": project.id,
        "projectTitle": project.title,
        "provider": "gitlab",
        "host": host,
    })
}

fn unresolved_list_error(
    project: &Project,
    host: &str,
    repository: &str,
    failure: Option<&gitlab::GlabFailure>,
) -> Value {
    let (reason, message) = unresolved_reason(host, failure);
    json!({
        "projectId": project.id,
        "projectTitle": project.title,
        "provider": "gitlab",
        "host": host,
        "repository": repository,
        "reason": reason,
        "message": message,
    })
}

fn append_errors(mut reply: Value, extra: &[Value]) -> Value {
    if extra.is_empty() {
        return reply;
    }
    let mut errors = reply["errors"].as_array().cloned().unwrap_or_default();
    errors.extend(extra.iter().cloned());
    reply["errors"] = Value::Array(errors);
    reply
}

/// A GitLab list can fail before producing per-project results (for example when the shared
/// deadline is already spent). Turn that top-level failure into ordinary list errors so a
/// mixed-provider reply keeps the GitHub half and surfaces the GitLab failure instead of
/// silently dropping it.
fn normalize_gitlab_list_reply(reply: Value, targets: &[(Project, String, String)]) -> Value {
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        return reply;
    }
    let reason = reply["reason"].as_str().unwrap_or("operation-failed").to_string();
    let message =
        reply["message"].as_str().unwrap_or("The GitLab list could not be read.").to_string();
    let errors: Vec<Value> = if targets.is_empty() {
        vec![json!({ "provider": "gitlab", "reason": reason, "message": message })]
    } else {
        targets
            .iter()
            .map(|(project, repository, host)| {
                json!({
                    "projectId": project.id,
                    "projectTitle": project.title,
                    "provider": "gitlab",
                    "host": host,
                    "repository": repository,
                    "reason": reason,
                    "message": message,
                })
            })
            .collect()
    };
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "results": [],
        "errors": errors,
    })
}

fn requested_host(request: &Value) -> Option<String> {
    request
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_ascii_lowercase)
}

fn is_github_explicit_host(host: &str) -> bool {
    matches!(
        host.trim_end_matches('.').to_ascii_lowercase().as_str(),
        "github.com" | "www.github.com"
    )
}

fn handle_list(projects: &[Project], request: &Value, deadline: Instant) -> Value {
    let host_filtered =
        request.get("host").and_then(Value::as_str).is_some_and(|host| !host.trim().is_empty());
    let selected = selected_projects_until(projects, request, deadline);
    if selected.is_empty() && host_filtered {
        return json!({ "ok": true, "type": "forge_result", "results": [], "errors": [] });
    }
    let mut gitlab_ids: Vec<Value> = Vec::new();
    let mut gitlab_targets: Vec<(Project, String, String)> = Vec::new();
    let mut github_ids: Vec<Value> = Vec::new();
    let mut unresolved_errors: Vec<Value> = Vec::new();
    for project in &selected {
        match resolve_project(&project.root_path(), deadline) {
            Ok(Resolution::Forge(Forge::GitLab(remote))) => {
                gitlab_ids.push(json!(project.id));
                gitlab_targets.push((project.clone(), remote.project, remote.host));
            }
            Ok(Resolution::Forge(Forge::GitHub(_))) | Ok(Resolution::None) | Err(_) => {
                github_ids.push(json!(project.id));
            }
            Ok(Resolution::Unresolved { host, project: repository, failure }) => {
                unresolved_errors.push(unresolved_list_error(
                    project,
                    &host,
                    &repository,
                    failure.as_ref(),
                ));
            }
        }
    }
    if gitlab_ids.is_empty() && github_ids.is_empty() {
        if unresolved_errors.is_empty() {
            return json!({ "ok": true, "type": "forge_result", "results": [], "errors": [] });
        }
        return json!({
            "ok": true,
            "type": "forge_result",
            "provider": "gitlab",
            "results": [],
            "errors": unresolved_errors,
        });
    }
    if gitlab_ids.is_empty() {
        let reply = if unresolved_errors.is_empty() && github_ids.len() == selected.len() {
            github::handle_until(projects, request, deadline)
        } else {
            github::handle_until(projects, &subset_request(request, &github_ids), deadline)
        };
        return append_errors(reply, &unresolved_errors);
    }
    if github_ids.is_empty() {
        let request = gitlab_request(&subset_request(request, &gitlab_ids));
        let reply = normalize_gitlab_list_reply(
            gitlab::handle_until(projects, &request, deadline),
            &gitlab_targets,
        );
        return append_errors(reply, &unresolved_errors);
    }
    let github_reply =
        github::handle_until(projects, &subset_request(request, &github_ids), deadline);
    let gitlab_request = gitlab_request(&subset_request(request, &gitlab_ids));
    let gitlab_reply = normalize_gitlab_list_reply(
        gitlab::handle_until(projects, &gitlab_request, deadline),
        &gitlab_targets,
    );
    append_errors(merge_replies(github_reply, gitlab_reply), &unresolved_errors)
}

fn handle_single(projects: &[Project], request: &Value, deadline: Instant) -> Value {
    let wanted_host = requested_host(request);
    let github_allowed = wanted_host.as_deref().is_none_or(is_github_explicit_host);
    if let Some(id) = request.get("projectId").and_then(Value::as_str).filter(|id| !id.is_empty()) {
        let Some(project) = projects.iter().find(|project| project.id == id) else {
            return json!({
                "ok": false,
                "reason": "not-found",
                "message": format!("No project with this id was found: {id}"),
            });
        };
        return match resolve_project(&project.root_path(), deadline) {
            Ok(Resolution::Forge(Forge::GitLab(_))) => {
                gitlab::handle_until(projects, &gitlab_request(request), deadline)
            }
            Ok(Resolution::Forge(Forge::GitHub(_))) | Ok(Resolution::None) | Err(_) => {
                if github_allowed {
                    github::handle_until(projects, request, deadline)
                } else {
                    json!({
                        "ok": false,
                        "reason": "not-found",
                        "message": format!("No GitLab project was found for host `{}`.", wanted_host.as_deref().unwrap_or("")),
                        "provider": "gitlab",
                        "host": wanted_host.clone().unwrap_or_default(),
                        "projectId": project.id,
                    })
                }
            }
            Ok(Resolution::Unresolved { host, failure, .. }) => {
                unresolved_response(project, &host, failure.as_ref())
            }
        };
    }
    if let Some(repository) =
        request.get("repository").and_then(Value::as_str).filter(|name| !name.is_empty())
    {
        let mut unresolved: Option<(Project, String, Option<gitlab::GlabFailure>)> = None;
        for project in projects.iter().filter(|project| project.archived_at.is_none()) {
            match resolve_project(&project.root_path(), deadline) {
                Ok(Resolution::Forge(Forge::GitLab(remote)))
                    if remote.project.eq_ignore_ascii_case(repository)
                        && wanted_host
                            .as_deref()
                            .is_none_or(|host| remote.host.eq_ignore_ascii_case(host)) =>
                {
                    return gitlab::handle_until(projects, &gitlab_request(request), deadline);
                }
                Ok(Resolution::Unresolved { host, project: candidate, failure })
                    if candidate.eq_ignore_ascii_case(repository)
                        && wanted_host
                            .as_deref()
                            .is_none_or(|wanted| wanted.eq_ignore_ascii_case(&host))
                        && unresolved.is_none() =>
                {
                    unresolved = Some((project.clone(), host, failure));
                }
                _ => {}
            }
        }
        if let Some((project, host, failure)) = unresolved {
            return unresolved_response(&project, &host, failure.as_ref());
        }
        if github_allowed {
            return github::handle_until(projects, request, deadline);
        }
        let host = wanted_host.unwrap_or_default();
        return json!({
            "ok": false,
            "reason": "not-found",
            "message": format!("No GitLab project with repository `{repository}` was found on host `{host}`."),
            "provider": "gitlab",
            "host": host,
            "repository": repository,
        });
    }
    if let Some(host) = wanted_host.as_deref() {
        if is_github_explicit_host(host) {
            return github::handle_until(projects, request, deadline);
        }
        return gitlab::handle_until(projects, &gitlab_request(request), deadline);
    }
    let active: Vec<&Project> = projects.iter().filter(|p| p.archived_at.is_none()).collect();
    if active.is_empty() {
        return github::handle_until(projects, request, deadline);
    }
    let mut all_gitlab = true;
    let mut any_github = false;
    let mut unresolved: Option<(Project, String, Option<gitlab::GlabFailure>)> = None;
    for project in &active {
        match resolve_project(&project.root_path(), deadline) {
            Ok(Resolution::Forge(Forge::GitLab(_))) => {}
            Ok(Resolution::Forge(Forge::GitHub(_))) | Ok(Resolution::None) | Err(_) => {
                all_gitlab = false;
                any_github = true;
            }
            Ok(Resolution::Unresolved { host, failure, .. }) => {
                all_gitlab = false;
                if unresolved.is_none() {
                    unresolved = Some(((*project).clone(), host, failure));
                }
            }
        }
    }
    if all_gitlab {
        gitlab::handle_until(projects, &gitlab_request(request), deadline)
    } else if !any_github {
        if let Some((project, host, failure)) = unresolved {
            unresolved_response(&project, &host, failure.as_ref())
        } else {
            github::handle_until(projects, request, deadline)
        }
    } else {
        github::handle_until(projects, request, deadline)
    }
}

/// The host entry point for every read-only forge RPC. Pure routing: each backend keeps its own
/// project resolution, honest errors, and process bounds. One deadline starts before provider
/// resolution so auth-probe time is subtracted from the GitLab forge operation budget.
pub fn handle(projects: &[Project], request: &Value) -> Value {
    handle_until(projects, request, Instant::now() + gitlab::FORGE_DEADLINE)
}

/// Host entry point with an already-started absolute deadline (including any queue time).
pub(crate) fn handle_until(projects: &[Project], request: &Value, deadline: Instant) -> Value {
    let kind = request.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "github_pr_list_stats" | "gitlab_pr_list_stats") {
        return gitlab::handle_until(projects, &gitlab_request(request), deadline);
    }
    if matches!(kind, "github_pr_list" | "github_issue_list") {
        handle_list(projects, request, deadline)
    } else {
        handle_single(projects, request, deadline)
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

    static FORGE_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvRestore {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvRestore {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let previous = std::env::var(key).ok();
            match value {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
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
        let _env_guard =
            FORGE_ENV_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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

    fn lookup(hosts: Vec<&str>) -> gitlab::AuthLookup {
        gitlab::AuthLookup { hosts: hosts.into_iter().map(str::to_string).collect(), failure: None }
    }

    #[test]
    fn recognised_origin_never_spawns_an_auth_probe_and_probe_is_lazy() {
        let auth_that_panics = || -> gitlab::AuthLookup { panic!("auth status must not run") };
        let remotes = vec![
            ("origin".to_string(), "https://github.com/acme/atlas.git".to_string()),
            ("gitlab".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
        ];
        let forge = resolve_remotes(remotes, &auth_that_panics);
        assert!(matches!(forge, Resolution::Forge(Forge::GitHub(_))));

        let labelled = vec![
            ("origin".to_string(), "https://gitlab.example.com/acme/tool.git".to_string()),
            ("mirror".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
        ];
        assert!(matches!(
            resolve_remotes(labelled, &auth_that_panics),
            Resolution::Forge(Forge::GitLab(_))
        ));

        let calls = std::cell::Cell::new(0usize);
        let auth = || -> gitlab::AuthLookup {
            calls.set(calls.get() + 1);
            lookup(vec!["git.acme.dev"])
        };
        let unlabelled = vec![
            ("origin".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
            ("mirror".to_string(), "https://github.com/acme/atlas.git".to_string()),
        ];
        match resolve_remotes(unlabelled, &auth) {
            Resolution::Forge(Forge::GitLab(remote)) => assert_eq!(remote.host, "git.acme.dev"),
            _ => panic!("an authenticated unlabelled origin must win"),
        }
        assert_eq!(calls.get(), 1, "one cached auth probe resolves the origin");

        let calls = std::cell::Cell::new(0usize);
        let empty_auth = || -> gitlab::AuthLookup {
            calls.set(calls.get() + 1);
            lookup(vec![])
        };
        let fallback = vec![
            ("origin".to_string(), "https://git.acme.dev/acme/tool.git".to_string()),
            ("upstream".to_string(), "https://gitlab.example.com/acme/tool.git".to_string()),
        ];
        match resolve_remotes(fallback, &empty_auth) {
            Resolution::Forge(Forge::GitLab(remote)) => {
                assert_eq!(remote.host, "gitlab.example.com")
            }
            _ => panic!("labelled remote is the fallback when the origin is not authenticated"),
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn non_gitlab_origin_keeps_github_upstream_fallback() {
        let remotes = vec![
            ("origin".to_string(), "https://code.acme.dev/acme/tool.git".to_string()),
            ("upstream".to_string(), "https://github.com/acme/atlas.git".to_string()),
        ];
        let failed = || gitlab::AuthLookup {
            hosts: Vec::new(),
            failure: Some(gitlab::GlabFailure::new("timeout", "The GitLab CLI command timed out.")),
        };
        match resolve_remotes(remotes.clone(), &failed) {
            Resolution::Forge(Forge::GitHub(remote)) => {
                assert_eq!(remote.name, "upstream");
                assert_eq!(remote.repository, "acme/atlas");
            }
            other => {
                panic!("a non-GitLab origin must keep the GitHub upstream fallback: {other:?}")
            }
        }
        let zero = || gitlab::AuthLookup { hosts: Vec::new(), failure: None };
        assert!(matches!(resolve_remotes(remotes, &zero), Resolution::Forge(Forge::GitHub(_))));

        // Without any recognised fallback the unlabelled origin still surfaces its classified
        // error instead of becoming a GitHub no-remote failure.
        let only_origin =
            vec![("origin".to_string(), "https://code.acme.dev/acme/tool.git".to_string())];
        match resolve_remotes(only_origin, &failed) {
            Resolution::Unresolved { host, project, failure } => {
                assert_eq!(host, "code.acme.dev");
                assert_eq!(project, "acme/tool");
                assert_eq!(failure.map(|failure| failure.reason), Some("timeout".to_string()));
            }
            other => panic!("probe failure without fallback must stay classified, got {other:?}"),
        }
    }

    #[test]
    fn hot_identity_path_takes_cache_only_and_never_forces_a_probe() {
        let remotes = |url: &str| vec![("origin".to_string(), url.to_string())];
        let no_cache = || gitlab::AuthLookup { hosts: Vec::new(), failure: None };
        assert!(matches!(
            resolve_remotes(remotes("https://git.acme.dev/acme/tool.git"), &no_cache),
            Resolution::Unresolved { .. }
        ));
        let auth = vec!["git.acme.dev".to_string()];
        match resolve_remotes(remotes("https://git.acme.dev/acme/tool.git"), &|| {
            gitlab::AuthLookup { hosts: auth.clone(), failure: None }
        }) {
            Resolution::Forge(Forge::GitLab(remote)) => assert_eq!(remote.host, "git.acme.dev"),
            _ => panic!("a cached authenticated host must refine locally"),
        }
        // Recognised origins never consult the cache at all.
        let panic_cache = || -> gitlab::AuthLookup { panic!("cache must not be consulted") };
        assert!(matches!(
            resolve_remotes(remotes("https://github.com/acme/atlas.git"), &panic_cache),
            Resolution::Forge(Forge::GitHub(_))
        ));
    }

    #[test]
    fn unlabelled_probe_failure_surfaces_classified_error_not_github() {
        let _guard =
            gitlab::AUTH_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        gitlab::reset_auth_cache_for_test();
        gitlab::seed_auth_cache_for_test(
            Vec::new(),
            Some(gitlab::GlabFailure::new("timeout", "The GitLab CLI command timed out.")),
        );
        let (dir, project) = repo("probe-failure", Some("https://code.acme.dev/acme/tool.git"));
        let view = handle(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "probe-failure", "number": 1}),
        );
        assert_eq!(view["ok"], false, "{view}");
        assert_eq!(view["reason"], "timeout");
        assert_ne!(view["reason"], "no-github-remote");
        assert_eq!(view["provider"], "gitlab");
        assert_eq!(view["host"], "code.acme.dev");

        let list = handle(&[project], &json!({"type": "github_pr_list", "state": "open"}));
        assert_eq!(list["ok"], true, "{list}");
        assert_eq!(list["errors"][0]["reason"], "timeout");
        assert_eq!(list["errors"][0]["provider"], "gitlab");
        assert_eq!(list["errors"][0]["host"], "code.acme.dev");
        assert_eq!(list["errors"][0]["repository"], "acme/tool");
        assert!(list["results"].as_array().is_some_and(Vec::is_empty));
        gitlab::reset_auth_cache_for_test();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mixed_list_surfaces_gitlab_deadline_error_instead_of_dropping_half() {
        let (gh_dir, gh_project) = repo("mixed-timeout-gh", None);
        let (gl_dir, gl_project) =
            repo("mixed-timeout-gl", Some("https://gitlab.example.com/acme/atlas.git"));
        let deadline = Instant::now() - std::time::Duration::from_millis(1);
        let reply = handle_list(
            &[gh_project, gl_project],
            &json!({"type": "github_pr_list", "state": "open"}),
            deadline,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["provider"], "mixed");
        assert!(reply["results"].as_array().is_some_and(Vec::is_empty));
        let errors = reply["errors"].as_array().unwrap();
        let github_error = errors
            .iter()
            .find(|error| error["projectId"] == "mixed-timeout-gh")
            .expect("github half error survives");
        assert_eq!(github_error["provider"], "github");
        let gitlab_error = errors
            .iter()
            .find(|error| error["projectId"] == "mixed-timeout-gl")
            .expect("gitlab timeout is surfaced, not dropped");
        assert_eq!(gitlab_error["provider"], "gitlab");
        assert_eq!(gitlab_error["host"], "gitlab.example.com");
        assert_eq!(gitlab_error["repository"], "acme/atlas");
        assert_eq!(gitlab_error["reason"], "timeout");
        let _ = std::fs::remove_dir_all(&gh_dir);
        let _ = std::fs::remove_dir_all(&gl_dir);
    }

    #[test]
    fn repository_only_gitlab_host_never_falls_through_to_a_github_project() {
        let _env_guard =
            FORGE_ENV_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _gh = EnvRestore::set("HELMR_GH_BIN", Some("helmr-gh-definitely-missing"));
        let _glab = EnvRestore::set("HELMR_GLAB_BIN", Some("helmr-glab-definitely-missing"));
        let (gh_dir, gh_project) =
            repo("repo-only-cross-gh", Some("https://github.com/acme/tool.git"));
        let (gl_dir, gl_project) =
            repo("repo-only-cross-gl", Some("https://gitlab.example.com/acme/api.git"));
        let reply = handle(
            &[gh_project, gl_project],
            &json!({
                "type": "github_pr_view",
                "host": "gitlab.example.com",
                "repository": "acme/tool",
                "number": 1
            }),
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["reason"], "not-found", "{reply}");
        assert_eq!(reply["provider"], "gitlab", "{reply}");
        assert_eq!(reply["host"], "gitlab.example.com", "{reply}");
        assert!(
            !reply["message"].as_str().unwrap_or("").contains("GitHub CLI"),
            "the GitHub backend must not be called for an explicit GitLab host: {reply}"
        );
        let _ = std::fs::remove_dir_all(&gh_dir);
        let _ = std::fs::remove_dir_all(&gl_dir);
    }

    #[test]
    fn host_only_gitlab_request_never_falls_through_to_a_github_project() {
        let _env_guard =
            FORGE_ENV_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _gh = EnvRestore::set("HELMR_GH_BIN", Some("helmr-gh-definitely-missing"));
        let _glab = EnvRestore::set("HELMR_GLAB_BIN", Some("helmr-glab-definitely-missing"));
        let (gh_dir, gh_project) =
            repo("host-only-cross-gh", Some("https://github.com/acme/tool.git"));
        let (gl_dir, gl_project) =
            repo("host-only-cross-gl", Some("https://gitlab.example.com/acme/api.git"));
        let reply = handle(
            &[gh_project, gl_project],
            &json!({
                "type": "github_issue_detail",
                "host": "gitlab.example.com",
                "number": 1
            }),
        );
        assert_eq!(reply["ok"], false, "{reply}");
        let message = reply["message"].as_str().unwrap_or("");
        assert!(
            message.contains("GitLab") || message.contains("glab"),
            "the explicit GitLab host must route to the GitLab backend: {reply}"
        );
        assert!(
            !message.contains("GitHub CLI"),
            "the GitHub backend must not be called for an explicit GitLab host: {reply}"
        );
        let _ = std::fs::remove_dir_all(&gh_dir);
        let _ = std::fs::remove_dir_all(&gl_dir);
    }

    #[test]
    fn mixed_list_passes_the_shared_deadline_into_the_github_half() {
        let _env_guard =
            FORGE_ENV_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _gh = EnvRestore::set("HELMR_GH_BIN", Some("helmr-gh-definitely-missing"));
        let (gh_dir, gh_project) =
            repo("mixed-deadline-gh", Some("https://github.com/acme/atlas.git"));
        let (gl_dir, gl_project) =
            repo("mixed-deadline-gl", Some("https://gitlab.example.com/acme/atlas.git"));
        let started = Instant::now();
        let reply = handle_list(
            &[gh_project, gl_project],
            &json!({"type": "github_pr_list", "state": "open"}),
            Instant::now() - std::time::Duration::from_millis(1),
        );
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        assert_eq!(reply["ok"], true, "{reply}");
        let errors = reply["errors"].as_array().unwrap();
        let github_error = errors
            .iter()
            .find(|error| error["projectId"] == "mixed-deadline-gh")
            .expect("github half error");
        assert_eq!(
            github_error["reason"], "timeout",
            "an already-spent shared deadline must time out the GitHub half: {reply}"
        );
        assert!(
            github_error["message"].as_str().unwrap_or("").contains("budget"),
            "{github_error}"
        );
        let _ = std::fs::remove_dir_all(&gh_dir);
        let _ = std::fs::remove_dir_all(&gl_dir);
    }
}
