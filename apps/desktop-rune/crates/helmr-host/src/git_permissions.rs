use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub const HUMAN_ACTOR: &str = "local-owner";
pub const ANONYMOUS_ACTOR: &str = "anonymous";
const APPROVALS_FILE: &str = "git-approvals.json";
const AUDIT_FILE: &str = "git-audit.jsonl";
const LOCK_FILE: &str = "git-approvals.lock";
const LOCK_WAIT: Duration = Duration::from_secs(5);
const APPROVAL_TTL_MS: u64 = 10 * 60 * 1000;
const MAX_FIELD_CHARS: usize = 120;

static PROCESS_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Principal {
    Human,
    Bot(String),
    Anonymous,
}

impl Principal {
    pub fn actor(&self) -> &str {
        match self {
            Principal::Human => HUMAN_ACTOR,
            Principal::Bot(actor) => actor,
            Principal::Anonymous => ANONYMOUS_ACTOR,
        }
    }

    pub fn is_human(&self) -> bool {
        matches!(self, Principal::Human)
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn clean_field(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_FIELD_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn canonical_repo(root: &Path) -> String {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    #[cfg(windows)]
    {
        canonical.to_string_lossy().replace('\\', "/")
    }
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::os::unix::ffi::OsStrExt;
        let bytes = canonical.as_os_str().as_bytes();
        let mut out = String::with_capacity(5 + bytes.len() * 2);
        out.push_str("unix:");
        for byte in bytes {
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }
}

pub fn scope_for_action(action: &str, feature_branch: bool) -> &'static str {
    match action {
        "branch" => "repo.branch",
        "commit" if feature_branch => "repo.branch+commit",
        "commit" => "repo.commit",
        "commit_push" if feature_branch => "repo.branch+commit+push",
        "commit_push" => "repo.commit+push",
        "push" => "repo.push",
        "stage" => "repo.stage",
        "unstage" => "repo.unstage",
        "init" => "repo.init",
        "file_write" => "file.write",
        _ => "repo.write",
    }
}

pub fn scope_for_request(kind: &str, request: &Value) -> Option<&'static str> {
    match kind {
        "git_status" | "git_diff_preview" | "git_file_contents" | "git_list_refs"
        | "git_branch_commits" => Some("repo.read"),
        "git_stage" => Some("repo.stage"),
        "git_unstage" => Some("repo.unstage"),
        "git_init" => Some("repo.init"),
        "workspace_write_file" => Some("file.write"),
        "git_run_action" => {
            let action = request.get("action").and_then(Value::as_str).unwrap_or("");
            let feature_branch =
                request.get("featureBranch").and_then(Value::as_bool).unwrap_or(false);
            Some(scope_for_action(action, feature_branch))
        }
        _ => None,
    }
}

pub fn is_read_scope(scope: &str) -> bool {
    scope == "repo.read"
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct ApprovalState {
    approvals: Vec<Approval>,
    next_id: u64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Approval {
    id: String,
    actor: String,
    repo: String,
    scope: String,
    granted_by: String,
    created_at: u64,
    expires_at: u64,
    consumed_at: Option<u64>,
}

struct FileLock {
    _file: File,
}

struct StateLock {
    _process: MutexGuard<'static, ()>,
    _file: FileLock,
}

fn acquire_file_lock(state_dir: &Path) -> Result<FileLock, String> {
    crate::secure_fs::secure_dir(state_dir)
        .map_err(|error| format!("cannot create state dir {}: {error}", state_dir.display()))?;
    let path = state_dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("cannot open state lock {}: {error}", path.display()))?;
    let _ = crate::secure_fs::secure_file(&path);
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(format!("timed out waiting for state lock {}", path.display()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("cannot lock state {}: {error}", path.display()));
            }
        }
    }
}

fn lock_state(state_dir: &Path) -> Result<StateLock, String> {
    let process = PROCESS_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let file = acquire_file_lock(state_dir)?;
    Ok(StateLock { _process: process, _file: file })
}

fn load_state(state_dir: &Path) -> Result<ApprovalState, String> {
    let path = state_dir.join(APPROVALS_FILE);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<ApprovalState>(&bytes)
            .map_err(|error| format!("approval state {} is invalid: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ApprovalState::default()),
        Err(error) => Err(format!("cannot read approval state {}: {error}", path.display())),
    }
}

fn save_state(state_dir: &Path, state: &ApprovalState) -> Result<(), String> {
    crate::secure_fs::secure_dir(state_dir)
        .map_err(|error| format!("cannot create state dir {}: {error}", state_dir.display()))?;
    let path = state_dir.join(APPROVALS_FILE);
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|error| format!("cannot encode approval state: {error}"))?;
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = state_dir.join(format!("{APPROVALS_FILE}.{}.{unique}.tmp", std::process::id()));
    {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(|error| {
            format!("cannot create approval temp file {}: {error}", tmp.display())
        })?;
        #[cfg(windows)]
        let _ = crate::secure_fs::secure_file(&tmp);
        if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("cannot write approval state {}: {error}", tmp.display()));
        }
    }
    if let Err(error) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot persist approval state {}: {error}", path.display()));
    }
    Ok(())
}

fn append_audit_locked(
    state_dir: &Path,
    actor: &str,
    action: &str,
    repo: &str,
    approval: Option<&str>,
    result: &str,
    reason: Option<&str>,
) -> Result<(), String> {
    crate::secure_fs::secure_dir(state_dir)
        .map_err(|error| format!("cannot create state dir {}: {error}", state_dir.display()))?;
    let mut entry = json!({
        "at": now_ms(),
        "actor": actor,
        "action": action,
        "repo": repo,
        "approval": approval,
        "result": result,
    });
    if let Some(reason) = reason {
        entry["reason"] = json!(reason);
    }
    let mut line = serde_json::to_string(&entry)
        .map_err(|error| format!("cannot encode audit entry: {error}"))?;
    line.push('\n');
    let path = state_dir.join(AUDIT_FILE);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("cannot open audit log {}: {error}", path.display()))?;
    let _ = crate::secure_fs::secure_file(&path);
    file.write_all(line.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("cannot write audit log {}: {error}", path.display()))
}

fn should_audit(principal: &Principal, scope: &str) -> bool {
    !principal.is_human() || !is_read_scope(scope)
}

fn deny(message: String, reason: &str) -> Value {
    json!({
        "ok": false,
        "type": "git_permission_denied",
        "denied": true,
        "phase": "permission",
        "reason": reason,
        "message": message,
    })
}

fn state_denial(error: String) -> Value {
    deny(format!("Git permission check failed: {error}"), "state_unavailable")
}

fn audit_denial(error: String) -> Value {
    deny(format!("Git permission check failed: {error}"), "audit_unavailable")
}

pub fn record_audit(
    state_dir: &Path,
    actor: &str,
    action: &str,
    repo: &str,
    approval: Option<&str>,
    result: &str,
    reason: Option<&str>,
) -> Result<(), String> {
    let _lock = lock_state(state_dir)?;
    append_audit_locked(state_dir, actor, action, repo, approval, result, reason)
}

pub fn finish(
    state_dir: &Path,
    principal: &Principal,
    repo: &str,
    scope: &str,
    approval: Option<&str>,
    result: &str,
) -> Result<(), String> {
    if !should_audit(principal, scope) {
        return Ok(());
    }
    let _lock = lock_state(state_dir)?;
    append_audit_locked(state_dir, principal.actor(), scope, repo, approval, result, None)
}

pub fn authorize(
    state_dir: &Path,
    principal: &Principal,
    repo: &str,
    scope: &str,
    approval_id: Option<&str>,
) -> Result<Option<String>, Value> {
    let actor = principal.actor();
    if is_read_scope(scope) {
        if should_audit(principal, scope) {
            let _lock = lock_state(state_dir).map_err(state_denial)?;
            append_audit_locked(state_dir, actor, scope, repo, None, "allowed", None)
                .map_err(audit_denial)?;
        }
        return Ok(None);
    }
    if principal.is_human() {
        let _lock = lock_state(state_dir).map_err(state_denial)?;
        append_audit_locked(state_dir, actor, scope, repo, Some("human-direct"), "allowed", None)
            .map_err(audit_denial)?;
        return Ok(Some("human-direct".to_string()));
    }
    let _lock = lock_state(state_dir).map_err(state_denial)?;
    let Some(approval_id) = approval_id.map(str::trim).filter(|id| !id.is_empty()) else {
        append_audit_locked(
            state_dir,
            actor,
            scope,
            repo,
            None,
            "denied",
            Some("approval_required"),
        )
        .map_err(audit_denial)?;
        return Err(deny(
            format!(
                "Write action '{scope}' requires explicit one-time human approval; no approval was provided."
            ),
            "approval_required",
        ));
    };
    let mut state = match load_state(state_dir) {
        Ok(state) => state,
        Err(error) => {
            let _ = append_audit_locked(
                state_dir,
                actor,
                scope,
                repo,
                Some(approval_id),
                "denied",
                Some("state_unavailable"),
            );
            return Err(state_denial(error));
        }
    };
    let now = now_ms();
    let Some(record) = state.approvals.iter_mut().find(|item| item.id == approval_id) else {
        append_audit_locked(
            state_dir,
            actor,
            scope,
            repo,
            Some(approval_id),
            "denied",
            Some("approval_unknown"),
        )
        .map_err(audit_denial)?;
        return Err(deny(
            format!("Write action '{scope}' was denied: approval '{approval_id}' does not exist."),
            "approval_unknown",
        ));
    };
    let reason = if record.consumed_at.is_some() {
        Some("approval_consumed")
    } else if record.expires_at <= now {
        Some("approval_expired")
    } else if record.actor != actor || record.repo != repo || record.scope != scope {
        Some("approval_mismatch")
    } else {
        None
    };
    if let Some(reason) = reason {
        let message = match reason {
            "approval_consumed" => format!(
                "Write action '{scope}' was denied: approval '{approval_id}' was already used once."
            ),
            "approval_expired" => {
                format!("Write action '{scope}' was denied: approval '{approval_id}' has expired.")
            }
            _ => format!(
                "Write action '{scope}' was denied: approval '{approval_id}' is for a different actor, repository or action."
            ),
        };
        append_audit_locked(
            state_dir,
            actor,
            scope,
            repo,
            Some(approval_id),
            "denied",
            Some(reason),
        )
        .map_err(audit_denial)?;
        return Err(deny(message, reason));
    }
    record.consumed_at = Some(now);
    if let Err(error) = save_state(state_dir, &state) {
        let _ = append_audit_locked(
            state_dir,
            actor,
            scope,
            repo,
            Some(approval_id),
            "denied",
            Some("state_unavailable"),
        );
        return Err(state_denial(error));
    }
    append_audit_locked(state_dir, actor, scope, repo, Some(approval_id), "allowed", None)
        .map_err(audit_denial)?;
    Ok(Some(approval_id.to_string()))
}

fn rollback_grant(
    state_dir: &Path,
    state: &mut ApprovalState,
    id: &str,
    audit_error: &str,
) -> Value {
    state.approvals.retain(|item| item.id != id);
    match save_state(state_dir, state) {
        Ok(()) => json!({
            "ok": false,
            "type": "git_approval_grant",
            "denied": true,
            "reason": "audit_unavailable",
            "message": format!("Approval was not granted: {audit_error}"),
        }),
        Err(rollback_error) => json!({
            "ok": false,
            "type": "git_approval_grant",
            "denied": true,
            "reason": "rollback_failed",
            "message": format!(
                "Approval was not granted, audit failed ({audit_error}), and rollback of approval '{id}' failed ({rollback_error}); do not use that approval."
            ),
        }),
    }
}

pub fn grant(state_dir: &Path, principal: &Principal, request: &Value, repo: &str) -> Value {
    let approver = principal.actor();
    if !principal.is_human() {
        let _ = lock_state(state_dir).and_then(|_lock| {
            append_audit_locked(
                state_dir,
                approver,
                "approval.grant",
                repo,
                None,
                "denied",
                Some("approval_requires_human"),
            )
        });
        return json!({
            "ok": false,
            "type": "git_approval_grant",
            "denied": true,
            "reason": "approval_requires_human",
            "message": "Only the local human owner can grant a git action approval; a bot cannot self-approve.",
        });
    }
    let grantee =
        request.get("grantee").and_then(Value::as_str).map(clean_field).unwrap_or_default();
    let action = request.get("action").and_then(Value::as_str).unwrap_or("");
    let feature_branch = request.get("featureBranch").and_then(Value::as_bool).unwrap_or(false);
    let scope = scope_for_action(action, feature_branch);
    let _lock = match lock_state(state_dir) {
        Ok(lock) => lock,
        Err(error) => {
            return json!({
                "ok": false,
                "type": "git_approval_grant",
                "denied": true,
                "reason": "state_unavailable",
                "message": format!("Approval was not granted: {error}"),
            });
        }
    };
    if grantee.is_empty() || grantee == HUMAN_ACTOR || grantee == ANONYMOUS_ACTOR {
        if let Err(error) = append_audit_locked(
            state_dir,
            approver,
            "approval.grant",
            repo,
            None,
            "denied",
            Some("invalid_grantee"),
        ) {
            return json!({
                "ok": false,
                "type": "git_approval_grant",
                "denied": true,
                "reason": "audit_unavailable",
                "message": format!("Approval was not granted: {error}"),
            });
        }
        return json!({
            "ok": false,
            "type": "git_approval_grant",
            "reason": "invalid_grantee",
            "message": "grantee must name a non-human bot actor.",
        });
    }
    if scope == "repo.write" {
        if let Err(error) = append_audit_locked(
            state_dir,
            approver,
            "approval.grant",
            repo,
            None,
            "denied",
            Some("unsupported_action"),
        ) {
            return json!({
                "ok": false,
                "type": "git_approval_grant",
                "denied": true,
                "reason": "audit_unavailable",
                "message": format!("Approval was not granted: {error}"),
            });
        }
        return json!({
            "ok": false,
            "type": "git_approval_grant",
            "reason": "unsupported_action",
            "message": format!("Unsupported git action '{action}' for a one-time approval."),
        });
    }
    let mut state = match load_state(state_dir) {
        Ok(state) => state,
        Err(error) => {
            return json!({
                "ok": false,
                "type": "git_approval_grant",
                "denied": true,
                "reason": "state_unavailable",
                "message": format!("Approval was not granted: {error}"),
            });
        }
    };
    state.next_id = state.next_id.saturating_add(1).max(1);
    let id = format!("git-appr-{}", state.next_id);
    let now = now_ms();
    let expires_at = now.saturating_add(APPROVAL_TTL_MS);
    state.approvals.push(Approval {
        id: id.clone(),
        actor: grantee.clone(),
        repo: repo.to_string(),
        scope: scope.to_string(),
        granted_by: approver.to_string(),
        created_at: now,
        expires_at,
        consumed_at: None,
    });
    if let Err(error) = save_state(state_dir, &state) {
        return json!({
            "ok": false,
            "type": "git_approval_grant",
            "denied": true,
            "reason": "state_unavailable",
            "message": format!("Approval was not granted: {error}"),
        });
    }
    if let Err(error) =
        append_audit_locked(state_dir, approver, scope, repo, Some(&id), "granted", None)
    {
        return rollback_grant(state_dir, &mut state, &id, &error);
    }
    json!({
        "ok": true,
        "type": "git_approval_grant",
        "approvalId": id,
        "actor": grantee,
        "action": scope,
        "repo": repo,
        "expiresAt": expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let path = home
            .join(".cache")
            .join("dori-scratch")
            .join("helmr-dori-bot-permissions")
            .join(format!("rollback-{name}-{}-{}", std::process::id(), now_ms()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn approval(id: &str) -> Approval {
        Approval {
            id: id.to_string(),
            actor: "dori-bot".to_string(),
            repo: "repo".to_string(),
            scope: "repo.commit".to_string(),
            granted_by: HUMAN_ACTOR.to_string(),
            created_at: now_ms(),
            expires_at: now_ms() + APPROVAL_TTL_MS,
            consumed_at: None,
        }
    }

    #[test]
    fn rollback_grant_success_removes_persisted_approval() {
        let base = scratch("ok");
        let mut state = ApprovalState { approvals: vec![approval("git-appr-1")], next_id: 1 };
        save_state(&base, &state).unwrap();
        let reply = rollback_grant(&base, &mut state, "git-appr-1", "audit unavailable");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["reason"], "audit_unavailable", "{reply}");
        let persisted = load_state(&base).unwrap();
        assert!(persisted.approvals.is_empty(), "approval must be gone after rollback");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rollback_grant_failure_is_surfaced() {
        let base = scratch("fail");
        let blocked = base.join("state-file");
        fs::write(&blocked, "not a directory").unwrap();
        let mut state = ApprovalState { approvals: vec![approval("git-appr-2")], next_id: 2 };
        let reply = rollback_grant(&blocked, &mut state, "git-appr-2", "audit unavailable");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["reason"], "rollback_failed", "{reply}");
        assert!(
            reply["message"].as_str().unwrap_or("").contains("rollback"),
            "rollback failure must be surfaced: {reply}"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
