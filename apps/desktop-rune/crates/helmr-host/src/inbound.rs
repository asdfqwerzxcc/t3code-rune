//! Dori bot adapter and persistent per-bot Inbound store for the HelmR host.
//!
//! The store is strictly local (`<state-dir>/bot-inbound.json`). Dori state is only ever read
//! (`~/.dori` by default, or an isolated `--dori-home`); a CLI bridge write is attempted only when
//! a bridge target is explicitly configured. Inbound text is capped and control characters are
//! stripped before anything is stored or broadcast.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub const DORI_BOT_ID: &str = "dori";
pub const DORI_BOT_THREAD: &str = "bot-dori";
pub const MAX_TEXT_CHARS: usize = 4000;
pub const MAX_FIELD_CHARS: usize = 120;
const MAX_RECORDS: usize = 1000;
const MAX_SYNC_FILES: usize = 20;
/// Delays before each retry of a failed HelmR→Dori push; after the last one the row stays failed.
pub const DORI_PUSH_RETRY_DELAYS_MS: [u64; 3] = [10_000, 30_000, 90_000];
const MAX_RECENT_LANES: usize = 12;
const MAX_SKILL_FILES: usize = 100;

/// Minimal helper written into the host state directory. Dori runs it with Bun after a HelmR
/// inbound; it appends one JSONL reply entry next to itself and never knows any absolute path.
const REPLY_HELPER_SCRIPT: &str = r#"// HelmR Dori reply helper (written at runtime; no machine paths).
const fs = require('node:fs');
const path = require('node:path');
const args = process.argv.slice(2);
const inboundId = (args.shift() || '').trim();
let text = args.join(' ').trim();
if (!inboundId) {
  console.error('usage: bun helmr-reply.cjs <inboundId> "<reply text>"');
  process.exit(2);
}
if (!text) {
  try { text = fs.readFileSync(0, 'utf8').trim(); } catch {}
}
if (!text) {
  console.error('reply text is empty');
  process.exit(2);
}
const clean = text.slice(0, 4000);
const entry = {
  replyId: inboundId + '-' + Date.now() + '-' + process.pid + '-' + Math.random().toString(36).slice(2, 8),
  inboundId,
  text: clean,
  at: Date.now(),
  source: 'helmr-reply-helper'
};
fs.appendFileSync(path.join(__dirname, 'dori-replies.jsonl'), JSON.stringify(entry) + '\n');
console.log('HELMR_REPLY_QUEUED ' + entry.replyId);
"#;

#[derive(Clone, Debug)]
pub struct AppliedReply {
    pub reply_id: String,
    pub inbound_id: String,
    pub text: String,
    pub at: u64,
    pub row: Option<Value>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// Removes control characters (keeping common whitespace) and clamps length.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_cr = false;
    for ch in raw.chars() {
        if count >= max_chars {
            break;
        }
        match ch {
            '\r' => {
                prev_cr = true;
                out.push('\n');
                count += 1;
                continue;
            }
            '\n' if prev_cr => {
                prev_cr = false;
                continue;
            }
            '\n' | '\t' => {
                prev_cr = false;
                out.push(ch);
                count += 1;
            }
            c if c.is_control() => {
                prev_cr = false;
                out.push(' ');
                count += 1;
            }
            c => {
                prev_cr = false;
                out.push(c);
                count += 1;
            }
        }
    }
    out.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn sanitize_field(raw: &str) -> String {
    let cleaned = sanitize_text(raw, MAX_FIELD_CHARS);
    let single = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    single
}

/// Walks a skill folder for `SKILL.md` files, skipping dependency and git folders.
fn collect_skill_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 || out.len() >= MAX_SKILL_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if out.len() >= MAX_SKILL_FILES {
            break;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
        if matches!(name, "node_modules" | ".git") {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            collect_skill_files(&path, depth + 1, out);
        } else if name == "SKILL.md" {
            out.push(path);
        }
    }
}

/// Reads the `name` and folded or single-line `description` of a SKILL.md frontmatter block.
fn skill_frontmatter(text: &str) -> (String, String) {
    let mut name = String::new();
    let mut description = String::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (name, description);
    }
    let mut in_description = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if in_description {
            if line.starts_with(' ') || line.starts_with('\t') {
                if !trimmed.is_empty() {
                    if !description.is_empty() {
                        description.push(' ');
                    }
                    description.push_str(trimmed);
                }
                continue;
            }
            in_description = false;
        }
        if let Some(value) = line.strip_prefix("name:") {
            name = value.trim().trim_matches(['"', '\'']).to_string();
        } else if let Some(value) = line.strip_prefix("description:") {
            let value = value.trim();
            if matches!(value, "" | ">" | ">-" | "|" | "|-" | ">+" | "|+") {
                in_description = true;
            } else {
                description = value.trim_matches(['"', '\'']).to_string();
            }
        }
    }
    (name, description)
}

pub fn default_dori_home() -> PathBuf {
    if let Some(value) = std::env::var_os("HELMR_DORI_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(value);
    }
    if let Some(value) = std::env::var_os("DORI_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(value);
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".dori")
}

#[derive(Clone, Debug)]
pub struct BotStore {
    path: PathBuf,
    state_dir: PathBuf,
    dori_home: PathBuf,
    dori_bin: String,
    bridge_target: Option<String>,
    state: StoreState,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct StoreState {
    inbound: Vec<Value>,
    outbound: Vec<Value>,
    next_id: u64,
    #[serde(default)]
    replies: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum DoriRoute {
    Delivered,
    Queued,
    Failed(String),
}

impl BotStore {
    pub fn new(
        state_dir: &Path,
        dori_home: PathBuf,
        dori_bin: String,
        bridge_target: Option<String>,
    ) -> Self {
        let path = state_dir.join("bot-inbound.json");
        let state = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<StoreState>(&bytes).ok())
            .unwrap_or_default();
        let store = Self {
            path,
            state_dir: state_dir.to_path_buf(),
            dori_home,
            dori_bin,
            bridge_target: bridge_target.filter(|value| !value.trim().is_empty()),
            state,
        };
        let _ = store.ensure_reply_helper();
        store
    }

    /// Explicit override wins; otherwise a local Dori home uses its standard `lead` target.
    pub fn effective_target(&self) -> Option<String> {
        if let Some(target) = self.bridge_target.as_deref() {
            return Some(target.to_string());
        }
        self.dori_home.is_dir().then(|| "lead".to_string())
    }

    pub fn reply_helper_path(&self) -> PathBuf {
        self.state_dir.join("helmr-reply.cjs")
    }

    pub fn reply_outbox_path(&self) -> PathBuf {
        self.state_dir.join("dori-replies.jsonl")
    }

    fn save(&self) {
        if let Some(parent) = self.path.parent()
            && let Err(error) = crate::secure_fs::secure_dir(parent)
        {
            eprintln!("helmr-host: could not create inbound state dir: {error}");
            return;
        }
        let Ok(bytes) = serde_json::to_vec_pretty(&self.state) else { return };
        let tmp = self.path.with_extension("json.tmp");
        if crate::secure_fs::write_private(&tmp, &bytes).is_ok()
            && fs::rename(&tmp, &self.path).is_ok()
        {
            return;
        }
        let _ = fs::remove_file(&tmp);
        if let Err(error) = crate::secure_fs::write_private(&self.path, &bytes) {
            eprintln!("helmr-host: could not save inbound store: {error}");
        }
    }

    pub fn list(&self) -> Vec<Value> {
        let mut rows = self.state.inbound.clone();
        rows.sort_by(|a, b| {
            let at = |v: &Value| v.get("receivedAt").and_then(Value::as_u64).unwrap_or(0);
            at(b).cmp(&at(a)).then_with(|| {
                let id = |v: &Value| v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                id(b).cmp(&id(a))
            })
        });
        rows
    }

    pub fn unread(&self) -> usize {
        self.state
            .inbound
            .iter()
            .filter(|row| row.get("status").and_then(Value::as_str) == Some("new"))
            .count()
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "inbound": self.list(),
            "unread": self.unread(),
        })
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.state
            .inbound
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
    }

    fn next_id(&mut self) -> String {
        self.state.next_id = self.state.next_id.saturating_add(1).max(1);
        format!("inb-{}", self.state.next_id)
    }

    /// Adds an inbound row. Returns `(record, duplicate)`.
    pub fn add(&mut self, input: &Value) -> Result<(Value, bool), String> {
        let source = sanitize_field(input.get("source").and_then(Value::as_str).unwrap_or("helmr"));
        if !matches!(source.as_str(), "dori" | "helmr" | "paired-device") {
            return Err("unsupported inbound source".into());
        }
        let raw_text = input.get("text").and_then(Value::as_str).unwrap_or("");
        if raw_text.trim().is_empty() {
            return Err("inbound text is empty".into());
        }
        if raw_text.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("inbound text exceeds {MAX_TEXT_CHARS} characters"));
        }
        let text = sanitize_text(raw_text, MAX_TEXT_CHARS);
        if text.is_empty() {
            return Err("inbound text is empty".into());
        }
        let channel =
            sanitize_field(input.get("channel").and_then(Value::as_str).unwrap_or("direct"));
        let sender =
            sanitize_field(input.get("sender").and_then(Value::as_str).unwrap_or("unknown"));
        let supplied_key = input.get("dedupeKey").and_then(Value::as_str).unwrap_or("");
        let dedupe_key = if supplied_key.trim().is_empty() {
            format!("{source}:{channel}:{sender}:{}", text.chars().take(200).collect::<String>())
        } else {
            sanitize_field(supplied_key)
        };
        if let Some(existing) =
            self.state.inbound.iter().find(|row| {
                row.get("dedupeKey").and_then(Value::as_str) == Some(dedupe_key.as_str())
            })
        {
            return Ok((existing.clone(), true));
        }
        let received_at = input
            .get("receivedAt")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .unwrap_or_else(now_ms);
        let id = self.next_id();
        let origin_device_id = input
            .get("originDeviceId")
            .and_then(Value::as_str)
            .map(sanitize_field)
            .filter(|value| !value.is_empty());
        let origin_address = input
            .get("originAddress")
            .and_then(Value::as_str)
            .map(sanitize_field)
            .filter(|value| !value.is_empty());
        let origin_message_id = input
            .get("originMessageId")
            .and_then(Value::as_str)
            .map(sanitize_field)
            .filter(|value| !value.is_empty());
        let parent_id = input
            .get("parentId")
            .and_then(Value::as_str)
            .map(sanitize_field)
            .filter(|value| !value.is_empty());
        let record = json!({
            "id": id,
            "botId": DORI_BOT_ID,
            "source": source,
            "channel": channel,
            "sender": sender,
            "text": text,
            "receivedAt": received_at,
            "dedupeKey": dedupe_key,
            "status": "new",
            "seenAt": Value::Null,
            "reply": Value::Null,
            "repliedAt": Value::Null,
            "replyStatus": Value::Null,
            "replyError": Value::Null,
            "replyAction": Value::Null,
            "originDeviceId": origin_device_id,
            "originAddress": origin_address,
            "originMessageId": origin_message_id,
            "parentId": parent_id,
            "doriPushStatus": Value::Null,
            "doriPushError": Value::Null,
            "doriPushedAt": Value::Null,
            "duplicate": false,
        });
        self.state.inbound.push(record.clone());
        while self.state.inbound.len() > MAX_RECORDS {
            let position = self
                .state
                .inbound
                .iter()
                .position(|row| row.get("status").and_then(Value::as_str) != Some("new"))
                .unwrap_or(0);
            self.state.inbound.remove(position);
        }
        self.save();
        Ok((record, false))
    }

    /// Records a user message sent from the Dori chat in HelmR. Returns (row, duplicate).
    /// Duplicate messageId or the same text within 3 seconds does not create another inbound.
    pub fn add_helmr_chat(
        &mut self,
        text: &str,
        message_id: Option<&str>,
    ) -> Result<(Value, bool), String> {
        self.add_helmr_chat_in_thread(text, message_id, None)
    }

    /// Same as [`Self::add_helmr_chat`], with an optional thread parent. A thread reply is only
    /// deduped against other replies to the same parent, so the same text can be sent in the DM
    /// and in a thread without one swallowing the other.
    pub fn add_helmr_chat_in_thread(
        &mut self,
        text: &str,
        message_id: Option<&str>,
        parent_id: Option<&str>,
    ) -> Result<(Value, bool), String> {
        let parent_id = parent_id.map(str::trim).filter(|value| !value.is_empty());
        let raw = text.trim();
        if raw.is_empty() {
            return Err("the message is empty".into());
        }
        if raw.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("message exceeds {} characters", MAX_TEXT_CHARS));
        }
        let clean = sanitize_text(raw, MAX_TEXT_CHARS);
        if clean.is_empty() {
            return Err("the message is empty".into());
        }
        let message_id = message_id.map(str::trim).filter(|value| !value.is_empty());
        if let Some(message_id) = message_id {
            let key = format!("helmr:msg:{message_id}");
            if let Some(row) = self
                .state
                .inbound
                .iter()
                .find(|row| row.get("dedupeKey").and_then(Value::as_str) == Some(key.as_str()))
            {
                return Ok((row.clone(), true));
            }
        }
        let now = now_ms();
        if let Some(row) = self.state.inbound.iter().rev().find(|row| {
            row.get("source").and_then(Value::as_str) == Some("helmr")
                && row.get("text").and_then(Value::as_str) == Some(clean.as_str())
                && row.get("parentId").and_then(Value::as_str) == parent_id
                && now.saturating_sub(row.get("receivedAt").and_then(Value::as_u64).unwrap_or(0))
                    <= 3000
        }) {
            return Ok((row.clone(), true));
        }
        let dedupe_key = match message_id {
            Some(message_id) => format!("helmr:msg:{message_id}"),
            None => format!("helmr:local:{now}:{}", self.state.next_id.saturating_add(1)),
        };
        let input = json!({
            "source": "helmr",
            "channel": "helmr",
            "sender": "You",
            "text": clean,
            "receivedAt": now,
            "dedupeKey": dedupe_key,
            "originMessageId": message_id,
            "parentId": parent_id,
        });
        let (row, _) = self.add(&input)?;
        let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let row = self.mark_seen(&id)?;
        Ok((row, false))
    }

    pub fn set_push_status(
        &mut self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Option<Value> {
        let index = self
            .state
            .inbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(id))?;
        let row = &mut self.state.inbound[index];
        row["doriPushStatus"] = json!(status);
        row["doriPushError"] = json!(error);
        row["doriPushedAt"] = json!(now_ms());
        let updated = row.clone();
        self.save();
        Some(updated)
    }

    /// Records one failed push attempt and schedules the next retry with backoff. Persisted with
    /// the row, so an offline queue continues its policy across a host restart.
    pub fn schedule_push_retry(&mut self, id: &str, now: u64) -> Option<Value> {
        let index = self
            .state
            .inbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(id))?;
        let row = &mut self.state.inbound[index];
        let attempts = row.get("doriPushAttempts").and_then(Value::as_u64).unwrap_or(0) + 1;
        row["doriPushAttempts"] = json!(attempts);
        let next = DORI_PUSH_RETRY_DELAYS_MS
            .get(attempts.saturating_sub(1) as usize)
            .map(|delay| now.saturating_add(*delay));
        row["doriPushNextAt"] = next.map_or(Value::Null, |at| json!(at));
        let updated = row.clone();
        self.save();
        Some(updated)
    }

    /// Clears the retry schedule for a row that was delivered, queued or can no longer retry.
    pub fn clear_push_retry(&mut self, id: &str) -> Option<Value> {
        let index = self
            .state
            .inbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(id))?;
        let row = &mut self.state.inbound[index];
        let attempts = row.get("doriPushAttempts").and_then(Value::as_u64).unwrap_or(0).max(1);
        row["doriPushAttempts"] = json!(attempts);
        row["doriPushNextAt"] = Value::Null;
        let updated = row.clone();
        self.save();
        Some(updated)
    }

    /// Failed HelmR pushes whose retry time has come and whose inbound still waits for an answer.
    pub fn due_push_retries(&self, now: u64) -> Vec<Value> {
        self.state
            .inbound
            .iter()
            .filter(|row| {
                row.get("source").and_then(Value::as_str) == Some("helmr")
                    && row.get("doriPushStatus").and_then(Value::as_str) == Some("failed")
                    && !matches!(
                        row.get("status").and_then(Value::as_str),
                        Some("answered" | "ignored")
                    )
                    && {
                        let attempts =
                            row.get("doriPushAttempts").and_then(Value::as_u64).unwrap_or(0);
                        match row.get("doriPushNextAt") {
                            Some(at) => {
                                at.as_u64().is_some_and(|at| at <= now)
                                    && attempts <= DORI_PUSH_RETRY_DELAYS_MS.len() as u64
                            }
                            None => attempts == 0,
                        }
                    }
            })
            .cloned()
            .collect()
    }

    /// Writes the same JSON record shape Dori's gateway catch-up writes under
    /// <dori-home>/state/inbound/<id>.json. Returns the written path.
    pub fn write_dori_inbound(&self, record: &Value) -> Result<PathBuf, String> {
        if !self.dori_home.is_dir() {
            return Err(format!("Dori home was not found at {}", self.dori_home.display()));
        }
        let id = record.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty()
            || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return Err("inbound id is not a safe file name".into());
        }
        let text = record.get("text").and_then(Value::as_str).unwrap_or("");
        let received_at = record.get("receivedAt").and_then(Value::as_u64).unwrap_or_else(now_ms);
        let dir = self.dori_home.join("state/inbound");
        crate::secure_fs::secure_dir(&dir)
            .map_err(|error| format!("create Dori inbound dir: {error}"))?;
        let path = dir.join(format!("{id}.json"));
        let value = json!({
            "id": id,
            "channel": "helmr",
            "author": "helmr",
            "username": "HelmR",
            "timestamp": iso_from_ms(received_at as i64),
            "content": text,
            "attachments": [],
            "replyTo": Value::Null,
        });
        let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        let tmp = dir.join(format!("{id}.json.tmp"));
        crate::secure_fs::write_private(&tmp, &bytes)
            .map_err(|error| format!("write Dori inbound: {error}"))?;
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
            crate::secure_fs::write_private(&path, &bytes)
                .map_err(|error| format!("write Dori inbound: {error}"))?;
        }
        Ok(path)
    }

    pub fn ensure_reply_helper(&self) -> Result<PathBuf, String> {
        crate::secure_fs::secure_dir(&self.state_dir)
            .map_err(|error| format!("create reply helper dir: {error}"))?;
        let path = self.reply_helper_path();
        let current = fs::read_to_string(&path).unwrap_or_default();
        if current != REPLY_HELPER_SCRIPT {
            crate::secure_fs::write_private(&path, REPLY_HELPER_SCRIPT.as_bytes())
                .map_err(|error| format!("write reply helper: {error}"))?;
        }
        Ok(path)
    }

    /// Builds the lead push body: Dori's gateway-style inbound header, the user's text, and a
    /// concise reply instruction with the runtime helper path.
    pub fn dori_push_payload(
        &self,
        record: &Value,
        inbound_path: &Path,
        helper_path: &Path,
    ) -> Result<String, String> {
        let id = record.get("id").and_then(Value::as_str).unwrap_or("");
        let text = record.get("text").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() || text.is_empty() {
            return Err("inbound record is incomplete".into());
        }
        let reply_to = inbound_path.to_string_lossy().replace('\\', "/");
        let helper = helper_path.to_string_lossy().replace('\\', "/");
        Ok(format!(
            "[INBOUND helmr] channel=helmr msg={id} from=HelmR reply_to={reply_to}\n{text}\nReply with: bun \"{helper}\" {id} \"<reply text>\""
        ))
    }

    pub fn push_helmr_inbound(&self, payload: &str) -> DoriRoute {
        let Some(target) = self.effective_target() else {
            return DoriRoute::Failed(
                "Dori home was not found and no target is configured on this HelmR host.".into(),
            );
        };
        self.run_dori_send(&target, payload)
    }

    pub fn reply_outbox_entries(&self) -> Vec<Value> {
        let Ok(body) = fs::read_to_string(self.reply_outbox_path()) else { return Vec::new() };
        body.lines().filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok()).collect()
    }

    /// Applies one reply-helper outbox entry. Returns None for an already-processed reply.
    pub fn apply_reply_entry(&mut self, entry: &Value) -> Result<Option<AppliedReply>, String> {
        let inbound_id = entry.get("inboundId").and_then(Value::as_str).unwrap_or("").trim();
        if inbound_id.is_empty() {
            return Err("reply entry has no inboundId".into());
        }
        let raw = entry.get("text").and_then(Value::as_str).unwrap_or("");
        if raw.trim().is_empty() {
            return Err("reply entry text is empty".into());
        }
        if raw.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("reply text exceeds {} characters", MAX_TEXT_CHARS));
        }
        let text = sanitize_text(raw, MAX_TEXT_CHARS);
        let at = entry.get("at").and_then(Value::as_u64).unwrap_or_else(now_ms);
        let supplied = entry.get("replyId").and_then(Value::as_str).unwrap_or("").trim();
        let reply_id = if supplied.is_empty() {
            sanitize_field(&format!("{inbound_id}:{at}:{text}"))
        } else {
            sanitize_field(supplied)
        };
        if self.state.replies.iter().any(|id| id == &reply_id) {
            return Ok(None);
        }
        let index = self
            .state
            .inbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(inbound_id));
        // First reply wins: an inbound that is already answered or ignored keeps its state and
        // its chat bubble even when a helper run sends another entry with a fresh replyId.
        let already_settled = index.is_some_and(|index| {
            matches!(
                self.state.inbound[index].get("status").and_then(Value::as_str),
                Some("answered" | "ignored")
            )
        });
        self.state.replies.push(reply_id.clone());
        if self.state.replies.len() > 2000 {
            let overflow = self.state.replies.len() - 2000;
            self.state.replies.drain(0..overflow);
        }
        if already_settled {
            self.save();
            return Ok(None);
        }
        let updated = match index {
            Some(index) => {
                let row = &mut self.state.inbound[index];
                row["status"] = json!("answered");
                row["reply"] = json!(text);
                row["repliedAt"] = json!(at);
                row["replyStatus"] = json!("delivered");
                row["replyError"] = Value::Null;
                row["replyAction"] = json!("reply");
                Some(row.clone())
            }
            None => None,
        };
        self.save();
        Ok(Some(AppliedReply {
            reply_id,
            inbound_id: inbound_id.to_string(),
            text,
            at,
            row: updated,
        }))
    }

    /// Marks an item seen (`new -> seen`); an answered/ignored item keeps its status.
    pub fn mark_seen(&mut self, id: &str) -> Result<Value, String> {
        let Some(index) = self
            .state
            .inbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Err(format!("unknown inbound item: {id}"));
        };
        let row = &mut self.state.inbound[index];
        if row.get("status").and_then(Value::as_str) == Some("new") {
            row["status"] = json!("seen");
            row["seenAt"] = json!(now_ms());
            let updated = row.clone();
            self.save();
            return Ok(updated);
        }
        Ok(row.clone())
    }

    pub fn mark_reply(
        &mut self,
        id: &str,
        reply: &str,
        action: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<Value, String> {
        let raw = reply.trim();
        if raw.is_empty() {
            return Err("reply text is empty".into());
        }
        if raw.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("reply text exceeds {MAX_TEXT_CHARS} characters"));
        }
        let text = sanitize_text(raw, MAX_TEXT_CHARS);
        let action = sanitize_field(action);
        let Some(index) = self
            .state
            .inbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Err(format!("unknown inbound item: {id}"));
        };
        let row = &mut self.state.inbound[index];
        row["status"] = json!(if status == "failed" { "seen" } else { "answered" });
        row["reply"] = json!(text);
        row["repliedAt"] = json!(now_ms());
        row["replyStatus"] = json!(status);
        row["replyError"] = json!(error);
        row["replyAction"] = json!(if action.is_empty() { "reply" } else { &action });
        let updated = row.clone();
        self.save();
        Ok(updated)
    }

    pub fn mark_ignored(&mut self, id: &str) -> Result<Value, String> {
        let Some(index) = self
            .state
            .inbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Err(format!("unknown inbound item: {id}"));
        };
        let row = &mut self.state.inbound[index];
        let status = row.get("status").and_then(Value::as_str).unwrap_or("new");
        if status != "answered" {
            row["status"] = json!("ignored");
            row["replyStatus"] = Value::Null;
            let updated = row.clone();
            self.save();
            return Ok(updated);
        }
        Ok(row.clone())
    }

    pub fn record_outbound(&mut self, entry: Value) -> Value {
        let mut entry = entry;
        if !entry.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty()) {
            let id = self.next_id();
            entry["id"] = json!(id);
        }
        entry["at"] = json!(entry.get("at").and_then(Value::as_u64).unwrap_or_else(now_ms));
        entry["status"] = json!(entry.get("status").and_then(Value::as_str).unwrap_or("sent"));
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(index) = self
            .state
            .outbound
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(id.as_str()))
        {
            let previous = &self.state.outbound[index];
            let mut merged = previous.clone();
            if let (Some(target), Some(source)) = (merged.as_object_mut(), entry.as_object()) {
                for (key, value) in source {
                    if !value.is_null() {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
            self.state.outbound[index] = merged.clone();
            self.save();
            return merged;
        }
        self.state.outbound.push(entry.clone());
        self.save();
        entry
    }

    pub fn outbound(&self) -> Vec<Value> {
        self.state.outbound.clone()
    }

    pub fn update_outbound_by_message(
        &mut self,
        device_id: &str,
        message_id: &str,
        status: &str,
        reply: Option<&str>,
        error: Option<&str>,
    ) {
        let mut changed = false;
        for row in &mut self.state.outbound {
            if row.get("deviceId").and_then(Value::as_str) == Some(device_id)
                && row.get("messageId").and_then(Value::as_str) == Some(message_id)
            {
                row["status"] = json!(status);
                if let Some(reply) = reply {
                    row["reply"] = json!(sanitize_text(reply, MAX_TEXT_CHARS));
                    row["repliedAt"] = json!(now_ms());
                }
                if let Some(error) = error {
                    row["error"] = json!(sanitize_field(error));
                }
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    pub fn update_outbound_by_inbound(
        &mut self,
        inbound_id: &str,
        status: &str,
        reply: Option<&str>,
    ) {
        let mut changed = false;
        for row in &mut self.state.outbound {
            if row.get("inboundId").and_then(Value::as_str) == Some(inbound_id) {
                row["status"] = json!(status);
                if let Some(reply) = reply {
                    row["reply"] = json!(sanitize_text(reply, MAX_TEXT_CHARS));
                    row["repliedAt"] = json!(now_ms());
                }
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    /// Sends a plain text payload to the effective Dori target through the real dori CLI with
    /// DORI_HOME set to this store's (read/isolated) Dori home. Used for Dori-sourced inbound replies.
    pub fn send_to_dori(&self, text: &str) -> DoriRoute {
        let Some(target) = self.effective_target() else {
            return DoriRoute::Failed(
                "Dori home was not found and no target is configured on this HelmR host.".into(),
            );
        };
        let text = sanitize_text(text, MAX_TEXT_CHARS);
        if text.is_empty() {
            return DoriRoute::Failed("message is empty".into());
        }
        self.run_dori_send(&target, &text)
    }

    fn run_dori_send(&self, target: &str, text: &str) -> DoriRoute {
        let mut command = Command::new(&self.dori_bin);
        command
            .args(["send", target, "--text", text])
            .env("DORI_HOME", &self.dori_home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let output = match command.output() {
            Ok(output) => output,
            Err(error) => {
                return DoriRoute::Failed(format!("could not run {}: {error}", self.dori_bin));
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if output.status.success() {
            if stdout.contains("DELIVERED") {
                return DoriRoute::Delivered;
            }
            if stdout.contains("QUEUED") || stdout.contains("HELD") {
                return DoriRoute::Queued;
            }
            return DoriRoute::Delivered;
        }
        // Dori enqueues before probing the pane runtime; when the probe is unavailable the entry
        // still sits in the isolated Dori inbox. Treat that as an honest queued result.
        if self.dori_inbox_has_text(target, text) {
            return DoriRoute::Queued;
        }
        let message = stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(|line| sanitize_text(line, 160))
            .unwrap_or_else(|| format!("dori send exited with {}", output.status));
        DoriRoute::Failed(message)
    }

    fn dori_inbox_has_text(&self, target: &str, text: &str) -> bool {
        let dir = self.dori_home.join("inbox");
        let Ok(entries) = fs::read_dir(&dir) else { return false };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(body) = fs::read_to_string(&path) else { continue };
            for line in body.lines().rev().take(20) {
                let Ok(value) = serde_json::from_str::<Value>(line) else { continue };
                if value.get("text").and_then(Value::as_str) == Some(text) {
                    return true;
                }
            }
        }
        let _ = target;
        false
    }

    /// Reads real Dori state files in `dori_home` (never writes) into a compact status snapshot.
    pub fn dori_status(&self) -> Value {
        let home = &self.dori_home;
        let available = home.is_dir();
        let read_json = |relative: &str| -> Option<Value> {
            let bytes = fs::read(home.join(relative)).ok()?;
            serde_json::from_slice::<Value>(&bytes).ok()
        };
        let roles = read_json("roles.json").unwrap_or_else(|| json!({}));
        let config = read_json("config.json").unwrap_or_else(|| json!({}));
        let lead_session = read_json("state/lead-session.json").unwrap_or(Value::Null);
        let lead = roles
            .get("lead")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| lead_session.get("ref").and_then(Value::as_str).map(str::to_string));
        let duty = roles.get("duty").and_then(Value::as_str).map(str::to_string);
        let runtime = config
            .get("runtime")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                roles
                    .as_object()
                    .into_iter()
                    .flat_map(|object| object.values())
                    .filter_map(Value::as_str)
                    .find_map(|value| value.split_once(':').map(|(kind, _)| kind.to_string()))
            })
            .unwrap_or_else(|| "unset".into());

        let supervisor = read_json("state/supervisor.json").unwrap_or(Value::Null);
        let sup_pid = supervisor.get("pid").and_then(Value::as_u64);
        let unit_names: Vec<String> = supervisor
            .get("units")
            .and_then(Value::as_array)
            .map(|units| {
                units
                    .iter()
                    .filter_map(|unit| unit.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let heartbeat_path = home.join("state/supervisor-heartbeat");
        let heartbeat = fs::read_to_string(&heartbeat_path)
            .ok()
            .map(|value| value.trim().to_string())
            .or_else(|| {
                fs::metadata(&heartbeat_path)
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .map(|at| iso_from_system(at))
            });
        let up = fs::metadata(&heartbeat_path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| age <= Duration::from_secs(120));

        let lanes_dir = home.join("lanes");
        let mut lane_total = 0usize;
        let mut lane_open: Vec<Value> = Vec::new();
        let mut lane_recent: Vec<(bool, u64, String, Value)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&lanes_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else { continue };
                let Ok(lane) = serde_json::from_slice::<Value>(&bytes) else { continue };
                lane_total += 1;
                let closed = lane.get("closedAt").is_some_and(|value| !value.is_null());
                let status = lane.get("status").and_then(Value::as_str).unwrap_or("");
                let open = !closed && !matches!(status, "done" | "dropped" | "lost");
                let key = lane.get("key").and_then(Value::as_str).unwrap_or("");
                if open {
                    lane_open.push(json!({
                        "key": key,
                        "title": lane.get("title").and_then(Value::as_str).unwrap_or(""),
                        "status": status,
                    }));
                }
                let title = lane
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or(key);
                let created_at = lane.get("createdAt").and_then(Value::as_u64).unwrap_or(0);
                let last_activity =
                    lane.get("lastActivityAt").and_then(Value::as_u64).unwrap_or(created_at);
                lane_recent.push((
                    open,
                    last_activity,
                    key.to_string(),
                    json!({
                        "key": key,
                        "title": title,
                        "status": status,
                        "createdAt": created_at,
                        "lastActivityAt": last_activity,
                        "open": open,
                    }),
                ));
            }
        }
        lane_open.sort_by(|a, b| {
            let key = |v: &Value| v.get("key").and_then(Value::as_str).unwrap_or("").to_string();
            key(a).cmp(&key(b))
        });
        lane_recent
            .sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
        let lane_recent: Vec<Value> =
            lane_recent.into_iter().take(MAX_RECENT_LANES).map(|(_, _, _, lane)| lane).collect();

        let backlog_dir = home.join("backlog");
        let mut backlog_total = 0usize;
        let mut backlog_counts = std::collections::BTreeMap::<String, usize>::new();
        let mut backlog_open: Vec<Value> = Vec::new();
        if let Ok(entries) = fs::read_dir(&backlog_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else { continue };
                let Ok(item) = serde_json::from_slice::<Value>(&bytes) else { continue };
                if item.get("id").and_then(Value::as_str).is_none() {
                    continue;
                }
                backlog_total += 1;
                let status = item.get("status").and_then(Value::as_str).unwrap_or("open");
                *backlog_counts.entry(status.to_string()).or_default() += 1;
                if status == "open" {
                    let decision = item.get("decision").and_then(Value::as_str).unwrap_or("");
                    backlog_open.push(json!({
                        "id": item.get("id").and_then(Value::as_str).unwrap_or(""),
                        "title": item.get("title").and_then(Value::as_str).unwrap_or(""),
                        "decision": decision,
                    }));
                }
            }
        }
        backlog_open.sort_by(|a, b| {
            let id = |v: &Value| v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            id(a).cmp(&id(b))
        });
        let decide_count = backlog_open
            .iter()
            .filter(|item| {
                item.get("decision").and_then(Value::as_str).is_some_and(|d| !d.trim().is_empty())
            })
            .count();

        let mut approvals: Vec<Value> = Vec::new();
        if let Some(runs) =
            read_json("state/sop-runs.json").and_then(|value| value.get("runs").cloned())
        {
            for run in runs.as_array().into_iter().flatten() {
                if run.pointer("/gate/state").and_then(Value::as_str) == Some("pending") {
                    approvals.push(json!({
                        "runId": run.get("runId").and_then(Value::as_str).unwrap_or(""),
                        "sop": run.get("sop").and_then(Value::as_str).unwrap_or(""),
                        "bundle": run.get("bundle").and_then(Value::as_str).unwrap_or(""),
                        "node": run.pointer("/gate/node").and_then(Value::as_str).unwrap_or(""),
                    }));
                }
            }
        }

        let inbound_files = fs::read_dir(home.join("state/inbound"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        entry.path().extension().and_then(|ext| ext.to_str()) == Some("json")
                    })
                    .count()
            })
            .unwrap_or(0);
        let loop_state = read_json("state/loop-quiet.json").unwrap_or(Value::Null);
        let duty_sweep = read_json("state/duty/sweep.json").unwrap_or(Value::Null);
        let environment = json!({
            "available": available,
            "home": home.display().to_string(),
            "runtime": runtime,
            "lead": lead,
            "duty": duty,
            "supervisor": {
                "pid": sup_pid,
                "up": up,
                "heartbeat": heartbeat,
                "units": unit_names,
            },
            "lanes": {
                "open": lane_open.len(),
                "total": lane_total,
                "items": lane_open,
                "recent": lane_recent,
            },
            "backlog": {
                "open": backlog_open.len(),
                "decide": decide_count,
                "total": backlog_total,
                "counts": backlog_counts,
                "items": backlog_open,
            },
            "approvals": { "pending": approvals.len(), "items": approvals },
            "inboundFiles": inbound_files,
            "loop": loop_state,
            "dutySweep": duty_sweep,
            "bridgeTarget": self.effective_target(),
            "replyHelper": self.reply_helper_path().display().to_string(),
            "replyOutbox": self.reply_outbox_path().display().to_string(),
            "at": now_ms(),
        });
        let summary = dori_summary(&environment);
        json!({
            "type": "dori_status",
            "dori": environment,
            "summary": summary,
            "threadId": DORI_BOT_THREAD,
            "inbound": self.snapshot(),
        })
    }

    /// Recent Dori loop runs (the hourly autonomous pass) from `<dori-home>/loop/runs`, newest
    /// first, read-only. Returned raw so the shim can shape human activity entries.
    pub fn dori_activity(&self, limit: usize) -> Value {
        let dir = self.dori_home.join("loop/runs");
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let name =
                    path.file_name().and_then(|name| name.to_str()).unwrap_or("").to_string();
                files.push((name, path));
            }
        }
        files.sort_by(|a, b| b.0.cmp(&a.0));
        files.truncate(limit.clamp(1, 100));
        let mut runs: Vec<Value> = files
            .into_iter()
            .filter_map(|(_, path)| fs::read(&path).ok())
            .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter(|run| run.get("at").and_then(Value::as_u64).is_some())
            .collect();
        if runs.is_empty()
            && let Ok(bytes) = fs::read(self.dori_home.join("loop/last-run.json"))
            && let Ok(run) = serde_json::from_slice::<Value>(&bytes)
            && run.get("at").and_then(Value::as_u64).is_some()
        {
            runs.push(run);
        }
        json!({ "type": "dori_activity", "runs": runs })
    }

    /// Skill files installed in `<dori-home>/src/skills`, read-only: name and description from
    /// each SKILL.md frontmatter. No skill source means an honest empty list.
    pub fn dori_skills(&self) -> Value {
        let mut files = Vec::new();
        collect_skill_files(&self.dori_home.join("src/skills"), 0, &mut files);
        files.sort();
        let skills: Vec<Value> = files
            .into_iter()
            .filter_map(|path| {
                let text = fs::read_to_string(&path).ok()?;
                let (mut name, description) = skill_frontmatter(&text);
                if name.trim().is_empty() {
                    name = path
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|name| name.to_str())
                        .unwrap_or("skill")
                        .to_string();
                }
                Some(json!({
                    "name": name,
                    "description": description,
                    "path": path.display().to_string(),
                    "uses": 0,
                }))
            })
            .collect();
        json!({ "type": "dori_skills", "skills": skills })
    }

    /// Imports newest JSON message files from `<dori-home>/state/inbound` into the persistent
    /// store as source `dori`. Existing files are only read; dedupe keys make replays harmless.
    pub fn sync_dori_inbound(&mut self, limit: Option<usize>) -> Result<Value, String> {
        let dir = self.dori_home.join("state/inbound");
        let mut files: Vec<(u64, PathBuf)> = Vec::new();
        if dir.is_dir() {
            let entries =
                fs::read_dir(&dir).map_err(|error| format!("read inbound dir: {error}"))?;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                files.push((modified, path));
            }
        }
        files.sort_by(|a, b| b.0.cmp(&a.0));
        files.truncate(limit.unwrap_or(MAX_SYNC_FILES).min(200));
        let mut added = 0usize;
        let mut duplicates = 0usize;
        let mut skipped = 0usize;
        for (_, path) in files {
            let Ok(bytes) = fs::read(&path) else {
                skipped += 1;
                continue;
            };
            let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
                skipped += 1;
                continue;
            };
            // Our own HelmR inbound source files share this directory; never import them as Dori inbound.
            if message.get("channel").and_then(Value::as_str) == Some("helmr")
                || message.get("author").and_then(Value::as_str) == Some("helmr")
            {
                skipped += 1;
                continue;
            }
            let id = message
                .get("id")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| value.as_u64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            let content = message.get("content").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() || content.trim().is_empty() {
                skipped += 1;
                continue;
            }
            let channel_id = message
                .get("channel")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| value.as_u64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| "discord".into());
            let sender = message
                .get("username")
                .and_then(Value::as_str)
                .or_else(|| message.get("author").and_then(Value::as_str))
                .unwrap_or("discord");
            let received_at = message
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
                .unwrap_or(0);
            let input = json!({
                "source": "dori",
                "channel": format!("discord:{channel_id}"),
                "sender": sender,
                "text": content,
                "receivedAt": received_at,
                "dedupeKey": format!("dori:{id}"),
            });
            match self.add(&input) {
                Ok((_, true)) => duplicates += 1,
                Ok((_, false)) => added += 1,
                Err(_) => skipped += 1,
            }
        }
        Ok(json!({
            "type": "inbound_sync",
            "ok": true,
            "added": added,
            "duplicates": duplicates,
            "skipped": skipped,
            "inbound": self.list(),
            "unread": self.unread(),
        }))
    }
}

/// How a Dori role reads in the status summary and bot record: a role is only called active
/// while the supervisor heartbeat is fresh; otherwise it is merely configured or not set.
pub fn role_state(assigned: bool, supervisor_up: bool) -> &'static str {
    match (assigned, supervisor_up) {
        (false, _) => "not_set",
        (true, true) => "active",
        (true, false) => "configured",
    }
}

/// The supervisor state without exposing its pid or unit list.
pub fn supervisor_state(up: bool, has_pid: bool) -> &'static str {
    if up {
        "up"
    } else if has_pid {
        "stale"
    } else {
        "down"
    }
}

fn dori_summary(dori: &Value) -> String {
    let text =
        |value: &Value, key: &str| value.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let num = |value: &Value, key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
    let supervisor = dori.get("supervisor").cloned().unwrap_or(Value::Null);
    let lanes = dori.get("lanes").cloned().unwrap_or(Value::Null);
    let backlog = dori.get("backlog").cloned().unwrap_or(Value::Null);
    let approvals = dori.get("approvals").cloned().unwrap_or(Value::Null);
    let up = supervisor.get("up").and_then(Value::as_bool).unwrap_or(false);
    let has_pid = supervisor.get("pid").and_then(Value::as_u64).is_some();
    let role = |key: &str| role_state(!text(dori, key).is_empty(), up);
    let role_words = |role: &str, state: &str| match state {
        "active" => format!("{role} active"),
        "configured" => format!("{role} configured"),
        _ => format!("{role} not set"),
    };
    let supervisor_word = match supervisor_state(up, has_pid) {
        "up" => "Supervisor up",
        "stale" => "Supervisor stale",
        _ => "Supervisor down",
    };
    let mut backlog_line = format!("Backlog {} open", num(&backlog, "open"));
    let decide = num(&backlog, "decide");
    if decide > 0 {
        backlog_line.push_str(&format!(" · {decide} to decide"));
    }
    let pending = num(&approvals, "pending");
    let mut approvals_line = format!("Approvals {pending} pending");
    let approval_names: Vec<String> = approvals
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("runId").and_then(Value::as_str))
        .take(3)
        .map(str::to_string)
        .collect();
    if !approval_names.is_empty() {
        approvals_line.push_str(&format!(" ({})", approval_names.join(", ")));
    }
    let mut lines = vec![
        format!(
            "{} · {} · {supervisor_word}",
            role_words("Lead", role("lead")),
            role_words("Duty", role("duty"))
        ),
        format!("Lanes {} open of {} · {backlog_line}", num(&lanes, "open"), num(&lanes, "total")),
        format!("{approvals_line} · Inbound files {}", num(dori, "inboundFiles")),
    ];
    let backlog_names: Vec<String> = backlog
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            let decide = item
                .get("decision")
                .and_then(Value::as_str)
                .is_some_and(|decision| !decision.trim().is_empty());
            Some(if decide { format!("{id} (to decide)") } else { id.to_string() })
        })
        .take(4)
        .collect();
    if !backlog_names.is_empty() {
        lines.push(format!("Open backlog · {}", backlog_names.join(", ")));
    }
    let mut summary = String::from("Dori status");
    for line in lines {
        summary.push('\n');
        summary.push_str(&line);
    }
    summary
}

fn iso_from_ms(ms: i64) -> String {
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:03}Z", rem % 1000)
}

fn iso_from_system(at: SystemTime) -> String {
    let ms = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:03}Z", rem % 1000)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (y + (month <= 2) as i64, month, day)
}

/// Parses `YYYY-MM-DDTHH:MM:SS(.fff)?Z` (UTC) to unix milliseconds.
fn parse_iso_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> { text.get(range)?.parse().ok() };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let fraction = if bytes.get(19) == Some(&b'.') {
        let rest = &text[20..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            0
        } else {
            let mut ms = digits.chars().take(3).collect::<String>();
            while ms.len() < 3 {
                ms.push('0');
            }
            ms.parse::<i64>().ok()?
        }
    } else {
        0
    };
    let days = days_from_civil(year, month, day);
    let ms = days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1000 + fraction;
    u64::try_from(ms).ok()
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helmr-inbound-{name}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn inbound_dedupes_and_moves_new_seen_answered() {
        let dir = temp("flow");
        let mut store = BotStore::new(&dir, dir.join("dori"), "dori".into(), None);
        let input = json!({
            "source": "paired-device",
            "channel": "paired-device",
            "sender": "peer",
            "text": "hello\u{0007} world",
            "dedupeKey": "paired:dev:1",
        });
        let (row, duplicate) = store.add(&input).unwrap();
        assert!(!duplicate);
        assert_eq!(row["status"], "new");
        assert_eq!(row["text"], "hello world");
        assert_eq!(store.unread(), 1);
        let (_, duplicate) = store.add(&input).unwrap();
        assert!(duplicate);
        assert_eq!(store.list().len(), 1);

        let seen = store.mark_seen(row["id"].as_str().unwrap()).unwrap();
        assert_eq!(seen["status"], "seen");
        assert_eq!(store.unread(), 0);
        let answered = store
            .mark_reply(row["id"].as_str().unwrap(), "ok", "reply", "delivered", None)
            .unwrap();
        assert_eq!(answered["status"], "answered");
        assert_eq!(answered["reply"], "ok");

        // A model restart sees the same records.
        let mut reopened = BotStore::new(&dir, dir.join("dori"), "dori".into(), None);
        assert_eq!(reopened.list().len(), 1);
        assert_eq!(reopened.list()[0]["status"], "answered");
        assert!(reopened.add(&input).unwrap().1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inbound_rejects_empty_oversize_and_marks_ignored() {
        let dir = temp("caps");
        let mut store = BotStore::new(&dir, dir.join("dori"), "dori".into(), None);
        assert!(store.add(&json!({"source":"helmr","text":" "})).is_err());
        let huge = "x".repeat(MAX_TEXT_CHARS + 1);
        assert!(store.add(&json!({"source":"helmr","text":huge})).is_err());
        let (row, _) = store
            .add(&json!({"source":"helmr","channel":"local","sender":"me","text":"noted"}))
            .unwrap();
        let ignored = store.mark_ignored(row["id"].as_str().unwrap()).unwrap();
        assert_eq!(ignored["status"], "ignored");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dori_status_and_inbound_sync_read_state_without_writing_it() {
        let dir = temp("dori");
        let home = dir.join("dori-home");
        fs::create_dir_all(home.join("state/inbound")).unwrap();
        fs::create_dir_all(home.join("lanes")).unwrap();
        fs::create_dir_all(home.join("backlog")).unwrap();
        fs::write(home.join("roles.json"), r#"{"lead":"hc:t1","duty":"hc:t2"}"#).unwrap();
        fs::write(home.join("config.json"), r#"{"runtime":"hc"}"#).unwrap();
        fs::write(
            home.join("state/supervisor.json"),
            r#"{"pid":9,"units":[{"name":"duty"},{"name":"loop"}]}"#,
        )
        .unwrap();
        fs::write(home.join("state/supervisor-heartbeat"), "2026-12-27T00:00:00.000Z").unwrap();
        fs::write(
            home.join("lanes/a.json"),
            r#"{"key":"a","title":"A","status":"working","createdAt":1700000000000,"lastActivityAt":1700000500000,"closedAt":null}"#,
        )
        .unwrap();
        fs::write(
            home.join("lanes/b.json"),
            r#"{"key":"b","title":"B done","status":"done","createdAt":1700000001000,"lastActivityAt":1700000100000,"closedAt":1700000200000}"#,
        )
        .unwrap();
        fs::write(
            home.join("backlog/b.json"),
            r#"{"id":"b","title":"B","status":"open","decision":"pick one"}"#,
        )
        .unwrap();
        fs::write(
            home.join("state/sop-runs.json"),
            r#"{"runs":[{"runId":"r1","sop":"s","bundle":"b","gate":{"state":"pending","node":"approve"}}]}"#,
        )
        .unwrap();
        fs::write(
            home.join("state/inbound/123.json"),
            r#"{"id":"123","channel":"456","username":"lee","timestamp":"2026-12-27T01:02:03.004Z","content":"real inbound"}"#,
        )
        .unwrap();
        let mut store = BotStore::new(&dir, home.clone(), "dori".into(), None);
        let status = store.dori_status();
        assert_eq!(status["dori"]["lead"], "hc:t1");
        assert_eq!(status["dori"]["lanes"]["open"], 1);
        assert_eq!(status["dori"]["lanes"]["total"], 2);
        let recent = status["dori"]["lanes"]["recent"].as_array().expect("recent lanes");
        assert_eq!(recent.len(), 2, "both real lanes are listed for details");
        assert_eq!(recent[0]["key"], "a", "open lanes come first");
        assert_eq!(recent[0]["title"], "A");
        assert_eq!(recent[0]["status"], "working");
        assert_eq!(recent[0]["createdAt"], 1_700_000_000_000u64);
        assert_eq!(recent[0]["lastActivityAt"], 1_700_000_500_000u64);
        assert_eq!(recent[0]["open"], true);
        assert_eq!(recent[1]["key"], "b");
        assert_eq!(recent[1]["open"], false);
        assert_eq!(status["dori"]["backlog"]["decide"], 1);
        assert_eq!(status["dori"]["approvals"]["pending"], 1);
        assert_eq!(status["dori"]["inboundFiles"], 1);
        let summary = status["summary"].as_str().unwrap();
        assert!(summary.starts_with("Dori status\n"), "heading without runtime: {summary}");
        assert!(summary.contains("Lead active") && summary.contains("Duty active"));
        assert!(summary.contains("Supervisor up"));
        assert!(summary.contains("Approvals 1 pending"));
        assert!(summary.contains("Open backlog · b (to decide)"));
        assert!(!summary.contains("hc:t1") && !summary.contains("hc:t2"), "transport ids hidden");
        assert!(!summary.contains("pid") && !summary.contains("units"), "diagnostics hidden");
        assert!(!summary.contains("\n- "), "no bullet diagnostic dump");
        assert_eq!(status["inbound"]["inbound"].as_array().map(Vec::len), Some(0));

        let synced = store.sync_dori_inbound(None).unwrap();
        assert_eq!(synced["added"], 1);
        let rows = store.list();
        assert_eq!(rows[0]["source"], "dori");
        assert_eq!(rows[0]["sender"], "lee");
        assert_eq!(rows[0]["text"], "real inbound");
        assert_eq!(rows[0]["receivedAt"], 1798333323004u64);
        assert_eq!(store.sync_dori_inbound(None).unwrap()["duplicates"], 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dori_activity_and_skills_read_real_dori_state_without_writing() {
        let dir = temp("details");
        let home = dir.join("dori-home");
        fs::create_dir_all(home.join("loop/runs")).unwrap();
        fs::create_dir_all(home.join("src/skills/dori-mode")).unwrap();
        fs::create_dir_all(home.join("src/skills/pstack/make-bot-ui")).unwrap();
        fs::write(
            home.join("loop/runs/2026-12-28T10-32-31Z.json"),
            r#"{"at":2000,"started":["lane-b"],"held":[]}"#,
        )
        .unwrap();
        fs::write(
            home.join("loop/runs/2026-12-28T11-32-31Z.json"),
            r#"{"at":3000,"started":[],"held":[]}"#,
        )
        .unwrap();
        fs::write(
            home.join("src/skills/dori-mode/SKILL.md"),
            "---\nname: dori-mode\ndescription: >-\n  Always-on\n  messenger agent.\n---\n# Dori\n",
        )
        .unwrap();
        fs::write(
            home.join("src/skills/pstack/make-bot-ui/SKILL.md"),
            "---\nname: make-bot-ui\ndescription: Build a bot UI\n---\n",
        )
        .unwrap();
        let store = BotStore::new(&dir, home.clone(), "dori".into(), None);

        let activity = store.dori_activity(5);
        let runs = activity["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0]["at"], 3000, "newest loop run first");
        assert_eq!(runs[1]["started"][0], "lane-b");
        assert_eq!(store.dori_activity(1)["runs"].as_array().unwrap().len(), 1);

        let skills = store.dori_skills();
        let list = skills["skills"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        let dori = list.iter().find(|skill| skill["name"] == "dori-mode").unwrap();
        assert_eq!(dori["description"], "Always-on messenger agent.");
        assert!(dori["path"].as_str().unwrap().ends_with("SKILL.md"));
        let ui = list.iter().find(|skill| skill["name"] == "make-bot-ui").unwrap();
        assert_eq!(ui["description"], "Build a bot UI");

        let empty =
            BotStore::new(&dir.join("state-empty"), dir.join("missing-home"), "dori".into(), None);
        assert!(empty.dori_activity(5)["runs"].as_array().unwrap().is_empty());
        assert!(empty.dori_skills()["skills"].as_array().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn helmr_inbound_writes_dori_record_helper_payload_and_applies_reply() {
        let dir = temp("m18");
        let dori = dir.join("dori-home");
        fs::create_dir_all(dori.join("state/inbound")).unwrap();
        fs::write(dori.join("roles.json"), r#"{"lead":"herdr:w9:p9"}"#).unwrap();
        let mut store = BotStore::new(&dir, dori.clone(), "dori".into(), None);
        assert_eq!(store.effective_target().as_deref(), Some("lead"));

        let (row, duplicate) = store.add_helmr_chat("Hello\u{0007}  Dori", Some("m1")).unwrap();
        assert!(!duplicate);
        let id = row["id"].as_str().unwrap().to_string();
        assert_eq!(row["source"], "helmr");
        assert_eq!(row["channel"], "helmr");
        assert_eq!(row["sender"], "You");
        assert_eq!(row["text"], "Hello Dori");
        assert_eq!(row["status"], "seen");
        let (same_id, duplicate_id) = store.add_helmr_chat("Hello Dori", Some("m1")).unwrap();
        assert!(duplicate_id && same_id["id"] == row["id"]);
        let (_, duplicate_text) = store.add_helmr_chat("Hello Dori", Some("m2")).unwrap();
        assert!(duplicate_text);
        assert_eq!(store.list().len(), 1);
        assert!(store.add_helmr_chat(&"x".repeat(MAX_TEXT_CHARS + 1), None).is_err());

        let path = store.write_dori_inbound(&row).unwrap();
        assert_eq!(path, dori.join("state/inbound").join(format!("{id}.json")));
        let dori_record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(dori_record["channel"], "helmr");
        assert_eq!(dori_record["author"], "helmr");
        assert_eq!(dori_record["username"], "HelmR");
        assert_eq!(dori_record["content"], "Hello Dori");
        assert_eq!(dori_record["attachments"], json!([]));
        assert!(dori_record["replyTo"].is_null());
        let stamp = dori_record["timestamp"].as_str().unwrap();
        assert!(stamp.starts_with("20") && stamp.ends_with('Z'), "ISO timestamp: {stamp}");
        assert!(parse_iso_ms(stamp).is_some(), "timestamp parses: {stamp}");

        let helper = store.ensure_reply_helper().unwrap();
        let helper_text = fs::read_to_string(&helper).unwrap();
        assert!(helper_text.contains("dori-replies.jsonl"));
        assert!(!helper_text.contains("C:") && !helper_text.contains(&*dir.to_string_lossy()));
        let payload = store.dori_push_payload(&row, &path, &helper).unwrap();
        assert!(
            payload.starts_with(&format!(
                "[INBOUND helmr] channel=helmr msg={id} from=HelmR reply_to="
            ))
        );
        assert!(payload.contains("\nHello Dori\nReply with: bun \""));
        assert!(payload.contains(&format!(
            "{}\" {id} \"<reply text>\"",
            helper.to_string_lossy().replace('\\', "/")
        )));
        let pushed = store.set_push_status(&id, "queued", None).unwrap();
        assert_eq!(pushed["doriPushStatus"], "queued");

        let entry = json!({
            "replyId": "reply-1",
            "inboundId": id,
            "text": "Dori reply text",
            "at": 123,
        });
        let applied = store.apply_reply_entry(&entry).unwrap().unwrap();
        assert_eq!(applied.text, "Dori reply text");
        let updated = applied.row.unwrap();
        assert_eq!(updated["status"], "answered");
        assert_eq!(updated["replyStatus"], "delivered");
        assert_eq!(updated["reply"], "Dori reply text");
        // Same reply id in a duplicate/outbox replay is ignored, and processed ids persist.
        assert!(store.apply_reply_entry(&entry).unwrap().is_none());
        let mut reopened = BotStore::new(&dir, dori.clone(), "dori".into(), None);
        assert!(reopened.apply_reply_entry(&entry).unwrap().is_none());
        let row = reopened.get(&id).unwrap();
        assert_eq!(row["status"], "answered");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dori_sync_skips_helmr_own_inbound_files() {
        let dir = temp("m18sync");
        let dori = dir.join("dori-home");
        fs::create_dir_all(dori.join("state/inbound")).unwrap();
        fs::write(dori.join("roles.json"), r#"{"lead":"herdr:w9:p9"}"#).unwrap();
        fs::write(
            dori.join("state/inbound/discord-1.json"),
            r#"{"id":"discord-1","channel":"123","username":"lee","timestamp":"2026-12-27T01:02:03.004Z","content":"from discord"}"#,
        )
        .unwrap();
        fs::write(
            dori.join("state/inbound/helmr-1.json"),
            r#"{"id":"helmr-1","channel":"helmr","author":"helmr","username":"HelmR","timestamp":"2026-12-27T01:02:04.000Z","content":"from helmr"}"#,
        )
        .unwrap();
        let mut store = BotStore::new(&dir, dori, "dori".into(), None);
        let synced = store.sync_dori_inbound(None).unwrap();
        assert_eq!(synced["added"], 1);
        let rows = store.list();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["text"], "from discord");
        assert_eq!(store.reply_outbox_entries().len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dori_push_failure_is_recorded_and_never_fabricates_a_reply() {
        let dir = temp("pushfail");
        let dori = dir.join("dori-home");
        fs::create_dir_all(dori.join("state/inbound")).unwrap();
        fs::write(dori.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let missing_bin = dori.join("missing-dori.exe");
        let mut store = BotStore::new(
            &dir,
            dori.clone(),
            missing_bin.to_string_lossy().into_owned(),
            Some("lead".into()),
        );
        assert_eq!(store.effective_target().as_deref(), Some("lead"));
        let (row, duplicate) = store.add_helmr_chat("Offline ping", Some("m-offline")).unwrap();
        assert!(!duplicate);
        let id = row["id"].as_str().unwrap().to_string();
        let helper = store.ensure_reply_helper().unwrap();
        let path = store.write_dori_inbound(&row).unwrap();
        let payload = store.dori_push_payload(&row, &path, &helper).unwrap();
        let why = match store.push_helmr_inbound(&payload) {
            DoriRoute::Failed(why) => why,
            other => panic!("missing dori CLI must fail honestly, got {other:?}"),
        };
        assert!(why.contains("could not run"), "failure reason names the missing CLI: {why}");
        let failed = store.set_push_status(&id, "failed", Some(&why)).unwrap();
        assert_eq!(failed["doriPushStatus"], "failed");
        assert_eq!(failed["doriPushError"], json!(why));

        // Restart: the failed push stays failed and no reply/answer is fabricated.
        let reopened = BotStore::new(
            &dir,
            dori.clone(),
            missing_bin.to_string_lossy().into_owned(),
            Some("lead".into()),
        );
        let stored = reopened.get(&id).unwrap();
        assert_eq!(stored["status"], "seen");
        assert_eq!(stored["doriPushStatus"], "failed");
        assert!(stored["reply"].is_null() && stored["replyStatus"].is_null());
        assert!(reopened.reply_outbox_entries().is_empty());
        assert!(!dori.join("inbox").exists(), "no inbox line written when the CLI cannot run");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn late_helper_reply_applies_after_restart_and_dedupes_its_outbox_line() {
        let dir = temp("late");
        let dori = dir.join("dori-home");
        fs::create_dir_all(dori.join("state/inbound")).unwrap();
        fs::write(dori.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let mut store = BotStore::new(&dir, dori.clone(), "dori".into(), Some("lead".into()));
        let (row, _) = store.add_helmr_chat("Late reply", Some("m-late")).unwrap();
        let id = row["id"].as_str().unwrap().to_string();
        let helper = store.ensure_reply_helper().unwrap();
        let path = store.write_dori_inbound(&row).unwrap();
        let payload = store.dori_push_payload(&row, &path, &helper).unwrap();
        assert!(payload.contains(&format!("{id} \"<reply text>\"")));
        drop(store); // the host is down while Dori runs the helper

        let entry = json!({
            "replyId": format!("{id}-1"),
            "inboundId": id,
            "text": "HELMR_LIVE_OK",
            "at": 1_790_000_000_000u64,
            "source": "helmr-reply-helper",
        });
        let line = serde_json::to_string(&entry).unwrap();
        fs::write(dir.join("dori-replies.jsonl"), format!("{line}\n{line}\n")).unwrap();

        let mut reopened = BotStore::new(&dir, dori.clone(), "dori".into(), Some("lead".into()));
        let entries = reopened.reply_outbox_entries();
        assert_eq!(entries.len(), 2, "both identical helper lines are read");
        let first = reopened.apply_reply_entry(&entries[0]).unwrap().unwrap();
        let answered = first.row.as_ref().unwrap();
        assert_eq!(answered["status"], "answered");
        assert_eq!(answered["replyStatus"], "delivered");
        assert_eq!(answered["reply"], "HELMR_LIVE_OK");
        assert!(
            reopened.apply_reply_entry(&entries[1]).unwrap().is_none(),
            "duplicate outbox line is ignored"
        );
        let stored = reopened.get(&id).unwrap();
        assert_eq!(stored["reply"], "HELMR_LIVE_OK");
        assert_eq!(stored["replyStatus"], "delivered");

        // A second restart still remembers the processed reply id.
        let mut third = BotStore::new(&dir, dori, "dori".into(), Some("lead".into()));
        assert!(third.apply_reply_entry(&entries[0]).unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_helper_reply_with_a_new_reply_id_keeps_the_first_reply() {
        let dir = temp("answered-once");
        let dori = dir.join("dori-home");
        fs::create_dir_all(dori.join("state/inbound")).unwrap();
        fs::write(dori.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let mut store = BotStore::new(&dir, dori.clone(), "dori".into(), Some("lead".into()));
        let (row, _) = store.add_helmr_chat("One question", Some("m-once")).unwrap();
        let id = row["id"].as_str().unwrap().to_string();
        let first = json!({
            "replyId": "reply-first",
            "inboundId": id,
            "text": "First answer",
            "at": 1_790_000_000_000u64,
        });
        let second = json!({
            "replyId": "reply-second",
            "inboundId": id,
            "text": "Second answer",
            "at": 1_790_000_000_500u64,
        });
        let applied = store.apply_reply_entry(&first).unwrap().expect("first reply applies");
        assert_eq!(applied.row.unwrap()["reply"], "First answer");
        assert!(
            store.apply_reply_entry(&second).unwrap().is_none(),
            "a fresh replyId for an already-answered inbound is ignored"
        );
        let stored = store.get(&id).unwrap();
        assert_eq!(stored["status"], "answered");
        assert_eq!(stored["reply"], "First answer");
        assert_eq!(stored["repliedAt"], 1_790_000_000_000u64);
        // The ignored reply id is remembered too, so a replay after restart stays a no-op.
        let mut reopened = BotStore::new(&dir, dori.clone(), "dori".into(), Some("lead".into()));
        assert!(reopened.apply_reply_entry(&second).unwrap().is_none());
        assert_eq!(reopened.get(&id).unwrap()["reply"], "First answer");

        // An ignored inbound keeps its status and gets no helper reply either.
        let (row2, _) = store.add_helmr_chat("Ignore me", Some("m-ignored")).unwrap();
        let ignored_id = row2["id"].as_str().unwrap().to_string();
        store.mark_ignored(&ignored_id).unwrap();
        let late = json!({
            "replyId": "reply-ignored",
            "inboundId": ignored_id,
            "text": "Should not stick",
            "at": 1_790_000_000_900u64,
        });
        assert!(
            store.apply_reply_entry(&late).unwrap().is_none(),
            "an ignored inbound accepts no helper reply"
        );
        let stored_ignored = store.get(&ignored_id).unwrap();
        assert_eq!(stored_ignored["status"], "ignored");
        assert!(stored_ignored["reply"].is_null());
        let _ = fs::remove_dir_all(&dir);
    }
}
