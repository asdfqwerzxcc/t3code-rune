use super::*;

use std::fs;
use std::path::{Path, PathBuf};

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

fn init_repo(base: &Path) -> PathBuf {
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git_support::run_git(&repo, &["init", "-b", "main"], false).unwrap();
    git_support::run_git(&repo, &["config", "user.email", "poc@example.invalid"], false).unwrap();
    git_support::run_git(&repo, &["config", "user.name", "POC"], false).unwrap();
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git_support::run_git(&repo, &["add", "-A"], false).unwrap();
    git_support::run_git(&repo, &["commit", "-m", "initial", "--no-verify"], false).unwrap();
    repo
}

fn poc_host(repo: &Path, base: &Path) -> Arc<Shared> {
    let opts = Options {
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
    };
    Arc::new(Shared::new(opts))
}

fn head(repo: &Path) -> String {
    git_support::git_ok(repo, &["rev-parse", "HEAD"]).unwrap()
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
#[test]
fn poc_case_a_read_only_git_allowed_under_read_scope() {
    let base = scratch_base("case-a");
    let repo = init_repo(&base);
    let before = head(&repo);
    fs::write(repo.join("README.md"), "changed\n").unwrap();
    let shared = poc_host(&repo, &base);
    let cwd = repo.display().to_string();

    let status =
        dispatch(&shared, &json!({"id": 1, "type": "git_status", "cwd": cwd, "actor": "dori-bot"}))
            .unwrap();
    assert_eq!(status["type"], "vcs_status", "{status}");

    let diff = dispatch(
        &shared,
        &json!({"id": 2, "type": "git_diff_preview", "cwd": cwd, "actor": "dori-bot"}),
    )
    .unwrap();
    assert!(!is_denied(&diff), "{diff}");

    let log = dispatch(
        &shared,
        &json!({"id": 3, "type": "git_branch_commits", "cwd": cwd, "actor": "dori-bot"}),
    )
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

    let reply = dispatch(
        &shared,
        &json!({
            "id": 10,
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "dori-bot",
            "action": "commit",
            "commitMessage": "should not happen"
        }),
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
    let self_grant = dispatch(
        &shared,
        &json!({
            "id": 20,
            "type": "git_approval_grant",
            "actor": "dori-bot",
            "grantee": "dori-bot",
            "cwd": cwd,
            "action": "commit"
        }),
    )
    .expect("git_approval_grant must be supported");
    assert_eq!(self_grant["ok"], false, "{self_grant}");
    assert_eq!(self_grant["reason"], "approval_requires_human", "{self_grant}");
    let grant = dispatch(
        &shared,
        &json!({
            "id": 21,
            "type": "git_approval_grant",
            "actor": "local-owner",
            "grantee": "dori-bot",
            "cwd": cwd,
            "action": "commit"
        }),
    )
    .expect("git_approval_grant must be supported");
    assert_eq!(grant["ok"], true, "{grant}");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();
    let wrong_action = dispatch(
        &shared,
        &json!({
            "id": 22,
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "dori-bot",
            "action": "push",
            "approvalId": approval_id
        }),
    )
    .unwrap();
    assert_eq!(wrong_action["ok"], false, "{wrong_action}");
    assert_eq!(wrong_action["reason"], "approval_mismatch", "{wrong_action}");
    let first = dispatch(
        &shared,
        &json!({
            "id": 23,
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "dori-bot",
            "action": "commit",
            "commitMessage": "poc: approved commit",
            "approvalId": approval_id
        }),
    )
    .unwrap();
    assert_eq!(first["ok"], true, "{first}");
    let after_first = head(&repo);
    assert_ne!(after_first, before, "approved commit must create a commit");
    fs::write(repo.join("README.md"), "third\n").unwrap();
    let second = dispatch(
        &shared,
        &json!({
            "id": 24,
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "dori-bot",
            "action": "commit",
            "commitMessage": "poc: replay must fail",
            "approvalId": approval_id
        }),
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

    let _ = dispatch(
        &shared,
        &json!({"id": 30, "type": "git_status", "cwd": cwd, "actor": "dori-bot"}),
    )
    .unwrap();
    let denied = dispatch(
        &shared,
        &json!({
            "id": 31,
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "dori-bot",
            "action": "commit",
            "commitMessage": "unapproved"
        }),
    )
    .unwrap();
    assert_eq!(denied["ok"], false, "{denied}");

    let grant = dispatch(
        &shared,
        &json!({
            "id": 32,
            "type": "git_approval_grant",
            "actor": "local-owner",
            "grantee": "dori-bot",
            "cwd": cwd,
            "action": "commit"
        }),
    )
    .expect("git_approval_grant must be supported");
    let approval_id = grant["approvalId"].as_str().expect("approval id").to_string();
    let approved = dispatch(
        &shared,
        &json!({
            "id": 33,
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "dori-bot",
            "action": "commit",
            "commitMessage": "approved",
            "approvalId": approval_id
        }),
    )
    .unwrap();
    assert_eq!(approved["ok"], true, "{approved}");

    let audit = audit_entries(&base.join("state"));
    assert!(audit.len() >= 4, "expected complete audit trail: {audit:?}");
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

    let read = dispatch(
        &shared,
        &json!({"id": 40, "type": "git_status", "cwd": cwd, "actor": "fresh-bot"}),
    )
    .unwrap();
    assert_eq!(read["type"], "vcs_status", "{read}");

    let write = dispatch(
        &shared,
        &json!({
            "id": 41,
            "type": "git_run_action",
            "cwd": cwd,
            "actor": "fresh-bot",
            "action": "commit",
            "commitMessage": "unapproved"
        }),
    )
    .unwrap();
    assert_eq!(write["ok"], false, "{write}");
    assert_eq!(write["reason"], "approval_required", "{write}");
    let _ = fs::remove_dir_all(&base);
}
