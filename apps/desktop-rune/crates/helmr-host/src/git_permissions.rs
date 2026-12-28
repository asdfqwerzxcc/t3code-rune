use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub const HUMAN_ACTOR: &str = "local-owner";
const APPROVALS_FILE: &str = "git-approvals.json";
const AUDIT_FILE: &str = "git-audit.jsonl";
const APPROVAL_TTL_MS: u64 = 10 * 60 * 1000;
const MAX_FIELD_CHARS: usize = 120;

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

pub fn actor_of(request: &Value) -> String {
    request
        .get("actor")
        .and_then(Value::as_str)
        .map(clean_field)
        .filter(|actor| !actor.is_empty())
        .unwrap_or_else(|| HUMAN_ACTOR.to_string())
}

pub fn is_human_actor(actor: &str) -> bool {
    actor == HUMAN_ACTOR
}

pub fn canonical_repo(root: &Path) -> String {
    fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn scope_for_action(action: &str, feature_branch: bool) -> &'static str {
    match action {
        "commit" if feature_branch => "repo.branch+commit",
        "commit" => "repo.commit",
        "commit_push" if feature_branch => "repo.branch+commit+push",
        "commit_push" => "repo.commit+push",
        "push" => "repo.push",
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

fn load_state(state_dir: &Path) -> ApprovalState {
    fs::read(state_dir.join(APPROVALS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ApprovalState>(&bytes).ok())
        .unwrap_or_default()
}

fn save_state(state_dir: &Path, state: &ApprovalState) {
    let _ = fs::create_dir_all(state_dir);
    let path = state_dir.join(APPROVALS_FILE);
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, &path).is_ok() {
            return;
        }
        let _ = fs::remove_file(&tmp);
        let _ = fs::write(&path, &bytes);
    }
}

fn append_audit(
    state_dir: &Path,
    actor: &str,
    action: &str,
    repo: &str,
    approval: Option<&str>,
    result: &str,
    reason: Option<&str>,
) {
    use std::io::Write;
    let _ = fs::create_dir_all(state_dir);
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
    if let Ok(line) = serde_json::to_string(&entry)
        && let Ok(mut file) =
            fs::OpenOptions::new().create(true).append(true).open(state_dir.join(AUDIT_FILE))
    {
        let _ = writeln!(file, "{line}");
    }
}

fn should_audit(actor: &str, scope: &str) -> bool {
    !is_human_actor(actor) || !is_read_scope(scope)
}

pub fn finish(
    state_dir: &Path,
    actor: &str,
    repo: &str,
    scope: &str,
    approval: Option<&str>,
    result: &str,
    reason: Option<&str>,
) {
    if should_audit(actor, scope) {
        append_audit(state_dir, actor, scope, repo, approval, result, reason);
    }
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

pub fn authorize(
    state_dir: &Path,
    actor: &str,
    repo: &str,
    scope: &str,
    approval_id: Option<&str>,
) -> Result<Option<String>, Value> {
    if is_read_scope(scope) {
        return Ok(None);
    }
    if is_human_actor(actor) {
        return Ok(Some("human-direct".to_string()));
    }
    let Some(approval_id) = approval_id.map(str::trim).filter(|id| !id.is_empty()) else {
        let message = format!(
            "Write action '{scope}' requires explicit one-time human approval; no approval was provided."
        );
        if should_audit(actor, scope) {
            append_audit(state_dir, actor, scope, repo, None, "denied", Some("approval_required"));
        }
        return Err(deny(message, "approval_required"));
    };
    let mut state = load_state(state_dir);
    let now = now_ms();
    let Some(record) = state.approvals.iter_mut().find(|item| item.id == approval_id) else {
        let message =
            format!("Write action '{scope}' was denied: approval '{approval_id}' does not exist.");
        append_audit(
            state_dir,
            actor,
            scope,
            repo,
            Some(approval_id),
            "denied",
            Some("approval_unknown"),
        );
        return Err(deny(message, "approval_unknown"));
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
        append_audit(state_dir, actor, scope, repo, Some(approval_id), "denied", Some(reason));
        return Err(deny(message, reason));
    }
    record.consumed_at = Some(now);
    save_state(state_dir, &state);
    Ok(Some(approval_id.to_string()))
}

pub fn grant(state_dir: &Path, request: &Value, repo: &str) -> Value {
    let approver = actor_of(request);
    if !is_human_actor(&approver) {
        append_audit(
            state_dir,
            &approver,
            "approval.grant",
            repo,
            None,
            "denied",
            Some("approval_requires_human"),
        );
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
    if grantee.is_empty() || is_human_actor(&grantee) {
        return json!({
            "ok": false,
            "type": "git_approval_grant",
            "reason": "invalid_grantee",
            "message": "grantee must name the bot actor receiving the approval.",
        });
    }
    let action = request.get("action").and_then(Value::as_str).unwrap_or("");
    let feature_branch = request.get("featureBranch").and_then(Value::as_bool).unwrap_or(false);
    let scope = scope_for_action(action, feature_branch);
    if scope == "repo.write" {
        return json!({
            "ok": false,
            "type": "git_approval_grant",
            "reason": "unsupported_action",
            "message": format!("Unsupported git action '{action}' for a one-time approval."),
        });
    }
    let mut state = load_state(state_dir);
    state.next_id = state.next_id.saturating_add(1).max(1);
    let id = format!("git-appr-{}", state.next_id);
    let now = now_ms();
    let expires_at = now.saturating_add(APPROVAL_TTL_MS);
    state.approvals.push(Approval {
        id: id.clone(),
        actor: grantee.clone(),
        repo: repo.to_string(),
        scope: scope.to_string(),
        granted_by: approver.clone(),
        created_at: now,
        expires_at,
        consumed_at: None,
    });
    save_state(state_dir, &state);
    append_audit(state_dir, &approver, scope, repo, Some(&id), "granted", None);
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
