//! Read-only Git status and diff data for the HelmR workspace.
//!
//! Only non-mutating Git commands are run in the workspace: rev-parse, symbolic-ref, status,
//! diff, show and for-each-ref. No hooks, external diff drivers or shell are used.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::workspace;

const MAX_GIT_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;

fn no_hooks_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("helmr-git-no-hooks");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub(crate) fn run_git(
    root: &Path,
    args: &[&str],
    allow_failure: bool,
) -> Result<(bool, String), String> {
    run_git_timeout(root, args, allow_failure, 10)
}

pub(crate) fn run_git_timeout(
    root: &Path,
    args: &[&str],
    allow_failure: bool,
    timeout_secs: u64,
) -> Result<(bool, String), String> {
    let hooks = no_hooks_dir().display().to_string().replace('\\', "/");
    let mut child = Command::new("git")
        .arg("-c")
        .arg(format!("core.hooksPath={hooks}"))
        .arg("-c")
        .arg("gc.auto=0")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .spawn()
        .map_err(|error| format!("cannot run git: {error}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_rx = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(mut stream) = stdout {
            let mut chunk = [0u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > MAX_GIT_OUTPUT {
                            break;
                        }
                    }
                }
            }
        }
        buf
    });
    let err_rx = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(mut stream) = stderr {
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > 64 * 1024 {
                            break;
                        }
                    }
                }
            }
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("git command timed out after {timeout_secs} seconds"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git command could not be waited on: {error}"));
            }
        }
    };
    let stdout = out_rx.join().unwrap_or_default();
    let stderr = err_rx.join().unwrap_or_default();
    if stdout.len() >= MAX_GIT_OUTPUT {
        return Err("git output exceeded the 4 MiB limit".into());
    }
    if !status.success() && !allow_failure {
        let stderr_text = String::from_utf8_lossy(&stderr).trim().to_string();
        let stdout_text = String::from_utf8_lossy(&stdout).trim().to_string();
        let detail = if stderr_text.is_empty() { stdout_text } else { stderr_text };
        return Err(if detail.is_empty() {
            format!(
                "git {} failed with exit {:?}",
                args.first().copied().unwrap_or(""),
                status.code()
            )
        } else {
            format!(
                "git {} failed with exit {:?}: {detail}",
                args.first().copied().unwrap_or(""),
                status.code()
            )
        });
    }
    Ok((status.success(), String::from_utf8_lossy(&stdout).into_owned()))
}

pub(crate) fn git_ok(root: &Path, args: &[&str]) -> Result<String, String> {
    let (_, out) = run_git(root, args, false)?;
    Ok(out.trim().to_string())
}

pub(crate) fn is_repo(root: &Path) -> Result<bool, String> {
    let (ok, out) = run_git(root, &["rev-parse", "--is-inside-work-tree"], true)?;
    Ok(ok && out.trim() == "true")
}

pub(crate) fn current_branch(root: &Path) -> Option<String> {
    if let Ok(name) = git_ok(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        if !name.is_empty() {
            return Some(name);
        }
    }
    let name = git_ok(root, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    (!name.is_empty() && name != "HEAD").then_some(name)
}

pub(crate) fn repo_root(root: &Path) -> PathBuf {
    git_ok(root, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(PathBuf::from)
        .and_then(|path| std::fs::canonicalize(path).ok())
        .unwrap_or_else(|| std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
}

fn has_head(root: &Path) -> bool {
    run_git(root, &["rev-parse", "--verify", "HEAD"], true).map(|(ok, _)| ok).unwrap_or(false)
}

fn parse_numstat(raw: &str) -> Vec<(String, u64, u64)> {
    let mut result = Vec::new();
    let tokens: Vec<&str> = raw.split('\0').collect();
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index];
        index += 1;
        if token.is_empty() {
            continue;
        }
        let parts: Vec<&str> = token.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let additions = parts[0].parse::<u64>().unwrap_or(0);
        let deletions = parts[1].parse::<u64>().unwrap_or(0);
        let mut path = parts.get(2).copied().unwrap_or("");
        if path.is_empty() {
            if index + 1 < tokens.len() {
                let new = tokens[index + 1];
                index += 2;
                path = new;
            } else {
                continue;
            }
        }
        if !path.is_empty() {
            result.push((path.to_string(), additions, deletions));
        }
    }
    result
}

fn parse_status(root: &Path) -> Result<Vec<StatusEntry>, String> {
    let (_, raw) =
        run_git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"], false)?;
    let mut entries = Vec::new();
    let tokens: Vec<&str> = raw.split('\0').collect();
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index];
        index += 1;
        if token.len() < 3 {
            continue;
        }
        let bytes = token.as_bytes();
        let code = String::from_utf8_lossy(&bytes[..2]).to_string();
        let path = token[3..].to_string();
        let mut previous = None;
        if code.starts_with('R')
            || code.starts_with('C')
            || code.chars().nth(1) == Some('R')
            || code.chars().nth(1) == Some('C')
        {
            if index < tokens.len() {
                previous = Some(tokens[index].to_string());
                index += 1;
            }
        }
        let change_type = if code == "??" || code.contains('A') {
            "new"
        } else if code.contains('D') {
            "deleted"
        } else if code.contains('R') || code.contains('C') {
            "rename-changed"
        } else {
            "change"
        };
        entries.push(StatusEntry { path, previous, change_type: change_type.to_string(), code });
    }
    Ok(entries)
}

struct StatusEntry {
    path: String,
    previous: Option<String>,
    change_type: String,
    code: String,
}

fn line_count(path: &Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 512 * 1024 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    if text.is_empty() { Some(0) } else { Some(text.lines().count() as u64) }
}

fn working_tree_changes(root: &Path) -> Result<(Vec<Stat>, bool), String> {
    let status = parse_status(root)?;
    let head = has_head(root);
    let numstat = if head {
        let (_, raw) = run_git(root, &["diff", "--numstat", "-z", "HEAD"], false)?;
        parse_numstat(&raw)
    } else {
        let (_, raw) = run_git(root, &["diff", "--cached", "--numstat", "-z"], false)?;
        parse_numstat(&raw)
    };
    let mut stats = Vec::new();
    for entry in status {
        let mut additions = 0u64;
        let mut deletions = 0u64;
        if let Some((_, add, del)) = numstat.iter().find(|(path, _, _)| path == &entry.path) {
            additions = *add;
            deletions = *del;
        } else if entry.code == "??" {
            additions =
                line_count(&root.join(entry.path.replace('/', std::path::MAIN_SEPARATOR_STR)))
                    .unwrap_or(0);
        }
        let fingerprint = format!(
            "{}:{}:{}:{}:{}",
            entry.path,
            entry.previous.clone().unwrap_or_default(),
            additions,
            deletions,
            entry.change_type
        );
        stats.push(Stat {
            path: entry.path,
            previous_path: entry.previous,
            change_type: entry.change_type,
            additions,
            deletions,
            fingerprint,
        });
    }
    stats.sort_by(|a, b| a.path.cmp(&b.path));
    let len = stats.len() as u64;
    Ok((stats, len > 0))
}

struct Stat {
    path: String,
    previous_path: Option<String>,
    change_type: String,
    additions: u64,
    deletions: u64,
    fingerprint: String,
}

impl Stat {
    fn json(&self) -> Value {
        json!({
            "path": self.path,
            "previousPath": self.previous_path,
            "changeType": self.change_type,
            "additions": self.additions,
            "deletions": self.deletions,
            "fingerprint": self.fingerprint,
        })
    }
}

fn remote_names(root: &Path) -> Vec<String> {
    git_ok(root, &["remote"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn primary_remote(root: &Path) -> Option<String> {
    let names = remote_names(root);
    if names.iter().any(|name| name == "origin") {
        return Some("origin".into());
    }
    names.into_iter().next()
}

fn remote_url(root: &Path, name: &str) -> Option<String> {
    git_ok(root, &["remote", "get-url", name]).ok().filter(|url| !url.is_empty())
}

fn provider_for_remote(url: &str) -> Option<Value> {
    if crate::github::parse_github_remote(url).is_some() {
        return Some(
            json!({ "kind": "github", "name": "GitHub", "baseUrl": "https://github.com" }),
        );
    }
    crate::gitlab::provider_for_remote_url(url)
}

fn upstream_of(root: &Path) -> Option<String> {
    git_ok(root, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .ok()
        .filter(|value| !value.is_empty() && value != "@{u}")
}

fn ahead_behind(root: &Path, range: &str) -> (u32, u32) {
    let raw = git_ok(root, &["rev-list", "--left-right", "--count", range]).unwrap_or_default();
    let mut parts = raw.split_whitespace();
    let ahead = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let behind = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (ahead, behind)
}

fn remote_default_branch(root: &Path, remote: &str) -> Option<String> {
    if let Ok(name) = git_ok(
        root,
        &["symbolic-ref", "--quiet", "--short", &format!("refs/remotes/{remote}/HEAD")],
    ) {
        if let Some(stripped) = name.strip_prefix(&format!("{remote}/")) {
            if !stripped.is_empty() {
                return Some(stripped.to_string());
            }
        }
    }
    for candidate in ["main", "master"] {
        let reference = format!("refs/remotes/{remote}/{candidate}");
        if run_git(root, &["show-ref", "--verify", "--quiet", &reference], true)
            .map(|(ok, _)| ok)
            .unwrap_or(false)
        {
            return Some(candidate.to_string());
        }
    }
    None
}

fn remote_status(root: &Path, branch: Option<&str>) -> Value {
    let names = remote_names(root);
    let primary = primary_remote(root);
    let has_primary_remote = !names.is_empty();
    let provider = primary
        .as_deref()
        .and_then(|name| remote_url(root, name))
        .and_then(|url| provider_for_remote(&url));
    let upstream = upstream_of(root);
    let has_upstream = upstream.is_some();
    let (ahead_count, behind_count) = if let Some(upstream) = upstream.as_deref() {
        ahead_behind(root, &format!("HEAD...{upstream}"))
    } else if let (Some(remote), Some(branch)) = (primary.as_deref(), branch) {
        let reference = format!("refs/remotes/{remote}/{branch}");
        let exists = run_git(root, &["show-ref", "--verify", "--quiet", &reference], true)
            .map(|(ok, _)| ok)
            .unwrap_or(false);
        if exists { ahead_behind(root, &format!("HEAD...{reference}")) } else { (0, 0) }
    } else {
        (0, 0)
    };
    let default_branch = primary.as_deref().and_then(|remote| remote_default_branch(root, remote));
    let is_default_ref = branch.is_some_and(|name| {
        default_branch.as_deref().is_some_and(|default| default == name)
            || (default_branch.is_none() && matches!(name, "main" | "master"))
    });
    let ahead_of_default = if is_default_ref {
        Some(0)
    } else if let (Some(remote), Some(default)) = (primary.as_deref(), default_branch.as_deref()) {
        let reference = format!("refs/remotes/{remote}/{default}");
        let exists = run_git(root, &["show-ref", "--verify", "--quiet", &reference], true)
            .map(|(ok, _)| ok)
            .unwrap_or(false);
        exists.then(|| ahead_behind(root, &format!("{reference}..HEAD")).0)
    } else {
        None
    };
    let mut remote = json!({
        "hasUpstream": has_upstream,
        "aheadCount": ahead_count,
        "behindCount": behind_count,
        "pr": Value::Null,
        "provider": provider,
        "hasPrimaryRemote": has_primary_remote,
        "isDefaultRef": is_default_ref,
    });
    if let Some(count) = ahead_of_default {
        remote["aheadOfDefaultCount"] = json!(count);
    }
    remote
}

pub fn status_local(root: &Path) -> Result<Value, String> {
    let is_repo = is_repo(root)?;
    if !is_repo {
        return Ok(json!({
            "isRepo": false,
            "sourceControlProvider": null,
            "hasPrimaryRemote": false,
            "isDefaultRef": false,
            "refName": null,
            "hasWorkingTreeChanges": false,
            "workingTree": { "rootPath": root.display().to_string(), "files": [], "filesOmitted": false }
        }));
    }
    let branch = current_branch(root);
    let (files, changed) = working_tree_changes(root)?;
    let root_path = repo_root(root).display().to_string();
    let remote = remote_status(root, branch.as_deref());
    Ok(json!({
        "isRepo": true,
        "sourceControlProvider": remote["provider"],
        "hasPrimaryRemote": remote["hasPrimaryRemote"],
        "isDefaultRef": remote["isDefaultRef"],
        "refName": branch,
        "hasWorkingTreeChanges": changed,
        "workingTree": {
            "rootPath": root_path,
            "files": files.iter().map(|file| json!({
                "path": file.path,
                "insertions": file.additions,
                "deletions": file.deletions,
            })).collect::<Vec<_>>(),
            "filesOmitted": false,
        }
    }))
}

pub fn status_with_remote(root: &Path) -> Result<(Value, Value), String> {
    let local = status_local(root)?;
    let remote = if local["isRepo"].as_bool().unwrap_or(false) {
        let branch = local["refName"].as_str();
        remote_status(root, branch)
    } else {
        json!({ "hasUpstream": false, "aheadCount": 0, "behindCount": 0, "pr": Value::Null })
    };
    Ok((local, remote))
}

fn patch_cap(mut text: String) -> (String, bool) {
    if text.len() <= MAX_PATCH_BYTES {
        return (text, false);
    }
    let mut cut = MAX_PATCH_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    if let Some(at) = text.rfind('\n') {
        text.truncate(at + 1);
    }
    (text, true)
}

fn untracked_patch(root: &Path, relative: &str) -> String {
    let path = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    let Ok(bytes) = std::fs::read(&path) else { return String::new() };
    if bytes.len() > 512 * 1024 || bytes.contains(&0) {
        return format!(
            "diff --git a/{relative} b/{relative}\nnew file mode 100644\nBinary files /dev/null and b/{relative} differ\n"
        );
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return format!(
            "diff --git a/{relative} b/{relative}\nnew file mode 100644\nBinary files /dev/null and b/{relative} differ\n"
        );
    };
    let lines: Vec<&str> = if text.is_empty() { Vec::new() } else { text.lines().collect() };
    let mut patch = format!(
        "diff --git a/{relative} b/{relative}\nnew file mode 100644\n--- /dev/null\n+++ b/{relative}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in lines {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    patch
}

struct ChangeSet {
    stats: Vec<Stat>,
    kind: String,
    commit_subject: Option<String>,
    base_ref: Option<String>,
    head_ref: Option<String>,
    merge_base: Option<String>,
    patch_args: Vec<String>,
    untracked: Vec<String>,
}

fn validate_commit_ref(root: &Path, raw: &str, label: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(format!("{label} is empty."));
    }
    if value.starts_with('-') || value.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(format!("{label} is not a valid git reference: {raw}"));
    }
    let (ok, out) = run_git(
        root,
        &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{value}^{{commit}}")],
        true,
    )?;
    let sha = out.trim();
    if ok && !sha.is_empty() && sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(sha.to_string())
    } else {
        Err(format!("{label} is not a valid commit reference: {raw}"))
    }
}

fn resolve_base(root: &Path, base_ref: Option<&str>) -> Result<String, String> {
    if let Some(base) = base_ref.filter(|value| !value.trim().is_empty()) {
        return validate_commit_ref(root, base, "baseRef");
    }
    if let Ok(name) =
        git_ok(root, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        && !name.is_empty()
        && let Ok(sha) = validate_commit_ref(root, &name, "origin/HEAD")
    {
        return Ok(sha);
    }
    for candidate in ["main", "master"] {
        if let Ok(sha) = validate_commit_ref(root, candidate, candidate) {
            return Ok(sha);
        }
    }
    Err("No base branch is available for branch-range changes. Choose Uncommitted in the diff scope.".into())
}

fn diff_stats(
    root: &Path,
    args: &[&str],
    kind: &str,
    include_untracked: bool,
) -> Result<Vec<Stat>, String> {
    let (_, raw) = run_git(root, args, false)?;
    let mut stats: Vec<Stat> = parse_numstat(&raw)
        .into_iter()
        .map(|(path, additions, deletions)| Stat {
            fingerprint: format!("{kind}:{path}:{additions}:{deletions}"),
            path,
            previous_path: None,
            change_type: "change".into(),
            additions,
            deletions,
        })
        .collect();
    if include_untracked {
        for entry in parse_status(root)? {
            if entry.code != "??" || stats.iter().any(|stat| stat.path == entry.path) {
                continue;
            }
            let additions =
                line_count(&root.join(entry.path.replace('/', std::path::MAIN_SEPARATOR_STR)))
                    .unwrap_or(0);
            stats.push(Stat {
                fingerprint: format!("{kind}:{}:{additions}:new", entry.path),
                path: entry.path,
                previous_path: None,
                change_type: "new".into(),
                additions,
                deletions: 0,
            });
        }
    }
    stats.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(stats)
}

fn changeset(
    root: &Path,
    source_kind: &str,
    base_ref: Option<&str>,
    commit_sha: Option<&str>,
    ignore_ws: bool,
) -> Result<ChangeSet, String> {
    if !is_repo(root)? {
        return Err("not_a_repo".into());
    }
    let ignore = ignore_ws.then_some("--ignore-all-space");
    let head_ref = current_branch(root);
    match source_kind {
        "unstaged" | "working-tree" => {
            let stats = diff_stats(root, &["diff", "--numstat", "-z"], "unstaged", true)?;
            let untracked = parse_status(root)?
                .into_iter()
                .filter(|entry| entry.code == "??")
                .map(|entry| entry.path)
                .collect::<Vec<_>>();
            let mut patch_args = vec![
                "diff".to_string(),
                "--no-ext-diff".to_string(),
                "--no-textconv".to_string(),
                "--no-color".to_string(),
                "--find-renames".to_string(),
            ];
            if let Some(ignore) = ignore {
                patch_args.push(ignore.to_string());
            }
            Ok(ChangeSet {
                stats,
                kind: "unstaged".into(),
                commit_subject: None,
                base_ref: None,
                head_ref,
                merge_base: None,
                patch_args,
                untracked,
            })
        }
        "staged" => {
            let stats =
                diff_stats(root, &["diff", "--cached", "--numstat", "-z"], "staged", false)?;
            let mut patch_args = vec![
                "diff".to_string(),
                "--cached".to_string(),
                "--no-ext-diff".to_string(),
                "--no-textconv".to_string(),
                "--no-color".to_string(),
                "--find-renames".to_string(),
            ];
            if let Some(ignore) = ignore {
                patch_args.push(ignore.to_string());
            }
            Ok(ChangeSet {
                stats,
                kind: "staged".into(),
                commit_subject: None,
                base_ref: None,
                head_ref,
                merge_base: None,
                patch_args,
                untracked: Vec::new(),
            })
        }
        "branch-range" => {
            let base = resolve_base(root, base_ref)?;
            let (_, merge_base_out) = run_git(root, &["merge-base", &base, "HEAD"], false)?;
            let merge_base = merge_base_out.trim().to_string();
            let range = format!("{base}...HEAD");
            let (_, raw) = run_git(root, &["diff", "--numstat", "-z", &range], false)?;
            let stats = parse_numstat(&raw)
                .into_iter()
                .map(|(path, additions, deletions)| Stat {
                    fingerprint: format!("{path}:{additions}:{deletions}:branch-range"),
                    path,
                    previous_path: None,
                    change_type: "change".into(),
                    additions,
                    deletions,
                })
                .collect::<Vec<_>>();
            let mut patch_args = vec![
                "diff".to_string(),
                "--no-ext-diff".to_string(),
                "--no-textconv".to_string(),
                "--no-color".to_string(),
                "--find-renames".to_string(),
            ];
            if let Some(ignore) = ignore {
                patch_args.push(ignore.to_string());
            }
            patch_args.push(range);
            let subject = git_ok(root, &["log", "-1", "--format=%s", "HEAD"])
                .ok()
                .filter(|it| !it.is_empty());
            Ok(ChangeSet {
                stats,
                kind: "branch-range".into(),
                commit_subject: subject,
                base_ref: Some(base),
                head_ref,
                merge_base: Some(merge_base),
                patch_args,
                untracked: Vec::new(),
            })
        }
        "commit" => {
            let raw = commit_sha
                .filter(|value| !value.trim().is_empty())
                .ok_or("A commit scope needs a commit SHA.")?;
            let sha = validate_commit_ref(root, raw, "commitSha")?;
            let sha_arg = sha.as_str();
            let subject = git_ok(root, &["log", "-1", "--format=%s", sha_arg])
                .ok()
                .filter(|it| !it.is_empty());
            let has_parent = run_git(root, &["rev-parse", "--verify", &format!("{sha}^")], true)
                .map(|(ok, _)| ok)
                .unwrap_or(false);
            let range = if has_parent { format!("{sha}^") } else { sha.clone() };
            let second = if has_parent { sha.clone() } else { String::new() };
            let mut numstat_args = vec!["diff", "--numstat", "-z"];
            numstat_args.push(&range);
            if !second.is_empty() {
                numstat_args.push(&second);
            }
            let (_, raw) = run_git(root, &numstat_args, false)?;
            let stats = parse_numstat(&raw)
                .into_iter()
                .map(|(path, additions, deletions)| Stat {
                    fingerprint: format!("{path}:{additions}:{deletions}:commit:{sha}"),
                    path,
                    previous_path: None,
                    change_type: "change".into(),
                    additions,
                    deletions,
                })
                .collect::<Vec<_>>();
            let mut patch_args = vec![
                "diff".to_string(),
                "--no-ext-diff".to_string(),
                "--no-textconv".to_string(),
                "--no-color".to_string(),
                "--find-renames".to_string(),
            ];
            if let Some(ignore) = ignore {
                patch_args.push(ignore.to_string());
            }
            patch_args.push(range);
            if !second.is_empty() {
                patch_args.push(second);
            }
            Ok(ChangeSet {
                stats,
                kind: "commit".into(),
                commit_subject: subject,
                base_ref: None,
                head_ref: None,
                merge_base: None,
                patch_args,
                untracked: Vec::new(),
            })
        }
        other => Err(format!("Unsupported diff source kind: {other}")),
    }
}

pub fn diff_preview(root: &Path, payload: &Value) -> Value {
    let source_kind = payload.get("sourceKind").and_then(Value::as_str).unwrap_or("working-tree");
    let metadata_only = payload.get("metadataOnly").and_then(Value::as_bool).unwrap_or(false);
    let ignore_ws = payload.get("ignoreWhitespace").and_then(Value::as_bool).unwrap_or(false);
    let base_ref = payload.get("baseRef").and_then(Value::as_str);
    let commit_sha = payload.get("commitSha").and_then(Value::as_str);
    let mut wanted: Vec<String> = Vec::new();
    if let Some(file) = payload.get("file") {
        if let Some(path) = file.get("path").and_then(Value::as_str) {
            wanted.push(path.to_string());
            if let Some(prev) = file.get("previousPath").and_then(Value::as_str) {
                wanted.push(prev.to_string());
            }
        }
    }
    if let Some(files) = payload.get("files").and_then(Value::as_array) {
        for file in files {
            if let Some(path) = file.get("path").and_then(Value::as_str) {
                wanted.push(path.to_string());
            }
            if let Some(prev) = file.get("previousPath").and_then(Value::as_str) {
                wanted.push(prev.to_string());
            }
        }
    }
    let changes = match changeset(root, source_kind, base_ref, commit_sha, ignore_ws) {
        Ok(changes) => changes,
        Err(error) if error == "not_a_repo" => {
            return workspace::error(
                "not_a_git_repository",
                "diff",
                "The workspace is not a Git repository.",
                None,
            );
        }
        Err(error) => {
            return workspace::error("operation_failed", "diff", &error, None);
        }
    };
    if metadata_only {
        let files: Vec<Value> = changes.stats.iter().map(Stat::json).collect();
        return json!({
            "sources": [{
                "kind": changes.kind,
                "commitSubject": changes.commit_subject,
                "baseRef": changes.base_ref,
                "headRef": changes.head_ref,
                "mergeBase": changes.merge_base,
                "diff": "",
                "truncated": false,
                "patchesDeferred": true,
                "files": files,
            }]
        });
    }
    let mut args: Vec<String> = changes.patch_args.clone();
    let filtering = !wanted.is_empty();
    if filtering {
        args.push("--".to_string());
        for path in &wanted {
            args.push(path.clone());
        }
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut patch = match run_git(root, &arg_refs, false) {
        Ok((_, out)) => out,
        Err(error) => return workspace::error("operation_failed", "diff", &error, None),
    };
    let untracked_patch_text = changes
        .untracked
        .iter()
        .filter(|path| !filtering || wanted.iter().any(|want| want == *path))
        .map(|path| untracked_patch(root, path))
        .collect::<String>();
    if !untracked_patch_text.is_empty() {
        if !patch.is_empty() && !patch.ends_with('\n') {
            patch.push('\n');
        }
        patch.push_str(&untracked_patch_text);
    }
    let (patch, truncated) = patch_cap(patch);
    json!({
        "sources": [{
            "kind": changes.kind,
            "commitSubject": changes.commit_subject,
            "baseRef": changes.base_ref,
            "headRef": changes.head_ref,
            "mergeBase": changes.merge_base,
            "diff": patch,
            "truncated": truncated,
            "patchesDeferred": false,
            "files": Value::Null,
        }]
    })
}

pub fn diff_file_contents(root: &Path, payload: &Value) -> Value {
    let Some(path) = payload.get("newPath").and_then(Value::as_str) else {
        return workspace::error(
            "operation_failed",
            "read",
            "The diff has no file path to read.",
            None,
        );
    };
    let source_kind = payload.get("sourceKind").and_then(Value::as_str).unwrap_or("unstaged");
    match source_kind {
        "unstaged" | "working-tree" => {
            let content = workspace::read_file(root, path);
            if content.get("type").and_then(Value::as_str) == Some("workspace_error") {
                return content;
            }
            json!({ "newContents": content.get("contents").cloned().unwrap_or(json!("")) })
        }
        "staged" => {
            let spec = format!(":{path}");
            match run_git(root, &["show", &spec], true) {
                Ok((true, text)) => json!({ "newContents": text }),
                Ok((false, _)) => workspace::error(
                    "operation_failed",
                    "read",
                    "The staged version of that file is not available.",
                    Some(path),
                ),
                Err(error) => workspace::error("operation_failed", "read", &error, Some(path)),
            }
        }
        "commit" => {
            let raw = payload
                .get("commitSha")
                .and_then(Value::as_str)
                .or_else(|| payload.get("headRef").and_then(Value::as_str))
                .unwrap_or("HEAD");
            let revision = match validate_commit_ref(root, raw, "revision") {
                Ok(sha) => sha,
                Err(error) => {
                    return workspace::error("operation_failed", "read", &error, Some(path));
                }
            };
            match run_git(root, &["show", &format!("{revision}:{path}")], true) {
                Ok((true, text)) => json!({ "newContents": text }),
                Ok((false, _)) => workspace::error(
                    "operation_failed",
                    "read",
                    "That file is not present in the selected commit.",
                    Some(path),
                ),
                Err(error) => workspace::error("operation_failed", "read", &error, Some(path)),
            }
        }
        _ => {
            let raw = payload.get("headRef").and_then(Value::as_str).unwrap_or("HEAD");
            let revision = match validate_commit_ref(root, raw, "headRef") {
                Ok(sha) => sha,
                Err(error) => {
                    return workspace::error("operation_failed", "read", &error, Some(path));
                }
            };
            match run_git(root, &["show", &format!("{revision}:{path}")], true) {
                Ok((true, text)) => json!({ "newContents": text }),
                Ok((false, _)) => workspace::error(
                    "operation_failed",
                    "read",
                    "That file is not present in the selected revision.",
                    Some(path),
                ),
                Err(error) => workspace::error("operation_failed", "read", &error, Some(path)),
            }
        }
    }
}

pub(crate) fn workspace_cwd(root: &Path, payload: &Value) -> Result<PathBuf, String> {
    let root_canon = std::fs::canonicalize(root)
        .map_err(|error| format!("The workspace folder cannot be resolved: {error}"))?;
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("").trim();
    if cwd.is_empty() {
        return Ok(root_canon);
    }
    let path = Path::new(cwd);
    let candidate = if path.is_absolute() { path.to_path_buf() } else { root_canon.join(path) };
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|error| format!("The requested folder cannot be resolved: {error}"))?;
    if !resolved.starts_with(&root_canon) {
        return Err("The requested folder is outside the workspace.".into());
    }
    Ok(resolved)
}

fn workspace_paths(payload: &Value) -> Result<Vec<String>, String> {
    let items = payload
        .get("paths")
        .or_else(|| payload.get("filePaths"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut paths = Vec::new();
    for item in items {
        let Some(raw) = item.as_str() else {
            return Err("A file path was not a string.".into());
        };
        let Some(normalized) = workspace::normalize_relative(raw).filter(|value| !value.is_empty())
        else {
            return Err(format!("The file path is outside the workspace: {raw}"));
        };
        if !paths.contains(&normalized) {
            paths.push(normalized);
        }
    }
    if paths.is_empty() {
        return Err("No files were given.".into());
    }
    Ok(paths)
}

fn action_error(operation: &str, failure: &str, message: &str, path: Option<&str>) -> Value {
    workspace::error(failure, operation, message, path)
}

pub fn stage_files(root: &Path, payload: &Value) -> Value {
    let cwd = match workspace_cwd(root, payload) {
        Ok(cwd) => cwd,
        Err(message) => {
            return action_error("stage", "workspace_path_outside_root", &message, None);
        }
    };
    if !is_repo(&cwd).unwrap_or(false) {
        return action_error(
            "stage",
            "not_a_git_repository",
            "The workspace is not a Git repository.",
            None,
        );
    }
    let paths = match workspace_paths(payload) {
        Ok(paths) => paths,
        Err(message) => {
            return action_error("stage", "workspace_path_outside_root", &message, None);
        }
    };
    let mut args = vec!["add", "-A", "--"];
    args.extend(paths.iter().map(String::as_str));
    match run_git(&cwd, &args, false) {
        Ok(_) => json!({ "ok": true, "paths": paths }),
        Err(error) => action_error("stage", "operation_failed", &error, None),
    }
}

pub fn unstage_files(root: &Path, payload: &Value) -> Value {
    let cwd = match workspace_cwd(root, payload) {
        Ok(cwd) => cwd,
        Err(message) => {
            return action_error("unstage", "workspace_path_outside_root", &message, None);
        }
    };
    if !is_repo(&cwd).unwrap_or(false) {
        return action_error(
            "unstage",
            "not_a_git_repository",
            "The workspace is not a Git repository.",
            None,
        );
    }
    let paths = match workspace_paths(payload) {
        Ok(paths) => paths,
        Err(message) => {
            return action_error("unstage", "workspace_path_outside_root", &message, None);
        }
    };
    let head = has_head(&cwd);
    let mut args: Vec<&str> = if head {
        vec!["reset", "-q", "HEAD", "--"]
    } else {
        vec!["rm", "--cached", "-q", "-r", "--ignore-unmatch", "--"]
    };
    args.extend(paths.iter().map(String::as_str));
    match run_git(&cwd, &args, false) {
        Ok(_) => json!({ "ok": true, "paths": paths }),
        Err(error) => action_error("unstage", "operation_failed", &error, None),
    }
}

pub fn init_repo(root: &Path, payload: &Value) -> Value {
    let cwd = match workspace_cwd(root, payload) {
        Ok(cwd) => cwd,
        Err(message) => return action_error("init", "workspace_path_outside_root", &message, None),
    };
    match run_git(&cwd, &["init"], false) {
        Ok((_, out)) => json!({ "ok": true, "message": out.trim() }),
        Err(error) => action_error("init", "operation_failed", &error, None),
    }
}

pub fn branch_commits(root: &Path, payload: &Value) -> Value {
    let cwd = match workspace_cwd(root, payload) {
        Ok(cwd) => cwd,
        Err(message) => {
            return action_error("commits", "workspace_path_outside_root", &message, None);
        }
    };
    if !is_repo(&cwd).unwrap_or(false) {
        return action_error(
            "commits",
            "not_a_git_repository",
            "The workspace is not a Git repository.",
            None,
        );
    }
    if !has_head(&cwd) {
        return json!({ "commits": [], "truncated": false });
    }
    let explicit = payload
        .get("baseRef")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let base = match explicit {
        Some(raw) => match validate_commit_ref(&cwd, raw, "baseRef") {
            Ok(sha) => Some(sha),
            Err(error) => return action_error("commits", "operation_failed", &error, None),
        },
        None => resolve_base(&cwd, None).ok(),
    };
    let head_sha = git_ok(&cwd, &["rev-parse", "HEAD"]).ok();
    let mut range = base
        .as_deref()
        .filter(|base| Some(*base) != head_sha.as_deref())
        .map(|base| format!("{base}..HEAD"));
    let mut lines = Vec::new();
    let run_log = |range: Option<&str>| -> Result<Vec<String>, String> {
        let mut args = vec!["log", "-n", "51", "--format=%H%x1f%s%x1f%cI"];
        if let Some(range) = range {
            args.push(range);
        } else {
            args.push("HEAD");
        }
        let (_, out) = run_git(&cwd, &args, false)?;
        Ok(out.lines().filter(|line| !line.trim().is_empty()).map(str::to_string).collect())
    };
    let mut rows = match run_log(range.as_deref()) {
        Ok(rows) => rows,
        Err(error) => return action_error("commits", "operation_failed", &error, None),
    };
    if rows.is_empty() && explicit.is_none() {
        // On the default branch there is no base..HEAD range; show the real recent history.
        range = None;
        rows = match run_log(None) {
            Ok(rows) => rows,
            Err(error) => return action_error("commits", "operation_failed", &error, None),
        };
    }
    let truncated = rows.len() > 50;
    for line in rows.into_iter().take(50) {
        let mut parts = line.splitn(3, '\x1f');
        let sha = parts.next().unwrap_or("").to_string();
        let subject = parts.next().unwrap_or("").to_string();
        let committed_at = parts.next().unwrap_or("").to_string();
        if sha.is_empty() {
            continue;
        }
        lines.push(json!({ "sha": sha, "subject": subject, "committedAt": committed_at }));
    }
    let _ = &mut range;
    json!({ "commits": lines, "truncated": truncated })
}

fn default_commit_message(cwd: &Path, paths: Option<&[String]>) -> String {
    if let Some(paths) = paths {
        return match paths {
            [one] => format!("Update {one}"),
            many => format!("Update {} files", many.len()),
        };
    }
    let names: Vec<String> = run_git(cwd, &["diff", "--cached", "--name-only", "-z"], true)
        .map(|(_, out)| {
            out.split('\0').filter(|name| !name.is_empty()).map(str::to_string).collect()
        })
        .unwrap_or_default();
    match names.as_slice() {
        [] => "Update workspace".into(),
        [one] => format!("Update {one}"),
        many => format!("Update {} files", many.len()),
    }
}

pub fn run_stacked_action(root: &Path, payload: &Value) -> Value {
    let Some(action) = payload.get("action").and_then(Value::as_str) else {
        return json!({ "ok": false, "phase": "commit", "message": "The Git action was not named." });
    };
    if matches!(action, "create_pr" | "commit_push_pr" | "push_pr") {
        return json!({
            "ok": false,
            "phase": "pr",
            "message": "Pull request creation is not available in HelmR mode. Push the branch, then use the read-only Pull requests page.",
        });
    }
    if !matches!(action, "commit" | "push" | "commit_push") {
        return json!({
            "ok": false,
            "phase": "unsupported",
            "message": format!("HelmR does not support the Git action '{action}'."),
        });
    }
    let cwd = match workspace_cwd(root, payload) {
        Ok(cwd) => cwd,
        Err(message) => return json!({ "ok": false, "phase": "commit", "message": message }),
    };
    if !is_repo(&cwd).unwrap_or(false) {
        return json!({
            "ok": false,
            "phase": if action == "push" { "push" } else { "commit" },
            "message": "The workspace is not a Git repository."
        });
    }
    let failure_phase = if action == "push" { "push" } else { "commit" };
    if let Some(expected) = payload.get("expectedBranch").and_then(Value::as_str) {
        let current = current_branch(&cwd);
        if current.as_deref() != Some(expected) {
            return json!({
                "ok": false,
                "phase": failure_phase,
                "message": format!(
                    "The checked-out branch changed (expected {expected}, found {}).",
                    current.unwrap_or_else(|| "detached HEAD".into())
                )
            });
        }
    }
    let mut created_branch: Option<String> = None;
    let mut commit_sha: Option<String> = None;
    let mut commit_message: Option<String> = None;
    if action != "push" {
        if payload.get("featureBranch").and_then(Value::as_bool).unwrap_or(false) {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| time.as_millis())
                .unwrap_or(0);
            let branch = format!("helmr/commit-{stamp}");
            match run_git(&cwd, &["switch", "-c", &branch], false) {
                Ok(_) => created_branch = Some(branch),
                Err(error) => {
                    return json!({
                        "ok": false,
                        "phase": "branch",
                        "message": error,
                    });
                }
            }
        }
        let paths = if payload
            .get("filePaths")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        {
            match workspace_paths(payload) {
                Ok(paths) => Some(paths),
                Err(message) => {
                    return json!({
                        "ok": false,
                        "phase": "commit",
                        "message": message,
                        "createdBranch": created_branch,
                    });
                }
            }
        } else {
            None
        };
        let mut add_args: Vec<&str> = vec!["add", "-A"];
        if let Some(paths) = &paths {
            add_args.push("--");
            add_args.extend(paths.iter().map(String::as_str));
        }
        if let Err(error) = run_git(&cwd, &add_args, false) {
            return json!({
                "ok": false,
                "phase": "commit",
                "message": error,
                "createdBranch": created_branch,
            });
        }
        let message = payload
            .get("commitMessage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| default_commit_message(&cwd, paths.as_deref()));
        let mut commit_args: Vec<&str> = vec!["commit", "-m", &message, "--no-verify"];
        if let Some(paths) = &paths {
            commit_args.push("--");
            commit_args.extend(paths.iter().map(String::as_str));
        }
        if let Err(error) = run_git(&cwd, &commit_args, false) {
            return json!({
                "ok": false,
                "phase": "commit",
                "message": error,
                "createdBranch": created_branch,
            });
        }
        let sha = git_ok(&cwd, &["rev-parse", "HEAD"]).unwrap_or_default();
        commit_sha = Some(sha);
        commit_message = Some(message);
    }
    if action == "commit" {
        return json!({
            "ok": true,
            "commitSha": commit_sha.unwrap_or_default(),
            "branch": created_branch,
            "message": commit_message.unwrap_or_default(),
            "pushed": false,
        });
    }
    // Push only to the configured remote; never force and never synthesize refspecs.
    let branch = match current_branch(&cwd) {
        Some(branch) => branch,
        None => {
            return json!({
                "ok": false,
                "phase": "push",
                "message": "Detached HEAD has no branch to push. Check out a branch first.",
                "createdBranch": created_branch,
            });
        }
    };
    let upstream = upstream_of(&cwd);
    let (remote, set_upstream) = if let Some(upstream) = upstream.as_deref() {
        let remote = upstream.split('/').next().unwrap_or("origin").to_string();
        (remote, false)
    } else {
        match primary_remote(&cwd) {
            Some(remote) => (remote, true),
            None => {
                return json!({
                    "ok": false,
                    "phase": "push",
                    "message": "This repository has no remote to push to. Add a remote (for example origin) before pushing.",
                    "createdBranch": created_branch,
                });
            }
        }
    };
    let mut push_args: Vec<&str> = vec!["push"];
    if set_upstream {
        push_args.extend(["--set-upstream", &remote, &branch]);
    }
    match run_git_timeout(&cwd, &push_args, false, 30) {
        Ok(_) => {
            let sha = git_ok(&cwd, &["rev-parse", "HEAD"]).unwrap_or_default();
            let push_output = format!("{branch} -> {remote}");
            json!({
                "ok": true,
                "pushed": true,
                "pushedBranch": branch,
                "remote": remote,
                "commitSha": commit_sha.unwrap_or(sha),
                "branch": created_branch,
                "message": commit_message.unwrap_or(push_output),
            })
        }
        Err(error) => json!({
            "ok": false,
            "phase": "push",
            "message": error,
            "createdBranch": created_branch,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_numstat_for_normal_and_renamed_files() {
        let normal = parse_numstat("3\t1\tsrc/a.rs\0");
        assert_eq!(normal, vec![("src/a.rs".to_string(), 3, 1)]);
        let renamed = parse_numstat("0\t0\t\0old.txt\0new.txt\0");
        assert_eq!(renamed, vec![("new.txt".to_string(), 0, 0)]);
    }

    #[test]
    fn untracked_patch_contains_real_file_text() {
        let root = std::env::temp_dir().join(format!("helmr-git-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.txt"), "first\nsecond\n").unwrap();
        let patch = untracked_patch(&root, "notes.txt");
        assert!(patch.contains("new file mode 100644"));
        assert!(patch.contains("@@ -0,0 +1,2 @@"));
        assert!(patch.contains("+first\n+second\n"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn non_repo_reports_honest_state_and_error() {
        let root = std::env::temp_dir().join(format!("helmr-git-nonrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let status = status_local(&root).unwrap();
        assert_eq!(status["isRepo"], false);
        let preview = diff_preview(&root, &json!({ "sourceKind": "working-tree" }));
        assert_eq!(preview["failure"], "not_a_git_repository");
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn staged_unstaged_split_stage_unstage_and_real_commit() {
        let root = std::env::temp_dir().join(format!("helmr-git-m7-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        run_git(&root, &["init"], false).unwrap();
        run_git(&root, &["config", "user.email", "helmr-test@example.invalid"], false).unwrap();
        run_git(&root, &["config", "user.name", "HelmR Test"], false).unwrap();
        std::fs::write(root.join("shared.txt"), "base\n").unwrap();
        run_git(&root, &["add", "shared.txt"], false).unwrap();
        run_git(&root, &["commit", "-m", "base"], false).unwrap();
        run_git(&root, &["branch", "-M", "main"], false).unwrap();
        run_git(&root, &["switch", "-c", "feature"], false).unwrap();

        std::fs::write(root.join("staged.txt"), "staged\n").unwrap();
        assert_eq!(
            stage_files(&root, &json!({ "cwd": root, "paths": ["staged.txt"] }))["ok"],
            true
        );
        std::fs::write(root.join("unstaged.txt"), "unstaged\n").unwrap();
        std::fs::write(root.join("shared.txt"), "base changed\n").unwrap();

        let staged = diff_preview(&root, &json!({ "sourceKind": "staged" }));
        assert_eq!(staged["sources"][0]["kind"], "staged");
        let staged_diff = staged["sources"][0]["diff"].as_str().unwrap();
        assert!(staged_diff.contains("staged.txt"));
        assert!(staged_diff.contains("+staged"));
        assert!(!staged_diff.contains("unstaged.txt"));
        assert!(!staged_diff.contains("base changed"));

        let unstaged = diff_preview(&root, &json!({ "sourceKind": "unstaged" }));
        assert_eq!(unstaged["sources"][0]["kind"], "unstaged");
        let unstaged_diff = unstaged["sources"][0]["diff"].as_str().unwrap();
        assert!(unstaged_diff.contains("+++ b/unstaged.txt"));
        assert!(unstaged_diff.contains("+++ b/shared.txt"));
        assert!(!unstaged_diff.contains("+++ b/staged.txt"));

        let staged_text =
            diff_file_contents(&root, &json!({ "sourceKind": "staged", "newPath": "staged.txt" }));
        assert_eq!(staged_text["newContents"], "staged\n");
        let unstaged_text = diff_file_contents(
            &root,
            &json!({ "sourceKind": "unstaged", "newPath": "unstaged.txt" }),
        );
        assert_eq!(unstaged_text["newContents"], "unstaged\n");

        assert_eq!(
            unstage_files(&root, &json!({ "cwd": root, "paths": ["staged.txt"] }))["ok"],
            true
        );
        let after_unstage = diff_preview(&root, &json!({ "sourceKind": "staged" }));
        assert!(!after_unstage["sources"][0]["diff"].as_str().unwrap().contains("staged.txt"));
        let unstaged_after = diff_preview(&root, &json!({ "sourceKind": "unstaged" }));
        assert!(
            unstaged_after["sources"][0]["diff"].as_str().unwrap().contains("+++ b/staged.txt")
        );
        assert_eq!(
            stage_files(&root, &json!({ "cwd": root, "paths": ["staged.txt"] }))["ok"],
            true
        );

        let commit = run_stacked_action(
            &root,
            &json!({
                "action": "commit",
                "cwd": root,
                "commitMessage": "M7 feature commit",
                "filePaths": ["staged.txt"],
                "expectedBranch": "feature",
            }),
        );
        assert_eq!(commit["ok"], true, "{commit}");
        assert_eq!(commit["message"], "M7 feature commit");
        assert!(commit["commitSha"].as_str().is_some_and(|sha| sha.len() >= 7));
        let committed_names = git_ok(&root, &["show", "--name-only", "--format=", "HEAD"]).unwrap();
        assert!(committed_names.contains("staged.txt"));
        assert!(!committed_names.contains("unstaged.txt"));
        let still_unstaged = parse_status(&root).unwrap();
        assert!(still_unstaged.iter().any(|entry| entry.path == "unstaged.txt"));
        assert!(!still_unstaged.iter().any(|entry| entry.path == "staged.txt"));

        let commits = branch_commits(&root, &json!({ "cwd": root, "baseRef": "main" }));
        assert_eq!(commits["commits"][0]["subject"], "M7 feature commit");
        assert!(commits["commits"][0]["sha"].as_str().is_some());
        assert!(commits["commits"][0]["committedAt"].as_str().is_some());

        std::fs::write(root.join("shared.txt"), "branch change\n").unwrap();
        let branched = run_stacked_action(
            &root,
            &json!({
                "action": "commit",
                "cwd": root,
                "commitMessage": "branch commit",
                "filePaths": ["shared.txt"],
                "featureBranch": true,
                "expectedBranch": "feature",
            }),
        );
        assert_eq!(branched["ok"], true, "{branched}");
        assert!(branched["branch"].as_str().is_some_and(|name| name.starts_with("helmr/commit-")));
        assert_eq!(current_branch(&root).as_deref(), branched["branch"].as_str());
        let _ = std::fs::remove_file(root.join("unstaged.txt"));

        let empty = run_stacked_action(
            &root,
            &json!({ "action": "commit", "cwd": root, "commitMessage": "nothing left" }),
        );
        assert_eq!(empty["ok"], false);
        let empty_message = empty["message"].as_str().unwrap_or("").to_lowercase();
        assert!(
            empty_message.contains("nothing to commit")
                || empty_message.contains("nothing added to commit"),
            "unexpected empty commit message: {empty}"
        );

        let push = run_stacked_action(&root, &json!({ "action": "push", "cwd": root }));
        assert_eq!(push["ok"], false);
        assert_eq!(push["phase"], "push");
        assert!(push["message"].as_str().unwrap_or("").to_lowercase().contains("no remote"));

        let escaped = stage_files(&root, &json!({ "cwd": root, "paths": ["../outside.txt"] }));
        assert_eq!(escaped["failure"], "workspace_path_outside_root");

        let non_repo =
            std::env::temp_dir().join(format!("helmr-git-nonrepo-m7-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&non_repo);
        std::fs::create_dir_all(&non_repo).unwrap();
        let stage = stage_files(&non_repo, &json!({ "cwd": non_repo, "paths": ["a.txt"] }));
        assert_eq!(stage["failure"], "not_a_git_repository");
        let commit_non_repo =
            run_stacked_action(&non_repo, &json!({ "action": "commit", "cwd": non_repo }));
        assert_eq!(commit_non_repo["ok"], false);
        let _ = std::fs::remove_dir_all(&non_repo);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn push_and_commit_push_go_to_real_bare_remote_and_reject_non_fast_forward() {
        let base = std::env::temp_dir().join(format!("helmr-git-v10-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bare = base.join("remote.git");
        let work = base.join("work");
        let other = base.join("other");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        run_git(&bare, &["init", "--bare", "-b", "main"], false).unwrap();
        run_git(&work, &["init", "-b", "main"], false).unwrap();
        run_git(&work, &["config", "user.email", "helmr-test@example.invalid"], false).unwrap();
        run_git(&work, &["config", "user.name", "HelmR Test"], false).unwrap();
        std::fs::write(work.join("a.txt"), "one\n").unwrap();
        run_git(&work, &["add", "a.txt"], false).unwrap();
        run_git(&work, &["commit", "-m", "base"], false).unwrap();
        let bare_url = bare.to_string_lossy().replace('\\', "/");
        run_git(&work, &["remote", "add", "origin", &bare_url], false).unwrap();
        run_git(&work, &["push", "-u", "origin", "main"], false).unwrap();
        let first = git_ok(&work, &["rev-parse", "HEAD"]).unwrap();

        std::fs::write(work.join("a.txt"), "two\n").unwrap();
        let committed = run_stacked_action(
            &work,
            &json!({ "action": "commit_push", "cwd": work, "commitMessage": "V10 commit and push" }),
        );
        assert_eq!(committed["ok"], true, "{committed}");
        assert_eq!(committed["pushed"], true);
        assert_eq!(committed["remote"], "origin");
        let second = git_ok(&work, &["rev-parse", "HEAD"]).unwrap();
        assert_ne!(first, second);
        assert_eq!(
            git_ok(&bare, &["rev-parse", "refs/heads/main"]).unwrap(),
            second,
            "bare remote must contain the committed commit"
        );
        assert!(
            git_ok(&bare, &["log", "-1", "--format=%s", "refs/heads/main"])
                .unwrap()
                .contains("V10 commit and push")
        );

        std::fs::write(work.join("a.txt"), "three\n").unwrap();
        run_git(&work, &["add", "a.txt"], false).unwrap();
        run_git(&work, &["commit", "-m", "ready to push"], false).unwrap();
        let ready = run_stacked_action(&work, &json!({ "action": "push", "cwd": work }));
        assert_eq!(ready["ok"], true, "{ready}");
        assert_eq!(ready["pushed"], true);
        let third = git_ok(&work, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(git_ok(&bare, &["rev-parse", "refs/heads/main"]).unwrap(), third);

        // Another writer advances the remote, so a plain (non-force) push must be rejected.
        let _ = std::fs::remove_dir_all(&other);
        run_git(&base, &["clone", &bare_url, &other.to_string_lossy()], false).unwrap();
        run_git(&other, &["config", "user.email", "helmr-test@example.invalid"], false).unwrap();
        run_git(&other, &["config", "user.name", "HelmR Test"], false).unwrap();
        std::fs::write(other.join("a.txt"), "remote change\n").unwrap();
        run_git(&other, &["add", "a.txt"], false).unwrap();
        run_git(&other, &["commit", "-m", "remote advance"], false).unwrap();
        run_git(&other, &["push", "origin", "main"], false).unwrap();
        let remote_head = git_ok(&bare, &["rev-parse", "refs/heads/main"]).unwrap();

        std::fs::write(work.join("a.txt"), "local change\n").unwrap();
        run_git(&work, &["add", "a.txt"], false).unwrap();
        run_git(&work, &["commit", "-m", "local diverged"], false).unwrap();
        let local_head = git_ok(&work, &["rev-parse", "HEAD"]).unwrap();
        let rejected = run_stacked_action(&work, &json!({ "action": "push", "cwd": work }));
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(rejected["phase"], "push");
        let message = rejected["message"].as_str().unwrap_or("").to_lowercase();
        assert!(
            message.contains("rejected")
                || message.contains("non-fast-forward")
                || message.contains("fetch first"),
            "unexpected rejected push message: {rejected}"
        );
        assert_eq!(
            git_ok(&bare, &["rev-parse", "refs/heads/main"]).unwrap(),
            remote_head,
            "a rejected non-force push must not overwrite the remote"
        );
        assert_ne!(remote_head, local_head);

        let pr = run_stacked_action(&work, &json!({ "action": "create_pr", "cwd": work }));
        assert_eq!(pr["ok"], false);
        assert_eq!(pr["phase"], "pr");
        assert!(pr["message"].as_str().unwrap_or("").contains("not available in HelmR"));

        // Detached HEAD is refused honestly before running git push.
        run_git(&work, &["checkout", "--detach", "HEAD"], false).unwrap();
        let detached = run_stacked_action(&work, &json!({ "action": "push", "cwd": work }));
        assert_eq!(detached["ok"], false);
        assert_eq!(detached["phase"], "push");
        assert!(detached["message"].as_str().unwrap_or("").to_lowercase().contains("detached"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_git_status_diff_and_commit_work_on_a_gitlab_remote_without_any_cli() {
        let root = std::env::temp_dir().join(format!("helmr-git-gitlab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        run_git(&root, &["init"], false).unwrap();
        run_git(&root, &["config", "user.email", "helmr-test@example.invalid"], false).unwrap();
        run_git(&root, &["config", "user.name", "HelmR Test"], false).unwrap();
        run_git(
            &root,
            &["remote", "add", "origin", "https://gitlab.example.com/team/app.git"],
            false,
        )
        .unwrap();
        std::fs::write(root.join("notes.txt"), "first\n").unwrap();

        let local = status_local(&root).unwrap();
        assert_eq!(local["isRepo"], true);
        assert_eq!(local["sourceControlProvider"]["kind"], "gitlab");
        assert_eq!(local["sourceControlProvider"]["name"], "GitLab Self-Hosted");
        let (local, remote) = status_with_remote(&root).unwrap();
        assert_eq!(local["hasWorkingTreeChanges"], true);
        assert_eq!(remote["provider"]["kind"], "gitlab");
        let preview = diff_preview(&root, &json!({ "sourceKind": "working-tree" }));
        assert!(preview["sources"][0]["diff"].as_str().is_some_and(|diff| diff.contains("+first")));
        assert_eq!(stage_files(&root, &json!({ "cwd": root, "paths": ["notes.txt"] }))["ok"], true);
        let committed = run_stacked_action(
            &root,
            &json!({ "action": "commit", "cwd": root, "commitMessage": "local only" }),
        );
        assert_eq!(committed["ok"], true, "{committed:?}");
        assert!(committed["commitSha"].as_str().is_some_and(|sha| sha.len() >= 7));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn provider_for_remote_accepts_case_and_ssh_port_variants() {
        for url in [
            "https://GitHub.COM/acme/atlas.git",
            "git@GitHub.com:acme/atlas.git",
            "ssh://git@GITHUB.COM:22/acme/atlas.git",
        ] {
            let provider = provider_for_remote(url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(provider["kind"], "github", "{url}");
        }
    }
}
