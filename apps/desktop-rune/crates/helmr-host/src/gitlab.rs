//! Read-only GitLab access for HelmR through the real, authenticated `glab` CLI.
//!
//! Ported from T3 Code's `packages/source-control-gitlab` server provider (GitLabCli /
//! GitLabPullRequestCli / GitLabIssueTracker): the same `glab api` endpoints and query parameters,
//! reduced to the read-only surface HelmR exposes. Only GET requests are ever built, and no token
//! is read or stored here: `glab` uses its own existing authentication for the project's host.
//!
//! Every process is run with direct argv (no shell), a deadline, and bounded stdout/stderr. Error
//! text from glab is classified into honest categories and redacted before it reaches the UI.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::forge;
use crate::git_support;
use crate::projects::Project;

const GLAB_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_GLAB_STDOUT: usize = 8 * 1024 * 1024;
const MAX_GLAB_STDERR: usize = 64 * 1024;
const MAX_GLAB_PATCH: usize = 2 * 1024 * 1024;
const MAX_MESSAGE: usize = 1200;
const MAX_PR_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_NOTES: usize = 100;
const MAX_PAGES: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLabRemote {
    /// Web host, lower case, with its port when the remote names one (e.g. `gitlab.example:8443`).
    pub host: String,
    /// Full project path including nested groups, e.g. `group/sub/project`.
    pub project: String,
}

#[derive(Debug)]
struct GlabFailure {
    reason: String,
    message: String,
}

impl GlabFailure {
    fn new(reason: &str, message: &str) -> Self {
        Self { reason: reason.into(), message: trim_message(message) }
    }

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

fn encode_project_path(path: &str) -> String {
    percent_encode(path.trim().trim_matches('/'))
}

/// GitLab hosts: com, its altssh alias, or any host with a `gitlab` label (self-managed GitLab
/// runs on any hostname, which is why the label rule is the same one T3 uses).
fn is_gitlab_hostname(hostname: &str) -> bool {
    let host = hostname.trim_end_matches('.').to_ascii_lowercase();
    host == "gitlab.com"
        || host == "altssh.gitlab.com"
        || host.split('.').any(|label| label == "gitlab")
}

/// Splits a git remote URL into `(host[:port], path)` without any provider decision.
fn split_remote_url(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let (authority, path) = if let Some(rest) = url
        .strip_prefix("ssh://")
        .or_else(|| url.strip_prefix("git://"))
        .or_else(|| url.strip_prefix("https://"))
        .or_else(|| url.strip_prefix("http://"))
    {
        let rest = rest.split(['?', '#']).next()?;
        let (authority, path) = rest.split_once('/')?;
        (authority.to_string(), path.to_string())
    } else {
        let rest = url.strip_prefix("git@")?;
        let (host, path) = rest.split_once(':')?;
        (host.to_string(), path.to_string())
    };
    let authority = authority.rsplit('@').next()?.trim().trim_end_matches(':').to_ascii_lowercase();
    if authority.is_empty() || authority.chars().any(char::is_whitespace) {
        return None;
    }
    let path = path.split(['?', '#']).next()?.trim().trim_matches('/').to_string();
    Some((authority, path))
}

fn hostname_of(host: &str) -> &str {
    host.split(':').next().unwrap_or(host)
}

/// Recognizes `https://`, `http://`, `ssh://`, `git://` and `git@host:path` GitLab remotes.
/// Returns the explicit host and full project path, or None for a non-GitLab or malformed remote.
pub fn parse_gitlab_remote(url: &str) -> Option<GitLabRemote> {
    let (mut host, path) = split_remote_url(url)?;
    let hostname = hostname_of(&host).to_string();
    if !is_gitlab_hostname(&hostname) {
        return None;
    }
    if hostname == "altssh.gitlab.com" {
        host = "gitlab.com".into();
    }
    let project = path.strip_suffix(".git").unwrap_or(&path).trim_matches('/').to_string();
    let segments: Vec<&str> = project.split('/').filter(|part| !part.is_empty()).collect();
    if segments.len() < 2 {
        return None;
    }
    let valid = segments.iter().all(|segment| {
        !segment.is_empty()
            && *segment != "."
            && *segment != ".."
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
    });
    if !valid {
        return None;
    }
    Some(GitLabRemote { host, project: segments.join("/") })
}

/// The project's GitLab remote from its git config, preferring `origin`.
pub fn gitlab_remote_for(root: &Path) -> Result<Option<GitLabRemote>, String> {
    if !root.is_dir() {
        return Ok(None);
    }
    let (ok, raw) =
        git_support::run_git(root, &["config", "--get-regexp", r"^remote\..*\.url$"], true)?;
    if !ok || raw.trim().is_empty() {
        return Ok(None);
    }
    let mut remotes: Vec<(String, GitLabRemote)> = Vec::new();
    for line in raw.lines() {
        let Some((key, value)) = line.trim().split_once(' ') else { continue };
        let Some(name) = key.strip_prefix("remote.").and_then(|rest| rest.strip_suffix(".url"))
        else {
            continue;
        };
        if let Some(remote) = parse_gitlab_remote(value) {
            remotes.push((name.to_string(), remote));
        }
    }
    if let Some(origin) = remotes.iter().find(|(name, _)| name == "origin") {
        return Ok(Some(origin.1.clone()));
    }
    Ok(remotes.into_iter().next().map(|(_, remote)| remote))
}

/// A repository identity for a GitLab remote, in the shape the T3 UI reads. The canonical key is
/// per host and full project path (nested groups included), so two hosts or two groups never
/// collapse into one repository.
pub fn repository_identity_for(root: &Path, remote: &GitLabRemote) -> Value {
    let segments: Vec<&str> = remote.project.split('/').collect();
    let owner = segments.first().copied().unwrap_or("");
    let name = segments.last().copied().unwrap_or("");
    json!({
        "canonicalKey": format!("{}/{}", remote.host.to_lowercase(), remote.project.to_lowercase()),
        "webUrl": format!("https://{}/{}", remote.host, remote.project),
        "rootPath": root.display().to_string(),
        "displayName": remote.project,
        "provider": "gitlab",
        "owner": owner,
        "name": name,
        "locator": {},
    })
}

fn glab_bin() -> String {
    std::env::var("HELMR_GLAB_BIN").unwrap_or_else(|_| "glab".into())
}

/// Redacts credential-looking material from CLI text before it can become an error message.
fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        let rest: String = chars[at..chars.len().min(at + 16)].iter().collect();
        let mut skipped = 0;
        for prefix in [
            "glpat-",
            "gldt-",
            "glft-",
            "gloas-",
            "glrt-",
            "glcbt-",
            "glptt-",
            "glsoat-",
            "glab_",
            "GR1348941",
        ] {
            if rest.len() >= prefix.len() && rest[..prefix.len()].eq_ignore_ascii_case(prefix) {
                out.push_str("[redacted]");
                at += prefix.chars().count();
                while at < chars.len()
                    && !chars[at].is_whitespace()
                    && !matches!(chars[at], '"' | '\'' | ',' | ')' | ']' | '}')
                {
                    at += 1;
                }
                skipped = 1;
                break;
            }
        }
        if skipped == 1 {
            continue;
        }
        // `scheme://user:password@host` -> `scheme://[redacted]@host`
        let tail: String = chars[at..chars.len().min(at + 8)].iter().collect();
        if tail.starts_with("://") {
            let window: String = chars[at..chars.len().min(at + 200)].iter().collect();
            let after = &window[3..];
            let end = after.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(after.len());
            if let Some((_, host)) = after[..end].split_once('@') {
                out.push_str("://");
                out.push_str("[redacted]@");
                out.push_str(host);
                at += 3 + end;
                continue;
            }
        }
        let lower_rest: String = chars[at..chars.len().min(at + 12)].iter().collect();
        let lower = lower_rest.to_ascii_lowercase();
        if lower.starts_with("bearer ")
            || lower.starts_with("token=")
            || lower.starts_with("token:")
        {
            let end = lower.find([' ', '=', ':']).unwrap_or(0);
            let prefix_len = end + 1;
            out.push_str(&chars[at..at + prefix_len].iter().collect::<String>());
            out.push_str("[redacted]");
            at += prefix_len;
            while at < chars.len() && !chars[at].is_whitespace() {
                at += 1;
            }
            continue;
        }
        let ch = chars[at];
        out.push(if ch.is_control() { ' ' } else { ch });
        at += 1;
    }
    out
}

fn classify_glab_failure(stderr: &str, stdout: &str) -> GlabFailure {
    let detail = if stderr.trim().is_empty() { stdout } else { stderr };
    let lower = detail.to_lowercase();
    if lower.contains("not logged in")
        || lower.contains("glab auth login")
        || lower.contains("authentication")
        || lower.contains("unauthorized")
        || lower.contains("bad credentials")
        || lower.contains("invalid token")
        || lower.contains("http 401")
        || lower.contains("401 unauthorized")
    {
        return GlabFailure::new(
            "cli-unauthenticated",
            "The GitLab CLI (glab) is not signed in for this host. Run `glab auth login`.",
        );
    }
    if lower.contains("http 403")
        || lower.contains("403 forbidden")
        || lower.contains("forbidden")
        || lower.contains("insufficient permission")
        || lower.contains("access denied")
        || lower.contains("permission denied")
    {
        return GlabFailure::new(
            "denied",
            "GitLab denied this read for the signed-in account (HTTP 403).",
        );
    }
    if lower.contains("rate limit") || lower.contains("http 429") || lower.contains("429 too many")
    {
        return GlabFailure::new("rate-limited", "GitLab rate limit was reached. Try again later.");
    }
    if lower.contains("could not resolve host")
        || lower.contains("no such host")
        || lower.contains("connection refused")
        || lower.contains("network is unreachable")
        || lower.contains("network unreachable")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("dial tcp")
        || lower.contains("no route to host")
        || lower.contains("tls handshake timeout")
        || lower.contains("connection timed out")
        || lower.contains("i/o timeout")
        || lower.contains("error connecting to")
    {
        return GlabFailure::new(
            "offline",
            "Could not reach the GitLab host. Check the network connection and try again.",
        );
    }
    if lower.contains("project not found")
        || lower.contains("404 not found")
        || lower.contains("http 404")
        || lower.contains("resource not found")
        || lower.contains("not found")
    {
        return GlabFailure::new("not-found", "The GitLab project or item was not found.");
    }
    if detail.trim().is_empty() {
        return GlabFailure::new("operation-failed", "The GitLab CLI command failed.");
    }
    let cleaned = trim_message(&redact(detail));
    if cleaned.is_empty() {
        return GlabFailure::new("operation-failed", "The GitLab CLI command failed.");
    }
    GlabFailure::new("operation-failed", &format!("The GitLab CLI command failed: {cleaned}"))
}

/// The `glab api` argv for a host-pinned read. The path is always a GET (no `--method`), and the
/// host is explicit so a request never falls through to a different configured host.
pub fn api_argv(host: &str, path: &str) -> Vec<String> {
    let mut args = vec!["api".to_string()];
    if !host.contains(':') && !host.eq_ignore_ascii_case("gitlab.com") {
        args.push("--hostname".into());
        args.push(host.to_ascii_lowercase());
    }
    args.push(path.into());
    args
}

fn run_glab_with(bin: &str, cwd: &Path, host: &str, path: &str) -> Result<String, GlabFailure> {
    let args = api_argv(host, path);
    let mut command = Command::new(bin);
    command
        .args(&args)
        .current_dir(if cwd.is_dir() { cwd } else { Path::new(".") })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GLAB_CHECK_UPDATE", "false");
    if host.contains(':') {
        // glab accepts a port in GITLAB_HOST but not in --hostname.
        command.env("GITLAB_HOST", format!("https://{host}"));
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            GlabFailure::new(
                "cli-missing",
                "The GitLab CLI (glab) is not installed or not on PATH for helmr-host.",
            )
        } else {
            GlabFailure::new("operation-failed", &format!("Could not run glab: {error}"))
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
                        if buf.len() > MAX_GLAB_STDOUT {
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
                        if buf.len() > MAX_GLAB_STDERR {
                            break;
                        }
                    }
                }
            }
        }
        buf
    });
    let deadline = Instant::now() + GLAB_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GlabFailure::new("timeout", "The GitLab CLI command timed out."));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GlabFailure::new(
                    "operation-failed",
                    &format!("glab could not be waited on: {error}"),
                ));
            }
        }
    };
    let stdout = out_rx.join().unwrap_or_default();
    let stderr = err_rx.join().unwrap_or_default();
    if stdout.len() > MAX_GLAB_STDOUT {
        return Err(GlabFailure::new(
            "output-too-large",
            "The GitLab CLI answer exceeded the 8 MiB limit.",
        ));
    }
    let out = String::from_utf8_lossy(&stdout).into_owned();
    let err = String::from_utf8_lossy(&stderr).into_owned();
    if !status.success() {
        return Err(classify_glab_failure(&err, &out));
    }
    Ok(out)
}

type Runner<'a> = dyn Fn(&Path, &str, &str) -> Result<String, GlabFailure> + 'a;

fn run_glab(root: &Path, host: &str, path: &str) -> Result<String, GlabFailure> {
    run_glab_with(&glab_bin(), root, host, path)
}

fn parse_json(raw: &str, what: &str) -> Result<Value, GlabFailure> {
    serde_json::from_str(raw).map_err(|_| {
        GlabFailure::new("operation-failed", &format!("glab {what} returned invalid JSON."))
    })
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

fn as_str(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

struct ResolvedProject {
    project: Project,
    remote: GitLabRemote,
    root: PathBuf,
}

fn resolve_projects(projects: &[Project], request: &Value) -> (Vec<ResolvedProject>, Vec<Value>) {
    let mut resolved = Vec::new();
    let mut errors = Vec::new();
    for project in forge::selected_projects(projects, request) {
        let root = project.root_path();
        let remote = match gitlab_remote_for(&root) {
            Ok(Some(remote)) => remote,
            Ok(None) => {
                errors.push(json!({
                    "projectId": project.id,
                    "projectTitle": project.title,
                    "provider": "gitlab",
                    "host": "",
                    "reason": "no-gitlab-remote",
                    "message": "No GitLab remote is configured for this project.",
                }));
                continue;
            }
            Err(error) => {
                errors.push(json!({
                    "projectId": project.id,
                    "projectTitle": project.title,
                    "provider": "gitlab",
                    "host": "",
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
        "repository": resolved.remote.project,
        "host": resolved.remote.host,
        "provider": "gitlab",
        "remoteName": "origin",
    })
}

fn failure_response(error: GlabFailure) -> Value {
    let mut value = error.value();
    value["ok"] = json!(false);
    value
}

fn target_failure(reason: &str, message: &str) -> Value {
    json!({ "ok": false, "reason": reason, "message": message })
}

fn requested_number(request: &Value) -> Option<u64> {
    request.get("number").and_then(Value::as_u64).or_else(|| {
        request
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .and_then(|key| key.trim_start_matches('#').trim_start_matches('!').parse().ok())
    })
}

fn find_target(projects: &[Project], request: &Value) -> Result<(ResolvedProject, u64), Value> {
    let number = requested_number(request).ok_or_else(|| {
        target_failure("invalid-request", "Missing merge request or issue number.")
    })?;
    let project_id = request.get("projectId").and_then(Value::as_str).unwrap_or("");
    let wanted_repo = request.get("repository").and_then(Value::as_str).unwrap_or("");
    let mut pool: Vec<Project> = if !project_id.is_empty() {
        projects.iter().filter(|p| p.id == project_id).cloned().collect()
    } else {
        projects.iter().filter(|p| p.archived_at.is_none()).cloned().collect()
    };
    if pool.is_empty() && !project_id.is_empty() {
        return Err(target_failure("not-found", "No project with this id was found."));
    }
    if !wanted_repo.is_empty() {
        pool.retain(|project| {
            gitlab_remote_for(&project.root_path())
                .ok()
                .flatten()
                .is_some_and(|remote| remote.project.eq_ignore_ascii_case(wanted_repo))
        });
    }
    let mut last_error: Option<Value> = None;
    for project in pool {
        let root = project.root_path();
        match gitlab_remote_for(&root) {
            Ok(Some(remote)) => return Ok((ResolvedProject { project, remote, root }, number)),
            Ok(None) => {
                last_error = Some(target_failure(
                    "no-gitlab-remote",
                    "No GitLab remote is configured for this project.",
                ));
            }
            Err(error) => {
                last_error = Some(target_failure("git-error", &error));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        target_failure("no-gitlab-remote", "No project with a matching GitLab remote was found.")
    }))
}

fn map_state(value: Option<&str>, fallback: &str) -> String {
    match value.unwrap_or(fallback).to_ascii_lowercase().as_str() {
        "open" | "opened" => "open".into(),
        "closed" => "closed".into(),
        "merged" => "merged".into(),
        "all" => "all".into(),
        other => other.to_string(),
    }
}

/// GitLab pipeline status (plus GitHub-style values used by fixtures) to the one word the T3
/// check list reads.
fn pipeline_conclusion(status: &str) -> &'static str {
    match status.to_ascii_lowercase().as_str() {
        "success" => "SUCCESS",
        "failed" | "failure" | "error" => "FAILURE",
        "canceled" | "cancelled" => "CANCELLED",
        "skipped" | "neutral" => "SKIPPED",
        "manual" | "action_required" => "ACTION_REQUIRED",
        "running" | "pending" | "created" | "preparing" | "waiting_for_resource" | "scheduled" => {
            "PENDING"
        }
        _ => "PENDING",
    }
}

fn pipeline_check(mr: &Value) -> Option<Value> {
    let pipeline = mr.get("head_pipeline")?;
    if !pipeline.is_object() {
        return None;
    }
    let id = pipeline.get("id").and_then(Value::as_u64).unwrap_or(0);
    let status = as_str(pipeline, "status");
    let name = pipeline
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Pipeline #{id}"));
    Some(json!({
        "name": name,
        "state": pipeline_conclusion(&status),
        "description": if status.is_empty() { Value::Null } else { json!(status) },
        "detailsUrl": pipeline.get("web_url").and_then(Value::as_str),
    }))
}

fn mergeability(mr: &Value) -> &'static str {
    if mr.get("has_conflicts").and_then(Value::as_bool) == Some(true) {
        return "CONFLICTING";
    }
    let detailed = as_str(mr, "detailed_merge_status").to_ascii_lowercase();
    if detailed == "conflict" || detailed == "need_rebase" {
        return "CONFLICTING";
    }
    if detailed == "mergeable" {
        return "MERGEABLE";
    }
    match as_str(mr, "merge_status").to_ascii_lowercase().as_str() {
        "can_be_merged" => "MERGEABLE",
        "cannot_be_merged" | "cannot_be_merged_recheck" => "CONFLICTING",
        _ => "UNKNOWN",
    }
}

fn normalized_labels(mr: &Value) -> Vec<Value> {
    mr.get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| match label {
                    Value::String(name) => Some(json!({ "name": name, "color": Value::Null })),
                    Value::Object(map) => {
                        let name = map.get("name").and_then(Value::as_str)?;
                        Some(json!({
                            "name": name,
                            "color": map.get("color").and_then(Value::as_str),
                        }))
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn normalized_people(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .map(|people| {
            people
                .iter()
                .filter_map(|person| {
                    let login = person.get("username").and_then(Value::as_str)?;
                    Some(json!({
                        "login": login,
                        "name": person.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn normalized_author(mr: &Value) -> Value {
    match mr.get("author") {
        Some(author) => json!({
            "login": author.get("username").and_then(Value::as_str).unwrap_or("ghost"),
            "name": author.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
        }),
        None => json!({ "login": "ghost", "name": Value::Null }),
    }
}

fn normalize_pr_item(mr: &Value) -> Value {
    let state = as_str(mr, "state").to_ascii_uppercase();
    let draft = mr.get("draft").and_then(Value::as_bool).unwrap_or(false)
        || mr.get("work_in_progress").and_then(Value::as_bool).unwrap_or(false);
    let mut checks = Vec::new();
    if let Some(check) = pipeline_check(mr) {
        checks.push(check);
    }
    json!({
        "number": mr.get("iid").and_then(Value::as_u64).unwrap_or(0),
        "title": mr.get("title").and_then(Value::as_str).unwrap_or(""),
        "url": mr.get("web_url").and_then(Value::as_str).unwrap_or(""),
        "author": normalized_author(mr),
        "headRefName": mr.get("source_branch").and_then(Value::as_str).unwrap_or(""),
        "baseRefName": mr.get("target_branch").and_then(Value::as_str).unwrap_or(""),
        "state": match state.as_str() {
            "MERGED" => "MERGED",
            "CLOSED" | "LOCKED" => "CLOSED",
            _ => "OPEN",
        },
        "isDraft": draft,
        "mergeable": mergeability(mr),
        "additions": 0,
        "deletions": 0,
        "createdAt": mr.get("created_at").and_then(Value::as_str).unwrap_or(""),
        "updatedAt": mr.get("updated_at").and_then(Value::as_str).unwrap_or(""),
        "labels": normalized_labels(mr),
        "reviewDecision": Value::Null,
        "statusCheckRollup": checks,
    })
}

fn pr_checks_state(item: &Value) -> Option<&'static str> {
    let checks = item.get("statusCheckRollup").and_then(Value::as_array)?;
    if checks.is_empty() {
        return None;
    }
    let mut pending = false;
    for check in checks {
        let status = check
            .get("state")
            .or_else(|| check.get("conclusion"))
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
        if !login.eq_ignore_ascii_case(author) && !author.eq_ignore_ascii_case("@me") {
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

fn viewer_username(run: &Runner, root: &Path, host: &str) -> Result<String, GlabFailure> {
    let raw = run(root, host, "user")?;
    let value = parse_json(&raw, "user")?;
    value
        .get("username")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GlabFailure::new("operation-failed", "GitLab returned no username."))
}

fn handle_pr_list(projects: &[Project], request: &Value, run: &Runner) -> Value {
    let (resolved, mut errors) = resolve_projects(projects, request);
    let state = map_state(request.get("state").and_then(Value::as_str), "open");
    let state = match state.as_str() {
        "closed" | "merged" | "all" => state,
        _ => "open".into(),
    };
    let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 500) as usize;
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
        let host = project.remote.host.clone();
        let encoded = encode_project_path(&project.remote.project);
        let viewer = if involvement == "authored" || involvement == "reviewing" {
            match viewer_username(run, &project.root, &host) {
                Ok(name) => Some(name),
                Err(error) => {
                    let mut entry = error.value();
                    entry["projectId"] = json!(project.project.id);
                    entry["projectTitle"] = json!(project.project.title);
                    entry["provider"] = json!("gitlab");
                    entry["host"] = json!(host);
                    errors.push(entry);
                    continue;
                }
            }
        } else {
            None
        };
        let state_param = match state.as_str() {
            "open" => "opened",
            other => other,
        };
        let mut base_params: Vec<(String, String)> = vec![
            ("state".into(), state_param.into()),
            ("order_by".into(), "updated_at".into()),
            ("sort".into(), "desc".into()),
            ("with_labels_details".into(), "true".into()),
        ];
        match involvement {
            "authored" => {
                if let Some(viewer) = &viewer {
                    base_params.push(("author_username".into(), viewer.clone()));
                }
            }
            "reviewing" => {
                if let Some(viewer) = &viewer {
                    base_params.push(("reviewer_username".into(), viewer.clone()));
                }
            }
            _ => {}
        }
        if let Some(text) = &query {
            base_params.push(("search".into(), text.clone()));
        }
        let groups: Vec<Vec<String>> = filters
            .get("labels")
            .and_then(Value::as_array)
            .map(|groups| groups.iter().map(|group| string_list(Some(group))).collect())
            .unwrap_or_default();
        let single_labels: Vec<String> = groups
            .iter()
            .filter(|group| group.len() == 1)
            .map(|group| group[0].clone())
            .filter(|name| {
                !name.contains(',')
                    && !name.eq_ignore_ascii_case("any")
                    && !name.eq_ignore_ascii_case("none")
            })
            .collect();
        if !single_labels.is_empty() {
            base_params.push(("labels".into(), single_labels.join(",")));
        }
        let excluded: Vec<String> = string_list(filters.get("excludedLabels"))
            .into_iter()
            .filter(|name| {
                !name.contains(',')
                    && !name.eq_ignore_ascii_case("any")
                    && !name.eq_ignore_ascii_case("none")
            })
            .collect();
        if !excluded.is_empty() {
            base_params.push(("not[labels]".into(), excluded.join(",")));
        }
        if let Some(draft) = filters.get("draft").and_then(Value::as_str) {
            match draft {
                "only" => base_params.push(("wip".into(), "yes".into())),
                "hide" => base_params.push(("wip".into(), "no".into())),
                _ => {}
            }
        }
        let per_page = (limit + 1).min(100);
        let mut collected: Vec<Value> = Vec::new();
        let mut page = 1usize;
        let mut more_pages = false;
        let mut failed: Option<GlabFailure> = None;
        loop {
            let mut params = base_params.clone();
            params.push(("per_page".into(), per_page.to_string()));
            params.push(("page".into(), page.to_string()));
            let qs = params
                .iter()
                .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
                .collect::<Vec<_>>()
                .join("&");
            let path = format!("projects/{encoded}/merge_requests?{qs}");
            match run(&project.root, &host, &path) {
                Ok(raw) => match parse_json(&raw, "merge_requests") {
                    Ok(Value::Array(items)) => {
                        let raw_count = items.len();
                        let mut page_items: Vec<Value> =
                            items.iter().map(normalize_pr_item).collect();
                        if filters.get("review").and_then(Value::as_str).is_some() {
                            for item in &mut page_items {
                                let number = item["number"].as_u64().unwrap_or(0);
                                let approvals_path =
                                    format!("projects/{encoded}/merge_requests/{number}/approvals");
                                if let Ok(raw) = run(&project.root, &host, &approvals_path)
                                    && let Ok(approvals) = parse_json(&raw, "approvals")
                                {
                                    let approved = approvals
                                        .get("approved_by")
                                        .and_then(Value::as_array)
                                        .is_some_and(|list| !list.is_empty())
                                        || approvals
                                            .get("approved")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                    item["reviewDecision"] =
                                        if approved { json!("APPROVED") } else { Value::Null };
                                }
                            }
                        }
                        collected.extend(page_items);
                        if raw_count < per_page || collected.len() > limit || page >= MAX_PAGES {
                            more_pages = raw_count >= per_page;
                            break;
                        }
                        page += 1;
                    }
                    _ => {
                        failed = Some(GlabFailure::new(
                            "operation-failed",
                            "glab merge_requests returned a response that was not a JSON array.",
                        ));
                        break;
                    }
                },
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = failed {
            let mut entry = error.value();
            entry["projectId"] = json!(project.project.id);
            entry["projectTitle"] = json!(project.project.title);
            entry["provider"] = json!("gitlab");
            entry["host"] = json!(host);
            errors.push(entry);
            continue;
        }
        let filtered: Vec<Value> =
            collected.into_iter().filter(|item| pr_matches_filters(item, &filters)).collect();
        let truncated = more_pages || filtered.len() > limit;
        let page_items: Vec<Value> = filtered.into_iter().take(limit).collect();
        let mut payload = project_payload(&project);
        payload["items"] = Value::Array(page_items);
        payload["truncated"] = json!(truncated);
        results.push(payload);
    }
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "results": results,
        "errors": errors,
    })
}

fn note_author(note: &Value) -> Value {
    match note.get("author") {
        Some(author) => json!({
            "login": author.get("username").and_then(Value::as_str).unwrap_or("ghost"),
            "name": author.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
        }),
        None => json!({ "login": "ghost", "name": Value::Null }),
    }
}

fn note_url(mr_url: &str, id: u64) -> String {
    format!("{mr_url}#note_{id}")
}

/// Maps GitLab discussions (diff threads) and plain notes into the shapes the T3 activity
/// builders already read: `comments` (issue-style) and `reviewComments` (diff threads).
fn normalize_discussions(
    discussions: &Value,
    mr_url: &str,
) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let mut comments = Vec::new();
    let mut review_comments = Vec::new();
    let mut approvers: Vec<Value> = Vec::new();
    let Some(list) = discussions.as_array() else {
        return (comments, review_comments, approvers);
    };
    for discussion in list {
        let notes = discussion.get("notes").and_then(Value::as_array);
        let Some(notes) = notes else { continue };
        let mut root_review_id: Option<u64> = None;
        for note in notes {
            let id = note.get("id").and_then(Value::as_u64).unwrap_or(0);
            if note.get("system").and_then(Value::as_bool) == Some(true) {
                let body = as_str(note, "body").to_ascii_lowercase();
                if body.contains("approved this merge request") {
                    let author = note_author(note);
                    if !approvers.iter().any(|known| known == &author) {
                        approvers.push(author);
                    }
                }
                continue;
            }
            let body = as_str(note, "body");
            let author = note_author(note);
            let created_at = as_str(note, "created_at");
            if let Some(position) = note.get("position").filter(|position| position.is_object()) {
                let root = match root_review_id {
                    Some(root) => root,
                    None => {
                        root_review_id = Some(id);
                        id
                    }
                };
                let path = position
                    .get("new_path")
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
                    .or_else(|| position.get("old_path").and_then(Value::as_str))
                    .unwrap_or("");
                let new_line = position.get("new_line").and_then(Value::as_u64);
                let old_line = position.get("old_line").and_then(Value::as_u64);
                let (line, side) = match new_line {
                    Some(line) => (Some(line), "RIGHT"),
                    None => (old_line, "LEFT"),
                };
                review_comments.push(json!({
                    "id": id,
                    "in_reply_to_id": if root == id { Value::Null } else { json!(root) },
                    "path": path,
                    "line": if side == "RIGHT" { json!(line) } else { Value::Null },
                    "original_line": line,
                    "side": side,
                    "user": author,
                    "body": body,
                    "created_at": created_at,
                    "updated_at": note.get("updated_at").and_then(Value::as_str),
                    "html_url": note_url(mr_url, id),
                    "reactions": Value::Null,
                }));
            } else {
                comments.push(json!({
                    "id": format!("note-{id}"),
                    "author": author,
                    "body": body,
                    "createdAt": created_at,
                    "url": note_url(mr_url, id),
                    "reactions": Value::Null,
                }));
            }
        }
    }
    (comments, review_comments, approvers)
}

fn merge_request_approvals(
    run: &Runner,
    root: &Path,
    host: &str,
    encoded: &str,
    number: u64,
) -> (Option<&'static str>, Vec<Value>) {
    let path = format!("projects/{encoded}/merge_requests/{number}/approvals");
    let Ok(raw) = run(root, host, &path) else { return (None, Vec::new()) };
    let Ok(value) = parse_json(&raw, "approvals") else { return (None, Vec::new()) };
    let approvers: Vec<Value> = value
        .get("approved_by")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|entry| {
                    let user = entry.get("user")?;
                    Some(json!({
                        "login": user.get("username").and_then(Value::as_str).unwrap_or("ghost"),
                        "name": user.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let approved =
        !approvers.is_empty() || value.get("approved").and_then(Value::as_bool).unwrap_or(false);
    (Some(if approved { "APPROVED" } else { "" }), approvers)
}

fn change_stats(changes: &Value) -> (u64, u64) {
    let mut additions = 0u64;
    let mut deletions = 0u64;
    let Some(list) = changes.get("changes").and_then(Value::as_array) else {
        return (0, 0);
    };
    for change in list {
        let Some(diff) = change.get("diff").and_then(Value::as_str) else { continue };
        for line in diff.lines() {
            if line.starts_with("+++") || line.starts_with("---") {
                continue;
            }
            if line.starts_with('+') {
                additions += 1;
            } else if line.starts_with('-') {
                deletions += 1;
            }
        }
    }
    (additions, deletions)
}

fn handle_pr_view(projects: &[Project], request: &Value, run: &Runner) -> Value {
    let (target, number) = match find_target(projects, request) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let host = target.remote.host.clone();
    let encoded = encode_project_path(&target.remote.project);
    let raw = match run(&target.root, &host, &format!("projects/{encoded}/merge_requests/{number}"))
    {
        Ok(raw) => raw,
        Err(error) => return failure_response(error),
    };
    let mr = match parse_json(&raw, "merge_request") {
        Ok(value) if value.is_object() => value,
        _ => {
            return failure_response(GlabFailure::new(
                "operation-failed",
                "glab merge_request returned invalid JSON.",
            ));
        }
    };
    let url = as_str(&mr, "web_url");
    let sha = mr
        .get("sha")
        .and_then(Value::as_str)
        .or_else(|| {
            mr.get("diff_refs").and_then(|refs| refs.get("head_sha")).and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();
    let discussions_path = format!(
        "projects/{encoded}/merge_requests/{number}/discussions?per_page={MAX_NOTES}&page=1"
    );
    let (comments, review_comments, mut approvers) =
        match run(&target.root, &host, &discussions_path) {
            Ok(raw) => match parse_json(&raw, "discussions") {
                Ok(discussions) => normalize_discussions(&discussions, &url),
                Err(_) => (Vec::new(), Vec::new(), Vec::new()),
            },
            Err(_) => (Vec::new(), Vec::new(), Vec::new()),
        };
    let (review_decision, approval_list) =
        merge_request_approvals(run, &target.root, &host, &encoded, number);
    for approver in approval_list {
        if !approvers.iter().any(|known| known == &approver) {
            approvers.push(approver);
        }
    }
    let commits_path =
        format!("projects/{encoded}/merge_requests/{number}/commits?per_page={MAX_NOTES}&page=1");
    let commits: Vec<Value> = match run(&target.root, &host, &commits_path) {
        Ok(raw) => match parse_json(&raw, "commits") {
            Ok(Value::Array(items)) => items
                .iter()
                .map(|commit| {
                    json!({
                        "oid": commit.get("id").and_then(Value::as_str).unwrap_or(""),
                        "messageHeadline": commit.get("title").and_then(Value::as_str).unwrap_or(""),
                        "committedDate": commit.get("created_at").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect(),
            _ => Vec::new(),
        },
        Err(_) => Vec::new(),
    };
    let (additions, deletions) = match run(
        &target.root,
        &host,
        &format!("projects/{encoded}/merge_requests/{number}/changes"),
    ) {
        Ok(raw) => parse_json(&raw, "changes").map(|value| change_stats(&value)).unwrap_or((0, 0)),
        Err(_) => (0, 0),
    };
    let changed_files: u64 = mr
        .get("changes_count")
        .and_then(|value| {
            value.as_u64().or_else(|| value.as_str()?.trim_end_matches('+').parse().ok())
        })
        .unwrap_or(0);
    let reviews: Vec<Value> = approvers
        .iter()
        .map(|approver| {
            json!({
                "id": format!("approval-{}", approver["login"].as_str().unwrap_or("user")),
                "state": "APPROVED",
                "body": "",
                "author": approver,
                "submittedAt": mr.get("updated_at").and_then(Value::as_str).unwrap_or(""),
                "url": Value::Null,
                "reactions": Value::Null,
            })
        })
        .collect();
    let mut checks = Vec::new();
    if let Some(check) = pipeline_check(&mr) {
        checks.push(check);
    }
    let draft = mr.get("draft").and_then(Value::as_bool).unwrap_or(false)
        || mr.get("work_in_progress").and_then(Value::as_bool).unwrap_or(false);
    let source_project = mr
        .get("target_project_id")
        .and_then(Value::as_u64)
        .zip(mr.get("source_project_id").and_then(Value::as_u64))
        .filter(|(target_id, source_id)| target_id != source_id)
        .map(|_| {
            mr.get("source_project")
                .and_then(|project| project.get("path_with_namespace"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        })
        .filter(|name| !name.is_empty());
    let merged_by = mr.get("merged_by").and_then(|user| {
        user.get("username").and_then(Value::as_str).map(|username| {
            json!({
                "login": username,
                "name": user.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
            })
        })
    });
    let data = json!({
        "number": mr.get("iid").and_then(Value::as_u64).unwrap_or(number),
        "title": mr.get("title").and_then(Value::as_str).unwrap_or(""),
        "body": mr.get("description").and_then(Value::as_str).unwrap_or(""),
        "url": url,
        "author": normalized_author(&mr),
        "state": match as_str(&mr, "state").to_ascii_uppercase().as_str() {
            "MERGED" => "MERGED",
            "CLOSED" | "LOCKED" => "CLOSED",
            _ => "OPEN",
        },
        "isDraft": draft,
        "mergeable": mergeability(&mr),
        "additions": additions,
        "deletions": deletions,
        "changedFiles": changed_files,
        "headRefName": mr.get("source_branch").and_then(Value::as_str).unwrap_or(""),
        "baseRefName": mr.get("target_branch").and_then(Value::as_str).unwrap_or(""),
        "headRefOid": sha,
        "headRepository": match source_project {
            Some(name) => json!({ "nameWithOwner": name }),
            None => Value::Null,
        },
        "createdAt": mr.get("created_at").and_then(Value::as_str).unwrap_or(""),
        "updatedAt": mr.get("updated_at").and_then(Value::as_str).unwrap_or(""),
        "mergedAt": mr.get("merged_at"),
        "mergedBy": merged_by,
        "closedAt": mr.get("closed_at"),
        "labels": normalized_labels(&mr),
        "reviewDecision": review_decision.map(|value| if value.is_empty() { Value::Null } else { json!(value) }).unwrap_or(Value::Null),
        "statusCheckRollup": checks,
        "maintainerCanModify": false,
        "comments": comments,
        "reviews": reviews,
        "latestReviews": [],
        "commits": commits,
        "reviewComments": review_comments,
    });
    let mut payload = project_payload(&target);
    payload["ok"] = json!(true);
    payload["type"] = json!("forge_result");
    payload["data"] = data;
    payload
}

fn build_patch(changes: &Value) -> String {
    let mut patch = String::new();
    let Some(list) = changes.get("changes").and_then(Value::as_array) else {
        return patch;
    };
    for change in list {
        let old_path = change.get("old_path").and_then(Value::as_str).unwrap_or("");
        let new_path = change.get("new_path").and_then(Value::as_str).unwrap_or(old_path);
        let new_file = change.get("new_file").and_then(Value::as_bool).unwrap_or(false);
        let deleted = change.get("deleted_file").and_then(Value::as_bool).unwrap_or(false);
        let renamed = change.get("renamed_file").and_then(Value::as_bool).unwrap_or(false);
        patch.push_str(&format!("diff --git a/{old_path} b/{new_path}\n"));
        if new_file {
            patch.push_str("new file mode 100644\n");
        }
        if deleted {
            patch.push_str("deleted file mode 100644\n");
        }
        if renamed {
            patch.push_str(&format!("rename from {old_path}\nrename to {new_path}\n"));
        }
        if change.get("too_large").and_then(Value::as_bool) == Some(true) {
            patch.push_str(&format!("Binary files a/{old_path} and b/{new_path} differ\n"));
            continue;
        }
        if new_file {
            patch.push_str("--- /dev/null\n");
        } else {
            patch.push_str(&format!("--- a/{old_path}\n"));
        }
        if deleted {
            patch.push_str("+++ /dev/null\n");
        } else {
            patch.push_str(&format!("+++ b/{new_path}\n"));
        }
        if let Some(diff) = change.get("diff").and_then(Value::as_str) {
            patch.push_str(diff);
            if !diff.is_empty() && !diff.ends_with('\n') {
                patch.push('\n');
            }
        }
    }
    patch
}

fn handle_pr_diff(projects: &[Project], request: &Value, run: &Runner) -> Value {
    let (target, number) = match find_target(projects, request) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let encoded = encode_project_path(&target.remote.project);
    let path = format!("projects/{encoded}/merge_requests/{number}/changes");
    match run(&target.root, &target.remote.host, &path) {
        Ok(raw) => match parse_json(&raw, "changes") {
            Ok(changes) => {
                let full = build_patch(&changes);
                let truncated = full.len() > MAX_GLAB_PATCH;
                json!({
                    "ok": true,
                    "type": "forge_result",
                    "provider": "gitlab",
                    "projectId": target.project.id,
                    "repository": target.remote.project,
                    "host": target.remote.host,
                    "patch": if truncated { cap_text(&full, MAX_GLAB_PATCH) } else { full },
                    "truncated": truncated,
                })
            }
            Err(error) => failure_response(error),
        },
        Err(error) => failure_response(error),
    }
}

fn handle_pr_file_contents(projects: &[Project], request: &Value, run: &Runner) -> Value {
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
        return target_failure("invalid-request", "Missing file path for merge request contents.");
    };
    if request.get("changeType").and_then(Value::as_str) == Some("deleted") {
        return failure_response(GlabFailure::new(
            "unsupported-change",
            "Deleted files have no new-side contents to load read-only.",
        ));
    }
    let host = target.remote.host.clone();
    let encoded = encode_project_path(&target.remote.project);
    let commit = match request
        .get("commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|commit| !commit.is_empty())
    {
        Some(commit) => commit.to_string(),
        None => {
            let raw = match run(
                &target.root,
                &host,
                &format!("projects/{encoded}/merge_requests/{number}"),
            ) {
                Ok(raw) => raw,
                Err(error) => return failure_response(error),
            };
            match parse_json(&raw, "merge_request") {
                Ok(mr) => mr
                    .get("sha")
                    .and_then(Value::as_str)
                    .filter(|sha| !sha.is_empty())
                    .map(str::to_string)
                    .unwrap_or_default(),
                Err(error) => return failure_response(error),
            }
        }
    };
    if commit.is_empty() {
        return failure_response(GlabFailure::new(
            "operation-failed",
            "The merge request head commit is unavailable.",
        ));
    }
    let encoded_path = encode_project_path(path);
    let file_path = format!(
        "projects/{encoded}/repository/files/{encoded_path}/raw?ref={}",
        percent_encode(&commit)
    );
    let text = match run(&target.root, &host, &file_path) {
        Ok(text) => text,
        Err(error) => return failure_response(error),
    };
    if text.len() > MAX_PR_FILE_BYTES {
        return failure_response(GlabFailure::new(
            "file-too-large",
            &format!(
                "The file is too large to load as read-only text ({} bytes; limit {}).",
                text.len(),
                MAX_PR_FILE_BYTES
            ),
        ));
    }
    if text.contains('\0') || text.contains('\u{FFFD}') {
        return failure_response(GlabFailure::new(
            "binary-file",
            "Binary files cannot be loaded as UTF-8 text.",
        ));
    }
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "projectId": target.project.id,
        "repository": target.remote.project,
        "host": host,
        "path": path,
        "commit": commit,
        "sizeBytes": text.len(),
        "newContents": text,
    })
}

fn normalize_issue_list_item(issue: &Value) -> Value {
    let state = as_str(issue, "state").to_ascii_lowercase();
    json!({
        "number": issue.get("iid").and_then(Value::as_u64).unwrap_or(0),
        "title": issue.get("title").and_then(Value::as_str).unwrap_or(""),
        "html_url": issue.get("web_url").and_then(Value::as_str).unwrap_or(""),
        "url": issue.get("web_url").and_then(Value::as_str).unwrap_or(""),
        "state": if state == "closed" { "closed" } else { "opened" },
        "author": normalized_author(issue),
        "labels": normalized_labels(issue),
        "assignees": normalized_people(issue.get("assignees")),
        "comments": issue.get("user_notes_count").and_then(Value::as_i64).unwrap_or(0),
        "created_at": issue.get("created_at").and_then(Value::as_str).unwrap_or(""),
        "updated_at": issue.get("updated_at").and_then(Value::as_str).unwrap_or(""),
        "closed_at": issue.get("closed_at"),
        "stateReason": Value::Null,
    })
}

type IssueParams = (Vec<(String, String)>, Option<String>);

fn issue_involvement_params(
    run: &Runner,
    root: &Path,
    host: &str,
    request: &Value,
) -> Result<IssueParams, GlabFailure> {
    let involvement = request.get("involvement").and_then(Value::as_str).unwrap_or("all");
    let assignee = request
        .get("assignee")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let mut params = Vec::new();
    match involvement {
        "authored" => {
            let viewer = viewer_username(run, root, host)?;
            params.push(("author_username".into(), viewer));
        }
        "assigned" => {
            let viewer = viewer_username(run, root, host)?;
            if let Some(name) = assignee {
                params.push(("assignee_username".into(), name.to_string()));
                return Ok((params, Some(viewer)));
            }
            params.push(("assignee_username".into(), viewer));
        }
        _ => {}
    }
    Ok((params, None))
}

fn handle_issue_list(projects: &[Project], request: &Value, run: &Runner) -> Value {
    let (resolved, mut errors) = resolve_projects(projects, request);
    let state = match request.get("state").and_then(Value::as_str).unwrap_or("open") {
        "closed" => "closed",
        "all" => "all",
        _ => "opened",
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
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let query =
        request.get("query").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
    let order = match request.get("sort").and_then(Value::as_str).unwrap_or("updated") {
        "created" => "created_at",
        _ => "updated_at",
    };
    let mut results = Vec::new();
    for project in resolved {
        let host = project.remote.host.clone();
        let encoded = encode_project_path(&project.remote.project);
        let cursor_key = format!("{host} {}", project.remote.project);
        let page = cursors
            .and_then(|map| map.get(&cursor_key))
            .and_then(Value::as_str)
            .and_then(|cursor| cursor.parse::<u64>().ok())
            .unwrap_or(1)
            .max(1);
        let (involvement, also_assigned_to) =
            match issue_involvement_params(run, &project.root, &host, request) {
                Ok(pair) => pair,
                Err(error) => {
                    let mut entry = error.value();
                    entry["projectId"] = json!(project.project.id);
                    entry["projectTitle"] = json!(project.project.title);
                    entry["repository"] = json!(project.remote.project);
                    entry["provider"] = json!("gitlab");
                    entry["host"] = json!(host);
                    errors.push(entry);
                    continue;
                }
            };
        let mut params: Vec<(String, String)> = vec![
            ("state".into(), state.into()),
            ("order_by".into(), order.into()),
            ("sort".into(), "desc".into()),
            ("with_labels_details".into(), "true".into()),
            ("per_page".into(), limit.to_string()),
            ("page".into(), page.to_string()),
        ];
        params.extend(involvement);
        if let Some(text) = query {
            params.push(("search".into(), text.to_string()));
        }
        if !labels.is_empty() {
            params.push(("labels".into(), labels.join(",")));
        }
        if let Some(name) = &assignee {
            params.push(("assignee_username".into(), name.clone()));
        }
        let qs = params
            .iter()
            .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let path = format!("projects/{encoded}/issues?{qs}");
        match run(&project.root, &host, &path) {
            Ok(raw) => match parse_json(&raw, "issues") {
                Ok(Value::Array(items)) => {
                    let raw_count = items.len();
                    let kept: Vec<Value> = items
                        .iter()
                        .filter(|issue| match &also_assigned_to {
                            Some(viewer) => issue
                                .get("assignees")
                                .and_then(Value::as_array)
                                .is_some_and(|people| {
                                    people.iter().any(|person| {
                                        person
                                            .get("username")
                                            .and_then(Value::as_str)
                                            .is_some_and(|name| name.eq_ignore_ascii_case(viewer))
                                    })
                                }),
                            None => true,
                        })
                        .map(normalize_issue_list_item)
                        .collect();
                    let has_more = raw_count >= limit as usize;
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
                        "repository": project.remote.project,
                        "provider": "gitlab",
                        "host": host,
                        "reason": "operation-failed",
                        "message": "glab issues returned invalid JSON.",
                    }));
                }
            },
            Err(error) => {
                let mut entry = error.value();
                entry["projectId"] = json!(project.project.id);
                entry["projectTitle"] = json!(project.project.title);
                entry["repository"] = json!(project.remote.project);
                entry["provider"] = json!("gitlab");
                entry["host"] = json!(host);
                errors.push(entry);
            }
        }
    }
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "results": results,
        "errors": errors,
    })
}

fn handle_issue_detail(projects: &[Project], request: &Value, run: &Runner) -> Value {
    let (target, number) = match find_target(projects, request) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let host = target.remote.host.clone();
    let encoded = encode_project_path(&target.remote.project);
    let raw = match run(&target.root, &host, &format!("projects/{encoded}/issues/{number}")) {
        Ok(raw) => raw,
        Err(error) => return failure_response(error),
    };
    let issue = match parse_json(&raw, "issue") {
        Ok(value) if value.is_object() => value,
        _ => {
            return failure_response(GlabFailure::new(
                "operation-failed",
                "glab issue returned invalid JSON.",
            ));
        }
    };
    let url = issue.get("web_url").and_then(Value::as_str).unwrap_or("");
    let notes_path = format!(
        "projects/{encoded}/issues/{number}/notes?per_page={MAX_NOTES}&page=1&order_by=created_at&sort=asc&activity_filter=only_comments"
    );
    let comments: Vec<Value> = match run(&target.root, &host, &notes_path) {
        Ok(raw) => match parse_json(&raw, "issue notes") {
            Ok(Value::Array(notes)) => notes
                .iter()
                .filter(|note| note.get("system").and_then(Value::as_bool) != Some(true))
                .map(|note| {
                    let id = note.get("id").and_then(Value::as_u64).unwrap_or(0);
                    json!({
                        "id": format!("note-{id}"),
                        "author": note_author(note),
                        "body": note.get("body").and_then(Value::as_str).unwrap_or(""),
                        "createdAt": note.get("created_at").and_then(Value::as_str).unwrap_or(""),
                        "url": note_url(url, id),
                        "reactions": Value::Null,
                    })
                })
                .collect(),
            _ => Vec::new(),
        },
        Err(_) => Vec::new(),
    };
    let mut data = normalize_issue_list_item(&issue);
    data["body"] = json!(issue.get("description").and_then(Value::as_str).unwrap_or(""));
    data["comments"] = Value::Array(comments);
    let mut payload = project_payload(&target);
    payload["ok"] = json!(true);
    payload["type"] = json!("forge_result");
    payload["data"] = data;
    payload
}

fn handle_with(projects: &[Project], request: &Value, run: &Runner) -> Value {
    match request.get("type").and_then(Value::as_str).unwrap_or("") {
        "gitlab_pr_list" | "github_pr_list" => handle_pr_list(projects, request, run),
        "gitlab_pr_view" | "github_pr_view" => handle_pr_view(projects, request, run),
        "gitlab_pr_diff" | "github_pr_diff" => handle_pr_diff(projects, request, run),
        "gitlab_pr_file_contents" | "github_pr_file_contents" => {
            handle_pr_file_contents(projects, request, run)
        }
        "gitlab_issue_list" | "github_issue_list" => handle_issue_list(projects, request, run),
        "gitlab_issue_detail" | "github_issue_detail" => {
            handle_issue_detail(projects, request, run)
        }
        other => json!({
            "ok": false,
            "reason": "invalid-request",
            "message": format!("Unknown GitLab request: {other}"),
        }),
    }
}

/// The host entry point for the read-only GitLab RPCs.
pub fn handle(projects: &[Project], request: &Value) -> Value {
    handle_with(projects, request, &run_glab)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helmr-gitlab-{name}-{}-{}",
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
            title: "Repo".into(),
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

    #[test]
    fn parses_https_ssh_and_self_managed_gitlab_remotes() {
        let remote = parse_gitlab_remote("https://gitlab.com/group/sub/project.git").unwrap();
        assert_eq!(remote.host, "gitlab.com");
        assert_eq!(remote.project, "group/sub/project");
        let remote = parse_gitlab_remote("git@gitlab.example.com:team/app.git").unwrap();
        assert_eq!(remote.host, "gitlab.example.com");
        assert_eq!(remote.project, "team/app");
        let remote = parse_gitlab_remote("ssh://git@code.gitlab.test:2222/team/deep/app").unwrap();
        assert_eq!(remote.host, "code.gitlab.test:2222");
        // `internal` is not a GitLab host label, so this is not claimed.
        assert_eq!(parse_gitlab_remote("ssh://git@git.internal:2222/team/deep/app"), None);
        let remote = parse_gitlab_remote("https://code.gitlab.company.test/a/b/c").unwrap();
        assert_eq!(remote.host, "code.gitlab.company.test");
        assert_eq!(remote.project, "a/b/c");
        let remote = parse_gitlab_remote("git@altssh.gitlab.com:group/project.git").unwrap();
        assert_eq!(remote.host, "gitlab.com");
        // GitHub and local paths are not GitLab remotes.
        assert_eq!(parse_gitlab_remote("https://github.com/owner/repo.git"), None);
        assert_eq!(parse_gitlab_remote("C:/tmp/bare.git"), None);
        assert_eq!(parse_gitlab_remote("https://gitlab.com/only-one"), None);
        assert_eq!(parse_gitlab_remote(""), None);
    }

    #[test]
    fn identity_is_per_host_and_keeps_nested_groups_and_worktrees() {
        let dir = scratch("identity");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", "https://gitlab.example.com/acme/platform/api.git"]);
        let remote = gitlab_remote_for(&dir).unwrap().unwrap();
        let identity = repository_identity_for(&dir, &remote);
        assert_eq!(identity["provider"], "gitlab");
        assert_eq!(identity["canonicalKey"], "gitlab.example.com/acme/platform/api");
        assert_eq!(identity["displayName"], "acme/platform/api");
        assert_eq!(identity["owner"], "acme");
        assert_eq!(identity["name"], "api");
        assert_eq!(identity["webUrl"], "https://gitlab.example.com/acme/platform/api");

        // A linked worktree resolves the same explicit host and project identity.
        git(&dir, &["config", "user.email", "t@example.com"]);
        git(&dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-m", "init"]);
        let worktree = scratch("identity-wt");
        let _ = std::fs::remove_dir_all(&worktree);
        git(&dir, &["worktree", "add", "-b", "wt", &worktree.display().to_string()]);
        let wt_remote = gitlab_remote_for(&worktree).unwrap().unwrap();
        assert_eq!(wt_remote, remote);

        // The same project path on another GitLab host is a different repository.
        let other = parse_gitlab_remote("https://gitlab.com/acme/platform/api.git").unwrap();
        let other_identity = repository_identity_for(&dir, &other);
        assert_ne!(other_identity["canonicalKey"], identity["canonicalKey"]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    #[test]
    fn identity_absent_for_local_only_and_github_remotes() {
        let dir = scratch("identity-local");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", "C:/tmp/local-bare.git"]);
        assert!(gitlab_remote_for(&dir).unwrap().is_none());
        git(&dir, &["remote", "add", "upstream", "https://github.com/owner/repo.git"]);
        assert!(gitlab_remote_for(&dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_argv_is_direct_get_and_pins_the_host() {
        assert_eq!(
            api_argv("gitlab.com", "projects/acme%2Fapp/merge_requests"),
            vec!["api", "projects/acme%2Fapp/merge_requests"]
        );
        assert_eq!(
            api_argv("gitlab.example.com", "projects/acme%2Fapp/issues"),
            vec!["api", "--hostname", "gitlab.example.com", "projects/acme%2Fapp/issues"]
        );
        assert_eq!(api_argv("gitlab.example.com:8443", "user"), vec!["api", "user"]);
        for argv in [
            api_argv("gitlab.com", "projects/a%2Fb/merge_requests/1"),
            api_argv("gitlab.example.com", "projects/a%2Fb/issues"),
        ] {
            assert!(!argv.iter().any(|arg| matches!(arg.as_str(), "--method" | "-X" | "--input")));
        }
    }

    #[test]
    fn missing_glab_reports_cli_missing_and_never_shells_out() {
        let dir = scratch("missing-glab");
        let error =
            run_glab_with("helmr-glab-definitely-missing", &dir, "gitlab.com", "user").unwrap_err();
        assert_eq!(error.reason, "cli-missing");
        assert!(error.message.contains("glab"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_glab_failures_and_redacts_secrets() {
        assert_eq!(
            classify_glab_failure("You are not logged into glab.com", "").reason,
            "cli-unauthenticated"
        );
        assert_eq!(classify_glab_failure("HTTP 403 Forbidden", "").reason, "denied");
        assert_eq!(classify_glab_failure("HTTP 429 Too Many Requests", "").reason, "rate-limited");
        assert_eq!(
            classify_glab_failure("dial tcp: lookup gitlab.example.com: no such host", "").reason,
            "offline"
        );
        assert_eq!(classify_glab_failure("404 Not Found", "").reason, "not-found");
        let error = classify_glab_failure(
            "fatal: Authorization: Bearer glpat-SECRETTOKEN123 at https://user:p4ss@gitlab.example.com/x token=abc",
            "",
        );
        assert_eq!(error.reason, "operation-failed");
        assert!(!error.message.contains("SECRETTOKEN123"), "{}", error.message);
        assert!(!error.message.contains("p4ss"), "{}", error.message);
        assert!(!error.message.contains("abc"), "{}", error.message);
        assert!(error.message.contains("[redacted]"));
    }

    fn gitlab_repo(name: &str, url: &str) -> (PathBuf, Project) {
        let dir = scratch(name);
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", url]);
        let project = project("p1", &dir);
        (dir, project)
    }

    #[test]
    fn pr_list_maps_gitlab_mrs_with_explicit_host_and_provider() {
        let (dir, project) =
            gitlab_repo("list", "https://gitlab.example.com/acme/platform/api.git");
        let mr = r#"[
          {"iid": 7, "title": "Add button", "web_url": "https://gitlab.example.com/acme/platform/api/-/merge_requests/7",
           "author": {"username": "ada", "name": "Ada"}, "source_branch": "feat/button", "target_branch": "main",
           "state": "opened", "draft": true, "has_conflicts": false, "detailed_merge_status": "mergeable",
           "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
           "labels": [{"name": "ui", "color": "ff0000"}],
           "head_pipeline": {"id": 42, "status": "success", "web_url": "https://gitlab.example.com/acme/platform/api/-/pipelines/42"}}
        ]"#;
        let run = move |_root: &Path, host: &str, path: &str| -> Result<String, GlabFailure> {
            assert_eq!(host, "gitlab.example.com");
            assert!(path.starts_with("projects/acme%2Fplatform%2Fapi/merge_requests?"), "{path}");
            assert!(path.contains("state=opened"));
            Ok(mr.to_string())
        };
        let reply = handle_with(
            &[project],
            &json!({"type": "github_pr_list", "state": "open", "limit": 10}),
            &run,
        );
        assert_eq!(reply["ok"], true);
        let result = &reply["results"][0];
        assert_eq!(result["provider"], "gitlab");
        assert_eq!(result["host"], "gitlab.example.com");
        assert_eq!(result["repository"], "acme/platform/api");
        let item = &result["items"][0];
        assert_eq!(item["number"], 7);
        assert_eq!(item["state"], "OPEN");
        assert_eq!(item["isDraft"], true);
        assert_eq!(item["mergeable"], "MERGEABLE");
        assert_eq!(item["author"]["login"], "ada");
        assert_eq!(item["statusCheckRollup"][0]["state"], "SUCCESS");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_view_and_diff_read_fixture_payloads_only() {
        let (dir, project) = gitlab_repo("view", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 3, "title": "Fix", "description": "Body", "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3",
            "author": {"username": "ada", "name": "Ada"}, "source_branch": "fix", "target_branch": "main",
            "state": "opened", "sha": "abc123", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
            "labels": ["bug"], "changes_count": "2+", "head_pipeline": {"id": 9, "status": "failed", "web_url": "https://gitlab.example.com/acme/api/-/pipelines/9"}}"#;
        let discussions = r#"[{"notes": [{"id": 11, "system": false, "body": "Nice", "created_at": "2026-01-02T00:00:00Z", "author": {"username": "bob"}},
            {"id": 12, "system": false, "body": "Inline", "created_at": "2026-01-02T00:01:00Z", "author": {"username": "bob"},
             "position": {"new_path": "src/lib.rs", "new_line": 5, "old_path": "src/lib.rs", "old_line": 4}}]}]"#;
        let approvals = r#"{"approved": true, "approved_by": [{"user": {"username": "carol", "name": "Carol"}}]}"#;
        let commits =
            r#"[{"id": "abc123", "title": "Fix it", "created_at": "2026-01-01T01:00:00Z"}]"#;
        let changes = r#"{"changes": [{"old_path": "src/lib.rs", "new_path": "src/lib.rs", "new_file": false, "deleted_file": false, "renamed_file": false, "too_large": false, "diff": "@@ -1,2 +1,3 @@\n a\n-b\n+c\n+d\n"}, {"old_path": "b.txt", "new_path": "b.txt", "new_file": true, "deleted_file": false, "renamed_file": false, "too_large": false, "diff": "@@ -0,0 +1 @@\n+new\n"}]}"#;
        let run = move |_root: &Path, _host: &str, path: &str| -> Result<String, GlabFailure> {
            let body = if path.ends_with("/merge_requests/3") {
                mr
            } else if path.contains("/merge_requests/3/discussions") {
                discussions
            } else if path.contains("/merge_requests/3/approvals") {
                approvals
            } else if path.contains("/merge_requests/3/commits") {
                commits
            } else if path.contains("/merge_requests/3/changes") {
                changes
            } else {
                return Err(GlabFailure::new("not-found", "fixture has no answer"));
            };
            Ok(body.to_string())
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["provider"], "gitlab");
        let data = &reply["data"];
        assert_eq!(data["title"], "Fix");
        assert_eq!(data["headRefOid"], "abc123");
        assert_eq!(data["changedFiles"], 2);
        assert_eq!(data["additions"], 3);
        assert_eq!(data["deletions"], 1);
        assert_eq!(data["reviewDecision"], "APPROVED");
        assert_eq!(data["statusCheckRollup"][0]["state"], "FAILURE");
        assert_eq!(data["comments"][0]["body"], "Nice");
        assert_eq!(data["comments"][0]["author"]["login"], "bob");
        assert_eq!(data["reviewComments"][0]["path"], "src/lib.rs");
        assert_eq!(data["reviewComments"][0]["line"], 5);
        assert_eq!(data["commits"][0]["oid"], "abc123");
        assert_eq!(data["reviews"][0]["state"], "APPROVED");
        assert_eq!(data["reviews"][0]["author"]["login"], "carol");

        let diff = handle_with(
            &[project],
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(diff["ok"], true);
        let patch = diff["patch"].as_str().unwrap();
        assert!(patch.contains("diff --git a/src/lib.rs b/src/lib.rs"));
        assert!(patch.contains("--- a/src/lib.rs"));
        assert!(patch.contains("+++ b/src/lib.rs"));
        assert!(patch.contains("diff --git a/b.txt b/b.txt"));
        assert!(patch.contains("--- /dev/null"));
        assert_eq!(diff["truncated"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_list_and_detail_map_gitlab_issues_and_notes() {
        let (dir, project) = gitlab_repo("issues", "https://gitlab.com/acme/shop.git");
        let issues = r#"[{"iid": 5, "title": "Broken", "web_url": "https://gitlab.com/acme/shop/-/issues/5",
            "state": "opened", "author": {"username": "ada", "name": "Ada"}, "labels": [{"name": "bug", "color": "d73a4a"}],
            "assignees": [{"username": "bob", "name": "Bob"}], "user_notes_count": 2,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z", "closed_at": null}]"#;
        let detail = r#"{"iid": 5, "title": "Broken", "description": "It breaks", "web_url": "https://gitlab.com/acme/shop/-/issues/5",
            "state": "opened", "author": {"username": "ada", "name": "Ada"}, "labels": [], "assignees": [],
            "user_notes_count": 1, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z", "closed_at": null}"#;
        let notes = r#"[{"id": 21, "system": false, "body": "Confirmed", "author": {"username": "bob"}, "created_at": "2026-01-02T00:00:00Z"}]"#;
        let run = move |_root: &Path, _host: &str, path: &str| -> Result<String, GlabFailure> {
            let body = if path.ends_with("/issues/5") {
                detail
            } else if path.contains("/issues/5/notes") {
                notes
            } else if path.contains("/issues?") {
                issues
            } else {
                return Err(GlabFailure::new("not-found", "fixture has no answer"));
            };
            Ok(body.to_string())
        };
        let list = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "limit": 10}),
            &run,
        );
        assert_eq!(list["ok"], true, "{list}");
        let result = &list["results"][0];
        assert_eq!(result["provider"], "gitlab");
        assert_eq!(result["host"], "gitlab.com");
        assert_eq!(result["repository"], "acme/shop");
        assert_eq!(result["items"][0]["number"], 5);
        assert_eq!(result["items"][0]["url"], "https://gitlab.com/acme/shop/-/issues/5");
        assert_eq!(result["items"][0]["comments"], 2);
        assert_eq!(result["nextCursor"], Value::Null);

        let detail_reply = handle_with(
            &[project],
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5"}),
            &run,
        );
        assert_eq!(detail_reply["ok"], true, "{detail_reply}");
        assert_eq!(detail_reply["data"]["body"], "It breaks");
        assert_eq!(detail_reply["data"]["comments"][0]["author"]["login"], "bob");
        assert_eq!(detail_reply["data"]["comments"][0]["body"], "Confirmed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_without_gitlab_remote_returns_honest_error_and_empty_list() {
        let dir = scratch("no-remote");
        git(&dir, &["init"]);
        let project = project("p-local", &dir);
        let run = |_: &Path, _: &str, _: &str| -> Result<String, GlabFailure> {
            panic!("no glab call may run for a project without a GitLab remote")
        };
        let reply =
            handle_with(&[project], &json!({"type": "github_pr_list", "state": "open"}), &run);
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["results"].as_array().unwrap().len(), 0);
        let errors = reply["errors"].as_array().unwrap();
        assert_eq!(errors[0]["reason"], "no-gitlab-remote");
        assert_eq!(errors[0]["provider"], "gitlab");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
