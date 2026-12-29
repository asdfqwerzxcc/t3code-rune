//! Read-only GitHub access for HelmR through the real, authenticated `gh` CLI.
//!
//! Only fixed read-only commands are built here: `gh pr list`, `gh pr view`, `gh pr diff`,
//! `gh issue list`, `gh issue view` and `gh api` GET calls. No mutation command is ever built,
//! and no token is read or stored by this host: `gh` uses its own existing authentication.

use std::cell::Cell;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::git_support;
use crate::projects::Project;
use crate::workspace;

const GH_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_GH_STDOUT: usize = 4 * 1024 * 1024;
const MAX_GH_STDERR: usize = 64 * 1024;
const MAX_GH_PATCH: usize = 2 * 1024 * 1024;
const MAX_MESSAGE: usize = 1200;
const MAX_PR_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REVIEW_COMMENTS: usize = 100;

const PR_LIST_FIELDS: &str = "additions,author,baseRefName,createdAt,deletions,headRefName,isDraft,labels,mergeable,number,reviewDecision,state,statusCheckRollup,title,updatedAt,url";
thread_local! {
    static GH_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

struct GhDeadlineGuard(Option<Instant>);

impl Drop for GhDeadlineGuard {
    fn drop(&mut self) {
        GH_DEADLINE.with(|slot| slot.set(self.0));
    }
}

const PR_VIEW_FIELDS: &str = "additions,author,baseRefName,body,changedFiles,closedAt,comments,commits,createdAt,deletions,headRefName,headRefOid,headRepository,headRepositoryOwner,isDraft,labels,latestReviews,maintainerCanModify,mergeStateStatus,mergeable,mergedAt,number,reviewDecision,reviewRequests,reviews,state,statusCheckRollup,title,updatedAt,url";
const ISSUE_VIEW_FIELDS: &str = "assignees,author,body,closedAt,comments,createdAt,labels,number,state,stateReason,title,updatedAt,url";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubRemote {
    pub name: String,
    pub repository: String,
}

#[derive(Debug)]
struct GhFailure {
    reason: String,
    message: String,
}

impl GhFailure {
    fn value(&self) -> Value {
        json!({ "reason": self.reason, "message": self.message })
    }
}

fn cap_text(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn trim_message(text: &str) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cap_text(&compact, MAX_MESSAGE)
}

/// Parses HTTPS, SSH and `git@github.com:` GitHub remotes into `owner/repository`.
pub fn parse_github_remote(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let is_github_host = |host: &str| {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        host == "github.com" || host == "www.github.com"
    };
    let (host_ok, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "https" | "http" | "ssh" | "git") {
            return None;
        }
        let rest = rest.split(['?', '#']).next()?;
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_port.split(':').next().unwrap_or(host_port);
        (is_github_host(host), path)
    } else {
        // scp-like `[user@]host:path` or `[user@]host/path`.
        let rest = url.rsplit_once('@').map(|(_, rest)| rest).unwrap_or(url);
        let (host, path) = if let Some((host, path)) = rest.split_once(':') {
            (host, path)
        } else if let Some((host, path)) = rest.split_once('/') {
            (host, path)
        } else {
            return None;
        };
        (is_github_host(host), path)
    };
    if !host_ok {
        return None;
    }
    let path = path.split(['?', '#']).next()?.trim_matches('/');
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let owner = parts.next()?;
    let repo = parts.next()?.strip_suffix(".git").unwrap_or_else(|| {
        // Re-read the original segment when it has no `.git` suffix.
        path.split('/').filter(|part| !part.is_empty()).nth(1).unwrap_or("")
    });
    if owner.is_empty()
        || repo.is_empty()
        || !owner.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || !repo.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn github_remote_for(root: &Path) -> Result<Option<GitHubRemote>, String> {
    if !root.is_dir() {
        return Ok(None);
    }
    let (ok, raw) =
        git_support::run_git(root, &["config", "--get-regexp", r"^remote\..*\.url$"], true)?;
    if !ok || raw.trim().is_empty() {
        return Ok(None);
    }
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in raw.lines() {
        let Some((key, value)) = line.trim().split_once(' ') else { continue };
        let Some(name) = key.strip_prefix("remote.").and_then(|rest| rest.strip_suffix(".url"))
        else {
            continue;
        };
        if let Some(repo) = parse_github_remote(value) {
            remotes.push((name.to_string(), repo));
        }
    }
    if let Some(origin) = remotes.iter().find(|(name, _)| name == "origin") {
        return Ok(Some(GitHubRemote { name: origin.0.clone(), repository: origin.1.clone() }));
    }
    Ok(remotes.into_iter().next().map(|(name, repository)| GitHubRemote { name, repository }))
}

/// The T3 project repository identity for a real GitHub remote, or None when this project has no
/// GitHub remote (so PR/Issue surfaces show an honest error instead of a fake identity).
pub fn repository_identity_for(root: &Path) -> Option<Value> {
    let remote = github_remote_for(root).ok().flatten()?;
    let (owner, name) = remote.repository.split_once('/')?;
    Some(json!({
        "canonicalKey": format!("github.com/{}", remote.repository.to_lowercase()),
        "webUrl": format!("https://github.com/{}", remote.repository),
        "rootPath": root.display().to_string(),
        "displayName": remote.repository,
        "provider": "github",
        "owner": owner,
        "name": name,
        "locator": {},
    }))
}

fn gh_bin() -> String {
    std::env::var("HELMR_GH_BIN").unwrap_or_else(|_| "gh".into())
}

fn classify_gh_failure(stderr: &str, stdout: &str) -> GhFailure {
    let detail = if stderr.trim().is_empty() { stdout } else { stderr };
    let lower = detail.to_lowercase();
    let (reason, message) = if lower.contains("not logged in")
        || lower.contains("gh auth login")
        || lower.contains("authentication")
        || lower.contains("bad credentials")
        || lower.contains("http 401")
        || lower.contains("requires authentication")
    {
        (
            "cli-unauthenticated",
            "The GitHub CLI (gh) is not signed in on this host. Run `gh auth login`.",
        )
    } else if lower.contains("rate limit") || lower.contains("http 429") {
        ("rate-limited", "GitHub rate limit was reached. Try again later.")
    } else if lower.contains("repository has disabled issues") {
        ("issues-disabled", "Issues are disabled for this GitHub repository.")
    } else if lower.contains("could not resolve to a repository")
        || lower.contains("not found")
        || lower.contains("http 404")
    {
        ("not-found", "The GitHub repository or item was not found.")
    } else if detail.trim().is_empty() {
        ("operation-failed", "The GitHub CLI command failed.")
    } else {
        ("operation-failed", detail.trim())
    };
    GhFailure { reason: reason.into(), message: trim_message(message) }
}

#[cfg(test)]
fn run_gh_with(bin: &str, cwd: &Path, args: &[String]) -> Result<String, GhFailure> {
    run_gh_with_deadline(bin, cwd, args, Instant::now() + GH_TIMEOUT)
}

fn run_gh_with_deadline(
    bin: &str,
    cwd: &Path,
    args: &[String],
    deadline: Instant,
) -> Result<String, GhFailure> {
    if Instant::now() >= deadline {
        return Err(GhFailure {
            reason: "timeout".into(),
            message: "The GitHub CLI command exceeded its shared time budget.".into(),
        });
    }
    let mut child = Command::new(bin)
        .args(args)
        .current_dir(if cwd.is_dir() { cwd } else { Path::new(".") })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                GhFailure {
                    reason: "cli-missing".into(),
                    message: "The GitHub CLI (gh) is not installed or not on PATH for helmr-host."
                        .into(),
                }
            } else {
                GhFailure {
                    reason: "operation-failed".into(),
                    message: format!("could not run gh: {error}"),
                }
            }
        })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_rx = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut stream) = stdout {
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > MAX_GH_STDOUT {
                            break;
                        }
                    }
                }
            }
        }
        buf
    });
    let err_rx = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut stream) = stderr {
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > MAX_GH_STDERR {
                            break;
                        }
                    }
                }
            }
        }
        buf
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GhFailure {
                        reason: "timeout".into(),
                        message:
                            "The GitHub CLI command timed out or exceeded its shared time budget."
                                .into(),
                    });
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GhFailure {
                    reason: "operation-failed".into(),
                    message: format!("gh could not be waited on: {error}"),
                });
            }
        }
    };
    let stdout = out_rx.join().unwrap_or_default();
    let stderr = err_rx.join().unwrap_or_default();
    if stdout.len() > MAX_GH_STDOUT {
        return Err(GhFailure {
            reason: "output-too-large".into(),
            message: "The GitHub CLI answer exceeded the 4 MiB limit.".into(),
        });
    }
    let out = String::from_utf8_lossy(&stdout).into_owned();
    let err = String::from_utf8_lossy(&stderr).into_owned();
    if !status.success() {
        return Err(classify_gh_failure(&err, &out));
    }
    Ok(out)
}

fn run_gh(root: &Path, args: &[String]) -> Result<String, GhFailure> {
    let deadline =
        GH_DEADLINE.with(|slot| slot.get()).unwrap_or_else(|| Instant::now() + GH_TIMEOUT);
    run_gh_with_deadline(&gh_bin(), root, args, deadline)
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

struct ResolvedProject {
    project: Project,
    remote: GitHubRemote,
    root: PathBuf,
}

fn selected_projects(projects: &[Project], request: &Value) -> Vec<Project> {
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
        .map(str::to_ascii_lowercase);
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
            Some(wanted) => {
                *wanted == "github.com"
                    && matches!(github_remote_for(&project.root_path()), Ok(Some(_)))
            }
            None => true,
        })
        .cloned()
        .collect()
}

fn resolve_projects(projects: &[Project], request: &Value) -> (Vec<ResolvedProject>, Vec<Value>) {
    let mut resolved = Vec::new();
    let mut errors = Vec::new();
    for project in selected_projects(projects, request) {
        let root = project.root_path();
        let remote = match github_remote_for(&root) {
            Ok(Some(remote)) => remote,
            Ok(None) => {
                errors.push(json!({
                    "projectId": project.id,
                    "projectTitle": project.title,
                    "provider": "github",
                    "host": "github.com",
                    "reason": "no-github-remote",
                    "message": "No GitHub remote is configured for this project (add an origin or other GitHub remote URL).",
                }));
                continue;
            }
            Err(error) => {
                errors.push(json!({
                    "projectId": project.id,
                    "projectTitle": project.title,
                    "provider": "github",
                    "host": "github.com",
                    "reason": "git-error",
                    "message": error,
                }));
                continue;
            }
        };
        resolved.push(ResolvedProject { project, remote, root });
    }
    (resolved, errors)
}

fn project_payload(resolved: &ResolvedProject) -> Value {
    json!({
        "projectId": resolved.project.id,
        "projectTitle": resolved.project.title,
        "workspaceRoot": resolved.project.workspace_root,
        "repository": resolved.remote.repository,
        "host": "github.com",
        "provider": "github",
        "remoteName": resolved.remote.name,
    })
}

fn failure_response(error: GhFailure) -> Value {
    let mut value = error.value();
    value["ok"] = json!(false);
    value
}

fn map_state(value: Option<&str>, fallback: &str) -> String {
    match value.unwrap_or(fallback).to_ascii_lowercase().as_str() {
        "open" => "open".into(),
        "closed" => "closed".into(),
        "merged" => "merged".into(),
        "all" => "all".into(),
        other => other.to_string(),
    }
}

fn pr_checks_state(item: &Value) -> Option<&'static str> {
    let checks = item.get("statusCheckRollup").and_then(Value::as_array)?;
    if checks.is_empty() {
        return None;
    }
    let mut pending = false;
    for check in checks {
        let status = check
            .get("conclusion")
            .or_else(|| check.get("state"))
            .or_else(|| check.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        match status.as_str() {
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" => {
                return Some("failing");
            }
            _ => pending = true,
        }
    }
    Some(if pending { "pending" } else { "passing" })
}

fn pr_matches_filters(item: &Value, filters: &Value) -> bool {
    let is_draft = item.get("isDraft").and_then(Value::as_bool).unwrap_or(false);
    if let Some(draft) = filters.get("draft").and_then(Value::as_str) {
        match draft {
            "only" if !is_draft => return false,
            "hide" if is_draft => return false,
            _ => {}
        }
    }
    if let Some(author) = filters.get("author").and_then(Value::as_str) {
        let login =
            item.get("author").and_then(|a| a.get("login")).and_then(Value::as_str).unwrap_or("");
        if !login.eq_ignore_ascii_case(author) {
            return false;
        }
    }
    let labels: Vec<String> = item
        .get("labels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|label| label.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(groups) = filters.get("labels").and_then(Value::as_array) {
        for group in groups {
            let wanted: Vec<&str> = group
                .as_array()
                .map(|g| g.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !wanted.is_empty()
                && !wanted
                    .iter()
                    .any(|want| labels.iter().any(|name| name.eq_ignore_ascii_case(want)))
            {
                return false;
            }
        }
    }
    for excluded in string_list(filters.get("excludedLabels")) {
        if labels.iter().any(|name| name.eq_ignore_ascii_case(&excluded)) {
            return false;
        }
    }
    if let Some(review) = filters.get("review").and_then(Value::as_str) {
        let decision = item.get("reviewDecision").and_then(Value::as_str).unwrap_or("");
        let want = match review {
            "approved" => "APPROVED",
            "changes-requested" => "CHANGES_REQUESTED",
            "review-required" => "REVIEW_REQUIRED",
            "none" => "",
            _ => return true,
        };
        if review == "none" {
            if decision == "APPROVED"
                || decision == "CHANGES_REQUESTED"
                || decision == "REVIEW_REQUIRED"
            {
                return false;
            }
        } else if decision != want {
            return false;
        }
    }
    if let Some(checks) = filters.get("checks").and_then(Value::as_str) {
        let actual = pr_checks_state(item);
        let want = match checks {
            "passing" => Some("passing"),
            "failing" => Some("failing"),
            "pending" => Some("pending"),
            _ => None,
        };
        if want.is_some() && actual != want {
            return false;
        }
    }
    true
}

fn handle_pr_list(projects: &[Project], request: &Value) -> Value {
    let (resolved, mut errors) = resolve_projects(projects, request);
    let state = map_state(request.get("state").and_then(Value::as_str), "open");
    let state = match state.as_str() {
        "open" | "closed" | "merged" | "all" => state,
        _ => "open".into(),
    };
    let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 500) as usize;
    let fetch_limit = if limit < 500 { limit + 1 } else { limit };
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_string);
    let involvement = request.get("involvement").and_then(Value::as_str).unwrap_or("all");
    let filters = request.get("filters").cloned().unwrap_or_else(|| json!({}));
    let mut results = Vec::new();
    for project in resolved {
        let mut gh_args = args(&[
            "pr",
            "list",
            "-R",
            &project.remote.repository,
            "--state",
            &state,
            "--limit",
            &fetch_limit.to_string(),
            "--json",
            PR_LIST_FIELDS,
        ]);
        if involvement == "authored" {
            gh_args.extend(args(&["--author", "@me"]));
        }
        let search = match (involvement == "reviewing", query.as_deref()) {
            (true, Some(text)) => Some(format!("{text} review-requested:@me")),
            (true, None) => Some("review-requested:@me".to_string()),
            (false, Some(text)) => Some(text.to_string()),
            (false, None) => None,
        };
        if let Some(search) = search {
            gh_args.extend(args(&["--search", &search]));
        }
        match run_gh(&project.root, &gh_args) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Array(items)) => {
                    let raw_count = items.len();
                    let filtered: Vec<Value> = items
                        .into_iter()
                        .filter(|item| pr_matches_filters(item, &filters))
                        .collect();
                    let truncated = raw_count > limit || filtered.len() > limit;
                    let page: Vec<Value> = filtered.into_iter().take(limit).collect();
                    let mut payload = project_payload(&project);
                    payload["items"] = Value::Array(page);
                    payload["truncated"] = json!(truncated);
                    results.push(payload);
                }
                _ => {
                    errors.push(json!({
                        "projectId": project.project.id,
                        "projectTitle": project.project.title,
                        "provider": "github",
                        "host": "github.com",
                        "reason": "operation-failed",
                        "message": "gh pr list returned a response that was not a JSON array.",
                    }));
                }
            },
            Err(error) => {
                let mut entry = error.value();
                entry["projectId"] = json!(project.project.id);
                entry["projectTitle"] = json!(project.project.title);
                entry["provider"] = json!("github");
                entry["host"] = json!("github.com");
                errors.push(entry);
            }
        }
    }
    json!({
        "ok": true,
        "type": "github_result",
        "results": results,
        "errors": errors,
        "repository": "github",
    })
}

fn requested_number(request: &Value) -> Option<u64> {
    request.get("number").and_then(Value::as_u64).or_else(|| {
        request
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .and_then(|key| key.trim_start_matches('#').parse().ok())
    })
}

fn find_target<'a>(
    projects: &'a [Project],
    request: &Value,
) -> Result<(ResolvedProject, u64), Value> {
    let number = requested_number(request)
        .ok_or_else(|| json!({ "ok": false, "reason": "invalid-request", "message": "Missing pull request or issue number." }))?;
    let project_id = request.get("projectId").and_then(Value::as_str);
    let repository = request.get("repository").and_then(Value::as_str);
    let candidates = selected_projects(projects, &json!({ "projectId": project_id }))
        .into_iter()
        .chain(
            project_id.filter(|id| !id.is_empty()).into_iter().flat_map(|_| Vec::<Project>::new()),
        )
        .collect::<Vec<_>>();
    let mut pool = candidates;
    if project_id.is_none_or(str::is_empty) {
        pool = projects.iter().filter(|p| p.archived_at.is_none()).cloned().collect();
    }
    let mut last_error: Option<Value> = None;
    for project in pool {
        let root = project.root_path();
        let remote = match github_remote_for(&root) {
            Ok(Some(remote)) => remote,
            Ok(None) => {
                last_error = Some(json!({
                    "ok": false,
                    "reason": "no-github-remote",
                    "message": "No GitHub remote is configured for this project.",
                }));
                continue;
            }
            Err(error) => {
                last_error = Some(json!({
                    "ok": false,
                    "reason": "git-error",
                    "message": error,
                }));
                continue;
            }
        };
        if let Some(wanted) = repository.filter(|name| !name.is_empty()) {
            if !remote.repository.eq_ignore_ascii_case(wanted) {
                continue;
            }
        }
        return Ok((ResolvedProject { project, remote, root }, number));
    }
    Err(last_error.unwrap_or_else(|| {
        json!({
            "ok": false,
            "reason": "no-github-remote",
            "message": "No project with a matching GitHub remote was found.",
        })
    }))
}

fn handle_pr_view(projects: &[Project], request: &Value) -> Value {
    let (target, number) = match find_target(projects, request) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let gh_args = args(&[
        "pr",
        "view",
        &number.to_string(),
        "-R",
        &target.remote.repository,
        "--json",
        PR_VIEW_FIELDS,
    ]);
    match run_gh(&target.root, &gh_args) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(mut data) => {
                match fetch_review_comments(&target, number) {
                    Ok(comments) => data["reviewComments"] = Value::Array(comments),
                    Err(error) => data["reviewCommentsError"] = json!(error.message),
                }
                let mut payload = project_payload(&target);
                payload["ok"] = json!(true);
                payload["type"] = json!("github_result");
                payload["data"] = data;
                payload
            }
            Err(_) => failure_response(GhFailure {
                reason: "operation-failed".into(),
                message: "gh pr view returned invalid JSON.".into(),
            }),
        },
        Err(error) => failure_response(error),
    }
}

fn fetch_pr_head(target: &ResolvedProject, number: u64) -> Result<String, GhFailure> {
    let raw = run_gh(
        &target.root,
        &args(&[
            "pr",
            "view",
            &number.to_string(),
            "-R",
            &target.remote.repository,
            "--json",
            "headRefOid",
        ]),
    )?;
    let value: Value = serde_json::from_str(&raw).map_err(|_| GhFailure {
        reason: "operation-failed".into(),
        message: "gh pr view returned invalid JSON for the pull request head.".into(),
    })?;
    value
        .get("headRefOid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GhFailure {
            reason: "operation-failed".into(),
            message: "The pull request head commit is unavailable.".into(),
        })
}

fn fetch_review_comments(target: &ResolvedProject, number: u64) -> Result<Vec<Value>, GhFailure> {
    let endpoint = format!(
        "repos/{}/pulls/{number}/comments?per_page={MAX_REVIEW_COMMENTS}",
        target.remote.repository
    );
    let raw = run_gh(&target.root, &args(&["api", &endpoint]))?;
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(items)) => Ok(items),
        Ok(_) => Err(GhFailure {
            reason: "operation-failed".into(),
            message: "GitHub review comments response was not a JSON array.".into(),
        }),
        Err(_) => Err(GhFailure {
            reason: "operation-failed".into(),
            message: "GitHub review comments response was invalid JSON.".into(),
        }),
    }
}

fn encode_repo_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim().trim_start_matches('/').trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("The file path is empty or invalid.".into());
    }
    Ok(trimmed.split('/').map(percent_encode).collect::<Vec<_>>().join("/"))
}

fn handle_pr_file_contents(projects: &[Project], request: &Value) -> Value {
    let (target, number) = match find_target(projects, request) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let path = request
        .get("newPath")
        .or_else(|| request.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let Some(path) = path else {
        return json!({
            "ok": false,
            "reason": "invalid-request",
            "message": "Missing file path for pull request file contents.",
        });
    };
    let change_type = request.get("changeType").and_then(Value::as_str).unwrap_or("");
    if change_type == "deleted" {
        return failure_response(GhFailure {
            reason: "unsupported-change".into(),
            message: "Deleted files have no new-side contents to load read-only.".into(),
        });
    }
    let commit = request
        .get("commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|commit| !commit.is_empty())
        .map(str::to_string);
    let commit = match commit {
        Some(commit) => commit,
        None => match fetch_pr_head(&target, number) {
            Ok(commit) => commit,
            Err(error) => return failure_response(error),
        },
    };
    let encoded_path = match encode_repo_path(path) {
        Ok(path) => path,
        Err(message) => {
            return failure_response(GhFailure { reason: "invalid-request".into(), message });
        }
    };
    let endpoint = format!(
        "repos/{}/contents/{}?ref={}",
        target.remote.repository,
        encoded_path,
        percent_encode(&commit)
    );
    let raw = match run_gh(&target.root, &args(&["api", &endpoint])) {
        Ok(raw) => raw,
        Err(error) => return failure_response(error),
    };
    let value: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => {
            return failure_response(GhFailure {
                reason: "operation-failed".into(),
                message: "GitHub file contents response was invalid JSON.".into(),
            });
        }
    };
    if !value.is_object() {
        return failure_response(GhFailure {
            reason: "operation-failed".into(),
            message: "GitHub file contents response was not a file.".into(),
        });
    }
    let size = value.get("size").and_then(Value::as_u64).unwrap_or(0) as usize;
    if size > MAX_PR_FILE_BYTES {
        return failure_response(GhFailure {
            reason: "file-too-large".into(),
            message: format!(
                "The file is too large to load as read-only text ({} bytes; limit {}).",
                size, MAX_PR_FILE_BYTES
            ),
        });
    }
    let encoding = value.get("encoding").and_then(Value::as_str).unwrap_or("base64");
    if encoding != "base64" {
        return failure_response(GhFailure {
            reason: "operation-failed".into(),
            message: format!("GitHub returned unsupported file encoding: {encoding}"),
        });
    }
    let encoded = value.get("content").and_then(Value::as_str).unwrap_or("");
    let bytes = match workspace::base64_decode(encoded) {
        Ok(bytes) => bytes,
        Err(error) => {
            return failure_response(GhFailure {
                reason: "operation-failed".into(),
                message: format!("GitHub file contents could not be decoded: {error}"),
            });
        }
    };
    if bytes.len() > MAX_PR_FILE_BYTES {
        return failure_response(GhFailure {
            reason: "file-too-large".into(),
            message: format!(
                "The file is larger than the {} byte read-only limit.",
                MAX_PR_FILE_BYTES
            ),
        });
    }
    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        return failure_response(GhFailure {
            reason: "binary-file".into(),
            message: "Binary files cannot be loaded as UTF-8 text.".into(),
        });
    }
    let text = String::from_utf8(bytes.clone()).unwrap_or_default();
    json!({
        "ok": true,
        "type": "github_result",
        "projectId": target.project.id,
        "repository": target.remote.repository,
        "path": path,
        "commit": commit,
        "sizeBytes": bytes.len(),
        "newContents": text,
    })
}

fn handle_pr_diff(projects: &[Project], request: &Value) -> Value {
    let (target, number) = match find_target(projects, request) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let gh_args = args(&["pr", "diff", &number.to_string(), "-R", &target.remote.repository]);
    match run_gh(&target.root, &gh_args) {
        Ok(raw) => {
            let truncated = raw.len() > MAX_GH_PATCH;
            let patch = if truncated { cap_text(&raw, MAX_GH_PATCH) } else { raw };
            json!({
                "ok": true,
                "type": "github_result",
                "projectId": target.project.id,
                "repository": target.remote.repository,
                "patch": patch,
                "truncated": truncated,
            })
        }
        Err(error) => failure_response(error),
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn handle_issue_list(projects: &[Project], request: &Value) -> Value {
    let (resolved, mut errors) = resolve_projects(projects, request);
    let state = match request.get("state").and_then(Value::as_str).unwrap_or("open") {
        "closed" => "closed",
        "all" => "all",
        "open" => "open",
        _ => "open",
    };
    let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 100);
    let cursors = request.get("cursors").and_then(Value::as_object);
    let labels: Vec<String> = string_list(request.get("labels"))
        .into_iter()
        .map(|label| label.trim().to_string())
        .filter(|label| !label.is_empty())
        .collect();
    let assignee = request
        .get("assignee")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let involvement = request.get("involvement").and_then(Value::as_str).unwrap_or("all");
    let query =
        request.get("query").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
    let order = match request.get("sort").and_then(Value::as_str).unwrap_or("updated") {
        "created" => "created",
        _ => "updated",
    };
    let mut results = Vec::new();
    for project in resolved {
        // GitHub search returns issues only (no PRs), with the real comment count, and supports
        // the same state/label/assignee/involvement qualifiers as the real tracker UI.
        let mut terms = vec![format!("repo:{}", project.remote.repository), "is:issue".to_string()];
        match state {
            "open" => terms.push("is:open".into()),
            "closed" => terms.push("is:closed".into()),
            _ => {}
        }
        for label in &labels {
            terms.push(format!("label:\"{}\"", label.replace('"', "")));
        }
        if let Some(name) = assignee {
            terms.push(format!("assignee:{name}"));
        }
        match involvement {
            "authored" => terms.push("author:@me".into()),
            "assigned" => terms.push("assignee:@me".into()),
            "mentioned" => terms.push("mentions:@me".into()),
            _ => {}
        }
        if let Some(text) = query {
            terms.push(text.to_string());
        }
        let search = terms.join(" ");
        let cursor_key = format!("github.com {}", project.remote.repository);
        let page = cursors
            .and_then(|map| map.get(&cursor_key))
            .and_then(Value::as_str)
            .and_then(|cursor| cursor.parse::<u64>().ok())
            .unwrap_or(1)
            .max(1);
        let endpoint = format!(
            "search/issues?q={}&per_page={limit}&page={page}&sort={order}&order=desc",
            percent_encode(&search)
        );
        match run_gh(&project.root, &args(&["api", &endpoint])) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(result) => {
                    let items =
                        result.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
                    let kept: Vec<Value> = items
                        .into_iter()
                        .filter(|item| item.get("pull_request").is_none_or(Value::is_null))
                        .filter_map(|mut item| {
                            // The search API puts its API URL in `url` and the human URL in
                            // `html_url`; T3 needs the human GitHub URL.
                            if let Some(url) = item.get("html_url").cloned() {
                                item["url"] = url;
                            }
                            Some(item)
                        })
                        .collect();
                    let total_count = result
                        .get("total_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(kept.len() as u64);
                    let reachable = total_count.min(1000);
                    let has_more = page.saturating_mul(limit) < reachable;
                    let mut payload = project_payload(&project);
                    payload["items"] = Value::Array(kept);
                    payload["nextCursor"] =
                        if has_more { json!((page + 1).to_string()) } else { Value::Null };
                    results.push(payload);
                }
                _ => {
                    errors.push(json!({
                        "projectId": project.project.id,
                        "projectTitle": project.project.title,
                        "repository": project.remote.repository,
                        "provider": "github",
                        "host": "github.com",
                        "reason": "operation-failed",
                        "message": "gh api search/issues returned invalid JSON.",
                    }));
                }
            },
            Err(error) => {
                let mut entry = error.value();
                entry["projectId"] = json!(project.project.id);
                entry["projectTitle"] = json!(project.project.title);
                entry["repository"] = json!(project.remote.repository);
                entry["provider"] = json!("github");
                entry["host"] = json!("github.com");
                errors.push(entry);
            }
        }
    }
    json!({
        "ok": true,
        "type": "github_result",
        "results": results,
        "errors": errors,
    })
}

fn handle_issue_detail(projects: &[Project], request: &Value) -> Value {
    let (target, number) = match find_target(projects, request) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let gh_args = args(&[
        "issue",
        "view",
        &number.to_string(),
        "-R",
        &target.remote.repository,
        "--json",
        ISSUE_VIEW_FIELDS,
    ]);
    match run_gh(&target.root, &gh_args) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(data) => {
                let mut payload = project_payload(&target);
                payload["ok"] = json!(true);
                payload["type"] = json!("github_result");
                payload["data"] = data;
                payload
            }
            Err(_) => failure_response(GhFailure {
                reason: "operation-failed".into(),
                message: "gh issue view returned invalid JSON.".into(),
            }),
        },
        Err(error) => failure_response(error),
    }
}

/// The host entry point for the read-only GitHub RPCs. `projects` is a snapshot; no network call
/// holds the core mutex.
#[cfg(test)]
pub fn handle(projects: &[Project], request: &Value) -> Value {
    handle_until(projects, request, Instant::now() + GH_TIMEOUT)
}

/// Host entry point with the caller's absolute forge deadline; every `gh` child shares it.
pub(crate) fn handle_until(projects: &[Project], request: &Value, deadline: Instant) -> Value {
    let _guard = GhDeadlineGuard(GH_DEADLINE.with(|slot| slot.replace(Some(deadline))));
    handle_inner(projects, request)
}

fn handle_inner(projects: &[Project], request: &Value) -> Value {
    match request.get("type").and_then(Value::as_str).unwrap_or("") {
        "github_pr_list" => handle_pr_list(projects, request),
        "github_pr_view" => handle_pr_view(projects, request),
        "github_pr_file_contents" => handle_pr_file_contents(projects, request),
        "github_pr_diff" => handle_pr_diff(projects, request),
        "github_issue_list" => handle_issue_list(projects, request),
        "github_issue_detail" => handle_issue_detail(projects, request),
        other => json!({
            "ok": false,
            "reason": "invalid-request",
            "message": format!("Unknown GitHub request: {other}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helmr-github-{name}-{}-{}",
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

    #[test]
    fn parses_github_remote_forms_and_rejects_other_hosts() {
        assert_eq!(
            parse_github_remote("https://github.com/sisyphuslabs/dori-superagent.git").as_deref(),
            Some("sisyphuslabs/dori-superagent")
        );
        assert_eq!(
            parse_github_remote("git@github.com:asdfqwerzxcc/dori-superagent.git").as_deref(),
            Some("asdfqwerzxcc/dori-superagent")
        );
        assert_eq!(
            parse_github_remote("ssh://git@github.com/owner/repo").as_deref(),
            Some("owner/repo")
        );
        assert_eq!(
            parse_github_remote("https://GitHub.COM/Owner/Repo.git").as_deref(),
            Some("Owner/Repo")
        );
        assert_eq!(
            parse_github_remote("git@GITHUB.COM:Owner/Repo.git").as_deref(),
            Some("Owner/Repo")
        );
        assert_eq!(
            parse_github_remote("SSH://git@GITHUB.COM:22/Owner/Repo.git").as_deref(),
            Some("Owner/Repo")
        );
        assert_eq!(
            parse_github_remote("ssh://git@github.com:22/Owner/Repo").as_deref(),
            Some("Owner/Repo")
        );
        assert_eq!(parse_github_remote("https://gitlab.com/owner/repo.git"), None);
        assert_eq!(parse_github_remote("https://notgithub.com/owner/repo.git"), None);
        assert_eq!(parse_github_remote("C:/tmp/bare.git"), None);
        assert_eq!(parse_github_remote(""), None);
    }

    #[test]
    fn resolves_github_remote_from_real_git_config_and_reports_absent_remote() {
        let dir = scratch("remote");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "upstream", "git@github.com:owner/upstream.git"]);
        git(
            &dir,
            &["remote", "add", "origin", "https://github.com/sisyphuslabs/dori-superagent.git"],
        );
        let remote = github_remote_for(&dir).unwrap().unwrap();
        assert_eq!(remote.name, "origin");
        assert_eq!(remote.repository, "sisyphuslabs/dori-superagent");

        git(&dir, &["remote", "remove", "origin"]);
        git(&dir, &["remote", "remove", "upstream"]);
        git(&dir, &["remote", "add", "origin", "C:/tmp/local-bare.git"]);
        assert!(github_remote_for(&dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encodes_repo_paths_for_real_contents_api() {
        assert_eq!(encode_repo_path("README.md").unwrap(), "README.md");
        assert_eq!(
            encode_repo_path("skills/dori mode/a+b.md").unwrap(),
            "skills/dori%20mode/a%2Bb.md"
        );
        assert!(encode_repo_path("").is_err());
        assert!(encode_repo_path("   ").is_err());
    }

    #[test]
    fn missing_gh_bin_reports_cli_missing_and_never_runs_a_shell() {
        let dir = scratch("missing-gh");
        let error =
            run_gh_with("helmr-gh-definitely-missing", &dir, &args(&["pr", "list"])).unwrap_err();
        assert_eq!(error.reason, "cli-missing");
        assert!(error.message.contains("gh"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_gh_failures_honestly() {
        assert_eq!(
            classify_gh_failure("not logged into any GitHub hosts", "").reason,
            "cli-unauthenticated"
        );
        assert_eq!(classify_gh_failure("API rate limit exceeded", "").reason, "rate-limited");
        assert_eq!(
            classify_gh_failure("the 'x' repository has disabled issues", "").reason,
            "issues-disabled"
        );
        assert_eq!(
            classify_gh_failure("Could not resolve to a Repository", "").reason,
            "not-found"
        );
        assert_eq!(classify_gh_failure("something odd", "").reason, "operation-failed");
    }

    #[test]
    fn project_without_github_remote_returns_honest_error_and_no_fake_rows() {
        let dir = scratch("no-remote");
        git(&dir, &["init"]);
        let project = Project {
            id: "p-local".into(),
            title: "Local only".into(),
            workspace_root: dir.display().to_string(),
            created_at: 0,
            updated_at: 0,
            archived_at: None,
            default_thread_env_mode: None,
            default_provider: None,
            default_model: None,
            default_runtime_mode: None,
        };
        let result =
            handle(&[project.clone()], &json!({ "type": "github_pr_list", "state": "open" }));
        assert_eq!(result["ok"], true);
        assert_eq!(result["results"].as_array().unwrap().len(), 0);
        let errors = result["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["reason"], "no-github-remote");
        let contents = handle(
            &[project],
            &json!({
                "type": "github_pr_file_contents",
                "projectId": "p-local",
                "number": 7,
                "path": "README.md",
                "commit": "abc"
            }),
        );
        assert_eq!(contents["ok"], false);
        assert_eq!(contents["reason"], "no-github-remote");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selected_projects_keeps_only_github_projects_for_the_github_host_filter() {
        let gh_dir = scratch("host-gh");
        git(&gh_dir, &["init"]);
        git(&gh_dir, &["remote", "add", "origin", "https://github.com/acme/atlas.git"]);
        let gl_dir = scratch("host-gl");
        git(&gl_dir, &["init"]);
        git(&gl_dir, &["remote", "add", "origin", "https://gitlab.example.com/acme/atlas.git"]);
        let make = |id: &str, root: &Path| Project {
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
        };
        let projects = vec![make("gh", &gh_dir), make("gl", &gl_dir)];
        let selected = selected_projects(&projects, &json!({ "host": "github.com" }));
        assert_eq!(
            selected.iter().map(|project| project.id.as_str()).collect::<Vec<_>>(),
            vec!["gh"]
        );
        let none = selected_projects(&projects, &json!({ "host": "gitlab.example.com" }));
        assert!(none.is_empty());
        let _ = std::fs::remove_dir_all(&gh_dir);
        let _ = std::fs::remove_dir_all(&gl_dir);
    }

    #[test]
    fn shared_deadline_expires_before_spawning_gh_for_a_ready_project() {
        let dir = scratch("shared-deadline");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", "https://github.com/acme/atlas.git"]);
        let project = Project {
            id: "p-deadline".into(),
            title: "Deadline".into(),
            workspace_root: dir.display().to_string(),
            created_at: 0,
            updated_at: 0,
            archived_at: None,
            default_thread_env_mode: None,
            default_provider: None,
            default_model: None,
            default_runtime_mode: None,
        };
        let started = Instant::now();
        let reply = handle_until(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p-deadline", "number": 1}),
            Instant::now() - Duration::from_millis(1),
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "an expired budget must not wait for a gh child"
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["reason"], "timeout", "{reply}");
        assert!(reply["message"].as_str().unwrap_or("").contains("budget"), "{reply}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
