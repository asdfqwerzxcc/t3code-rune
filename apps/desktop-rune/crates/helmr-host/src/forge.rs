//! Provider routing between the read-only GitHub (`gh`) and GitLab (`glab`) backends.
//!
//! The shim speaks one set of forge RPC names (`github_pr_list`, `github_issue_detail`, ...). This
//! module resolves each project's own Git remote to its provider and sends the request to the
//! matching read-only backend, keeping a mixed workspace's results together and never guessing a
//! provider for a project whose remote is unknown.

use std::path::Path;

use serde_json::{Value, json};

use crate::git_support;
use crate::github;
use crate::gitlab;
use crate::projects::Project;

#[derive(Clone, Debug)]
pub enum Forge {
    GitHub(github::GitHubRemote),
    GitLab(gitlab::GitLabRemote),
}

fn remote_urls(root: &Path) -> Result<Vec<(String, String)>, String> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let (ok, raw) =
        git_support::run_git(root, &["config", "--get-regexp", r"^remote\..*\.url$"], true)?;
    if !ok || raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut remotes = Vec::new();
    for line in raw.lines() {
        let Some((key, value)) = line.trim().split_once(' ') else { continue };
        let Some(name) = key.strip_prefix("remote.").and_then(|rest| rest.strip_suffix(".url"))
        else {
            continue;
        };
        remotes.push((name.to_string(), value.to_string()));
    }
    Ok(remotes)
}

/// The provider for a checkout: its `origin` when that remote is recognized, otherwise the first
/// GitHub remote (the behavior HelmR already had), otherwise the first GitLab remote.
pub fn resolve(root: &Path) -> Result<Option<Forge>, String> {
    let remotes = remote_urls(root)?;
    let parsed: Vec<(String, Option<Forge>)> = remotes
        .into_iter()
        .map(|(name, url)| {
            let forge = github::parse_github_remote(&url)
                .map(|repository| {
                    Forge::GitHub(github::GitHubRemote { name: name.clone(), repository })
                })
                .or_else(|| gitlab::parse_gitlab_remote(&url).map(Forge::GitLab));
            (name, forge)
        })
        .collect();
    if let Some(origin) = parsed.iter().find(|(name, _)| name == "origin")
        && origin.1.is_some()
    {
        return Ok(origin.1.clone());
    }
    if let Some(github) = parsed.iter().find_map(|(_, forge)| match forge {
        Some(Forge::GitHub(remote)) => Some(Forge::GitHub(remote.clone())),
        _ => None,
    }) {
        return Ok(Some(github));
    }
    Ok(parsed.into_iter().find_map(|(_, forge)| forge))
}

pub fn repository_identity_for(root: &Path) -> Option<Value> {
    match resolve(root).ok().flatten()? {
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
        let selected = selected_projects(projects, request);
        if selected.is_empty()
            && request
                .get("host")
                .and_then(Value::as_str)
                .is_some_and(|host| !host.trim().is_empty())
        {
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
        if gitlab_ids.is_empty() {
            return github::handle(projects, request);
        }
        if github_ids.is_empty() {
            return gitlab::handle(projects, &gitlab_request(request));
        }
        let mut github_req = request.clone();
        github_req["projectIds"] = Value::Array(github_ids);
        if let Some(object) = github_req.as_object_mut() {
            object.remove("projectId");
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
    if target_is_gitlab(projects, request) {
        gitlab::handle(projects, &gitlab_request(request))
    } else {
        github::handle(projects, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
