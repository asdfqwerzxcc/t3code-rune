use super::*;

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::git_permissions::{self, Principal};

fn scratch_base(name: &str) -> PathBuf {
    let root = std::env::var_os("HELMR_POC_SCRATCH").map(PathBuf::from).unwrap_or_else(|| {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join(".cache").join("dori-scratch").join("helmr-dori-bot-permissions")
    });
    let base = root.join(format!("test-{name}-{}-{}", std::process::id(), now_ms()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    base
}

fn init_named_repo(path: &Path) -> PathBuf {
    fs::create_dir_all(path).unwrap();
    git_support::run_git(path, &["init", "-b", "main"], false).unwrap();
    git_support::run_git(path, &["config", "user.email", "poc@example.invalid"], false).unwrap();
    git_support::run_git(path, &["config", "user.name", "POC"], false).unwrap();
    fs::write(path.join("README.md"), "hello\n").unwrap();
    git_support::run_git(path, &["add", "-A"], false).unwrap();
    git_support::run_git(path, &["commit", "-m", "initial", "--no-verify"], false).unwrap();
    path.to_path_buf()
}

fn init_repo(base: &Path) -> PathBuf {
    init_named_repo(&base.join("repo"))
}

fn poc_options(repo: &Path, base: &Path) -> Options {
    Options {
        addr: DEFAULT_ADDR.into(),
        state_dir: base.join("state"),
        cwd: repo.to_path_buf(),
        fixture: true,
        omo_bin: "omo".into(),
        omo_agent_dir: None,
        provider: DEFAULT_PROVIDER.into(),
        model: DEFAULT_MODEL.into(),
        permission_preset: None,
        exit_on_stdin_eof: false,
        no_seed_thread: true,
        dori_home: base.join("dori-home"),
        dori_bin: "dori".into(),
        dori_bridge_target: None,
        human_token: None,
        bot_tokens: Vec::new(),
    }
}

fn poc_host(repo: &Path, base: &Path) -> Arc<Shared> {
    Arc::new(Shared::new(poc_options(repo, base)))
}

fn bot(actor: &str) -> Principal {
    Principal::Bot(actor.to_string())
}

fn head(repo: &Path) -> String {
    git_support::git_ok(repo, &["rev-parse", "HEAD"]).unwrap()
}

fn commit_count(repo: &Path) -> usize {
    git_support::git_ok(repo, &["rev-list", "--count", "HEAD"]).unwrap().parse().unwrap()
}

fn audit_entries(state_dir: &Path) -> Vec<Value> {
    fs::read_to_string(state_dir.join("git-audit.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn is_denied(value: &Value) -> bool {
    value.get("denied").and_then(Value::as_bool) == Some(true)
        || value.get("type").and_then(Value::as_str) == Some("error")
}

fn grant_action(shared: &Arc<Shared>, cwd: &str, grantee: &str, action: &str) -> Value {
    dispatch_as(
        shared,
        &json!({
            "type": "git_approval_grant",
            "grantee": grantee,
            "cwd": cwd,
            "action": action
        }),
        &Principal::Human,
    )
    .unwrap()
}

fn grant_commit(shared: &Arc<Shared>, cwd: &str, grantee: &str) -> Value {
    grant_action(shared, cwd, grantee, "commit")
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    git_support::run_git(
        repo,
        &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")],
        true,
    )
    .map(|(ok, _)| ok)
    .unwrap_or(false)
}

fn cached_paths(repo: &Path) -> String {
    git_support::git_ok(repo, &["diff", "--cached", "--name-only"]).unwrap()
}

#[test]
fn poc_case_a_read_only_git_allowed_under_read_scope() {
    let base = scratch_base("case-a");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "changed\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();
    let reader = bot("dori-bot");

    let status =
        dispatch_as(&shared, &json!({"id": 1, "type": "git_status", "cwd": cwd}), &reader).unwrap();
    assert_eq!(status["type"], "vcs_status", "{status}");

    let diff =
        dispatch_as(&shared, &json!({"id": 2, "type": "git_diff_preview", "cwd": cwd}), &reader)
            .unwrap();
    assert!(!is_denied(&diff), "{diff}");

    let log =
        dispatch_as(&shared, &json!({"id": 3, "type": "git_branch_commits", "cwd": cwd}), &reader)
            .unwrap();
    assert!(!is_denied(&log), "{log}");
    assert_eq!(log["commits"][0]["subject"], "initial", "{log}");

    assert_eq!(head(&repo), before, "read scope must not mutate the repository");

    let audit = audit_entries(&base.join("state"));
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.read"
            && e["approval"].is_null()
            && e["result"] == "ok"),
        "missing read audit entry: {audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_case_b_write_denied_without_human_approval_and_no_mutation() {
    let base = scratch_base("case-b");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "second\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let reply = dispatch_as(
        &shared,
        &json!({
            "id": 10,
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "should not happen"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["denied"], true, "{reply}");
    assert_eq!(reply["reason"], "approval_required", "{reply}");
    assert!(
        reply["message"].as_str().unwrap_or("").contains("human approval"),
        "honest refusal expected: {reply}"
    );
    assert_eq!(head(&repo), before, "denied write must not create a commit");
    let status = git_support::git_ok(&repo, &["status", "--porcelain"]).unwrap();
    assert!(status.contains("README.md"), "denied write must not stage files: {status}");

    let audit = audit_entries(&base.join("state"));
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.commit"
            && e["approval"].is_null()
            && e["result"] == "denied"
            && e["reason"] == "approval_required"),
        "missing denial audit entry: {audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_case_c_one_time_approval_allows_exact_action_once_then_consumed() {
    let base = scratch_base("case-c");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "second\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let self_grant = dispatch_as(
        &shared,
        &json!({
            "id": 20,
            "type": "git_approval_grant",
            "grantee": "dori-bot",
            "cwd": cwd,
            "action": "commit"
        }),
        &bot("dori-bot"),
    )
    .expect("git_approval_grant must be supported");
    assert_eq!(self_grant["ok"], false, "{self_grant}");
    assert_eq!(self_grant["reason"], "approval_requires_human", "{self_grant}");

    let grant = grant_commit(&shared, &cwd, "dori-bot");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();

    let wrong_action = dispatch_as(
        &shared,
        &json!({
            "id": 22,
            "type": "git_run_action",
            "cwd": cwd,
            "action": "push",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(wrong_action["ok"], false, "{wrong_action}");
    assert_eq!(wrong_action["reason"], "approval_mismatch", "{wrong_action}");

    let first = dispatch_as(
        &shared,
        &json!({
            "id": 23,
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "poc: approved commit",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(first["ok"], true, "{first}");
    let after_first = head(&repo);
    assert_ne!(after_first, before, "approved commit must create a commit");

    fs::write(repo.join("README.md"), "third\n").unwrap();
    let second = dispatch_as(
        &shared,
        &json!({
            "id": 24,
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "poc: replay must fail",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(second["ok"], false, "{second}");
    assert_eq!(second["denied"], true, "{second}");
    assert_eq!(second["reason"], "approval_consumed", "{second}");
    assert_eq!(head(&repo), after_first, "consumed approval must not mutate the repository");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_case_d_audit_log_records_actor_action_approval_result() {
    let base = scratch_base("case-d");
    let repo = init_repo(&base);
    fs::write(repo.join("README.md"), "second\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let _ = dispatch_as(
        &shared,
        &json!({"id": 30, "type": "git_status", "cwd": cwd}),
        &bot("dori-bot"),
    )
    .unwrap();
    let denied = dispatch_as(
        &shared,
        &json!({
            "id": 31,
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "unapproved"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(denied["ok"], false, "{denied}");

    let grant = grant_commit(&shared, &cwd, "dori-bot");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();
    let approved = dispatch_as(
        &shared,
        &json!({
            "id": 33,
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "approved",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(approved["ok"], true, "{approved}");

    let audit = audit_entries(&base.join("state"));
    assert!(audit.len() >= 5, "expected complete audit trail: {audit:?}");
    for entry in &audit {
        for field in ["at", "actor", "action", "repo", "approval", "result"] {
            assert!(entry.get(field).is_some(), "audit entry missing {field}: {entry}");
        }
    }
    assert!(
        audit
            .iter()
            .any(|e| e["actor"] == "dori-bot" && e["action"] == "repo.read" && e["result"] == "ok"),
        "{audit:?}"
    );
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.commit"
            && e["approval"].is_null()
            && e["result"] == "denied"),
        "{audit:?}"
    );
    assert!(
        audit.iter().any(|e| e["actor"] == "local-owner"
            && e["action"] == "repo.commit"
            && e["result"] == "granted"),
        "grant must be audited: {audit:?}"
    );
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.commit"
            && e["approval"] == approval_id
            && e["result"] == "ok"),
        "approved action must carry its approval id: {audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_default_policy_is_read_only_for_bot() {
    let base = scratch_base("default-readonly");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let read = dispatch_as(
        &shared,
        &json!({"id": 40, "type": "git_status", "cwd": cwd}),
        &bot("fresh-bot"),
    )
    .unwrap();
    assert_eq!(read["type"], "vcs_status", "{read}");

    let write = dispatch_as(
        &shared,
        &json!({
            "id": 41,
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "unapproved"
        }),
        &bot("fresh-bot"),
    )
    .unwrap();
    assert_eq!(write["ok"], false, "{write}");
    assert_eq!(write["reason"], "approval_required", "{write}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_spoofed_actor_field_and_anonymous_connection_are_denied() {
    let base = scratch_base("spoof");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "spoof\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let bot_write = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "local-owner",
            "action": "commit",
            "commitMessage": "spoofed human"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_write["ok"], false, "{bot_write}");
    assert_eq!(bot_write["reason"], "approval_required", "{bot_write}");

    let bot_grant = dispatch_as(
        &shared,
        &json!({
            "type": "git_approval_grant",
            "cwd": cwd,
            "actor": "local-owner",
            "grantee": "dori-bot",
            "action": "commit"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_grant["ok"], false, "{bot_grant}");
    assert_eq!(bot_grant["reason"], "approval_requires_human", "{bot_grant}");

    let anonymous_write = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "local-owner",
            "action": "commit",
            "commitMessage": "spoofed anonymous"
        }),
        &Principal::Anonymous,
    )
    .unwrap();
    assert_eq!(anonymous_write["ok"], false, "{anonymous_write}");
    assert_eq!(anonymous_write["reason"], "approval_required", "{anonymous_write}");

    let anonymous_grant = dispatch_as(
        &shared,
        &json!({
            "type": "git_approval_grant",
            "cwd": cwd,
            "actor": "local-owner",
            "grantee": "dori-bot",
            "action": "commit"
        }),
        &Principal::Anonymous,
    )
    .unwrap();
    assert_eq!(anonymous_grant["ok"], false, "{anonymous_grant}");
    assert_eq!(anonymous_grant["reason"], "approval_requires_human", "{anonymous_grant}");

    assert_eq!(head(&repo), before, "spoofed actors must not mutate the repository");

    let human_write = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "human direct"
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(human_write["ok"], true, "{human_write}");
    assert_ne!(head(&repo), before);
    let audit = audit_entries(&base.join("state"));
    assert!(
        audit.iter().any(|e| e["actor"] == "local-owner"
            && e["action"] == "repo.commit"
            && e["approval"] == "human-direct"
            && e["result"] == "ok"),
        "{audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_expired_approval_is_denied() {
    let base = scratch_base("expired");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "expired\n").unwrap();
    let state_dir = base.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let repo_key = git_permissions::canonical_repo(&repo);
    fs::write(
        state_dir.join("git-approvals.json"),
        serde_json::to_vec_pretty(&json!({
            "approvals": [{
                "id": "git-appr-expired",
                "actor": "dori-bot",
                "repo": repo_key,
                "scope": "repo.commit",
                "granted_by": "local-owner",
                "created_at": 1,
                "expires_at": 1,
                "consumed_at": null
            }],
            "next_id": 1
        }))
        .unwrap(),
    )
    .unwrap();
    let shared = poc_host(&repo, &base);
    let reply = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": repo.display().to_string(),
            "action": "commit",
            "commitMessage": "expired approval",
            "approvalId": "git-appr-expired"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["reason"], "approval_expired", "{reply}");
    assert_eq!(head(&repo), before);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_actor_and_repo_mismatch_are_denied_without_consuming_approval() {
    let base = scratch_base("mismatch");
    let repo = init_repo(&base);
    let other_repo = init_named_repo(&base.join("repo-b"));
    let before = head(&repo);
    let other_before = head(&other_repo);
    fs::write(repo.join("README.md"), "second\n").unwrap();
    fs::write(other_repo.join("README.md"), "second\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let grant = grant_commit(&shared, &cwd, "other-bot");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();

    let created = dispatch(
        &shared,
        &json!({
            "type": "project_create",
            "title": "Repo B",
            "workspaceRoot": other_repo.display().to_string()
        }),
    )
    .unwrap();
    assert_eq!(created["ok"], true, "{created}");
    let other_cwd = other_repo.display().to_string();

    let actor_mismatch = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "wrong actor",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(actor_mismatch["ok"], false, "{actor_mismatch}");
    assert_eq!(actor_mismatch["reason"], "approval_mismatch", "{actor_mismatch}");
    assert_eq!(head(&repo), before);

    let repo_mismatch = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": other_cwd,
            "action": "commit",
            "commitMessage": "wrong repo",
            "approvalId": approval_id
        }),
        &bot("other-bot"),
    )
    .unwrap();
    assert_eq!(repo_mismatch["ok"], false, "{repo_mismatch}");
    assert_eq!(repo_mismatch["reason"], "approval_mismatch", "{repo_mismatch}");
    assert_eq!(head(&other_repo), other_before);

    let persisted: Value =
        serde_json::from_slice(&fs::read(base.join("state").join("git-approvals.json")).unwrap())
            .unwrap();
    let record = persisted["approvals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == approval_id.as_str())
        .unwrap()
        .clone();
    assert!(record["consumed_at"].is_null(), "mismatch must not consume approval");

    let right = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "right actor and repo",
            "approvalId": approval_id
        }),
        &bot("other-bot"),
    )
    .unwrap();
    assert_eq!(right["ok"], true, "{right}");
    assert_ne!(head(&repo), before);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_invalid_grantee_and_unsupported_action_are_denied() {
    let base = scratch_base("grant-validation");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    for grantee in ["local-owner", "anonymous", ""] {
        let reply = grant_commit(&shared, &cwd, grantee);
        assert_eq!(reply["ok"], false, "grantee {grantee:?}: {reply}");
        assert_eq!(reply["reason"], "invalid_grantee", "grantee {grantee:?}: {reply}");
    }

    let unsupported = dispatch_as(
        &shared,
        &json!({
            "type": "git_approval_grant",
            "grantee": "dori-bot",
            "cwd": cwd,
            "action": "delete_everything"
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(unsupported["ok"], false, "{unsupported}");
    assert_eq!(unsupported["reason"], "unsupported_action", "{unsupported}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_concurrent_replay_allows_exactly_one_action() {
    let base = scratch_base("concurrent");
    let repo = init_repo(&base);
    let before_commits = commit_count(&repo);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "concurrent\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();
    let grant = grant_commit(&shared, &cwd, "dori-bot");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();

    let replies: Vec<Value> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let shared = Arc::clone(&shared);
                let cwd = cwd.clone();
                let approval_id = approval_id.clone();
                scope.spawn(move || {
                    dispatch_as(
                        &shared,
                        &json!({
                            "type": "git_run_action",
                            "cwd": cwd,
                            "action": "commit",
                            "commitMessage": "concurrent approved",
                            "approvalId": approval_id
                        }),
                        &bot("dori-bot"),
                    )
                    .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().unwrap()).collect()
    });

    let successes: Vec<&Value> =
        replies.iter().filter(|reply| reply["ok"].as_bool() == Some(true)).collect();
    assert_eq!(successes.len(), 1, "exactly one concurrent replay may succeed: {replies:?}");
    assert!(
        replies
            .iter()
            .filter(|reply| reply["ok"].as_bool() != Some(true))
            .all(|reply| reply["reason"] == "approval_consumed"),
        "losers must be denied as consumed: {replies:?}"
    );
    assert_eq!(commit_count(&repo), before_commits + 1);
    assert_ne!(head(&repo), before);
    let audit = audit_entries(&base.join("state"));
    let allowed = audit
        .iter()
        .filter(|e| {
            e["action"] == "repo.commit"
                && e["approval"] == approval_id.as_str()
                && e["result"] == "allowed"
        })
        .count();
    assert_eq!(allowed, 1, "one allowed audit entry expected: {audit:?}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_unwritable_state_and_audit_fail_closed() {
    let base = scratch_base("fail-closed");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "fail closed\n").unwrap();
    let cwd = repo.display().to_string();
    let shared = poc_host(&repo, &base);

    fs::write(base.join("state-blocker"), "not a directory").unwrap();
    let blocked_state = base.join("state-blocker");
    let denied = git_permissions::authorize(
        &blocked_state,
        &bot("dori-bot"),
        &git_permissions::canonical_repo(&repo),
        "repo.commit",
        Some("git-appr-1"),
    )
    .unwrap_err();
    assert_eq!(denied["reason"], "state_unavailable", "{denied}");
    let grant = git_permissions::grant(
        &blocked_state,
        &Principal::Human,
        &json!({"grantee": "dori-bot", "action": "commit"}),
        &git_permissions::canonical_repo(&repo),
    );
    assert_eq!(grant["ok"], false, "{grant}");
    assert_eq!(grant["reason"], "state_unavailable", "{grant}");

    let grant = grant_commit(&shared, &cwd, "dori-bot");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();
    let audit_path = base.join("state").join("git-audit.jsonl");
    fs::remove_file(&audit_path).unwrap();
    fs::create_dir_all(&audit_path).unwrap();

    let audit_blocked = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "audit unavailable",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(audit_blocked["ok"], false, "{audit_blocked}");
    assert_eq!(audit_blocked["denied"], true, "{audit_blocked}");
    assert_eq!(audit_blocked["reason"], "audit_unavailable", "{audit_blocked}");
    assert_eq!(head(&repo), before, "audit failure must not execute the write");

    let grant_blocked = dispatch_as(
        &shared,
        &json!({
            "type": "git_approval_grant",
            "grantee": "dori-bot",
            "cwd": cwd,
            "action": "commit"
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(grant_blocked["ok"], false, "{grant_blocked}");
    assert_eq!(grant_blocked["reason"], "audit_unavailable", "{grant_blocked}");

    fs::remove_dir_all(&audit_path).unwrap();
    fs::write(base.join("state").join("git-approvals.json"), "{not json\n").unwrap();
    let corrupted = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "corrupt state",
            "approvalId": "git-appr-any"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(corrupted["ok"], false, "{corrupted}");
    assert_eq!(corrupted["reason"], "state_unavailable", "{corrupted}");
    assert_eq!(head(&repo), before);
    let _ = fs::remove_dir_all(&base);
}

fn read_line(reader: &mut BufReader<TcpStream>, id: u64) -> Value {
    let mut line = String::new();
    for _ in 0..200 {
        line.clear();
        reader.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            return value;
        }
    }
    panic!("no response for id {id}");
}

fn rpc(
    stream: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    id: u64,
    request: Value,
) -> Value {
    let mut request = request;
    request["id"] = json!(id);
    stream.write_all(format!("{}\n", request).as_bytes()).unwrap();
    stream.flush().unwrap();
    read_line(reader, id)
}

#[test]
fn poc_tcp_connection_authentication_controls_principal() {
    let base = scratch_base("tcp-auth");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "tcp\n").unwrap();
    let mut opts = poc_options(&repo, &base);
    opts.human_token = Some("human-secret".into());
    opts.bot_tokens = vec![("dori-bot".into(), "bot-secret".into())];
    let shared = Arc::new(Shared::new(opts));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Arc::clone(&shared);
    std::thread::spawn(move || serve(server, listener));

    let mut unauthenticated = TcpStream::connect(addr).unwrap();
    unauthenticated.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut unauth_reader = BufReader::new(unauthenticated.try_clone().unwrap());
    let mut hello = String::new();
    unauth_reader.read_line(&mut hello).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&hello).unwrap()["type"], "hello");

    let bad = rpc(
        &mut unauthenticated,
        &mut unauth_reader,
        1,
        json!({"type": "authenticate", "token": "wrong"}),
    );
    assert_eq!(bad["ok"], false, "{bad}");
    let spoof = rpc(
        &mut unauthenticated,
        &mut unauth_reader,
        2,
        json!({
            "type": "git_run_action",
            "cwd": repo.display().to_string(),
            "actor": "local-owner",
            "action": "commit",
            "commitMessage": "unauth spoof"
        }),
    );
    assert_eq!(spoof["ok"], false, "{spoof}");
    assert_eq!(spoof["reason"], "approval_required", "{spoof}");
    let spoof_grant = rpc(
        &mut unauthenticated,
        &mut unauth_reader,
        3,
        json!({
            "type": "git_approval_grant",
            "cwd": repo.display().to_string(),
            "actor": "local-owner",
            "grantee": "dori-bot",
            "action": "commit"
        }),
    );
    assert_eq!(spoof_grant["ok"], false, "{spoof_grant}");
    assert_eq!(spoof_grant["reason"], "approval_requires_human", "{spoof_grant}");
    assert_eq!(head(&repo), before);

    let good = rpc(
        &mut unauthenticated,
        &mut unauth_reader,
        4,
        json!({"type": "authenticate", "token": "human-secret"}),
    );
    assert_eq!(good["ok"], true, "{good}");
    assert_eq!(good["role"], "human", "{good}");
    let reauth = rpc(
        &mut unauthenticated,
        &mut unauth_reader,
        6,
        json!({"type": "authenticate", "token": "human-secret"}),
    );
    assert_eq!(reauth["type"], "error", "{reauth}");
    assert!(reauth["message"].as_str().unwrap_or("").contains("already authenticated"), "{reauth}");
    let human_write = rpc(
        &mut unauthenticated,
        &mut unauth_reader,
        5,
        json!({
            "type": "git_run_action",
            "cwd": repo.display().to_string(),
            "action": "commit",
            "commitMessage": "authenticated human"
        }),
    );
    assert_eq!(human_write["ok"], true, "{human_write}");
    let after_human = head(&repo);
    assert_ne!(after_human, before);

    let mut bot_conn = TcpStream::connect(addr).unwrap();
    bot_conn.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut bot_reader = BufReader::new(bot_conn.try_clone().unwrap());
    let mut bot_hello = String::new();
    bot_reader.read_line(&mut bot_hello).unwrap();
    let bot_auth = rpc(
        &mut bot_conn,
        &mut bot_reader,
        10,
        json!({"type": "authenticate", "token": "bot-secret"}),
    );
    assert_eq!(bot_auth["ok"], true, "{bot_auth}");
    assert_eq!(bot_auth["role"], "bot", "{bot_auth}");
    assert_eq!(bot_auth["actor"], "dori-bot", "{bot_auth}");
    let bot_spoof = rpc(
        &mut bot_conn,
        &mut bot_reader,
        11,
        json!({
            "type": "git_run_action",
            "cwd": repo.display().to_string(),
            "actor": "local-owner",
            "action": "commit",
            "commitMessage": "bot spoof"
        }),
    );
    assert_eq!(bot_spoof["ok"], false, "{bot_spoof}");
    assert_eq!(bot_spoof["reason"], "approval_required", "{bot_spoof}");
    let bot_grant = rpc(
        &mut bot_conn,
        &mut bot_reader,
        12,
        json!({
            "type": "git_approval_grant",
            "cwd": repo.display().to_string(),
            "actor": "local-owner",
            "grantee": "dori-bot",
            "action": "commit"
        }),
    );
    assert_eq!(bot_grant["ok"], false, "{bot_grant}");
    assert_eq!(bot_grant["reason"], "approval_requires_human", "{bot_grant}");
    assert_eq!(head(&repo), after_human);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_worktree_creation_requires_human_or_one_time_branch_approval() {
    let base = scratch_base("worktree-gate");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let anon = dispatch_as(
        &shared,
        &json!({
            "type": "create_thread",
            "title": "Anon worktree",
            "workspaceStrategy": {"type": "worktree", "branch": "probe-anon-branch"}
        }),
        &Principal::Anonymous,
    )
    .unwrap();
    assert_eq!(anon["ok"], false, "{anon}");
    assert_eq!(anon["reason"], "approval_required", "{anon}");
    assert!(!branch_exists(&repo, "probe-anon-branch"));

    let bot_reply = dispatch_as(
        &shared,
        &json!({
            "type": "create_thread",
            "title": "Bot worktree",
            "workspaceStrategy": {"type": "worktree", "branch": "probe-bot-branch"}
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_reply["ok"], false, "{bot_reply}");
    assert_eq!(bot_reply["reason"], "approval_required", "{bot_reply}");
    assert!(!branch_exists(&repo, "probe-bot-branch"));

    let grant = grant_action(&shared, &cwd, "dori-bot", "branch");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id");
    let approved = dispatch_as(
        &shared,
        &json!({
            "id": 70,
            "type": "create_thread",
            "title": "Bot approved worktree",
            "workspaceStrategy": {"type": "worktree", "branch": "probe-bot-approved"},
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(approved["type"], "thread", "{approved}");
    assert!(branch_exists(&repo, "probe-bot-approved"));

    let human = dispatch_as(
        &shared,
        &json!({
            "type": "create_thread",
            "title": "Human worktree",
            "workspaceStrategy": {"type": "worktree", "branch": "probe-human-branch"}
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(human["type"], "thread", "{human}");
    assert!(branch_exists(&repo, "probe-human-branch"));

    let audit = audit_entries(&base.join("state"));
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.branch"
            && e["approval"] == approval_id
            && e["result"] == "ok"),
        "{audit:?}"
    );
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.branch"
            && e["approval"].is_null()
            && e["result"] == "denied"),
        "{audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_nested_repo_cannot_use_root_repo_approval() {
    let base = scratch_base("nested-repo");
    let repo = init_repo(&base);
    let nested = init_named_repo(&repo.join("nested"));
    let root_before = head(&repo);
    let nested_before = head(&nested);
    fs::write(repo.join("README.md"), "root change\n").unwrap();
    fs::write(nested.join("README.md"), "nested change\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();
    let nested_cwd = nested.display().to_string();
    let thread =
        dispatch(&shared, &json!({"type": "create_thread", "title": "Root thread"})).unwrap();
    let thread_id = thread["thread"]["id"].as_str().expect("thread id").to_string();

    let grant = grant_commit(&shared, &cwd, "dori-bot");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();

    let nested_reply = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "threadId": thread_id,
            "cwd": nested_cwd,
            "action": "commit",
            "commitMessage": "nested repo bypass",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(nested_reply["ok"], false, "{nested_reply}");
    assert_eq!(nested_reply["reason"], "approval_mismatch", "{nested_reply}");
    assert_eq!(head(&nested), nested_before, "nested repo must not change");
    assert_eq!(head(&repo), root_before, "root repo must not change");

    let audit = audit_entries(&base.join("state"));
    let nested_repo = git_permissions::canonical_repo(&nested);
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.commit"
            && e["repo"] == nested_repo.as_str()
            && e["result"] == "denied"
            && e["reason"] == "approval_mismatch"),
        "audit must record the actual nested repo: {audit:?}"
    );

    let root_reply = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "threadId": thread_id,
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "root repo approved",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(root_reply["ok"], true, "{root_reply}");
    assert_ne!(head(&repo), root_before);
    assert_eq!(head(&nested), nested_before);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_stage_unstage_init_denied_then_approved_once() {
    let base = scratch_base("stage-unstage-init");
    let repo = init_repo(&base);
    fs::write(repo.join("README.md"), "staged\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let stage_denied = dispatch_as(
        &shared,
        &json!({"type": "git_stage", "cwd": cwd, "paths": ["README.md"]}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(stage_denied["ok"], false, "{stage_denied}");
    assert_eq!(stage_denied["reason"], "approval_required", "{stage_denied}");
    assert!(cached_paths(&repo).is_empty());

    let stage_grant = grant_action(&shared, &cwd, "dori-bot", "stage");
    assert_eq!(stage_grant["ok"], true, "{stage_grant}");
    let stage_approval = stage_grant["approvalId"].as_str().expect("approval id");
    let staged = dispatch_as(
        &shared,
        &json!({
            "type": "git_stage",
            "cwd": cwd,
            "paths": ["README.md"],
            "approvalId": stage_approval
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(staged["ok"], true, "{staged}");
    assert!(cached_paths(&repo).contains("README.md"));

    let unstage_denied = dispatch_as(
        &shared,
        &json!({"type": "git_unstage", "cwd": cwd, "paths": ["README.md"]}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(unstage_denied["ok"], false, "{unstage_denied}");
    assert_eq!(unstage_denied["reason"], "approval_required", "{unstage_denied}");
    let unstage_grant = grant_action(&shared, &cwd, "dori-bot", "unstage");
    assert_eq!(unstage_grant["ok"], true, "{unstage_grant}");
    let unstage_approval = unstage_grant["approvalId"].as_str().expect("approval id");
    let unstaged = dispatch_as(
        &shared,
        &json!({
            "type": "git_unstage",
            "cwd": cwd,
            "paths": ["README.md"],
            "approvalId": unstage_approval
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(unstaged["ok"], true, "{unstaged}");
    assert!(cached_paths(&repo).is_empty());

    let init_dir = base.join("fresh-repo");
    fs::create_dir_all(&init_dir).unwrap();
    let created = dispatch(
        &shared,
        &json!({
            "type": "project_create",
            "title": "Fresh",
            "workspaceRoot": init_dir.display().to_string()
        }),
    )
    .unwrap();
    assert_eq!(created["ok"], true, "{created}");
    let init_cwd = init_dir.display().to_string();
    let init_denied =
        dispatch_as(&shared, &json!({"type": "git_init", "cwd": init_cwd}), &bot("dori-bot"))
            .unwrap();
    assert_eq!(init_denied["ok"], false, "{init_denied}");
    assert_eq!(init_denied["reason"], "approval_required", "{init_denied}");
    assert!(!init_dir.join(".git").exists());
    let init_grant = grant_action(&shared, &init_cwd, "dori-bot", "init");
    assert_eq!(init_grant["ok"], true, "{init_grant}");
    let init_approval = init_grant["approvalId"].as_str().expect("approval id");
    let initialized = dispatch_as(
        &shared,
        &json!({
            "type": "git_init",
            "cwd": init_cwd,
            "approvalId": init_approval
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(initialized["ok"], true, "{initialized}");
    assert!(init_dir.join(".git").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_auth_failures_are_rate_limited() {
    let base = scratch_base("auth-rate-limit");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "rate\n").unwrap();
    let mut opts = poc_options(&repo, &base);
    opts.human_token = Some("human-secret".into());
    let shared = Arc::new(Shared::new(opts));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Arc::clone(&shared);
    std::thread::spawn(move || serve(server, listener));

    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut hello = String::new();
    reader.read_line(&mut hello).unwrap();
    for attempt in 1..=10u64 {
        let reply = rpc(
            &mut stream,
            &mut reader,
            attempt,
            json!({"type": "authenticate", "token": format!("wrong-{attempt}")}),
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"], "invalid token", "{reply}");
    }
    let blocked =
        rpc(&mut stream, &mut reader, 11, json!({"type": "authenticate", "token": "human-secret"}));
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert!(blocked["error"].as_str().unwrap_or("").contains("too many"), "{blocked}");
    let mut owner = TcpStream::connect(addr).unwrap();
    owner.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut owner_reader = BufReader::new(owner.try_clone().unwrap());
    let mut owner_hello = String::new();
    owner_reader.read_line(&mut owner_hello).unwrap();
    let owner_auth = rpc(
        &mut owner,
        &mut owner_reader,
        13,
        json!({"type": "authenticate", "token": "human-secret"}),
    );
    assert_eq!(owner_auth["ok"], true, "bad peer must not lock out owner: {owner_auth}");
    assert_eq!(owner_auth["role"], "human", "{owner_auth}");
    let write = rpc(
        &mut stream,
        &mut reader,
        12,
        json!({
            "type": "git_run_action",
            "cwd": repo.display().to_string(),
            "actor": "local-owner",
            "action": "commit",
            "commitMessage": "rate limited spoof"
        }),
    );
    assert_eq!(write["ok"], false, "{write}");
    assert_eq!(write["reason"], "approval_required", "{write}");
    assert_eq!(head(&repo), before);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_grant_binds_same_repo_for_subdirectory_workspace() {
    let base = scratch_base("subdir-grant");
    let outer = init_repo(&base);
    let subdir = outer.join("sub");
    fs::create_dir_all(&subdir).unwrap();
    fs::write(subdir.join("data.txt"), "one\n").unwrap();
    git_support::run_git(&outer, &["add", "-A"], false).unwrap();
    git_support::run_git(&outer, &["commit", "-m", "sub initial", "--no-verify"], false).unwrap();
    let before = head(&outer);
    fs::write(subdir.join("data.txt"), "two\n").unwrap();
    let shared = Arc::new(Shared::new(poc_options(&subdir, &base)));
    let cwd = subdir.display().to_string();

    let grant = grant_commit(&shared, &cwd, "dori-bot");
    assert_eq!(grant["ok"], true, "{grant}");
    assert_eq!(grant["repo"], git_permissions::canonical_repo(&outer), "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id");
    let committed = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "cwd": cwd,
            "action": "commit",
            "commitMessage": "subdir workspace commit",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(committed["ok"], true, "{committed}");
    assert_ne!(head(&outer), before);
    let files = git_support::git_ok(&outer, &["show", "--name-only", "--format=", "HEAD"]).unwrap();
    assert!(files.contains("sub/data.txt"), "{files}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_grant_can_target_nested_repo_via_thread_and_cwd() {
    let base = scratch_base("nested-grant");
    let root = init_repo(&base);
    let nested = init_named_repo(&root.join("nested"));
    let root_before = head(&root);
    let nested_before = head(&nested);
    fs::write(nested.join("README.md"), "nested grant\n").unwrap();
    let shared = poc_host(&root, &base);
    let thread =
        dispatch(&shared, &json!({"type": "create_thread", "title": "Nested thread"})).unwrap();
    let thread_id = thread["thread"]["id"].as_str().expect("thread id").to_string();
    let nested_cwd = nested.display().to_string();

    let grant = dispatch_as(
        &shared,
        &json!({
            "type": "git_approval_grant",
            "threadId": thread_id,
            "cwd": nested_cwd,
            "grantee": "dori-bot",
            "action": "commit"
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(grant["ok"], true, "{grant}");
    assert_eq!(grant["repo"], git_permissions::canonical_repo(&nested), "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id");
    let committed = dispatch_as(
        &shared,
        &json!({
            "type": "git_run_action",
            "threadId": thread_id,
            "cwd": nested_cwd,
            "action": "commit",
            "commitMessage": "nested approved commit",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(committed["ok"], true, "{committed}");
    assert_ne!(head(&nested), nested_before);
    assert_eq!(head(&root), root_before);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_worktree_removal_requires_human_principal() {
    let base = scratch_base("worktree-delete");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);

    let created = dispatch_as(
        &shared,
        &json!({
            "type": "create_thread",
            "title": "Human worktree",
            "workspaceStrategy": {"type": "worktree", "branch": "probe-delete-branch"}
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(created["type"], "thread", "{created}");
    let thread_id = created["thread"]["id"].as_str().expect("thread id").to_string();
    let worktree_path =
        created["thread"]["worktreePath"].as_str().expect("worktree path").to_string();
    assert!(Path::new(&worktree_path).exists());
    assert!(branch_exists(&repo, "probe-delete-branch"));

    let bot_delete = dispatch_as(
        &shared,
        &json!({"type": "delete_thread", "threadId": thread_id}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_delete["ok"], false, "{bot_delete}");
    assert_eq!(bot_delete["reason"], "approval_required", "{bot_delete}");
    assert!(Path::new(&worktree_path).exists());
    assert!(branch_exists(&repo, "probe-delete-branch"));

    let anon_delete = dispatch_as(
        &shared,
        &json!({"type": "delete_thread", "threadId": thread_id}),
        &Principal::Anonymous,
    )
    .unwrap();
    assert_eq!(anon_delete["ok"], false, "{anon_delete}");
    assert_eq!(anon_delete["reason"], "approval_required", "{anon_delete}");

    let bot_project_delete = dispatch_as(
        &shared,
        &json!({"type": "project_delete", "projectId": "helmr-project", "force": true}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_project_delete["ok"], false, "{bot_project_delete}");
    assert_eq!(bot_project_delete["reason"], "approval_required", "{bot_project_delete}");
    assert!(Path::new(&worktree_path).exists());

    let human_delete = dispatch_as(
        &shared,
        &json!({"type": "delete_thread", "threadId": thread_id}),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(human_delete["type"], "thread_deleted", "{human_delete}");
    assert!(!Path::new(&worktree_path).exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_failed_git_actions_audit_error_not_ok() {
    let base = scratch_base("audit-errors");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let stage_failed = dispatch_as(
        &shared,
        &json!({"type": "git_stage", "cwd": cwd, "paths": ["../outside.txt"]}),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(stage_failed["type"], "workspace_error", "{stage_failed}");

    let blocker = repo.join("blocker.txt");
    fs::write(&blocker, "not a directory\n").unwrap();
    let thread =
        dispatch(&shared, &json!({"type": "create_thread", "title": "Init fail"})).unwrap();
    let thread_id = thread["thread"]["id"].as_str().expect("thread id").to_string();
    let init_failed = dispatch_as(
        &shared,
        &json!({
            "type": "git_init",
            "threadId": thread_id,
            "cwd": blocker.display().to_string()
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(init_failed["type"], "workspace_error", "{init_failed}");

    let read_failed = dispatch_as(
        &shared,
        &json!({
            "type": "git_file_contents",
            "cwd": cwd,
            "newPath": "missing-file.txt",
            "sourceKind": "unstaged"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(read_failed["type"], "workspace_error", "{read_failed}");

    let audit = audit_entries(&base.join("state"));
    assert!(
        audit.iter().any(|e| e["actor"] == "local-owner"
            && e["action"] == "repo.stage"
            && e["result"] == "error"),
        "stage failure must be audited as error: {audit:?}"
    );
    assert!(
        audit.iter().any(|e| e["actor"] == "local-owner"
            && e["action"] == "repo.init"
            && e["result"] == "error"),
        "init failure must be audited as error: {audit:?}"
    );
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.read"
            && e["result"] == "error"),
        "file read failure must be audited as error: {audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_worktree_cleanup_is_audited_for_denial_and_human_cleanup() {
    let base = scratch_base("worktree-audit");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let created = dispatch_as(
        &shared,
        &json!({
            "type": "create_thread",
            "title": "Audit worktree",
            "workspaceStrategy": {"type": "worktree", "branch": "probe-audit-branch"}
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(created["type"], "thread", "{created}");
    let thread_id = created["thread"]["id"].as_str().expect("thread id").to_string();
    let worktree_path =
        created["thread"]["worktreePath"].as_str().expect("worktree path").to_string();

    let bot_delete = dispatch_as(
        &shared,
        &json!({"type": "delete_thread", "threadId": thread_id}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_delete["reason"], "approval_required", "{bot_delete}");
    let bot_project_delete = dispatch_as(
        &shared,
        &json!({"type": "project_delete", "projectId": "helmr-project", "force": true}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_project_delete["reason"], "approval_required", "{bot_project_delete}");
    let human_delete = dispatch_as(
        &shared,
        &json!({"type": "delete_thread", "threadId": thread_id}),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(human_delete["type"], "thread_deleted", "{human_delete}");
    assert!(!Path::new(&worktree_path).exists());

    let audit = audit_entries(&base.join("state"));
    let cleanup_entries: Vec<&Value> =
        audit.iter().filter(|e| e["action"] == "repo.worktree.remove").collect();
    assert!(
        cleanup_entries.iter().any(|e| e["actor"] == "dori-bot"
            && e["result"] == "denied"
            && e["reason"] == "approval_required"),
        "missing denial audit: {audit:?}"
    );
    assert!(
        cleanup_entries
            .iter()
            .filter(|e| e["actor"] == "dori-bot"
                && e["result"] == "denied"
                && e["reason"] == "approval_required")
            .count()
            >= 2,
        "both delete_thread and project_delete denials must be audited: {audit:?}"
    );
    assert!(
        cleanup_entries
            .iter()
            .any(|e| e["actor"] == "local-owner" && e["result"] == "ok" && e["reason"] == "clean"),
        "human cleanup must be audited: {audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_workspace_write_file_requires_human_or_approval() {
    let base = scratch_base("file-write-gate");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let bot_denied = dispatch_as(
        &shared,
        &json!({
            "type": "workspace_write_file",
            "cwd": cwd,
            "relativePath": "README.md",
            "contents": "bot wrote this\n"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_denied["ok"], false, "{bot_denied}");
    assert_eq!(bot_denied["reason"], "approval_required", "{bot_denied}");
    assert_eq!(fs::read_to_string(repo.join("README.md")).unwrap(), "hello\n");

    let anon_denied = dispatch_as(
        &shared,
        &json!({
            "type": "workspace_write_file",
            "cwd": cwd,
            "relativePath": "README.md",
            "contents": "anon wrote this\n"
        }),
        &Principal::Anonymous,
    )
    .unwrap();
    assert_eq!(anon_denied["ok"], false, "{anon_denied}");
    assert_eq!(anon_denied["reason"], "approval_required", "{anon_denied}");
    assert_eq!(fs::read_to_string(repo.join("README.md")).unwrap(), "hello\n");

    let human_ok = dispatch_as(
        &shared,
        &json!({
            "type": "workspace_write_file",
            "cwd": cwd,
            "relativePath": "README.md",
            "contents": "human wrote this\n"
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(human_ok["ok"], true, "{human_ok}");
    assert_eq!(fs::read_to_string(repo.join("README.md")).unwrap(), "human wrote this\n");

    let grant = grant_action(&shared, &cwd, "dori-bot", "file_write");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id");
    let bot_approved = dispatch_as(
        &shared,
        &json!({
            "type": "workspace_write_file",
            "cwd": cwd,
            "relativePath": "README.md",
            "contents": "approved bot wrote this\n",
            "approvalId": approval_id
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_approved["ok"], true, "{bot_approved}");
    assert_eq!(fs::read_to_string(repo.join("README.md")).unwrap(), "approved bot wrote this\n");
    let audit = audit_entries(&base.join("state"));
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "file.write"
            && e["approval"] == approval_id
            && e["result"] == "ok"),
        "{audit:?}"
    );
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "file.write"
            && e["result"] == "denied"),
        "{audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_read_audit_matches_repository_actually_read() {
    let base = scratch_base("read-audit-repo");
    let root = init_repo(&base);
    let nested = init_named_repo(&root.join("nested"));
    fs::write(nested.join("only-nested.txt"), "nested content\n").unwrap();
    let shared = poc_host(&root, &base);
    let thread =
        dispatch(&shared, &json!({"type": "create_thread", "title": "Read thread"})).unwrap();
    let thread_id = thread["thread"]["id"].as_str().expect("thread id").to_string();
    let nested_cwd = nested.display().to_string();

    let status = dispatch_as(
        &shared,
        &json!({
            "type": "git_status",
            "threadId": thread_id,
            "cwd": nested_cwd
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(status["type"], "vcs_status", "{status}");
    let root_path = status["local"]["workingTree"]["rootPath"].as_str().unwrap_or("");
    assert!(root_path.to_ascii_lowercase().ends_with("nested"), "{status}");

    let file = dispatch_as(
        &shared,
        &json!({
            "type": "git_file_contents",
            "threadId": thread_id,
            "cwd": nested_cwd,
            "newPath": "only-nested.txt",
            "sourceKind": "unstaged"
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(file["newContents"], "nested content\n", "{file}");

    let audit = audit_entries(&base.join("state"));
    let nested_repo = git_permissions::canonical_repo(&nested);
    assert!(
        audit.iter().any(|e| e["actor"] == "dori-bot"
            && e["action"] == "repo.read"
            && e["repo"] == nested_repo.as_str()
            && e["result"] == "ok"),
        "read audit must match actually read nested repo: {audit:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_shutdown_requires_human_principal() {
    let base = scratch_base("shutdown-gate");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    for (principal, label) in [(Principal::Anonymous, "anonymous"), (bot("dori-bot"), "bot")] {
        let reply =
            dispatch_as(&shared, &json!({"id": 1, "type": "shutdown"}), &principal).unwrap();
        assert_eq!(reply["type"], "error", "{label}: {reply}");
        assert!(
            reply["message"].as_str().unwrap_or("").contains("shutdown requires"),
            "{label}: {reply}"
        );
        let ping = dispatch_as(&shared, &json!({"id": 2, "type": "ping"}), &principal).unwrap();
        assert_eq!(ping["type"], "pong", "{label}: host must stay alive: {ping}");
    }
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn poc_canonical_repo_is_lossless_on_unix() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let base = scratch_base("unix-canonical");
    let backslash = base.join("a\\b");
    let slash = base.join("a").join("b");
    fs::create_dir_all(&backslash).unwrap();
    fs::create_dir_all(&slash).unwrap();
    assert_ne!(
        git_permissions::canonical_repo(&backslash),
        git_permissions::canonical_repo(&slash),
        "backslash and path separator must not collide on Unix"
    );
    let raw = base.join(OsString::from_vec(vec![b'n', b'o', b'n', b'-', 0xff]));
    fs::create_dir_all(&raw).unwrap();
    let key = git_permissions::canonical_repo(&raw);
    assert!(key.starts_with("unix:"), "{key}");
    assert_ne!(key, git_permissions::canonical_repo(&base.join("non-\u{fffd}")));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_option_like_git_refs_are_rejected_and_cannot_write_files() {
    let base = scratch_base("option-refs");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();
    let reader = bot("dori-bot");

    for (index, (kind, extra)) in [
        ("git_diff_preview", json!({"sourceKind": "commit"})),
        ("git_diff_preview", json!({"sourceKind": "branch-range"})),
        ("git_branch_commits", json!({})),
        ("git_file_contents", json!({"sourceKind": "commit", "newPath": "README.md"})),
        ("git_file_contents", json!({"sourceKind": "other", "newPath": "README.md"})),
    ]
    .into_iter()
    .enumerate()
    {
        let out = base.join(format!("injected-{index}.txt"));
        let payload = format!("--output={}", out.display());
        let mut request = extra;
        request["type"] = json!(kind);
        request["cwd"] = json!(cwd);
        if (kind == "git_diff_preview" && request["sourceKind"] == "branch-range")
            || kind == "git_branch_commits"
        {
            request["baseRef"] = json!(payload);
        } else if request["sourceKind"] == "other" {
            request["headRef"] = json!(payload);
        } else {
            request["commitSha"] = json!(payload);
        }
        let reply = dispatch_as(&shared, &request, &reader).unwrap();
        assert_eq!(reply["type"], "workspace_error", "{kind} {index}: {reply}");
        assert!(!out.exists(), "option-like ref must not create {}", out.display());
    }

    let valid = dispatch_as(
        &shared,
        &json!({
            "type": "git_diff_preview",
            "cwd": cwd,
            "sourceKind": "commit",
            "commitSha": "HEAD"
        }),
        &reader,
    )
    .unwrap();
    assert_ne!(valid["type"], "workspace_error", "valid HEAD ref must still work: {valid}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_git_init_binds_directory_being_initialized() {
    let base = scratch_base("init-binding");
    let repo = init_repo(&base);
    let sub = repo.join("sub");
    let sub2 = repo.join("sub2");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&sub2).unwrap();
    let shared = poc_host(&repo, &base);
    let thread =
        dispatch(&shared, &json!({"type": "create_thread", "title": "Init thread"})).unwrap();
    let thread_id = thread["thread"]["id"].as_str().expect("thread id").to_string();

    let sub_grant = dispatch_as(
        &shared,
        &json!({
            "type": "git_approval_grant",
            "threadId": thread_id,
            "cwd": sub.display().to_string(),
            "grantee": "dori-bot",
            "action": "init"
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(sub_grant["ok"], true, "{sub_grant}");
    assert_eq!(sub_grant["repo"], git_permissions::canonical_repo(&sub), "{sub_grant}");
    assert_ne!(sub_grant["repo"], git_permissions::canonical_repo(&repo));
    let sub_approval = sub_grant["approvalId"].as_str().expect("approval id");
    let initialized = dispatch_as(
        &shared,
        &json!({
            "type": "git_init",
            "threadId": thread_id,
            "cwd": sub.display().to_string(),
            "approvalId": sub_approval
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(initialized["ok"], true, "{initialized}");
    assert!(sub.join(".git").exists());

    let root_grant = dispatch_as(
        &shared,
        &json!({
            "type": "git_approval_grant",
            "grantee": "dori-bot",
            "cwd": repo.display().to_string(),
            "action": "init"
        }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(root_grant["ok"], true, "{root_grant}");
    let root_approval = root_grant["approvalId"].as_str().expect("approval id");
    let wrong_target = dispatch_as(
        &shared,
        &json!({
            "type": "git_init",
            "threadId": thread_id,
            "cwd": sub2.display().to_string(),
            "approvalId": root_approval
        }),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(wrong_target["ok"], false, "{wrong_target}");
    assert_eq!(wrong_target["reason"], "approval_mismatch", "{wrong_target}");
    assert!(!sub2.join(".git").exists());
    let _ = fs::remove_dir_all(&base);
}
