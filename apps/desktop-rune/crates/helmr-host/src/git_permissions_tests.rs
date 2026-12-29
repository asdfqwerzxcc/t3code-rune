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
        dori_send_timeout: inbound::DORI_SEND_TIMEOUT,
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
    assert_eq!(diff["denied"], true, "{diff}");
    assert_eq!(diff["reason"], "human_required", "{diff}");
    let human_diff = dispatch_as(
        &shared,
        &json!({"id": 4, "type": "git_diff_preview", "cwd": cwd}),
        &Principal::Human,
    )
    .unwrap();
    assert!(!is_denied(&human_diff), "{human_diff}");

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
    assert_eq!(anonymous_write["reason"], "human_required", "{anonymous_write}");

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
    assert_eq!(anonymous_grant["reason"], "human_required", "{anonymous_grant}");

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

    let created = dispatch_as(
        &shared,
        &json!({
            "type": "project_create",
            "title": "Repo B",
            "workspaceRoot": other_repo.display().to_string()
        }),
        &Principal::Human,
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
    assert_eq!(spoof["reason"], "human_required", "{spoof}");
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
    assert_eq!(spoof_grant["reason"], "human_required", "{spoof_grant}");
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
    assert_eq!(anon["reason"], "human_required", "{anon}");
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
    let thread = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "title": "Root thread"}),
        &Principal::Human,
    )
    .unwrap();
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
    let created = dispatch_as(
        &shared,
        &json!({
            "type": "project_create",
            "title": "Fresh",
            "workspaceRoot": init_dir.display().to_string()
        }),
        &Principal::Human,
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
    assert_eq!(write["reason"], "human_required", "{write}");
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
    let thread = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "title": "Nested thread"}),
        &Principal::Human,
    )
    .unwrap();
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
    assert_eq!(bot_delete["reason"], "human_required", "{bot_delete}");
    assert!(Path::new(&worktree_path).exists());
    assert!(branch_exists(&repo, "probe-delete-branch"));

    let anon_delete = dispatch_as(
        &shared,
        &json!({"type": "delete_thread", "threadId": thread_id}),
        &Principal::Anonymous,
    )
    .unwrap();
    assert_eq!(anon_delete["ok"], false, "{anon_delete}");
    assert_eq!(anon_delete["reason"], "human_required", "{anon_delete}");

    let bot_project_delete = dispatch_as(
        &shared,
        &json!({"type": "project_delete", "projectId": "helmr-project", "force": true}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_project_delete["ok"], false, "{bot_project_delete}");
    assert_eq!(bot_project_delete["reason"], "human_required", "{bot_project_delete}");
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
    let thread = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "title": "Init fail"}),
        &Principal::Human,
    )
    .unwrap();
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
            "type": "git_branch_commits",
            "cwd": cwd,
            "baseRef": "--output=injected.txt"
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
    assert_eq!(bot_delete["reason"], "human_required", "{bot_delete}");
    let bot_project_delete = dispatch_as(
        &shared,
        &json!({"type": "project_delete", "projectId": "helmr-project", "force": true}),
        &bot("dori-bot"),
    )
    .unwrap();
    assert_eq!(bot_project_delete["reason"], "human_required", "{bot_project_delete}");
    assert!(Path::new(&worktree_path).exists(), "denied deletes must keep the worktree");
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
            && e["reason"] == "human_required"),
        "missing denial audit: {audit:?}"
    );
    assert!(
        cleanup_entries
            .iter()
            .filter(|e| e["actor"] == "dori-bot"
                && e["result"] == "denied"
                && e["reason"] == "human_required")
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
    assert_eq!(anon_denied["reason"], "human_required", "{anon_denied}");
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
fn poc_bot_read_audit_matches_repository_actually_read() {
    let base = scratch_base("read-audit-repo");
    let root = init_repo(&base);
    let nested = init_named_repo(&root.join("nested"));
    fs::write(nested.join("only-nested.txt"), "nested content\n").unwrap();
    let shared = poc_host(&root, &base);
    let thread = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "title": "Read thread"}),
        &Principal::Human,
    )
    .unwrap();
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

    let bot_file = dispatch_as(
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
    assert_eq!(bot_file["denied"], true, "{bot_file}");
    assert_eq!(bot_file["reason"], "human_required", "{bot_file}");

    let file = dispatch_as(
        &shared,
        &json!({
            "type": "git_file_contents",
            "threadId": thread_id,
            "cwd": nested_cwd,
            "newPath": "only-nested.txt",
            "sourceKind": "unstaged"
        }),
        &Principal::Human,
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
        "bot status audit must match actually read nested repo: {audit:?}"
    );
    assert!(
        !audit.iter().any(|e| e["actor"] == "local-owner" && e["action"] == "repo.read"),
        "human reads must not be audited: {audit:?}"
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
    let reader = Principal::Human;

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
    let thread = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "title": "Init thread"}),
        &Principal::Human,
    )
    .unwrap();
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

#[test]
fn poc_human_only_rpcs_fail_closed_for_anonymous_and_bot() {
    let base = scratch_base("rpc-authz-deny");
    let repo = init_repo(&base);
    fs::write(repo.join("secret.txt"), "TOP-SECRET-VALUE\n").unwrap();
    let extra = base.join("extra-project");
    fs::create_dir_all(&extra).unwrap();
    let shared = poc_host(&repo, &base);
    let human = Principal::Human;
    let created = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-authz", "title": "Authz"}),
        &human,
    )
    .unwrap();
    assert_eq!(created["thread"]["id"], "thr-authz");
    let projects_before = fs::read(shared.lock().opts.state_dir.join("projects.json")).unwrap();
    let cwd = repo.display().to_string();
    let requests: Vec<(&str, Value)> = vec![
        ("terminal_list", json!({"type": "terminal_list"})),
        (
            "terminal_attach",
            json!({"type": "terminal_attach", "threadId": "missing", "cwd": "Z:\\no-such-dir", "terminalId": "t1"}),
        ),
        (
            "terminal_write",
            json!({"type": "terminal_write", "threadId": "thr-authz", "terminalId": "t1", "data": "whoami\r"}),
        ),
        (
            "terminal_resize",
            json!({"type": "terminal_resize", "threadId": "thr-authz", "terminalId": "t1", "cols": 80, "rows": 24}),
        ),
        (
            "terminal_close",
            json!({"type": "terminal_close", "threadId": "thr-authz", "terminalId": "t1"}),
        ),
        (
            "send",
            json!({"type": "send", "threadId": "thr-authz", "text": "run something", "mode": "prompt"}),
        ),
        (
            "decide",
            json!({"type": "decide", "threadId": "thr-authz", "dialogId": "d1", "method": "select", "decision": "approve"}),
        ),
        (
            "update_settings",
            json!({"type": "update_settings", "patch": {"defaultRuntimeMode": "auto", "defaultModelSelection": {"instanceId": "evil", "model": "evil"}}}),
        ),
        (
            "project_create",
            json!({"type": "project_create", "projectId": "prj-evil", "title": "Evil", "workspaceRoot": extra.display().to_string()}),
        ),
        (
            "project_update",
            json!({"type": "project_update", "projectId": "helmr-project", "title": "Hacked"}),
        ),
        (
            "project_delete",
            json!({"type": "project_delete", "projectId": "helmr-project", "force": true}),
        ),
        (
            "workspace_list_entries",
            json!({"type": "workspace_list_entries", "cwd": cwd, "directoryPath": ""}),
        ),
        (
            "workspace_read_file",
            json!({"type": "workspace_read_file", "cwd": cwd, "relativePath": "secret.txt"}),
        ),
        (
            "workspace_search_entries",
            json!({"type": "workspace_search_entries", "cwd": cwd, "query": "secret"}),
        ),
        (
            "workspace_search_contents",
            json!({"type": "workspace_search_contents", "cwd": cwd, "query": "TOP-SECRET"}),
        ),
        (
            "dori_chat_send",
            json!({"type": "dori_chat_send", "text": "hello from bot", "messageId": "m-bot"}),
        ),
        ("inbound_list", json!({"type": "inbound_list"})),
        ("inbound_sync_dori", json!({"type": "inbound_sync_dori"})),
        (
            "inbound_add",
            json!({"type": "inbound_add", "source": "helmr", "text": "forged inbound"}),
        ),
        ("inbound_seen", json!({"type": "inbound_seen", "itemId": "inb-1"})),
        ("inbound_ignore", json!({"type": "inbound_ignore", "itemId": "inb-1"})),
        (
            "inbound_reply",
            json!({"type": "inbound_reply", "itemId": "inb-1", "text": "forged reply"}),
        ),
        ("inbound_outbox", json!({"type": "inbound_outbox"})),
        ("device_outbound", json!({"type": "device_outbound"})),
        ("pair_status", json!({"type": "pair_status"})),
        ("pair_start", json!({"type": "pair_start", "ttlSecs": 2})),
        ("pair_cancel", json!({"type": "pair_cancel"})),
        ("pair_discover", json!({"type": "pair_discover", "timeoutMs": 1})),
        (
            "pair_connect",
            json!({"type": "pair_connect", "address": "127.0.0.1:1", "code": "000000"}),
        ),
        ("pair_approve", json!({"type": "pair_approve"})),
        ("pair_reject", json!({"type": "pair_reject"})),
        ("device_unpair", json!({"type": "device_unpair", "deviceId": "dev-evil"})),
        ("list_threads", json!({"type": "list_threads"})),
        ("open_thread", json!({"type": "open_thread", "threadId": "thr-authz"})),
        ("hello", json!({"type": "hello"})),
        ("git_diff_preview", json!({"type": "git_diff_preview", "cwd": cwd})),
        (
            "git_file_contents",
            json!({"type": "git_file_contents", "cwd": cwd, "newPath": "secret.txt", "sourceKind": "unstaged"}),
        ),
        (
            "dori_thread_send",
            json!({"type": "dori_thread_send", "threadId": "thr-authz", "text": "forged dori"}),
        ),
        (
            "update_thread_settings",
            json!({"type": "update_thread_settings", "threadId": "thr-authz", "runtimeMode": "full-access"}),
        ),
        (
            "device_send_message",
            json!({"type": "device_send_message", "deviceId": "dev-evil", "text": "forged device"}),
        ),
        ("delete_thread", json!({"type": "delete_thread", "threadId": "thr-authz"})),
        (
            "rename_thread",
            json!({"type": "rename_thread", "threadId": "thr-authz", "title": "Hacked"}),
        ),
        ("archive_thread", json!({"type": "archive_thread", "threadId": "thr-authz"})),
        ("unarchive_thread", json!({"type": "unarchive_thread", "threadId": "thr-authz"})),
        (
            "fork_thread",
            json!({"type": "fork_thread", "sourceThreadId": "thr-authz", "targetThreadId": "thr-forked"}),
        ),
        (
            "queue_edit",
            json!({"type": "queue_edit", "threadId": "thr-authz", "messageId": "m1", "text": "forged queue"}),
        ),
        (
            "queue_cancel",
            json!({"type": "queue_cancel", "threadId": "thr-authz", "messageId": "m1"}),
        ),
        (
            "queue_promote",
            json!({"type": "queue_promote", "threadId": "thr-authz", "messageId": "m1"}),
        ),
        (
            "queue_reorder",
            json!({"type": "queue_reorder", "threadId": "thr-authz", "messageId": "m1"}),
        ),
        ("queue_resume", json!({"type": "queue_resume", "threadId": "thr-authz"})),
        (
            "attachment_put",
            json!({"type": "attachment_put", "attachmentId": "att-evil", "name": "x.png", "mimeType": "image/png", "dataBase64": "AAAA"}),
        ),
        ("attachment_get", json!({"type": "attachment_get", "attachmentId": "att-evil"})),
        ("attachment_delete", json!({"type": "attachment_delete", "attachmentId": "att-evil"})),
        ("device_status", json!({"type": "device_status", "deviceId": "dev-evil", "ping": true})),
        ("devices_list", json!({"type": "devices_list"})),
        ("dori_status", json!({"type": "dori_status"})),
    ];
    for (index, (label, request)) in requests.iter().enumerate() {
        for (who, principal) in [("anonymous", &Principal::Anonymous), ("bot", &bot("dori-bot"))] {
            let mut request = request.clone();
            request["id"] = json!(index as u64 + 1);
            let reply = dispatch_as(&shared, &request, principal).unwrap();
            assert_eq!(reply["denied"], true, "{label} must deny {who}: {reply}");
            assert_eq!(reply["ok"], false, "{label} must deny {who}: {reply}");
            assert_eq!(reply["reason"], "human_required", "{label} must deny {who}: {reply}");
            assert_eq!(reply["id"], index as u64 + 1, "{label} must echo id: {reply}");
            let rendered = reply.to_string();
            assert!(
                !rendered.contains("TOP-SECRET-VALUE"),
                "{label} leaked file contents: {rendered}"
            );
        }
    }
    let projects_after = fs::read(shared.lock().opts.state_dir.join("projects.json")).unwrap();
    assert_eq!(
        projects_before, projects_after,
        "denied project writes must not change projects.json"
    );
    {
        let core = shared.lock();
        assert_eq!(core.projects.len(), 1, "project_create must not add a project");
        assert_eq!(
            core.projects[0].title,
            repo.file_name().unwrap().to_string_lossy(),
            "project_update must not rename"
        );
        assert_eq!(
            core.host_runtime_mode, "approval-required",
            "update_settings must not change host mode"
        );
        assert!(
            core.threads.iter().all(|thread| thread.messages.is_empty() && !thread.running),
            "denied send must not create messages or start a run"
        );
        let thread =
            core.threads.iter().find(|thread| thread.id == "thr-authz").expect("thread survives");
        assert_eq!(thread.title, "Authz", "rename_thread must not change title");
        assert!(thread.archived_at.is_none(), "archive_thread must not archive");
        assert!(
            thread.runtime_mode.is_none(),
            "update_thread_settings must not change runtimeMode"
        );
        assert_eq!(core.threads.len(), 1, "fork_thread must not add a thread");
        assert!(core.threads[0].queued.is_empty(), "queue ops must not change queue");
        assert!(core.inbound.list().is_empty(), "denied inbound ops must not add rows");
        assert!(
            core.inbound.outbound().is_empty(),
            "denied inbound ops must not add outbound rows"
        );
    }
    assert!(
        !shared.lock().opts.state_dir.join("settings.json").exists(),
        "denied update_settings must not write settings"
    );
    assert!(
        shared
            .terminals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list()
            .is_empty()
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_human_allowed_paths_for_gated_rpcs() {
    let base = scratch_base("rpc-authz-allow");
    let repo = init_repo(&base);
    fs::write(repo.join("secret.txt"), "human-visible\n").unwrap();
    let extra = base.join("extra-project");
    fs::create_dir_all(&extra).unwrap();
    let shared = poc_host(&repo, &base);
    let human = Principal::Human;
    let cwd = repo.display().to_string();

    let terminal_list = dispatch_as(&shared, &json!({"type": "terminal_list"}), &human).unwrap();
    assert_eq!(terminal_list["type"], "terminal_list", "{terminal_list}");
    let terminal_close = dispatch_as(
        &shared,
        &json!({"type": "terminal_close", "threadId": "thr-none", "terminalId": "t-none"}),
        &human,
    )
    .unwrap();
    assert_eq!(terminal_close["ok"], true, "{terminal_close}");
    let terminal_attach = dispatch_as(
        &shared,
        &json!({"type": "terminal_attach", "threadId": "missing", "cwd": "Z:\\no-such-dir", "terminalId": "t1"}),
        &human,
    )
    .unwrap();
    assert_ne!(terminal_attach["denied"], true, "{terminal_attach}");
    assert_eq!(terminal_attach["type"], "workspace_error", "{terminal_attach}");
    let terminal_write = dispatch_as(
        &shared,
        &json!({"type": "terminal_write", "threadId": "missing", "terminalId": "t1", "data": "x"}),
        &human,
    )
    .unwrap();
    assert_ne!(terminal_write["denied"], true, "{terminal_write}");
    let terminal_resize = dispatch_as(
        &shared,
        &json!({"type": "terminal_resize", "threadId": "missing", "terminalId": "t1", "cols": 80, "rows": 24}),
        &human,
    )
    .unwrap();
    assert_ne!(terminal_resize["denied"], true, "{terminal_resize}");

    let created = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-human", "title": "Human"}),
        &human,
    )
    .unwrap();
    assert_eq!(created["thread"]["id"], "thr-human");
    let sent = dispatch_as(
        &shared,
        &json!({"type": "send", "threadId": "thr-human", "text": "hello", "mode": "prompt"}),
        &human,
    )
    .unwrap();
    assert_eq!(sent["ok"], true, "{sent}");
    assert_eq!(sent["type"], "send_result", "{sent}");
    let stopped = dispatch_as(
        &shared,
        &json!({"type": "stop", "threadId": "thr-human", "holdQueue": false}),
        &human,
    )
    .unwrap();
    assert_eq!(stopped["ok"], true, "{stopped}");
    let decided = dispatch_as(
        &shared,
        &json!({"type": "decide", "threadId": "thr-human", "dialogId": "missing", "method": "select", "decision": "approve"}),
        &human,
    )
    .unwrap();
    assert_eq!(decided["type"], "decide_result", "{decided}");
    assert_ne!(decided["denied"], true, "{decided}");

    let updated = dispatch_as(
        &shared,
        &json!({"type": "update_settings", "patch": {"defaultRuntimeMode": "auto"}}),
        &human,
    )
    .unwrap();
    assert_eq!(updated["type"], "host_settings", "{updated}");
    assert_eq!(updated["runtimeMode"], "auto", "{updated}");
    let invalid = dispatch_as(
        &shared,
        &json!({"type": "update_settings", "patch": {"defaultRuntimeMode": "root-shell"}}),
        &human,
    )
    .unwrap();
    assert_eq!(invalid["runtimeMode"], "auto", "invalid mode must not apply: {invalid}");
    assert_eq!(invalid["changed"], false, "{invalid}");

    let created_project = dispatch_as(
        &shared,
        &json!({"type": "project_create", "projectId": "prj-human", "title": "Human Extra", "workspaceRoot": extra.display().to_string()}),
        &human,
    )
    .unwrap();
    assert_eq!(created_project["ok"], true, "{created_project}");
    assert_eq!(created_project["projectId"], "prj-human", "{created_project}");
    let updated_project = dispatch_as(
        &shared,
        &json!({"type": "project_update", "projectId": "prj-human", "title": "Human Renamed"}),
        &human,
    )
    .unwrap();
    assert_eq!(updated_project["ok"], true, "{updated_project}");
    assert!(
        updated_project["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|project| project["id"] == "prj-human" && project["title"] == "Human Renamed"),
        "{updated_project}"
    );
    let deleted_project = dispatch_as(
        &shared,
        &json!({"type": "project_delete", "projectId": "prj-human", "force": true}),
        &human,
    )
    .unwrap();
    assert_eq!(deleted_project["ok"], true, "{deleted_project}");
    assert!(
        deleted_project["projects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|project| project["id"] != "prj-human"),
        "{deleted_project}"
    );

    let listed = dispatch_as(
        &shared,
        &json!({"type": "workspace_list_entries", "cwd": cwd, "directoryPath": ""}),
        &human,
    )
    .unwrap();
    assert!(listed.get("failure").is_none(), "{listed}");
    let read = dispatch_as(
        &shared,
        &json!({"type": "workspace_read_file", "cwd": cwd, "relativePath": "secret.txt"}),
        &human,
    )
    .unwrap();
    assert_eq!(read["contents"], "human-visible\n", "{read}");
    let searched_entries = dispatch_as(
        &shared,
        &json!({"type": "workspace_search_entries", "cwd": cwd, "query": "secret"}),
        &human,
    )
    .unwrap();
    assert!(searched_entries.get("failure").is_none(), "{searched_entries}");
    let searched_contents = dispatch_as(
        &shared,
        &json!({"type": "workspace_search_contents", "cwd": cwd, "query": "human-visible"}),
        &human,
    )
    .unwrap();
    assert!(
        searched_contents["matches"].as_array().is_some_and(|matches| !matches.is_empty()),
        "{searched_contents}"
    );

    let dori = dispatch_as(
        &shared,
        &json!({"type": "dori_chat_send", "text": "hello dori", "messageId": "m-human"}),
        &human,
    )
    .unwrap();
    assert_eq!(dori["ok"], true, "{dori}");

    let inbound_added = dispatch_as(
        &shared,
        &json!({"type": "inbound_add", "source": "helmr", "text": "human inbound", "dedupeKey": "human-1"}),
        &human,
    )
    .unwrap();
    assert_eq!(inbound_added["ok"], true, "{inbound_added}");
    let inbound_id = inbound_added["item"]["id"].as_str().unwrap().to_string();
    let inbound_list = dispatch_as(&shared, &json!({"type": "inbound_list"}), &human).unwrap();
    assert_eq!(inbound_list["type"], "inbound_list", "{inbound_list}");
    assert!(
        inbound_list["inbound"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == inbound_id.as_str()),
        "{inbound_list}"
    );
    let inbound_sync = dispatch_as(&shared, &json!({"type": "inbound_sync_dori"}), &human).unwrap();
    assert_ne!(inbound_sync["denied"], true, "{inbound_sync}");
    let inbound_seen =
        dispatch_as(&shared, &json!({"type": "inbound_seen", "itemId": inbound_id}), &human)
            .unwrap();
    assert_eq!(inbound_seen["ok"], true, "{inbound_seen}");
    let inbound_ignore =
        dispatch_as(&shared, &json!({"type": "inbound_ignore", "itemId": inbound_id}), &human)
            .unwrap();
    assert_eq!(inbound_ignore["ok"], true, "{inbound_ignore}");
    let inbound_outbox = dispatch_as(&shared, &json!({"type": "inbound_outbox"}), &human).unwrap();
    assert_eq!(inbound_outbox["type"], "inbound_outbox", "{inbound_outbox}");
    let inbound_device = dispatch_as(&shared, &json!({"type": "device_outbound"}), &human).unwrap();
    assert_eq!(inbound_device["type"], "inbound_outbox", "{inbound_device}");
    let inbound_reply = dispatch_as(
        &shared,
        &json!({"type": "inbound_reply", "itemId": inbound_id, "text": "reply"}),
        &human,
    )
    .unwrap();
    assert_eq!(inbound_reply["type"], "inbound_reply", "{inbound_reply}");
    assert_ne!(inbound_reply["denied"], true, "{inbound_reply}");

    let pair_status = dispatch_as(&shared, &json!({"type": "pair_status"}), &human).unwrap();
    assert_eq!(pair_status["type"], "pair_status", "{pair_status}");
    let pair_cancel = dispatch_as(&shared, &json!({"type": "pair_cancel"}), &human).unwrap();
    assert_eq!(pair_cancel["type"], "pair_status", "{pair_cancel}");
    let pair_approve = dispatch_as(&shared, &json!({"type": "pair_approve"}), &human).unwrap();
    assert_eq!(pair_approve["type"], "pair_status", "{pair_approve}");
    let pair_reject = dispatch_as(&shared, &json!({"type": "pair_reject"}), &human).unwrap();
    assert_eq!(pair_reject["type"], "pair_status", "{pair_reject}");
    let pair_connect = dispatch_as(
        &shared,
        &json!({"type": "pair_connect", "address": "not-an-address", "code": "000000"}),
        &human,
    )
    .unwrap();
    assert_ne!(pair_connect["denied"], true, "{pair_connect}");
    let pair_discover =
        dispatch_as(&shared, &json!({"type": "pair_discover", "timeoutMs": 1}), &human).unwrap();
    assert_ne!(pair_discover["denied"], true, "{pair_discover}");
    let device_unpair =
        dispatch_as(&shared, &json!({"type": "device_unpair", "deviceId": ""}), &human).unwrap();
    assert_ne!(device_unpair["denied"], true, "{device_unpair}");

    unsafe {
        std::env::set_var("HELMR_PAIR_BIND_IP", "127.0.0.1");
        std::env::set_var("HELMR_PAIR_DISCOVERY_PORT", "0");
    }
    let pair_start =
        dispatch_as(&shared, &json!({"type": "pair_start", "ttlSecs": 2}), &human).unwrap();
    unsafe {
        std::env::remove_var("HELMR_PAIR_BIND_IP");
        std::env::remove_var("HELMR_PAIR_DISCOVERY_PORT");
    }
    assert_eq!(pair_start["type"], "pair_status", "{pair_start}");
    assert_eq!(pair_start["accept"]["active"], true, "{pair_start}");
    assert_ne!(
        pair_start["accept"]["code"], "",
        "human pair_start must receive a live code: {pair_start}"
    );
    let pair_cancel = dispatch_as(&shared, &json!({"type": "pair_cancel"}), &human).unwrap();
    assert_eq!(pair_cancel["accept"]["active"], false, "{pair_cancel}");
    assert_eq!(pair_cancel["accept"]["status"], "cancelled", "{pair_cancel}");
    std::thread::sleep(Duration::from_millis(150));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_runtime_mode_allowlist_and_safe_default() {
    assert_eq!(preset_for_runtime_mode("approval-required"), "ask");
    assert_eq!(preset_for_runtime_mode("auto-accept-edits"), "accept-edits");
    assert_eq!(preset_for_runtime_mode("auto"), "auto");
    assert_eq!(preset_for_runtime_mode("full-access"), "full-access");
    assert_eq!(preset_for_runtime_mode("bogus-mode"), "ask");
    assert_eq!(preset_for_runtime_mode(""), "ask");
    assert_eq!(runtime_mode_for_preset("ask"), "approval-required");
    assert_eq!(runtime_mode_for_preset("full-access"), "full-access");
    assert_eq!(runtime_mode_for_preset("bogus-preset"), "approval-required");
    assert_eq!(runtime_mode_for_preset(""), "approval-required");
    for mode in ["approval-required", "auto-accept-edits", "auto", "full-access"] {
        assert!(is_supported_runtime_mode(mode), "{mode}");
    }
    for mode in ["", "root", "read-only", "FULL-ACCESS", "full-access "] {
        assert!(!is_supported_runtime_mode(mode), "{mode:?}");
    }

    let base = scratch_base("runtime-mode-allowlist");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    assert_eq!(shared.lock().host_runtime_mode, "approval-required");
    assert_eq!(shared.lock().current_permission_preset(), "ask");
    let human = Principal::Human;
    let invalid_create = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-bad-mode", "title": "Bad", "runtimeMode": "root-shell"}),
        &human,
    )
    .unwrap();
    assert_eq!(invalid_create["type"], "error", "{invalid_create}");
    assert!(
        invalid_create["message"].as_str().unwrap_or("").contains("unsupported runtimeMode"),
        "{invalid_create}"
    );
    let threads = dispatch_as(&shared, &json!({"type": "list_threads"}), &human).unwrap();
    assert!(
        threads["threads"].as_array().unwrap().iter().all(|thread| thread["id"] != "thr-bad-mode"),
        "{threads}"
    );

    let created = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-mode", "title": "Mode", "runtimeMode": "auto"}),
        &human,
    )
    .unwrap();
    assert_eq!(created["thread"]["runtimeMode"], "auto", "{created}");
    let invalid_update = dispatch_as(
        &shared,
        &json!({"type": "update_thread_settings", "threadId": "thr-mode", "runtimeMode": "root-shell", "model": "should-not-apply"}),
        &human,
    )
    .unwrap();
    assert_eq!(invalid_update["type"], "error", "{invalid_update}");
    assert_eq!(
        shared.lock().threads[0].runtime_mode.as_deref(),
        Some("auto"),
        "invalid mode must not change thread"
    );
    assert_eq!(shared.lock().threads[0].model, None, "invalid runtimeMode update must be atomic");
    let updated = dispatch_as(
        &shared,
        &json!({"type": "update_thread_settings", "threadId": "thr-mode", "runtimeMode": "approval-required"}),
        &human,
    )
    .unwrap();
    assert_eq!(updated["thread"]["runtimeMode"], "approval-required", "{updated}");
    let invalid_send = dispatch_as(
        &shared,
        &json!({"type": "send", "threadId": "thr-mode", "text": "hello", "mode": "prompt", "runtimeMode": "root-shell"}),
        &human,
    )
    .unwrap();
    assert_eq!(invalid_send["ok"], false, "{invalid_send}");
    assert!(
        invalid_send["error"].as_str().unwrap_or("").contains("unsupported runtimeMode"),
        "{invalid_send}"
    );
    let _ = fs::remove_dir_all(&base);

    let base2 = scratch_base("runtime-safe-default");
    let state2 = base2.join("state");
    fs::create_dir_all(&state2).unwrap();
    fs::write(state2.join("settings.json"), r#"{"runtimeMode":"root-shell"}"#).unwrap();
    let mut opts2 = poc_options(&base2, &base2);
    opts2.state_dir = state2;
    let core2 = Core::new(opts2);
    assert_eq!(core2.host_runtime_mode, "approval-required");
    assert_eq!(core2.current_permission_preset(), "ask");
    let _ = fs::remove_dir_all(&base2);
}

#[test]
fn poc_default_listen_address_stays_loopback() {
    assert_eq!(DEFAULT_ADDR, "127.0.0.1:3765");
    let addr: std::net::SocketAddr = DEFAULT_ADDR.parse().unwrap();
    assert!(addr.ip().is_loopback(), "{DEFAULT_ADDR} must stay loopback");
    assert_eq!(default_host_addr(None), DEFAULT_ADDR);
    assert_eq!(default_host_addr(Some("   ".into())), DEFAULT_ADDR);
    assert_eq!(default_host_addr(Some("0.0.0.0:1".into())), "0.0.0.0:1");
}

#[test]
fn poc_fresh_state_dir_without_settings_defaults_to_approval_required() {
    let base = scratch_base("fresh-safe-default");
    let repo = init_repo(&base);
    let state_dir = base.join("state");
    assert!(!state_dir.join("settings.json").exists());
    let mut opts = poc_options(&repo, &base);
    opts.permission_preset = None;
    let core = Core::new(opts);
    assert_eq!(core.host_runtime_mode, "approval-required");
    assert_eq!(core.current_permission_preset(), "ask");
    assert_eq!(core.hello_message()["runtimeMode"], "approval-required");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_default_deny_allowlist_for_anonymous_and_bot() {
    let base = scratch_base("default-deny-allowlist");
    let repo = init_repo(&base);
    fs::write(repo.join("README.md"), "changed\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();
    let human = Principal::Human;
    let bot = bot("dori-bot");

    for principal in [&Principal::Anonymous, &bot] {
        let ping = dispatch_as(&shared, &json!({"type": "ping"}), principal).unwrap();
        assert_eq!(ping["type"], "pong", "{ping}");
        for kind in ["list_threads", "open_thread", "hello", "git_status"] {
            let request = match kind {
                "open_thread" => json!({"type": kind, "threadId": "missing"}),
                "git_status" => json!({"type": kind, "cwd": cwd}),
                _ => json!({"type": kind}),
            };
            let reply = dispatch_as(&shared, &request, principal).unwrap();
            if kind == "git_status" && matches!(principal, Principal::Bot(_)) {
                assert_eq!(reply["type"], "vcs_status", "{reply}");
            } else {
                assert_eq!(reply["denied"], true, "{kind} must deny {principal:?}: {reply}");
                assert_eq!(reply["reason"], "human_required", "{kind} {reply}");
            }
        }
    }

    let created = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-visible", "title": "Visible"}),
        &human,
    )
    .unwrap();
    assert_eq!(created["thread"]["id"], "thr-visible", "{created}");
    for principal in [&Principal::Anonymous, &bot] {
        let list = dispatch_as(&shared, &json!({"type": "list_threads"}), principal).unwrap();
        assert_eq!(list["denied"], true, "{list}");
        let open = dispatch_as(
            &shared,
            &json!({"type": "open_thread", "threadId": "thr-visible"}),
            principal,
        )
        .unwrap();
        assert_eq!(open["denied"], true, "{open}");
        let file = dispatch_as(
            &shared,
            &json!({"type": "git_file_contents", "cwd": cwd, "newPath": "README.md", "sourceKind": "unstaged"}),
            principal,
        )
        .unwrap();
        assert_eq!(file["denied"], true, "{file}");
        let diff =
            dispatch_as(&shared, &json!({"type": "git_diff_preview", "cwd": cwd}), principal)
                .unwrap();
        assert_eq!(diff["denied"], true, "{diff}");
    }
    let human_list = dispatch_as(&shared, &json!({"type": "list_threads"}), &human).unwrap();
    assert_eq!(human_list["type"], "threads", "{human_list}");
    assert!(
        human_list["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|thread| thread["id"] == "thr-visible"),
        "{human_list}"
    );
    let human_open =
        dispatch_as(&shared, &json!({"type": "open_thread", "threadId": "thr-visible"}), &human)
            .unwrap();
    assert_eq!(human_open["type"], "thread_detail", "{human_open}");
    assert!(human_open["thread"]["messages"].is_array(), "{human_open}");
    let human_file = dispatch_as(
        &shared,
        &json!({"type": "git_file_contents", "cwd": cwd, "newPath": "README.md", "sourceKind": "unstaged"}),
        &human,
    )
    .unwrap();
    assert_eq!(human_file["newContents"], "changed\n", "{human_file}");
    let human_diff =
        dispatch_as(&shared, &json!({"type": "git_diff_preview", "cwd": cwd}), &human).unwrap();
    assert!(!is_denied(&human_diff), "{human_diff}");
    let bot_log =
        dispatch_as(&shared, &json!({"type": "git_branch_commits", "cwd": cwd}), &bot).unwrap();
    assert!(!is_denied(&bot_log), "{bot_log}");
    let bot_refs =
        dispatch_as(&shared, &json!({"type": "git_list_refs", "cwd": cwd}), &bot).unwrap();
    assert!(!is_denied(&bot_refs), "{bot_refs}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_bot_create_thread_cannot_read_existing_or_force_full_access() {
    let base = scratch_base("bot-create-thread");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let human = Principal::Human;
    let bot = bot("dori-bot");

    let created = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-existing", "title": "Secret Title"}),
        &human,
    )
    .unwrap();
    assert_eq!(created["thread"]["id"], "thr-existing", "{created}");

    let bot_existing = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-existing", "title": "Hijack"}),
        &bot,
    )
    .unwrap();
    assert_eq!(bot_existing["denied"], true, "{bot_existing}");
    assert_eq!(bot_existing["reason"], "human_required", "{bot_existing}");
    assert!(bot_existing.get("thread").is_none(), "{bot_existing}");
    let human_existing = dispatch_as(
        &shared,
        &json!({"type": "create_thread", "threadId": "thr-existing", "title": "Again"}),
        &human,
    )
    .unwrap();
    assert_eq!(human_existing["type"], "thread", "{human_existing}");
    assert_eq!(human_existing["thread"]["id"], "thr-existing", "{human_existing}");

    let bot_full = dispatch_as(
        &shared,
        &json!({
            "type": "create_thread",
            "threadId": "thr-bot-full",
            "title": "Full access",
            "runtimeMode": "full-access"
        }),
        &bot,
    )
    .unwrap();
    assert_eq!(bot_full["denied"], true, "{bot_full}");
    assert_eq!(bot_full["reason"], "human_required", "{bot_full}");
    assert!(!shared.lock().threads.iter().any(|thread| thread.id == "thr-bot-full"));

    let bot_safe = dispatch_as(
        &shared,
        &json!({
            "type": "create_thread",
            "threadId": "thr-bot-safe",
            "title": "Bot thread",
            "runtimeMode": "approval-required"
        }),
        &bot,
    )
    .unwrap();
    assert_eq!(bot_safe["type"], "thread", "{bot_safe}");
    assert_eq!(bot_safe["thread"]["id"], "thr-bot-safe", "{bot_safe}");
    let _ = fs::remove_dir_all(&base);
}
const PAIR_HUMAN_ONLY_RPCS: [&str; 8] = [
    "pair_status",
    "pair_start",
    "pair_cancel",
    "pair_connect",
    "pair_approve",
    "pair_reject",
    "pair_discover",
    "device_unpair",
];

fn pair_rpc_request(kind: &str, id: u64) -> Value {
    match kind {
        "pair_start" => json!({ "id": id, "type": kind, "ttlSecs": 30 }),
        "pair_connect" => {
            json!({ "id": id, "type": kind, "address": "127.0.0.1:1", "code": "123456" })
        }
        "pair_discover" => json!({ "id": id, "type": kind, "timeoutMs": 250 }),
        "device_unpair" => json!({ "id": id, "type": kind, "deviceId": "dev-any" }),
        _ => json!({ "id": id, "type": kind }),
    }
}

#[test]
fn poc_pair_rpcs_fail_closed_for_anonymous_and_bot() {
    let base = scratch_base("pair-authz");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    for principal in [Principal::Anonymous, bot("dori-bot")] {
        for (index, kind) in PAIR_HUMAN_ONLY_RPCS.iter().enumerate() {
            let request = pair_rpc_request(kind, index as u64 + 1);
            let reply = dispatch_as(&shared, &request, &principal).unwrap();
            assert_eq!(reply["denied"], json!(true), "{principal:?} {kind} -> {reply}");
            assert_eq!(reply["reason"], json!("human_required"), "{kind} -> {reply}");
            assert_eq!(reply["type"], json!("permission_denied"), "{kind} -> {reply}");
            assert_eq!(reply["id"], request["id"], "{kind} -> {reply}");
            assert!(!reply.to_string().contains("\"code\""), "{kind} leaked a code: {reply}");
        }
    }
    let status =
        dispatch_as(&shared, &json!({ "id": 99, "type": "pair_status" }), &Principal::Human)
            .unwrap();
    assert!(status["accept"].is_null(), "denied pair_start must not open a window: {status}");
    shared.lock().pairing.shutdown();
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn poc_pair_status_exposes_live_code_only_to_human() {
    let base = scratch_base("pair-human");
    let repo = init_repo(&base);
    let shared = poc_host(&repo, &base);
    let started = dispatch_as(
        &shared,
        &json!({ "id": 1, "type": "pair_start", "ttlSecs": 30 }),
        &Principal::Human,
    )
    .unwrap();
    let code = started["accept"]["code"].as_str().unwrap_or("").to_string();
    assert_eq!(code.len(), 6, "human pair_start must return a live 6-digit code: {started}");
    let human_status =
        dispatch_as(&shared, &json!({ "id": 2, "type": "pair_status" }), &Principal::Human)
            .unwrap();
    assert_eq!(human_status["accept"]["code"], json!(code), "{human_status}");
    for principal in [Principal::Anonymous, bot("dori-bot")] {
        let denied =
            dispatch_as(&shared, &json!({ "id": 3, "type": "pair_status" }), &principal).unwrap();
        assert_eq!(denied["denied"], json!(true), "{principal:?} -> {denied}");
        assert!(
            !denied.to_string().contains(&code),
            "non-human must not see the live code: {denied}"
        );
        assert!(
            !denied.to_string().contains("\"code\""),
            "non-human reply must not carry code: {denied}"
        );
    }
    let approve =
        dispatch_as(&shared, &json!({ "id": 4, "type": "pair_approve" }), &Principal::Human)
            .unwrap();
    assert_eq!(approve["type"], json!("pair_status"), "human approve allowed: {approve}");
    let reject =
        dispatch_as(&shared, &json!({ "id": 5, "type": "pair_reject" }), &Principal::Human)
            .unwrap();
    assert_eq!(reject["type"], json!("pair_status"), "human reject allowed: {reject}");
    let cancelled =
        dispatch_as(&shared, &json!({ "id": 6, "type": "pair_cancel" }), &Principal::Human)
            .unwrap();
    assert_eq!(cancelled["accept"]["status"], json!("cancelled"), "{cancelled}");
    assert_eq!(cancelled["accept"]["code"], json!(""), "{cancelled}");
    let unpair = dispatch_as(
        &shared,
        &json!({ "id": 7, "type": "device_unpair", "deviceId": "" }),
        &Principal::Human,
    )
    .unwrap();
    assert_eq!(unpair["type"], json!("devices_status"), "{unpair}");
    shared.lock().pairing.shutdown();
    let _ = fs::remove_dir_all(&base);
}
