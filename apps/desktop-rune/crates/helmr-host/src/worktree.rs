//! Real Git worktrees for HelmR threads, created with real `git worktree add`.
//!
//! Worktrees live under the host state dir (`worktrees/<project>/<branch>`) so HelmR never
//! writes into unrelated repositories. Cleanup only removes a host-managed worktree when a real
//! `git status --porcelain` is empty; dirty worktrees and branches are never deleted silently.

use std::path::Path;

use serde_json::{Value, json};

use crate::git_support::{current_branch, is_repo, repo_root, run_git, run_git_timeout};

#[derive(Clone, Debug)]
pub struct WorktreeRecord {
    pub path: String,
    pub branch: String,
    pub base_ref: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WorktreeEntry {
    pub path: String,
    pub branch: Option<String>,
}

fn slug(text: &str) -> String {
    let mut slug = String::new();
    for c in text.to_ascii_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' => slug.push(c),
            '-' | '_' => {
                if !slug.ends_with('-') {
                    slug.push('-');
                } else {
                    slug.push('_');
                }
            }
            _ => {
                if !slug.is_empty() && !slug.ends_with('-') {
                    slug.push('-');
                }
            }
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug.truncate(48);
    if slug.is_empty() { "task".into() } else { slug }
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    run_git(repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")], true)
        .map(|(ok, _)| ok)
        .unwrap_or(false)
}

fn valid_branch(repo: &Path, branch: &str) -> Result<(), String> {
    if branch.is_empty() || branch.starts_with('-') || branch.chars().any(char::is_control) {
        return Err(format!("Invalid branch name: {branch}"));
    }
    let (ok, _) = run_git(repo, &["check-ref-format", "--branch", branch], true)?;
    if !ok {
        return Err(format!("Invalid branch name: {branch}"));
    }
    Ok(())
}

pub fn list_worktrees(project_root: &Path) -> Vec<WorktreeEntry> {
    let Ok(repo) = std::fs::canonicalize(project_root) else { return Vec::new() };
    let Ok((true, out)) = run_git(&repo, &["worktree", "list", "--porcelain"], true) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut path: Option<String> = None;
    let mut branch: Option<String> = None;
    let flush = |entries: &mut Vec<WorktreeEntry>,
                 path: &mut Option<String>,
                 branch: &mut Option<String>| {
        if let Some(path) = path.take() {
            entries.push(WorktreeEntry {
                path: std::fs::canonicalize(&path).map(|p| p.display().to_string()).unwrap_or(path),
                branch: branch.take(),
            });
        }
        *branch = None;
    };
    for line in out.lines() {
        if line.trim().is_empty() {
            flush(&mut entries, &mut path, &mut branch);
        } else if let Some(rest) = line.strip_prefix("worktree ") {
            flush(&mut entries, &mut path, &mut branch);
            path = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
            branch = Some(rest.trim().to_string());
        } else if line.trim() == "bare" || line.trim() == "detached" {
            // keep branch None
        }
    }
    flush(&mut entries, &mut path, &mut branch);
    entries
}

fn unique_branch(repo: &Path, title: &str, thread_id: &str, base_ref: Option<&str>) -> String {
    let stem = if !title.trim().is_empty() { slug(title) } else { slug(thread_id) };
    let mut candidate = format!("helmr/{stem}");
    if candidate == format!("helmr/task") && thread_id.chars().any(|c| c.is_ascii_alphanumeric()) {
        candidate = format!("helmr/{}", slug(thread_id));
    }
    let _ = base_ref;
    if !branch_exists(repo, &candidate) {
        return candidate;
    }
    for n in 2..1000 {
        let next = format!("{candidate}-{n}");
        if !branch_exists(repo, &next) {
            return next;
        }
    }
    format!("helmr/task-{}", crate::now_ms())
}

fn ensure_not_option(value: &str, label: &str) -> Result<(), String> {
    if value.starts_with('-') || value.chars().any(char::is_control) || value.trim().is_empty() {
        return Err(format!("Invalid {label}: {value}"));
    }
    Ok(())
}

fn resolve_origin_base(repo: &Path, requested: Option<&str>) -> Result<String, String> {
    let (has_origin, _) = run_git(repo, &["remote", "get-url", "origin"], true)?;
    if !has_origin {
        return Err(
            "Cannot start from origin: this repository has no origin remote. Add origin or turn off Start from origin.".into(),
        );
    }
    run_git_timeout(repo, &["fetch", "--prune", "origin"], false, 60)
        .map_err(|error| format!("Could not fetch origin before creating the worktree: {error}"))?;
    let requested = requested.map(str::trim).filter(|value| !value.is_empty());
    let candidates: Vec<String> = match requested {
        Some(base) if base.starts_with("origin/") => vec![base.to_string()],
        Some(base) => vec![format!("origin/{base}")],
        None => {
            let mut values = Vec::new();
            if let Ok((true, out)) = run_git(
                repo,
                &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"],
                true,
            ) {
                let name = out.trim();
                if !name.is_empty() {
                    values.push(name.to_string());
                }
            }
            values.extend(["origin/main".into(), "origin/master".into()]);
            values
        }
    };
    for candidate in candidates {
        ensure_not_option(&candidate, "origin base reference")?;
        let (ok, _) = run_git(
            repo,
            &["rev-parse", "--verify", "--quiet", &format!("{candidate}^{{commit}}")],
            true,
        )?;
        if ok {
            return Ok(candidate);
        }
    }
    Err(format!(
        "The origin base branch does not exist after fetch: {}",
        requested
            .map(|base| format!("origin/{base}"))
            .unwrap_or_else(|| "origin's default branch".into())
    ))
}

/// Creates a real Git worktree and branch under the host state directory.
pub fn create_worktree(
    project_root: &Path,
    state_dir: &Path,
    project_id: &str,
    thread_id: &str,
    title: &str,
    base_ref: Option<&str>,
    requested_branch: Option<&str>,
    start_from_origin: bool,
) -> Result<WorktreeRecord, String> {
    let project_root = std::fs::canonicalize(project_root)
        .map_err(|error| format!("The project folder cannot be resolved: {error}"))?;
    if !is_repo(&project_root)? {
        return Err(
            "The project folder is not a Git repository; a worktree needs a real repo.".into()
        );
    }
    let repo = repo_root(&project_root);
    let requested_base = base_ref.map(str::trim).filter(|base| !base.is_empty());
    let base = if start_from_origin {
        resolve_origin_base(&repo, requested_base)?
    } else {
        let base = requested_base
            .map(str::to_string)
            .unwrap_or_else(|| current_branch(&repo).unwrap_or_else(|| "HEAD".into()));
        ensure_not_option(&base, "base reference")?;
        let (base_ok, _) = run_git(
            &repo,
            &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")],
            true,
        )?;
        if !base_ok {
            return Err(format!("The base branch or commit does not exist: {base}"));
        }
        base
    };
    let branch = match requested_branch.map(str::trim).filter(|branch| !branch.is_empty()) {
        Some(branch) => {
            valid_branch(&repo, branch)?;
            if branch_exists(&repo, branch) {
                return Err(format!("The branch already exists: {branch}"));
            }
            branch.to_string()
        }
        None => unique_branch(&repo, title, thread_id, Some(&base)),
    };
    valid_branch(&repo, &branch)?;
    if branch_exists(&repo, &branch) {
        return Err(format!("The branch already exists: {branch}"));
    }
    let worktrees_root = state_dir.join("worktrees");
    std::fs::create_dir_all(&worktrees_root)
        .map_err(|error| format!("Cannot create the worktrees directory: {error}"))?;
    let project_key = slug(project_id);
    let branch_key = slug(&branch);
    let mut path = worktrees_root.join(&project_key).join(&branch_key);
    if path.exists() {
        for n in 2..1000 {
            let next = worktrees_root.join(&project_key).join(format!("{branch_key}-{n}"));
            if !next.exists() {
                path = next;
                break;
            }
        }
    }
    if path.exists() {
        return Err(format!("The worktree path already exists: {}", path.display()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Cannot create the worktree folder: {error}"))?;
    }
    let canonical_state = std::fs::canonicalize(&worktrees_root).unwrap_or(worktrees_root);
    let path_text = path.display().to_string();
    let (ok, _) = run_git(&repo, &["worktree", "add", "-b", &branch, &path_text, &base], false)
        .map_err(|error| format!("Could not create the Git worktree: {error}"))?;
    if !ok {
        return Err("Could not create the Git worktree.".into());
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|error| format!("The new worktree could not be resolved: {error}"))?;
    if !canonical.starts_with(&canonical_state) {
        return Err("The new worktree resolved outside the host-managed worktrees folder.".into());
    }
    let actual_branch = current_branch(&canonical).unwrap_or_else(|| branch.clone());
    Ok(WorktreeRecord {
        path: canonical.display().to_string(),
        branch: actual_branch,
        base_ref: Some(base),
    })
}

/// Validates an existing worktree (for T3's ExistingWorktree strategy / previous worktree).
pub fn validate_existing_worktree(
    project_root: &Path,
    raw_path: &str,
    requested_branch: Option<&str>,
) -> Result<WorktreeRecord, String> {
    let path = std::fs::canonicalize(raw_path.trim())
        .map_err(|error| format!("The existing worktree folder cannot be resolved: {error}"))?;
    if !path.is_dir() {
        return Err("The existing worktree path is not a directory.".into());
    }
    let project_root = std::fs::canonicalize(project_root)
        .map_err(|error| format!("The project folder cannot be resolved: {error}"))?;
    if !is_repo(&path)? {
        return Err("The existing worktree path is not a Git working tree.".into());
    }
    let repo = repo_root(&project_root);
    let listed = list_worktrees(&repo);
    let found = listed
        .iter()
        .find(|entry| std::fs::canonicalize(&entry.path).map(|p| p == path).unwrap_or(false));
    if found.is_none() {
        return Err("The folder is not a worktree of this project's Git repository.".into());
    }
    let branch = current_branch(&path)
        .ok_or_else(|| "The existing worktree is not on a branch.".to_string())?;
    if let Some(requested) = requested_branch.map(str::trim).filter(|b| !b.is_empty())
        && requested != branch
    {
        return Err(format!(
            "The existing worktree is on branch '{branch}', not the requested '{requested}'."
        ));
    }
    Ok(WorktreeRecord { path: path.display().to_string(), branch, base_ref: None })
}

fn dirty_status(path: &Path) -> Result<String, String> {
    let (_, out) = run_git(path, &["status", "--porcelain"], false)?;
    Ok(out)
}

/// Removes a host-managed worktree only when it is clean. Keeps the branch always.
pub fn cleanup_worktree(project_root: &Path, state_dir: &Path, worktree_path: &str) -> Value {
    if worktree_path.trim().is_empty() {
        return json!({ "removed": false, "reason": "none" });
    }
    let managed = state_dir.join("worktrees");
    let Ok(managed_canonical) = std::fs::canonicalize(&managed) else {
        return json!({ "removed": false, "reason": "not_host_managed" });
    };
    let Ok(path) = std::fs::canonicalize(worktree_path) else {
        return json!({ "removed": false, "reason": "missing" });
    };
    if !path.starts_with(&managed_canonical) {
        return json!({ "removed": false, "reason": "not_host_managed" });
    }
    let status = match dirty_status(&path) {
        Ok(status) => status,
        Err(error) => {
            return json!({ "removed": false, "reason": "status_failed", "message": error });
        }
    };
    let dirty_lines: Vec<&str> = status.lines().filter(|line| !line.trim().is_empty()).collect();
    if !dirty_lines.is_empty() {
        return json!({
            "removed": false,
            "reason": "dirty",
            "dirtyCount": dirty_lines.len(),
            "message": "The worktree has uncommitted changes and was kept.",
        });
    }
    let branch = current_branch(&path);
    let repo = std::fs::canonicalize(project_root)
        .ok()
        .map(|root| repo_root(&root))
        .unwrap_or_else(|| repo_root(&path));
    let path_text = path.display().to_string();
    let outcome = run_git(&repo, &["worktree", "remove", &path_text], false);
    match outcome {
        Ok(_) => json!({
            "removed": true,
            "reason": "clean",
            "branchKept": true,
            "branch": branch,
        }),
        Err(error) => json!({ "removed": false, "reason": "remove_failed", "message": error }),
    }
}

/// Real branch/worktree entries for T3's ref picker: each checked-out branch carries the worktree
/// path it is checked out in, and the current branch is marked.
pub fn ref_listing(project_root: &Path, cwd: &Path) -> Value {
    let Ok(root) = std::fs::canonicalize(project_root) else {
        return json!({ "refs": [], "isRepo": false, "totalCount": 0 });
    };
    if !is_repo(&root).unwrap_or(false) {
        return json!({ "refs": [], "isRepo": false, "totalCount": 0 });
    }
    let (_, out) = match run_git(
        &root,
        &["for-each-ref", "--format=%(refname)%09%(refname:short)", "refs/heads", "refs/remotes"],
        true,
    ) {
        Ok(value) => value,
        Err(_) => return json!({ "refs": [], "isRepo": true, "totalCount": 0 }),
    };
    let worktrees = list_worktrees(&root);
    let cwd_canonical = std::fs::canonicalize(cwd).ok();
    let by_branch = |branch: &str| -> Option<String> {
        worktrees
            .iter()
            .find(|entry| entry.branch.as_deref() == Some(branch))
            .map(|entry| entry.path.clone())
    };
    let cwd_branch = worktrees
        .iter()
        .find(|entry| {
            cwd_canonical
                .as_ref()
                .and_then(|cwd| std::fs::canonicalize(&entry.path).ok().filter(|p| p == cwd))
                .is_some()
        })
        .and_then(|entry| entry.branch.clone());
    let refs: Vec<Value> = out
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let (full, short) = line.split_once('\t')?;
            let short = short.trim();
            let is_remote = full.starts_with("refs/remotes/");
            let worktree_path = if is_remote { None } else { by_branch(short) };
            Some(json!({
                "name": short,
                "isRemote": is_remote,
                "remoteName": if is_remote { short.split_once('/').map(|(remote, _)| remote) } else { None },
                "current": !is_remote && cwd_branch.as_deref() == Some(short),
                "isDefault": false,
                "worktreePath": worktree_path,
            }))
        })
        .collect();
    let total = refs.len();
    json!({ "refs": refs, "isRepo": true, "totalCount": total, "nextCursor": Value::Null })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn scratch(name: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("helmr-wt-{}-{n}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn init_repo(root: &Path) {
        run_git(root, &["init", "-q", "-b", "main"], false).unwrap();
        run_git(root, &["config", "user.email", "helmr-wt@example.invalid"], false).unwrap();
        run_git(root, &["config", "user.name", "HelmR Worktree Test"], false).unwrap();
        std::fs::write(root.join("README.md"), "# base\n").unwrap();
        run_git(root, &["add", "README.md"], false).unwrap();
        run_git(root, &["commit", "-q", "-m", "base"], false).unwrap();
    }

    #[test]
    fn creates_real_worktree_with_branch_and_validates_existing_and_errors() {
        let base = scratch("create");
        let repo = base.join("repo");
        let state = base.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        let made = create_worktree(
            &repo,
            &state,
            "helmr-project",
            "thr-1",
            "Fix login",
            Some("main"),
            None,
            false,
        )
        .unwrap();
        assert_eq!(made.branch, "helmr/fix-login");
        assert_eq!(made.base_ref.as_deref(), Some("main"));
        let path = PathBuf::from(&made.path);
        assert!(path.join("README.md").is_file());
        assert!(made.path.starts_with(
            std::fs::canonicalize(state.join("worktrees")).unwrap().display().to_string().as_str()
        ));
        let listed = list_worktrees(&repo);
        assert!(
            listed.iter().any(|entry| entry.path == made.path
                && entry.branch.as_deref() == Some("helmr/fix-login"))
        );
        let existing =
            validate_existing_worktree(&repo, &made.path, Some("helmr/fix-login")).unwrap();
        assert_eq!(existing.branch, "helmr/fix-login");
        let refs = ref_listing(&repo, &repo);
        let branch_ref =
            refs["refs"].as_array().unwrap().iter().find(|r| r["name"] == "main").unwrap();
        assert_eq!(branch_ref["current"], true);
        assert!(branch_ref["worktreePath"].as_str().is_some());
        let branch_ref = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "helmr/fix-login")
            .unwrap();
        assert_eq!(branch_ref["worktreePath"], made.path.clone());

        // Distinct thread gets a distinct branch.
        let second = create_worktree(
            &repo,
            &state,
            "helmr-project",
            "thr-2",
            "Fix login",
            Some("main"),
            None,
            false,
        )
        .unwrap();
        assert_eq!(second.branch, "helmr/fix-login-2");
        assert_ne!(second.path, made.path);

        // Explicit duplicate branch is refused; missing base and non-repo are refused.
        let dup = create_worktree(
            &repo,
            &state,
            "helmr-project",
            "thr-3",
            "x",
            Some("main"),
            Some("helmr/fix-login"),
            false,
        );
        assert!(dup.unwrap_err().contains("already exists"));
        let missing_base = create_worktree(
            &repo,
            &state,
            "helmr-project",
            "thr-4",
            "x",
            Some("no-such-base"),
            None,
            false,
        );
        assert!(missing_base.unwrap_err().contains("does not exist"));
        let non_repo = base.join("plain");
        std::fs::create_dir_all(&non_repo).unwrap();
        let plain =
            create_worktree(&non_repo, &state, "helmr-project", "thr-5", "x", None, None, false);
        assert!(plain.unwrap_err().contains("not a Git repository"));

        let escaped = validate_existing_worktree(&repo, &base.to_string_lossy(), None);
        assert!(escaped.is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn start_from_origin_fetches_real_remote_commit_and_refuses_missing_or_broken_origin() {
        let base = scratch("origin");
        let bare = base.join("origin.git");
        let source = base.join("source");
        let clone = base.join("clone");
        let other = base.join("other");
        let state = base.join("state");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        run_git(&bare, &["init", "--bare", "-q"], false).unwrap();
        run_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"], false).unwrap();
        init_repo(&source);
        let bare_text = bare.display().to_string();
        run_git(&source, &["remote", "add", "origin", &bare_text], false).unwrap();
        run_git(&source, &["push", "-q", "-u", "origin", "main"], false).unwrap();
        let clone_text = clone.display().to_string();
        run_git(&base, &["clone", "-q", &bare_text, &clone_text], false).unwrap();
        run_git(&clone, &["config", "user.email", "helmr-wt@example.invalid"], false).unwrap();
        run_git(&clone, &["config", "user.name", "HelmR Worktree Test"], false).unwrap();
        // Push an origin-only commit from another clone; the local clone stays behind.
        let other_text = other.display().to_string();
        run_git(&base, &["clone", "-q", &bare_text, &other_text], false).unwrap();
        run_git(&other, &["config", "user.email", "helmr-wt@example.invalid"], false).unwrap();
        run_git(&other, &["config", "user.name", "HelmR Worktree Test"], false).unwrap();
        std::fs::write(other.join("origin-only.txt"), "from origin\n").unwrap();
        run_git(&other, &["add", "origin-only.txt"], false).unwrap();
        run_git(&other, &["commit", "-q", "-m", "origin only commit"], false).unwrap();
        run_git(&other, &["push", "-q", "origin", "main"], false).unwrap();
        assert!(
            run_git(&clone, &["cat-file", "-e", "main:origin-only.txt"], true).unwrap().0 == false,
            "local main must not contain the origin-only commit before fetch"
        );
        let made = create_worktree(
            &clone,
            &state,
            "helmr-project",
            "thr-origin",
            "Origin base task",
            Some("main"),
            None,
            true,
        )
        .unwrap();
        assert_eq!(made.base_ref.as_deref(), Some("origin/main"));
        let worktree = PathBuf::from(&made.path);
        assert_eq!(
            std::fs::read_to_string(worktree.join("origin-only.txt")).unwrap().trim(),
            "from origin"
        );
        let (_, log) = run_git(&worktree, &["log", "-1", "--format=%s"], false).unwrap();
        assert_eq!(log.trim(), "origin only commit");
        assert_eq!(
            run_git(&clone, &["cat-file", "-e", "main:origin-only.txt"], true).unwrap().0,
            false,
            "the local branch was not advanced; only the new worktree starts from origin/main"
        );

        // Missing origin is refused honestly.
        let no_origin = base.join("no-origin");
        std::fs::create_dir_all(&no_origin).unwrap();
        init_repo(&no_origin);
        let error = create_worktree(
            &no_origin,
            &state,
            "helmr-project",
            "thr-no-origin",
            "x",
            Some("main"),
            None,
            true,
        )
        .unwrap_err();
        assert!(error.contains("no origin remote"), "{error}");

        // A broken origin fails during fetch and creates no worktree.
        let broken = base.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        init_repo(&broken);
        let missing = base.join("missing-origin.git").display().to_string();
        run_git(&broken, &["remote", "add", "origin", &missing], false).unwrap();
        let error = create_worktree(
            &broken,
            &state,
            "helmr-project",
            "thr-broken",
            "x",
            Some("main"),
            None,
            true,
        )
        .unwrap_err();
        assert!(error.contains("Could not fetch origin"), "{error}");
        assert!(!branch_exists(&broken, "helmr/x"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cleanup_refuses_dirty_keeps_branch_and_removes_only_clean_host_worktrees() {
        let base = scratch("cleanup");
        let repo = base.join("repo");
        let state = base.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        let made = create_worktree(
            &repo,
            &state,
            "helmr-project",
            "thr-dirty",
            "Dirty task",
            Some("main"),
            Some("helmr/dirty"),
            false,
        )
        .unwrap();
        let path = PathBuf::from(&made.path);
        std::fs::write(path.join("uncommitted.txt"), "not committed\n").unwrap();
        let refused = cleanup_worktree(&repo, &state, &made.path);
        assert_eq!(refused["removed"], false);
        assert_eq!(refused["reason"], "dirty");
        assert!(refused["dirtyCount"].as_u64().unwrap_or(0) >= 1);
        assert!(path.join("uncommitted.txt").exists());
        // Clean it and clean up for real; the branch remains.
        std::fs::remove_file(path.join("uncommitted.txt")).unwrap();
        let removed = cleanup_worktree(&repo, &state, &made.path);
        assert_eq!(removed["removed"], true, "{removed}");
        assert_eq!(removed["branchKept"], true);
        assert_eq!(removed["branch"], "helmr/dirty");
        assert!(!path.exists());
        assert!(branch_exists(&repo, "helmr/dirty"));
        // A folder outside the host-managed root is never removed.
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let kept = cleanup_worktree(&repo, &state, &outside.to_string_lossy());
        assert_eq!(kept["removed"], false);
        assert_eq!(kept["reason"], "not_host_managed");
        assert!(outside.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
