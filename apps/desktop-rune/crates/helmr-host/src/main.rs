//! HelmR's minimal vertical-slice host.
//!
//! The host owns the thread list and drives the real `omo` CLI over its JSONL RPC mode
//! (`omo --mode rpc`). The Rune UI talks to it over a localhost-only, newline-delimited JSON
//! TCP protocol. Threads are stored under `--state-dir`; the OmO process is given its own
//! isolated agent directory so no existing OmO/Dori sessions or settings are touched.
//!
//! `--fixture` swaps the real engine for a deterministic local streamer so the UI transport
//! can be tested without a model call. Everything else (threads, protocol, UI) is identical.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod device_pair;
mod forge;
mod git_permissions;
mod git_support;
mod github;
mod gitlab;
mod inbound;
mod logger;
mod projects;
mod remote_status;
mod secure_fs;
mod terminal;
mod usage_report;
mod workspace;
mod worktree;

#[cfg(test)]
mod git_permissions_tests;

const DEFAULT_ADDR: &str = "127.0.0.1:3765";
const DEFAULT_PROVIDER: &str = "opencode-go";
const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";

// ---------------------------------------------------------------------------------------------
// Arguments

#[derive(Clone)]
struct Options {
    addr: String,
    state_dir: PathBuf,
    cwd: PathBuf,
    fixture: bool,
    omo_bin: String,
    omo_agent_dir: Option<PathBuf>,
    provider: String,
    model: String,
    permission_preset: Option<String>,
    exit_on_stdin_eof: bool,
    no_seed_thread: bool,
    dori_home: PathBuf,
    dori_bin: String,
    dori_bridge_target: Option<String>,
    dori_send_timeout: Duration,
    human_token: Option<String>,
    bot_tokens: Vec<(String, String)>,
}

fn print_help() {
    println!(
        "helmr-host: local thread host for the HelmR Rune slice\n\
         \n\
         Usage: helmr-host [options]\n\
         \n\
         Options:\n\
           --addr <host:port>       Listen address (default 127.0.0.1:3765; env HELMR_HOST_ADDR)\n\
           --state-dir <dir>        Host state directory (threads.json; default temp/helmr-host)\n\
           --cwd <dir>              Project/working directory shown in the UI and given to OmO\n\
           --fixture                Use the deterministic fixture engine instead of real OmO\n\
           --omo-bin <path>         OmO executable (default: omo from PATH)\n\
           --omo-agent-dir <dir>    Isolated OmO agent dir (default: <state-dir>/omo-agent)\n\
           --provider <name>        OmO provider (default {DEFAULT_PROVIDER})\n\
           --model <pattern>        OmO model (default {DEFAULT_MODEL})\n\
           --permission-preset <p>  OmO permission preset for the engine (e.g. read-only, ask)\n\
           --exit-on-stdin-eof     Exit when the parent closes this process's stdin (managed child)\n\
           --no-seed-thread         Start with no threads; create them through create_thread\n\
           --dori-home <dir>        Dori state read-only source (default HELMR_DORI_HOME/DORI_HOME/~/.dori)\n\
           --dori-bin <path>        Dori CLI used for the optional outbound bridge (default dori)\n\
           --dori-bridge-target <t> Override target for Dori CLI sends (default: lead when Dori home exists)\n\
           --help                   Show this help\n\
         \n\
         Connection tokens are read from the environment only:\n\
           HELMR_HOST_HUMAN_TOKEN   Authenticates a connection as the local human owner\n\
           HELMR_HOST_BOT_TOKENS    Comma-separated <actor>=<token> bot connection tokens"
    );
}

fn scrub_host_token_env() {
    unsafe {
        std::env::remove_var("HELMR_HOST_HUMAN_TOKEN");
        std::env::remove_var("HELMR_HOST_TOKEN");
        std::env::remove_var("HELMR_HOST_BOT_TOKENS");
        std::env::remove_var("HELMR_T3_TOKEN");
        std::env::remove_var("T3_TOKEN");
        std::env::remove_var("T3_URL");
    }
}

fn parse_bot_token(spec: &str) -> Result<(String, String), String> {
    let Some((actor, token)) = spec.split_once('=') else {
        return Err("bot token expects <actor>=<token>".into());
    };
    let actor = actor.trim();
    if actor.is_empty()
        || token.is_empty()
        || actor == git_permissions::HUMAN_ACTOR
        || actor == git_permissions::ANONYMOUS_ACTOR
    {
        return Err("bot token needs a non-human actor and a token".into());
    }
    Ok((actor.to_string(), token.to_string()))
}

fn parse_bot_tokens(spec: &str) -> Result<Vec<(String, String)>, String> {
    spec.split(',').map(str::trim).filter(|item| !item.is_empty()).map(parse_bot_token).collect()
}

fn args_request_help(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

fn default_host_addr(env: Option<String>) -> String {
    env.filter(|value| !value.trim().is_empty()).unwrap_or_else(|| DEFAULT_ADDR.to_string())
}

fn parse_args() -> Result<Options, String> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if args_request_help(&raw_args) {
        print_help();
        std::process::exit(0);
    }
    let mut opts = Options {
        addr: default_host_addr(std::env::var("HELMR_HOST_ADDR").ok()),
        state_dir: std::env::temp_dir().join("helmr-host"),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        fixture: false,
        omo_bin: std::env::var("HELMR_OMO_BIN").unwrap_or_else(|_| "omo".into()),
        omo_agent_dir: std::env::var_os("HELMR_OMO_AGENT_DIR").map(PathBuf::from),
        provider: std::env::var("HELMR_OMO_PROVIDER").unwrap_or_else(|_| DEFAULT_PROVIDER.into()),
        model: std::env::var("HELMR_OMO_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into()),
        permission_preset: std::env::var("HELMR_OMO_PERMISSION_PRESET").ok(),
        exit_on_stdin_eof: false,
        no_seed_thread: std::env::var_os("HELMR_NO_SEED_THREAD").is_some(),
        dori_home: std::env::var_os("HELMR_DORI_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(inbound::default_dori_home),
        dori_bin: std::env::var("HELMR_DORI_BIN").unwrap_or_else(|_| "dori".into()),
        dori_bridge_target: std::env::var("HELMR_DORI_BRIDGE_TARGET")
            .ok()
            .filter(|value| !value.trim().is_empty()),
        dori_send_timeout: inbound::DORI_SEND_TIMEOUT,
        human_token: std::env::var("HELMR_HOST_HUMAN_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty()),
        bot_tokens: std::env::var("HELMR_HOST_BOT_TOKENS")
            .ok()
            .map(|value| parse_bot_tokens(&value))
            .transpose()?
            .unwrap_or_default(),
    };
    let mut args = raw_args.into_iter();
    while let Some(arg) = args.next() {
        let mut take = |name: &str| -> Result<String, String> {
            args.next().ok_or_else(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--addr" => opts.addr = take("--addr")?,
            "--state-dir" => opts.state_dir = PathBuf::from(take("--state-dir")?),
            "--cwd" => opts.cwd = PathBuf::from(take("--cwd")?),
            "--fixture" => opts.fixture = true,
            "--omo-bin" => opts.omo_bin = take("--omo-bin")?,
            "--omo-agent-dir" => opts.omo_agent_dir = Some(PathBuf::from(take("--omo-agent-dir")?)),
            "--provider" => opts.provider = take("--provider")?,
            "--model" => opts.model = take("--model")?,
            "--permission-preset" => opts.permission_preset = Some(take("--permission-preset")?),
            "--exit-on-stdin-eof" => opts.exit_on_stdin_eof = true,
            "--no-seed-thread" => opts.no_seed_thread = true,
            "--dori-home" => opts.dori_home = PathBuf::from(take("--dori-home")?),
            "--dori-bin" => opts.dori_bin = take("--dori-bin")?,
            "--dori-bridge-target" => opts.dori_bridge_target = Some(take("--dori-bridge-target")?),
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    opts.cwd = std::fs::canonicalize(&opts.cwd).unwrap_or(opts.cwd);
    Ok(opts)
}

// ---------------------------------------------------------------------------------------------
// State

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Message {
    role: String,
    text: String,
    #[serde(default)]
    input_intent: Option<String>,
    /// When the message was written, in unix milliseconds (0 for files from older builds).
    #[serde(default)]
    at: u64,
    /// Stable message id (assigned on load for files written before ids existed).
    #[serde(default)]
    id: String,
    /// The root message this message is a thread reply to; `None` for main-timeline messages.
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct QueuedTurn {
    message_id: String,
    text: String,
    #[serde(default)]
    attachments: Vec<Value>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    runtime_mode: Option<String>,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    omo_queued_id: Option<String>,
    #[serde(default)]
    omo_client_message_id: Option<String>,
    #[serde(default)]
    revision: Option<u64>,
    #[serde(default)]
    enqueue_order: Option<i64>,
    /// A queue entry held behind a stop or failure until the user resumes the queue.
    #[serde(default)]
    held: bool,
}

impl QueuedTurn {
    fn public_json(&self) -> Value {
        json!({
            "messageId": self.message_id,
            "text": self.text,
            "attachments": self.attachments,
            "provider": self.provider,
            "model": self.model,
            "runtimeMode": self.runtime_mode,
            "createdAt": self.created_at,
            "queueHeld": self.held,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Thread {
    id: String,
    title: String,
    updated_at: u64,
    #[serde(default)]
    messages: Vec<Message>,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    archived_at: Option<u64>,
    #[serde(default)]
    forked_from_thread_id: Option<String>,
    #[serde(default)]
    forked_from_run_id: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    runtime_mode: Option<String>,
    #[serde(default)]
    omo_session_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    worktree_path: Option<String>,
    #[serde(default)]
    base_ref: Option<String>,
    #[serde(default)]
    queued: Vec<QueuedTurn>,
    /// When the user last read this thread, in unix milliseconds.
    #[serde(default)]
    last_visited_at: Option<u64>,
    /// Per-message-thread read markers: parent message id -> last read time in unix ms.
    #[serde(default)]
    thread_reads: HashMap<String, u64>,
}

impl Thread {
    fn summary(&self) -> Value {
        let preview = self
            .messages
            .iter()
            .rev()
            .find(|m| m.parent_id.is_none() && !m.text.trim().is_empty())
            .map(|m| truncate_chars(&collapse_ws(&m.text), 72))
            .unwrap_or_default();
        json!({
            "id": self.id,
            "title": self.title,
            "status": if self.running { "running" } else { "idle" },
            "preview": preview,
            "updatedAt": self.updated_at,
            "lastVisitedAt": self.last_visited_at,
            "archivedAt": self.archived_at,
            "forkedFromThreadId": self.forked_from_thread_id,
            "forkedFromRunId": self.forked_from_run_id,
            "provider": self.provider,
            "model": self.model,
            "runtimeMode": self.runtime_mode,
            "projectId": self.project_id,
            "branch": self.branch,
            "worktreePath": self.worktree_path,
            "queued": self.queued.iter().map(QueuedTurn::public_json).collect::<Vec<_>>(),
        })
    }

    fn detail(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "status": if self.running { "running" } else { "idle" },
            "updatedAt": self.updated_at,
            "lastVisitedAt": self.last_visited_at,
            "archivedAt": self.archived_at,
            "forkedFromThreadId": self.forked_from_thread_id,
            "forkedFromRunId": self.forked_from_run_id,
            "provider": self.provider,
            "model": self.model,
            "runtimeMode": self.runtime_mode,
            "projectId": self.project_id,
            "branch": self.branch,
            "worktreePath": self.worktree_path,
            "queued": self.queued.iter().map(QueuedTurn::public_json).collect::<Vec<_>>(),
            "threadReads": self.thread_reads,
            "messages": self.messages.iter().map(|message| json!({
                "id": message.id,
                "parentId": message.parent_id,
                "role": message.role,
                "text": message.text,
                "inputIntent": message.input_intent,
                "at": message.at,
            })).collect::<Vec<_>>(),
        })
    }
}

const CLIENT_QUEUE_MAX_ITEMS: usize = 1024;
const CLIENT_QUEUE_MAX_BYTES: usize = 2 * 1024 * 1024;
const CLIENT_DIRECT_MAX_ITEMS: usize = 128;
const CLIENT_DIRECT_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
enum Outbound {
    Line(Arc<str>),
    TextDelta { thread_id: String, delta: String },
    TerminalOutput { thread_id: String, terminal_id: String, data: String, sequence: u64 },
    TerminalResync { thread_id: String, terminal_id: String },
}

impl Outbound {
    fn from_broadcast(value: &Value) -> Self {
        let kind = value.get("type").and_then(Value::as_str);
        if kind == Some("event")
            && let Some(event) = value.get("event")
            && event.get("type").and_then(Value::as_str) == Some("text_delta")
            && let Some(delta) = event.get("delta").and_then(Value::as_str)
            && let Some(thread_id) = value.get("threadId").and_then(Value::as_str)
        {
            return Self::TextDelta { thread_id: thread_id.to_string(), delta: delta.to_string() };
        }
        if kind == Some("terminal_event")
            && let Some(event) = value.get("event")
            && event.get("type").and_then(Value::as_str) == Some("output")
            && let Some(data) = event.get("data").and_then(Value::as_str)
            && let Some(thread_id) = value.get("threadId").and_then(Value::as_str)
            && let Some(terminal_id) = value.get("terminalId").and_then(Value::as_str)
        {
            return Self::TerminalOutput {
                thread_id: thread_id.to_string(),
                terminal_id: terminal_id.to_string(),
                data: data.to_string(),
                sequence: event.get("sequence").and_then(Value::as_u64).unwrap_or(0),
            };
        }
        Self::Line(Arc::from(serde_json::to_string(value).unwrap_or_default()))
    }

    fn size(&self) -> usize {
        match self {
            Self::Line(line) => line.len(),
            Self::TextDelta { thread_id, delta } => thread_id.len() + delta.len() + 64,
            Self::TerminalOutput { thread_id, terminal_id, data, .. } => {
                thread_id.len() + terminal_id.len() + data.len() + 96
            }
            Self::TerminalResync { thread_id, terminal_id } => {
                thread_id.len() + terminal_id.len() + 128
            }
        }
    }

    fn can_merge(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::TextDelta { thread_id: a, .. }, Self::TextDelta { thread_id: b, .. }) if a == b
        )
    }

    fn merged_extra(&self, other: &Self) -> Option<usize> {
        match (self, other) {
            (Self::TextDelta { thread_id: a, .. }, Self::TextDelta { thread_id: b, delta }) => {
                (a == b).then_some(delta.len())
            }
            _ => None,
        }
    }

    fn merge_from(&mut self, other: &Self) {
        if let (Self::TextDelta { delta, .. }, Self::TextDelta { delta: next, .. }) = (self, other)
        {
            delta.push_str(next);
        }
    }

    fn encode(&self) -> String {
        match self {
            Self::Line(line) => line.to_string(),
            Self::TextDelta { thread_id, delta } => serde_json::to_string(&json!({
                "type": "event",
                "threadId": thread_id,
                "event": { "type": "text_delta", "delta": delta },
            }))
            .unwrap_or_default(),
            Self::TerminalOutput { thread_id, terminal_id, data, sequence } => {
                serde_json::to_string(&json!({
                    "type": "terminal_event",
                    "threadId": thread_id,
                    "terminalId": terminal_id,
                    "event": { "type": "output", "data": data, "sequence": sequence },
                }))
                .unwrap_or_default()
            }
            Self::TerminalResync { thread_id, terminal_id } => serde_json::to_string(&json!({
                "type": "terminal_event",
                "threadId": thread_id,
                "terminalId": terminal_id,
                "event": { "type": "resync", "reason": "output_backlog_overflow" },
            }))
            .unwrap_or_default(),
        }
    }
}

struct ClientQueue {
    state: Mutex<ClientQueueState>,
    ready: Condvar,
    senders: AtomicUsize,
    shutdown: Mutex<Option<TcpStream>>,
}

#[derive(Clone)]
struct QueuedOutbound {
    item: Outbound,
    direct: bool,
}

struct ClientQueueState {
    items: VecDeque<QueuedOutbound>,
    bytes: usize,
    oversized_bytes: usize,
    resync_pending: HashSet<(String, String)>,
    closed: bool,
}

impl ClientQueueState {
    fn account_removed(&mut self, size: usize) {
        self.bytes = self.bytes.saturating_sub(size);
        if size > CLIENT_QUEUE_MAX_BYTES {
            self.oversized_bytes = self.oversized_bytes.saturating_sub(size);
        }
    }

    fn pop_merged(&mut self) -> Option<Outbound> {
        let mut current = self.items.pop_front()?;
        let current_size = current.item.size();
        self.account_removed(current_size);
        if let Outbound::TerminalResync { thread_id, terminal_id } = &current.item {
            self.resync_pending.remove(&(thread_id.clone(), terminal_id.clone()));
        }
        while let Some(next) = self.items.front() {
            if current.direct
                || next.direct
                || current_size > CLIENT_QUEUE_MAX_BYTES
                || next.item.size() > CLIENT_QUEUE_MAX_BYTES
                || !current.item.can_merge(&next.item)
            {
                break;
            }
            let Some(next) = self.items.pop_front() else { break };
            self.account_removed(next.item.size());
            current.item.merge_from(&next.item);
        }
        Some(current.item)
    }

    fn enqueue_resync(&mut self, thread_id: String, terminal_id: String) {
        if !self.resync_pending.insert((thread_id.clone(), terminal_id.clone())) {
            return;
        }
        let item = Outbound::TerminalResync { thread_id, terminal_id };
        let size = item.size();
        self.bytes = self.bytes.saturating_add(size);
        self.items.push_back(QueuedOutbound { item, direct: true });
    }

    fn push_direct(&mut self, item: Outbound) -> Option<Vec<(String, String)>> {
        let item_size = item.size();
        let item_oversized = item_size > CLIENT_QUEUE_MAX_BYTES;
        let direct_items = self.items.iter().filter(|entry| entry.direct).count();
        let direct_bytes: usize =
            self.items.iter().filter(|entry| entry.direct).map(|entry| entry.item.size()).sum();
        if direct_items >= CLIENT_DIRECT_MAX_ITEMS
            || (direct_items > 0
                && direct_bytes.saturating_add(item_size) > CLIENT_DIRECT_MAX_BYTES)
        {
            return None;
        }
        let mut resyncs = Vec::new();
        if item_oversized && self.oversized_bytes == 0 {
            self.bytes = self.bytes.saturating_add(item_size);
            self.oversized_bytes = item_size;
            self.items.push_back(QueuedOutbound { item, direct: true });
            return Some(resyncs);
        }
        loop {
            let backlog_bytes = self.bytes.saturating_sub(self.oversized_bytes);
            let over_bounds = self.items.len() >= CLIENT_QUEUE_MAX_ITEMS
                || backlog_bytes.saturating_add(item_size) > CLIENT_QUEUE_MAX_BYTES;
            if !over_bounds {
                break;
            }
            let Some(position) = self.items.iter().position(|entry| !entry.direct) else {
                break;
            };
            let Some(removed) = self.items.remove(position) else { break };
            self.account_removed(removed.item.size());
            if let Outbound::TerminalOutput { thread_id, terminal_id, .. } = &removed.item {
                let key = (thread_id.clone(), terminal_id.clone());
                if !resyncs.contains(&key) {
                    resyncs.push(key);
                }
            }
        }
        self.bytes = self.bytes.saturating_add(item_size);
        if item_oversized {
            self.oversized_bytes = self.oversized_bytes.saturating_add(item_size);
        }
        self.items.push_back(QueuedOutbound { item, direct: true });
        Some(resyncs)
    }

    fn push_broadcast(&mut self, item: Outbound) -> bool {
        let item_size = item.size();
        let item_oversized = item_size > CLIENT_QUEUE_MAX_BYTES;
        if item_oversized && self.oversized_bytes == 0 {
            self.bytes = self.bytes.saturating_add(item_size);
            self.oversized_bytes = item_size;
            self.items.push_back(QueuedOutbound { item, direct: false });
            return true;
        }
        let backlog_bytes = self.bytes.saturating_sub(self.oversized_bytes);
        let over_bounds = self.items.len() >= CLIENT_QUEUE_MAX_ITEMS
            || backlog_bytes.saturating_add(item_size) > CLIENT_QUEUE_MAX_BYTES;
        if over_bounds {
            let last_oversized =
                self.items.back().is_some_and(|last| last.item.size() > CLIENT_QUEUE_MAX_BYTES);
            let can_merge = !item_oversized
                && !last_oversized
                && self.items.back().is_some_and(|last| {
                    !last.direct
                        && last.item.merged_extra(&item).is_some_and(|extra| {
                            backlog_bytes.saturating_add(extra) <= CLIENT_QUEUE_MAX_BYTES
                        })
                });
            if can_merge {
                let Some(last) = self.items.back_mut() else { return false };
                let before = last.item.size();
                last.item.merge_from(&item);
                let after = last.item.size();
                self.bytes = self.bytes.saturating_sub(before).saturating_add(after);
                return true;
            }
            return false;
        }
        self.bytes = self.bytes.saturating_add(item_size);
        if item_oversized {
            self.oversized_bytes = self.oversized_bytes.saturating_add(item_size);
        }
        self.items.push_back(QueuedOutbound { item, direct: false });
        true
    }
}

impl ClientQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ClientQueueState {
                items: VecDeque::new(),
                bytes: 0,
                oversized_bytes: 0,
                resync_pending: HashSet::new(),
                closed: false,
            }),
            ready: Condvar::new(),
            senders: AtomicUsize::new(1),
            shutdown: Mutex::new(None),
        })
    }

    fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    fn set_shutdown_stream(&self, stream: TcpStream) {
        *self.shutdown.lock().unwrap_or_else(|p| p.into_inner()) = Some(stream);
    }

    fn shutdown_socket(&self) {
        let stream = self.shutdown.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(stream) = stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn push(&self, item: Outbound, direct: bool) -> bool {
        let resync_target = match &item {
            Outbound::TerminalOutput { thread_id, terminal_id, .. } => {
                Some((thread_id.clone(), terminal_id.clone()))
            }
            _ => None,
        };
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            drop(state);
            self.shutdown_socket();
            return false;
        }
        if direct {
            let Some(resyncs) = state.push_direct(item) else {
                state.closed = true;
                self.ready.notify_all();
                drop(state);
                self.shutdown_socket();
                return false;
            };
            for (thread_id, terminal_id) in resyncs {
                state.enqueue_resync(thread_id, terminal_id);
            }
            self.ready.notify_one();
            return true;
        }
        let accepted = state.push_broadcast(item);
        if accepted {
            self.ready.notify_one();
        } else if let Some((thread_id, terminal_id)) = resync_target {
            state.enqueue_resync(thread_id, terminal_id);
            self.ready.notify_one();
        }
        accepted
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        self.ready.notify_all();
    }

    fn recv_batch(&self) -> Option<Vec<String>> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if !state.items.is_empty() {
                break;
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).unwrap_or_else(|p| p.into_inner());
        }
        let mut batch = Vec::new();
        while batch.len() < 64 {
            let Some(item) = state.pop_merged() else { break };
            batch.push(item);
        }
        drop(state);
        Some(batch.iter().map(Outbound::encode).collect())
    }
}

struct ClientSender {
    queue: Arc<ClientQueue>,
}

impl Clone for ClientSender {
    fn clone(&self) -> Self {
        self.queue.senders.fetch_add(1, Ordering::SeqCst);
        Self { queue: Arc::clone(&self.queue) }
    }
}

impl Drop for ClientSender {
    fn drop(&mut self) {
        if self.queue.senders.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.queue.close();
        }
    }
}

impl ClientSender {
    fn channel() -> (Self, ClientReceiver) {
        let queue = ClientQueue::new();
        (Self { queue: Arc::clone(&queue) }, ClientReceiver { queue })
    }

    fn push(&self, item: Outbound) -> bool {
        self.queue.push(item, false)
    }

    fn is_closed(&self) -> bool {
        self.queue.is_closed()
    }

    fn set_shutdown_stream(&self, stream: TcpStream) {
        self.queue.set_shutdown_stream(stream);
    }

    #[cfg(test)]
    fn send_line(&self, line: String) -> bool {
        self.queue.push(Outbound::Line(Arc::from(line)), false)
    }

    fn send_response(&self, line: String) -> bool {
        self.queue.push(Outbound::Line(Arc::from(line)), true)
    }

    #[cfg(test)]
    fn pending(&self) -> (usize, usize) {
        let state = self.queue.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.items.len(), state.bytes)
    }
}

struct ClientReceiver {
    queue: Arc<ClientQueue>,
}

impl Drop for ClientReceiver {
    fn drop(&mut self) {
        self.queue.close();
    }
}

impl ClientReceiver {
    fn recv_batch(&self) -> Option<Vec<String>> {
        self.queue.recv_batch()
    }

    fn shutdown_socket(&self) {
        self.queue.shutdown_socket();
    }

    #[cfg(test)]
    fn recv_timeout(&self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        let mut state = self.queue.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if !state.items.is_empty() {
                break;
            }
            if state.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next, result) =
                self.queue.ready.wait_timeout(state, remaining).unwrap_or_else(|p| p.into_inner());
            state = next;
            if result.timed_out() && state.items.is_empty() {
                return None;
            }
        }
        state.pop_merged().map(|item| item.encode())
    }

    #[cfg(test)]
    fn try_recv(&self) -> Result<String, ()> {
        let mut state = self.queue.state.lock().unwrap_or_else(|p| p.into_inner());
        state.pop_merged().map(|item| item.encode()).ok_or(())
    }
}

struct ClientSink {
    id: u64,
    tx: ClientSender,
    human: Arc<AtomicBool>,
}

struct OmoProc {
    stdin: ChildStdin,
    child: Child,
    generation: u64,
}

struct FixtureRun {
    seq: u64,
    stop: Arc<AtomicBool>,
}

struct PendingDialog {
    id: String,
    method: String,
    /// The review card's version when this dialog carries one.
    version: Option<String>,
    /// The thread the dialog belongs to, so its accepted review history stays with that thread.
    thread_id: Option<String>,
    /// The dialog's questions, kept so the read-only review card can be rebuilt after a restart.
    questions: Value,
}

#[derive(Clone)]
struct PendingInput {
    id: String,
    mode: String,
    text: String,
    message_id: Option<String>,
}

#[derive(Clone)]
struct PendingPrompt {
    text: String,
    images: Vec<Value>,
    command_id: String,
    need_model: bool,
    need_preset: bool,
    target_provider: String,
    target_model: String,
    target_preset: String,
}

enum DoriChatStart {
    Immediate(Value),
    Ready(PreparedDoriChatSend),
}

struct PreparedDoriChatSend {
    inbound_id: String,
    message_id: Option<String>,
    parent_id: Option<String>,
    target: Option<String>,
    text: String,
    plan: Result<inbound::DoriSendPlan, String>,
}

impl PreparedDoriChatSend {
    fn pending_response(&self) -> Value {
        json!({
            "type": "dori_chat_send",
            "ok": true,
            "duplicate": false,
            "inboundId": self.inbound_id.clone(),
            "originMessageId": self.message_id.clone(),
            "parentId": self.parent_id.clone(),
            "reply": "Sending to Dori…",
            "status": "pending",
            "target": self.target.clone(),
        })
    }
}

#[derive(Clone)]
struct DoriPushJob {
    id: String,
    plan: Result<inbound::DoriSendPlan, String>,
}

struct DoriPushResult {
    id: String,
    route: Result<inbound::DoriRoute, String>,
}

#[derive(Clone)]
struct DoriRetryBatch {
    jobs: Vec<DoriPushJob>,
    now: u64,
    changed: bool,
}

struct PreparedDoriAnswer {
    id: String,
    clean: String,
    action: String,
    plan: inbound::DoriSendPlan,
    response: Value,
}

const DORI_SEND_QUEUE_DEPTH: usize = 32;

enum DoriSendJob {
    Answer(PreparedDoriAnswer),
    Chat(PreparedDoriChatSend),
}

struct DoriSendQueue {
    state: Mutex<DoriSendQueueState>,
    ready: Condvar,
}

struct DoriSendQueueState {
    jobs: VecDeque<DoriSendJob>,
    reserved: usize,
}

struct DoriSendReservation {
    queue: Arc<DoriSendQueue>,
    active: bool,
}

impl Drop for DoriSendReservation {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.queue.state.lock().unwrap_or_else(|p| p.into_inner());
            state.reserved = state.reserved.saturating_sub(1);
        }
    }
}

impl DoriSendQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(DoriSendQueueState { jobs: VecDeque::new(), reserved: 0 }),
            ready: Condvar::new(),
        }
    }

    fn try_reserve(self: &Arc<Self>) -> Option<DoriSendReservation> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.jobs.len() + state.reserved >= DORI_SEND_QUEUE_DEPTH {
            return None;
        }
        state.reserved += 1;
        Some(DoriSendReservation { queue: Arc::clone(self), active: true })
    }

    fn submit(&self, mut reservation: DoriSendReservation, job: DoriSendJob) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.reserved = state.reserved.saturating_sub(1);
        state.jobs.push_back(job);
        reservation.active = false;
        drop(state);
        self.ready.notify_one();
    }

    fn next(&self) -> DoriSendJob {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(job) = state.jobs.pop_front() {
                return job;
            }
            state = self.ready.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }
}

enum AnswerInboundStart {
    Done(Value),
    SendDori(Box<PreparedDoriAnswer>),
}

struct Core {
    opts: Options,
    project_root: PathBuf,
    project_name: String,
    projects: Vec<projects::Project>,
    default_project_id: String,
    default_thread_env_mode: String,
    threads: Vec<Thread>,
    next_thread_id: u64,
    active_thread: Option<String>,
    active_run: bool,
    /// Monotonic id for the current run; stale engine responses are matched against it.
    active_run_seq: u64,
    /// The run a stop was requested for; a late abort response only finishes that run.
    stopping_run_seq: Option<u64>,
    /// Set once the engine reports `agent_start`/`turn_start` for the current prompt. It keeps a
    /// late `agent_idle` from the previous turn from finishing a newly sent turn.
    engine_started: bool,
    /// Whether the newest assistant message is the one the current stream is filling.
    current_assistant: bool,
    clients: Vec<ClientSink>,
    next_client_id: u64,
    log_events: bool,
    outbox_threads_pending: bool,
    dori_sends_pending: usize,
    engine: &'static str,
    omo: Option<OmoProc>,
    omo_agent_prepared: bool,
    fixture: Option<FixtureRun>,
    run_seq: u64,
    dialogs: Vec<PendingDialog>,
    /// Accepted review answers, read-only, by dialog id. One per dialog, never overwritten.
    review_history: HashMap<String, Value>,
    pending_inputs: VecDeque<PendingInput>,
    /// The thread whose next local queued turn should start once the OmO reader sees idle.
    autostart_thread: Option<String>,
    pending_queue_ops: HashMap<String, mpsc::Sender<Value>>,
    pending_feedback: Option<String>,
    next_input_id: u64,
    host_provider: String,
    host_model: String,
    host_runtime_mode: String,
    /// Explicit permission preset (from --permission-preset or a T3 setting change). None derives
    /// the preset from host_runtime_mode.
    host_permission_preset: Option<String>,
    provider_catalog: Option<Value>,
    omo_provider: String,
    omo_model: String,
    omo_permission_preset: String,
    pending_prompt: Option<PendingPrompt>,
    next_queue_order: i64,
    omo_thread_id: Option<String>,
    omo_session_id: String,
    next_omo_generation: u64,
    pairing: Arc<device_pair::DevicePairing>,
    inbound: inbound::BotStore,
}

fn copy_dir_recursive(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    secure_fs::secure_dir(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let destination = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &destination)?;
        } else {
            secure_fs::copy_private(&entry.path(), &destination)?;
        }
    }
    Ok(())
}

fn copy_session_dir(
    source: &std::path::Path,
    target: &std::path::Path,
    session_id: &str,
) -> std::io::Result<()> {
    secure_fs::secure_dir(target)?;
    let file_suffix = format!("_{session_id}.jsonl");
    let artifacts_suffix = format!("_{session_id}-artifacts");
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(&file_suffix) && !name.ends_with(&artifacts_suffix) {
            continue;
        }
        let destination = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &destination)?;
        } else {
            secure_fs::copy_private(&entry.path(), &destination)?;
        }
    }
    Ok(())
}

fn log_field(raw: &str) -> String {
    let clean: String = raw.chars().filter(|ch| !ch.is_control()).take(120).collect();
    if clean.is_empty() { "-".to_string() } else { clean }
}

fn event_log_line(value: &Value, bytes: usize) -> String {
    let kind = log_field(value.get("type").and_then(Value::as_str).unwrap_or("unknown"));
    let thread = log_field(value.get("threadId").and_then(Value::as_str).unwrap_or("-"));
    format!("helmr-host: event type={kind} thread={thread} bytes={bytes}")
}

fn session_storage_key(thread_id: &str) -> String {
    if !thread_id.is_empty()
        && thread_id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return thread_id.to_string();
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(thread_id, &mut hash);
    let mut key: String = thread_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '_' })
        .collect();
    if key.is_empty() {
        key.push_str("thread");
    }
    format!("{key}-{:x}", std::hash::Hasher::finish(&hash))
}

fn is_supported_runtime_mode(mode: &str) -> bool {
    matches!(mode, "approval-required" | "auto-accept-edits" | "auto" | "full-access")
}

fn preset_for_runtime_mode(mode: &str) -> &'static str {
    match mode {
        "approval-required" => "ask",
        "auto-accept-edits" => "accept-edits",
        "auto" => "auto",
        "full-access" => "full-access",
        _ => "ask",
    }
}

fn runtime_mode_for_preset(preset: &str) -> &'static str {
    match preset {
        "ask" | "read-only" | "workspace" => "approval-required",
        "accept-edits" => "auto-accept-edits",
        "auto" => "auto",
        "full-access" => "full-access",
        _ => "approval-required",
    }
}

fn provider_display_name(id: &str) -> &str {
    match id {
        "opencode-go" => "OpenCode Go",
        "chatgpt-subscription" => "ChatGPT Subscription",
        "commandcode" => "Command Code",
        other => other,
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// What a repeated Dori chat send answers with: the existing inbound row's honest state, without
/// adding another chat bubble or another push. Raw inbound ids stay out of the chat copy.
fn dori_duplicate_status(record: &Value) -> (String, String) {
    if record.get("status").and_then(Value::as_str) == Some("answered") {
        let reply = record.get("reply").and_then(Value::as_str).unwrap_or("");
        return ("answered".into(), format!("Dori replied: {reply}"));
    }
    if record.get("doriPushStatus").and_then(Value::as_str) == Some("failed") {
        let why = record.get("doriPushError").and_then(Value::as_str).unwrap_or("Dori push failed");
        return ("failed".into(), format!("Could not send to Dori: {why}"));
    }
    let push = record.get("doriPushStatus").and_then(Value::as_str).unwrap_or("pending");
    (push.to_string(), "Waiting for Dori…".into())
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, ch) in text.chars().enumerate() {
        if i >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn minimal_hello() -> Value {
    json!({ "type": "hello", "host": "helmr-host", "authRequired": true })
}

fn normalized_raster_mime(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/bmp" | "image/x-ms-bmp" => Some("image/bmp"),
        _ => None,
    }
}

fn raster_magic_matches(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "image/bmp" => bytes.starts_with(b"BM"),
        _ => false,
    }
}

/// Returns a stable unused message id. A caller-supplied id is kept as is when free; collisions
/// and missing ids get a deterministic suffix.
fn next_unique_message_id(messages: &[Message], wanted: Option<String>) -> String {
    let base = wanted
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("msg-{}-{}", now_ms(), messages.len() + 1));
    if !messages.iter().any(|message| message.id == base) {
        return base;
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !messages.iter().any(|message| message.id == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn write_json_line<W: Write>(w: &mut W, value: &Value) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    w.write_all(&bytes)?;
    w.flush()
}

impl Core {
    fn new(opts: Options) -> Self {
        if let Err(error) = secure_fs::secure_tree(&opts.state_dir) {
            eprintln!("helmr-host: could not restrict state dir permissions: {error}");
        }
        let opts_provider = opts.provider.clone();
        let opts_model = opts.model.clone();
        let project_name = opts
            .cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "workspace".into());
        let engine = if opts.fixture { "fixture" } else { "omo" };
        let inbound = inbound::BotStore::new(
            &opts.state_dir,
            opts.dori_home.clone(),
            opts.dori_bin.clone(),
            opts.dori_bridge_target.clone(),
        );
        let pairing = Arc::new(device_pair::DevicePairing::new(&opts.state_dir));
        let mut core = Self {
            opts,
            project_root: PathBuf::new(),
            project_name,
            projects: Vec::new(),
            default_project_id: projects::DEFAULT_PROJECT_ID.into(),
            default_thread_env_mode: "local".into(),
            threads: Vec::new(),
            next_thread_id: 1,
            active_thread: None,
            active_run: false,
            active_run_seq: 0,
            stopping_run_seq: None,
            engine_started: false,
            current_assistant: false,
            clients: Vec::new(),
            next_client_id: 1,
            log_events: logger::event_line_enabled(),
            outbox_threads_pending: false,
            dori_sends_pending: 0,
            engine,
            omo: None,
            omo_agent_prepared: false,
            fixture: None,
            run_seq: 0,
            dialogs: Vec::new(),
            review_history: HashMap::new(),
            pending_inputs: VecDeque::new(),
            autostart_thread: None,
            pending_queue_ops: HashMap::new(),
            pending_feedback: None,
            next_input_id: 1,
            host_provider: opts_provider,
            host_model: opts_model,
            host_runtime_mode: "approval-required".into(),
            host_permission_preset: None,
            provider_catalog: None,
            omo_provider: String::new(),
            omo_model: String::new(),
            omo_permission_preset: String::new(),
            pending_prompt: None,
            next_queue_order: 1000,
            omo_thread_id: None,
            omo_session_id: String::new(),
            next_omo_generation: 0,
            pairing,
            inbound,
        };
        core.project_root = core.opts.cwd.clone();
        core.projects = projects::load_or_initialize(&core.opts.state_dir, &core.opts.cwd);
        if let Some(default) = core
            .projects
            .iter()
            .find(|project| project.id == core.default_project_id)
            .or_else(|| core.projects.first())
        {
            core.default_project_id = default.id.clone();
            core.project_root = default.root_path();
            core.project_name = default.title.clone();
        }
        core.load_host_settings();
        core.load_threads();
        core.load_review_history();
        if core.threads.is_empty() && !core.opts.no_seed_thread {
            core.seed_thread();
        }
        if !core.opts.no_seed_thread {
            core.ensure_dori_bot_thread();
        }
        core
    }

    fn dori_thread(&self) -> Option<&Thread> {
        self.thread_index(inbound::DORI_BOT_THREAD).map(|index| &self.threads[index])
    }

    fn dori_last_reply(&self) -> (String, u64) {
        if let Some(thread) = self.dori_thread()
            && let Some(message) = thread.messages.iter().rev().find(|message| {
                message.role == "assistant"
                    && message.parent_id.is_none()
                    && !message.text.starts_with("Dori status")
            })
        {
            let at = if message.at > 0 { message.at } else { thread.updated_at };
            return (message.text.clone(), at);
        }
        (String::new(), self.dori_thread().map_or_else(now_ms, |thread| thread.updated_at))
    }

    /// Dori replies the user has not seen yet: every real assistant reply newer than the last
    /// recorded visit of the Dori thread.
    fn dori_unread(&self) -> u64 {
        let Some(thread) = self.dori_thread() else { return 0 };
        let read_at = thread.last_visited_at.unwrap_or(0);
        thread
            .messages
            .iter()
            .filter(|message| {
                message.role == "assistant"
                    && message.parent_id.is_none()
                    && !message.text.starts_with("Dori status")
                    && message.at > read_at
            })
            .count() as u64
    }

    /// Records that the user opened or read a thread. The marker only ever moves forward and
    /// lives in threads.json so it survives a host or app restart.
    fn mark_thread_visited(&mut self, thread_id: &str, visited_at: u64) -> bool {
        let Some(index) = self.thread_index(thread_id) else { return false };
        let thread = &mut self.threads[index];
        let next = thread.last_visited_at.map_or(visited_at, |old| old.max(visited_at));
        if thread.last_visited_at == Some(next) {
            return true;
        }
        thread.last_visited_at = Some(next);
        self.persist();
        true
    }

    /// Records that the user opened one message thread under `parent_id` in the Dori chat. The
    /// marker only ever moves forward and lives in threads.json.
    fn mark_dori_thread_visited(&mut self, parent_id: &str, visited_at: u64) -> bool {
        self.ensure_dori_bot_thread();
        let Some(index) = self.thread_index(inbound::DORI_BOT_THREAD) else { return false };
        let thread = &mut self.threads[index];
        let Some(parent) = thread
            .messages
            .iter()
            .find(|message| message.id == parent_id && message.parent_id.is_none())
        else {
            return false;
        };
        let _ = parent;
        let next = thread
            .thread_reads
            .get(parent_id)
            .copied()
            .map_or(visited_at, |old| old.max(visited_at));
        if thread.thread_reads.get(parent_id).copied() == Some(next) {
            return true;
        }
        thread.thread_reads.insert(parent_id.to_string(), next);
        self.persist();
        true
    }

    fn dori_thread_group(thread: &Thread, root: &Message) -> Value {
        let replies: Vec<&Message> = thread
            .messages
            .iter()
            .filter(|message| message.parent_id.as_deref() == Some(root.id.as_str()))
            .collect();
        let read_at = thread.thread_reads.get(&root.id).copied().unwrap_or(0);
        let last_reply_at = replies.iter().map(|reply| reply.at).max().unwrap_or(0);
        let unread = replies.iter().filter(|reply| reply.at > read_at).count();
        json!({
            "parentId": root.id,
            "role": root.role,
            "at": root.at,
            "readAt": read_at,
            "unread": unread,
            "replyCount": replies.len(),
            "lastReplyAt": last_reply_at,
            "replies": replies.iter().map(|reply| json!({
                "id": reply.id,
                "parentId": root.id,
                "role": reply.role,
                "at": reply.at,
            })).collect::<Vec<_>>(),
        })
    }

    /// The Dori chat's message threads: every root message (so any message can start a thread)
    /// with its replies in order, reply count, last reply time and unread count. Sent once when
    /// the UI subscribes; later changes go out as per-parent deltas.
    fn dori_threads_snapshot(&self) -> Value {
        let Some(thread) = self.dori_thread() else { return json!([]) };
        let roots: Vec<Value> = thread
            .messages
            .iter()
            .filter(|root| root.parent_id.is_none() && !root.id.is_empty())
            .map(|root| Self::dori_thread_group(thread, root))
            .collect();
        Value::Array(roots)
    }

    /// Only the thread groups named by `parent_ids`; a root message id names a new empty group.
    fn dori_threads_delta(&self, parent_ids: &[String]) -> Value {
        let Some(thread) = self.dori_thread() else { return json!([]) };
        let mut seen = BTreeSet::new();
        let mut groups = Vec::new();
        for parent_id in parent_ids {
            if !seen.insert(parent_id.clone()) {
                continue;
            }
            if let Some(root) = thread
                .messages
                .iter()
                .find(|message| message.id == *parent_id && message.parent_id.is_none())
            {
                groups.push(Self::dori_thread_group(thread, root));
            }
        }
        Value::Array(groups)
    }

    fn broadcast_dori_threads(&mut self, parent_ids: &[String]) {
        let threads = self.dori_threads_delta(parent_ids);
        if threads.as_array().is_some_and(|groups| groups.is_empty()) {
            return;
        }
        self.broadcast(&json!({ "type": "dori_threads_changed", "threads": threads }));
    }

    /// The `dori_status` reply plus the Dori chat's live sidebar fields: the latest reply and its
    /// time, and how many replies arrived after the thread was last read.
    fn dori_status_reply(&mut self) -> Value {
        self.ensure_dori_bot_thread();
        let mut value = self.inbound.dori_status();
        let (last_reply, last_reply_at) = self.dori_last_reply();
        let updated_at = self.dori_thread().map_or_else(now_ms, |thread| thread.updated_at);
        let unread = self.dori_unread();
        if let Some(object) = value.as_object_mut() {
            object.insert("lastReply".into(), json!(last_reply));
            object.insert("lastReplyAt".into(), json!(last_reply_at));
            object.insert("updatedAt".into(), json!(updated_at));
            object.insert("unreadReplies".into(), json!(unread));
        }
        value
    }

    /// Ensures the Dori bot's own chat thread exists and keeps its first status message on the
    /// latest real Dori state. User messages and replies are preserved.
    fn ensure_dori_bot_thread(&mut self) -> bool {
        let status = self.inbound.dori_status();
        let summary = status["summary"].as_str().unwrap_or("Dori status unavailable").to_string();
        let now = now_ms();
        if let Some(index) = self.thread_index(inbound::DORI_BOT_THREAD) {
            let thread = &mut self.threads[index];
            let mut changed = false;
            if let Some(message) = thread.messages.iter_mut().find(|message| {
                message.role == "assistant" && message.text.starts_with("Dori status")
            }) {
                if message.text != summary {
                    message.text = summary;
                    changed = true;
                }
            } else {
                thread.messages.insert(
                    0,
                    Message {
                        role: "assistant".into(),
                        text: summary,
                        input_intent: None,
                        at: now,
                        id: String::new(),
                        parent_id: None,
                        reply_id: None,
                    },
                );
                changed = true;
            }
            if changed {
                thread.updated_at = now;
                self.persist();
                self.broadcast_threads();
            }
            return changed;
        }
        self.threads.push(Thread {
            id: inbound::DORI_BOT_THREAD.into(),
            title: "Dori".into(),
            updated_at: now,
            messages: vec![Message {
                role: "assistant".into(),
                text: summary,
                input_intent: None,
                at: now,
                id: format!("{}-seed", inbound::DORI_BOT_THREAD),
                parent_id: None,
                reply_id: None,
            }],
            running: false,
            archived_at: None,
            forked_from_thread_id: None,
            forked_from_run_id: None,
            provider: Some(self.host_provider.clone()),
            model: Some(self.host_model.clone()),
            runtime_mode: Some(self.host_runtime_mode.clone()),
            omo_session_id: Some(inbound::DORI_BOT_THREAD.into()),
            project_id: Some(self.default_project_id.clone()),
            branch: None,
            worktree_path: None,
            base_ref: None,
            queued: Vec::new(),
            last_visited_at: None,
            thread_reads: HashMap::new(),
        });
        self.persist();
        self.broadcast_threads();
        true
    }

    fn broadcast_inbound(&mut self) {
        let snapshot = self.inbound.snapshot();
        let (last_reply, last_reply_at) = self.dori_last_reply();
        let unread_replies = self.dori_unread();
        let mut event = json!({
            "type": "inbound_changed",
            "lastReply": last_reply,
            "lastReplyAt": last_reply_at,
            "unreadReplies": unread_replies,
        });
        if let (Some(target), Some(source)) = (event.as_object_mut(), snapshot.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        self.broadcast(&event);
    }

    /// Handles authenticated paired-device bot messages/replies received over E2EE.
    fn on_paired_frame(&mut self, device_id: &str, payload: &Value) -> Result<Value, String> {
        let kind = payload.get("t").and_then(Value::as_str).unwrap_or("");
        let devices = self.pairing.devices_list();
        let device = devices
            .get("devices")
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter().find(|row| row.get("id").and_then(Value::as_str) == Some(device_id))
            })
            .cloned()
            .unwrap_or(Value::Null);
        let device_name = device
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(device_id)
            .to_string();
        let device_address = device.get("address").and_then(Value::as_str).map(str::to_string);
        match kind {
            "bot_message" => {
                let message_id = payload.get("messageId").and_then(Value::as_str).unwrap_or("");
                if message_id.trim().is_empty() || message_id.chars().count() > 120 {
                    return Err(
                        "a paired message needs a messageId of at most 120 characters".into()
                    );
                }
                let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                let input = json!({
                    "source": "paired-device",
                    "channel": "paired-device",
                    "sender": device_name,
                    "text": text,
                    "dedupeKey": format!("paired:{device_id}:{message_id}"),
                    "originDeviceId": device_id,
                    "originMessageId": message_id,
                    "originAddress": device_address,
                });
                let (row, duplicate) = self.inbound.add(&input)?;
                self.broadcast_inbound();
                Ok(json!({
                    "inboundId": row.get("id").cloned().unwrap_or(Value::Null),
                    "status": row.get("status").cloned().unwrap_or(Value::Null),
                    "duplicate": duplicate,
                }))
            }
            "bot_message_ack" => {
                let message_id = payload.get("messageId").and_then(Value::as_str).unwrap_or("");
                let duplicate = payload.get("duplicate").and_then(Value::as_bool).unwrap_or(false);
                let status = if duplicate { "duplicate" } else { "acked" };
                self.inbound.update_outbound_by_message(device_id, message_id, status, None, None);
                self.broadcast(&json!({
                    "type": "paired_message_ack",
                    "deviceId": device_id,
                    "messageId": message_id,
                    "status": status,
                    "inboundId": payload.get("inboundId").cloned().unwrap_or(Value::Null),
                }));
                Ok(json!({ "ok": true }))
            }
            "bot_message_nack" => {
                let message_id = payload.get("messageId").and_then(Value::as_str).unwrap_or("");
                let error = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("peer rejected the message");
                self.inbound.update_outbound_by_message(
                    device_id,
                    message_id,
                    "failed",
                    None,
                    Some(error),
                );
                self.broadcast(&json!({
                    "type": "paired_message_nack",
                    "deviceId": device_id,
                    "messageId": message_id,
                    "error": error,
                }));
                Ok(json!({ "ok": true }))
            }
            "bot_reply" => {
                let inbound_id = payload.get("inboundId").and_then(Value::as_str).unwrap_or("");
                let message_id = payload.get("messageId").and_then(Value::as_str).unwrap_or("");
                let text = inbound::sanitize_text(
                    payload.get("text").and_then(Value::as_str).unwrap_or(""),
                    inbound::MAX_TEXT_CHARS,
                );
                if inbound_id.is_empty() && message_id.is_empty() {
                    return Err("a bot reply needs an inboundId or messageId".into());
                }
                self.inbound.update_outbound_by_message(
                    device_id,
                    message_id,
                    "replied",
                    Some(&text),
                    None,
                );
                self.inbound.update_outbound_by_inbound(inbound_id, "replied", Some(&text));
                self.broadcast(&json!({
                    "type": "paired_reply",
                    "deviceId": device_id,
                    "inboundId": inbound_id,
                    "messageId": message_id,
                    "text": text,
                }));
                Ok(json!({ "ok": true }))
            }
            other => Err(format!("unsupported paired message: {other}")),
        }
    }

    /// Sends the Dori chat message as a real HelmR inbound source to Dori (state/inbound JSON
    /// plus the real dori CLI lead push). The honest delivery state lives on the inbound row, so
    /// the chat shows only the user's message and Dori's replies. Duplicate sends are idempotent:
    /// they add no user message, no second push and no extra chat bubbles.
    #[cfg(test)]
    fn dori_chat_send(&mut self, text: &str, message_id: Option<&str>) -> Result<Value, String> {
        self.dori_chat_send_in_thread(text, message_id, None)
    }

    /// Sends a reply into the thread under `parent_id` of the Dori chat. Same inbound/reply
    /// pipeline and idempotency as a main-timeline send, but the user message and Dori's answer
    /// carry `parent_id` and stay out of the main timeline.
    #[cfg(test)]
    fn dori_thread_send(
        &mut self,
        parent_id: &str,
        text: &str,
        message_id: Option<&str>,
    ) -> Result<Value, String> {
        self.dori_chat_send_in_thread(text, message_id, Some(parent_id))
    }

    #[cfg(test)]
    fn dori_chat_send_in_thread(
        &mut self,
        text: &str,
        message_id: Option<&str>,
        parent_id: Option<&str>,
    ) -> Result<Value, String> {
        match self.start_dori_chat_send_in_thread(text, message_id, parent_id)? {
            DoriChatStart::Immediate(value) => Ok(value),
            DoriChatStart::Ready(prepared) => {
                let result =
                    prepared.plan.as_ref().map(|plan| plan.execute()).map_err(|e| e.clone());
                Ok(self.finish_dori_chat_send(prepared, result))
            }
        }
    }

    fn start_dori_chat_send_in_thread(
        &mut self,
        text: &str,
        message_id: Option<&str>,
        parent_id: Option<&str>,
    ) -> Result<DoriChatStart, String> {
        let raw = text.trim();
        if raw.is_empty() {
            return Err("the message is empty".into());
        }
        if raw.chars().count() > inbound::MAX_TEXT_CHARS {
            return Err(format!("message exceeds {} characters", inbound::MAX_TEXT_CHARS));
        }
        let text = inbound::sanitize_text(raw, inbound::MAX_TEXT_CHARS);
        let parent_id = parent_id.map(str::trim).filter(|id| !id.is_empty());
        if let Some(parent_id) = parent_id {
            self.ensure_dori_bot_thread();
            let Some(thread) = self.dori_thread() else {
                return Err("Dori thread is missing".into());
            };
            let Some(parent) = thread.messages.iter().find(|message| message.id == parent_id)
            else {
                return Err(format!("unknown thread parent: {parent_id}"));
            };
            if parent.parent_id.is_some() {
                return Err("cannot reply to a thread reply; reply to the thread's parent".into());
            }
        }
        let (record, duplicate) = match parent_id {
            Some(_) => self.inbound.add_helmr_chat_in_thread(&text, message_id, parent_id)?,
            None => self.inbound.add_helmr_chat(&text, message_id)?,
        };
        let inbound_id = record.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let target = self.inbound.effective_target();
        if duplicate {
            let (status, status_msg) = dori_duplicate_status(&record);
            return Ok(DoriChatStart::Immediate(json!({
                "type": "dori_chat_send",
                "ok": true,
                "duplicate": true,
                "inboundId": inbound_id,
                "originMessageId": record.get("originMessageId").cloned().unwrap_or(Value::Null),
                "parentId": parent_id,
                "reply": status_msg,
                "status": status,
                "target": target,
            })));
        }
        self.ensure_dori_bot_thread();
        let index = self.thread_index(inbound::DORI_BOT_THREAD).ok_or("Dori thread is missing")?;
        let now = now_ms();
        let stored_message_id =
            record.get("originMessageId").and_then(Value::as_str).map(str::to_string);
        let message = {
            let thread = &mut self.threads[index];
            let id = next_unique_message_id(&thread.messages, stored_message_id);
            thread.messages.push(Message {
                role: "user".into(),
                text: text.clone(),
                input_intent: Some("turn_start".into()),
                at: now,
                id,
                parent_id: parent_id.map(str::to_string),
                reply_id: None,
            });
            if let Some(parent_id) = parent_id {
                // The user is in the thread as they write, so their own reply is already read.
                let read = thread.thread_reads.get(parent_id).copied().unwrap_or(0).max(now);
                thread.thread_reads.insert(parent_id.to_string(), read);
            }
            thread.running = true;
            thread.updated_at = now;
            thread.messages.last().unwrap().id.clone()
        };
        let changed_parent = parent_id.map(str::to_string).unwrap_or_else(|| message.clone());
        self.persist();
        let mut user_event = json!({ "type": "user_message", "text": text, "messageId": message });
        if let Some(parent_id) = parent_id {
            user_event["parentId"] = json!(parent_id);
        }
        self.broadcast_event(inbound::DORI_BOT_THREAD, user_event);
        self.broadcast_event(inbound::DORI_BOT_THREAD, json!({ "type": "run_started" }));
        self.broadcast_threads();
        self.broadcast_dori_threads(&[changed_parent]);
        let plan = self.inbound.plan_dori_push(&record, self.opts.dori_send_timeout);
        self.dori_sends_pending += 1;
        Ok(DoriChatStart::Ready(PreparedDoriChatSend {
            inbound_id,
            message_id: message_id.map(str::to_string),
            parent_id: parent_id.map(str::to_string),
            target,
            text,
            plan,
        }))
    }

    fn finish_dori_chat_send(
        &mut self,
        prepared: PreparedDoriChatSend,
        result: Result<inbound::DoriRoute, String>,
    ) -> Value {
        let PreparedDoriChatSend { inbound_id, message_id, parent_id, target, text, plan: _ } =
            prepared;
        let (status, error, status_msg) = match result {
            Ok(inbound::DoriRoute::Delivered) => {
                ("delivered".to_string(), None, "Sent to Dori".to_string())
            }
            Ok(inbound::DoriRoute::Queued) => {
                ("queued".to_string(), None, "Waiting for Dori…".to_string())
            }
            Ok(inbound::DoriRoute::Failed(why)) => {
                ("failed".to_string(), Some(why.clone()), format!("Could not send to Dori: {why}"))
            }
            Err(why) => (
                "failed".to_string(),
                Some(why.clone()),
                format!("Could not prepare HelmR inbound: {why}"),
            ),
        };
        let _ = self.inbound.set_push_status(&inbound_id, &status, error.as_deref());
        if status == "failed" {
            if self.inbound.effective_target().is_some() {
                let _ = self.inbound.schedule_push_retry(&inbound_id, now_ms());
            } else {
                // Without a configured target the failure is permanent for this host process.
                let _ = self.inbound.clear_push_retry(&inbound_id);
            }
        }
        self.inbound.record_outbound(json!({
            "kind": "dori-chat",
            "target": target,
            "inboundId": inbound_id,
            "text": text,
            "status": status,
            "error": error,
        }));
        self.dori_sends_pending = self.dori_sends_pending.saturating_sub(1);
        let sends_pending = self.dori_sends_pending > 0;
        self.broadcast_inbound();
        if let Some(index) = self.thread_index(inbound::DORI_BOT_THREAD) {
            let thread = &mut self.threads[index];
            if !sends_pending {
                thread.running = false;
            }
            thread.updated_at = now_ms();
        }
        self.persist();
        if !sends_pending {
            self.broadcast_event(
                inbound::DORI_BOT_THREAD,
                json!({ "type": "run_finished", "reason": "completed" }),
            );
        }
        self.broadcast_threads();
        json!({
            "type": "dori_chat_send",
            "ok": true,
            "duplicate": false,
            "inboundId": inbound_id,
            "originMessageId": message_id,
            "parentId": parent_id,
            "reply": status_msg,
            "status": status,
            "target": target,
        })
    }

    /// Reads the HelmR-owned reply outbox and routes new Dori replies into the bot chat/inbound.
    /// Processed reply ids persist in bot-inbound.json, so restarts and duplicate lines are safe.
    #[cfg(test)]
    fn poll_dori_replies(&mut self) -> usize {
        let (applied, compaction) = self.poll_dori_replies_locked();
        if let Some(compaction) = compaction
            && compaction.run()
        {
            self.inbound.finish_outbox_compaction();
        }
        applied
    }

    #[cfg(test)]
    fn poll_dori_replies_locked(&mut self) -> (usize, Option<inbound::OutboxCompaction>) {
        self.poll_dori_replies_state()
    }

    fn poll_dori_replies_state(&mut self) -> (usize, Option<inbound::OutboxCompaction>) {
        let position = self.inbound.outbox_position();
        let entries = self.inbound.drain_reply_outbox();
        if entries.is_empty() {
            if self.outbox_threads_pending {
                let saved = self.persist();
                self.outbox_threads_pending = !saved;
                if !saved {
                    return (0, None);
                }
            }
            return (0, self.inbound.pending_outbox_compaction());
        }
        let mut applied = 0;
        for entry in entries {
            match self.inbound.apply_reply_entry_deferred(&entry) {
                Ok(None) => continue,
                Ok(Some(out)) => {
                    if out.row.is_none() {
                        eprintln!(
                            "helmr-host: dori reply ignored for unknown inbound id={}",
                            out.inbound_id
                        );
                        continue;
                    }
                    let text = out.text.clone();
                    let parent_id = out
                        .row
                        .as_ref()
                        .and_then(|row| row.get("parentId"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let base_message_id = format!("reply-{}", out.reply_id);
                    let mut appended_id = String::new();
                    self.ensure_dori_bot_thread();
                    if let Some(index) = self.thread_index(inbound::DORI_BOT_THREAD) {
                        let thread = &mut self.threads[index];
                        if let Some(existing) = thread.messages.iter().find(|message| {
                            message.reply_id.as_deref() == Some(out.reply_id.as_str())
                                || (message.role == "assistant" && message.id == base_message_id)
                        }) {
                            appended_id = existing.id.clone();
                        } else {
                            let message_id =
                                next_unique_message_id(&thread.messages, Some(base_message_id));
                            appended_id = message_id.clone();
                            thread.messages.push(Message {
                                role: "assistant".into(),
                                text: text.clone(),
                                input_intent: None,
                                at: out.at,
                                id: message_id,
                                parent_id: parent_id.clone(),
                                reply_id: Some(out.reply_id.clone()),
                            });
                        }
                        thread.running = true;
                        thread.updated_at = now_ms();
                    }
                    let changed_parent = parent_id.clone().unwrap_or(appended_id);
                    self.broadcast_inbound();
                    self.broadcast_event(
                        inbound::DORI_BOT_THREAD,
                        json!({ "type": "run_started" }),
                    );
                    let mut final_event = json!({ "type": "assistant_final", "text": text });
                    if let Some(index) = self.thread_index(inbound::DORI_BOT_THREAD) {
                        let thread = &self.threads[index];
                        if let Some(message) = thread.messages.last() {
                            final_event["messageId"] = json!(message.id);
                        }
                    }
                    if let Some(parent_id) = parent_id.as_deref() {
                        final_event["parentId"] = json!(parent_id);
                    }
                    self.broadcast_event(inbound::DORI_BOT_THREAD, final_event);
                    let sends_pending = self.dori_sends_pending > 0;
                    if let Some(index) = self.thread_index(inbound::DORI_BOT_THREAD) {
                        let thread = &mut self.threads[index];
                        if !sends_pending {
                            thread.running = false;
                        }
                        thread.updated_at = now_ms();
                    }
                    if !sends_pending {
                        self.broadcast_event(
                            inbound::DORI_BOT_THREAD,
                            json!({ "type": "run_finished", "reason": "completed" }),
                        );
                    }
                    self.broadcast_threads();
                    self.broadcast_dori_threads(&[changed_parent]);
                    eprintln!(
                        "helmr-host: dori reply applied inbound={} replyId={}",
                        out.inbound_id, out.reply_id
                    );
                    applied += 1;
                }
                Err(error) => eprintln!("helmr-host: dori reply entry skipped: {error}"),
            }
        }
        let threads_saved = if applied > 0 || self.outbox_threads_pending {
            let saved = self.persist();
            self.outbox_threads_pending = !saved;
            saved
        } else {
            true
        };
        let inbound_saved = if threads_saved { self.inbound.flush_if_dirty() } else { false };
        if inbound_saved && threads_saved {
            (applied, self.inbound.pending_outbox_compaction())
        } else {
            self.inbound.rewind_reply_outbox(position);
            (applied, None)
        }
    }

    /// Retries failed HelmR→Dori pushes whose backoff is due. A recovered push updates the row and
    /// outbound status and broadcasts inbound_changed; a still-failed push schedules the next
    /// retry or stays failed with the real reason after the last one. Returns how many recovered.
    #[cfg(test)]
    fn retry_failed_dori_pushes(&mut self, now: u64) -> usize {
        let Some(batch) = self.prepare_dori_retry_batch(now) else {
            return 0;
        };
        let results = batch
            .jobs
            .iter()
            .map(|job| DoriPushResult {
                id: job.id.clone(),
                route: job.plan.as_ref().map(|plan| plan.execute()).map_err(|e| e.clone()),
            })
            .collect();
        self.finish_dori_retry_batch(batch, results)
    }

    fn prepare_dori_retry_batch(&mut self, now: u64) -> Option<DoriRetryBatch> {
        let due = self.inbound.due_push_retries(now);
        if due.is_empty() {
            return None;
        }
        let mut jobs = Vec::new();
        let mut changed = false;
        for record in due {
            let id = record.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }
            if self.inbound.effective_target().is_none() {
                // No target can appear inside this process; keep the failure and stop retrying.
                let _ = self.inbound.clear_push_retry(&id);
                changed = true;
                continue;
            }
            let plan = self.inbound.plan_dori_push(&record, self.opts.dori_send_timeout);
            jobs.push(DoriPushJob { id, plan });
        }
        if jobs.is_empty() {
            if changed {
                self.broadcast_inbound();
            }
            return None;
        }
        Some(DoriRetryBatch { jobs, now, changed })
    }

    fn finish_dori_retry_batch(
        &mut self,
        batch: DoriRetryBatch,
        results: Vec<DoriPushResult>,
    ) -> usize {
        let now = batch.now;
        let changed = batch.changed || !results.is_empty();
        let mut recovered = 0usize;
        for result in results {
            let id = result.id;
            match result.route {
                Ok(inbound::DoriRoute::Delivered) => {
                    let _ = self.inbound.set_push_status(&id, "delivered", None);
                    let _ = self.inbound.clear_push_retry(&id);
                    self.inbound.update_outbound_by_inbound(&id, "delivered", None);
                    recovered += 1;
                }
                Ok(inbound::DoriRoute::Queued) => {
                    let _ = self.inbound.set_push_status(&id, "queued", None);
                    let _ = self.inbound.clear_push_retry(&id);
                    self.inbound.update_outbound_by_inbound(&id, "queued", None);
                    recovered += 1;
                }
                Ok(inbound::DoriRoute::Failed(why)) => {
                    let _ = self.inbound.set_push_status(&id, "failed", Some(&why));
                    let _ = self.inbound.schedule_push_retry(&id, now);
                }
                Err(why) => {
                    let _ = self.inbound.set_push_status(&id, "failed", Some(&why));
                    let _ = self.inbound.schedule_push_retry(&id, now);
                }
            }
        }
        if changed {
            self.broadcast_inbound();
        }
        recovered
    }

    /// Routes an inbound answer to its original source and stores the real delivery state.
    fn start_answer_inbound(&mut self, id: &str, text: &str, action: &str) -> AnswerInboundStart {
        let Some(row) = self.inbound.get(id) else {
            return AnswerInboundStart::Done(
                json!({ "type": "inbound_reply", "ok": false, "error": format!("unknown inbound item: {id}"), }),
            );
        };
        let source = row.get("source").and_then(Value::as_str).unwrap_or("helmr");
        let raw_text = text.trim();
        if raw_text.is_empty() {
            return AnswerInboundStart::Done(
                json!({ "type": "inbound_reply", "ok": false, "error": "reply text is empty" }),
            );
        }
        if raw_text.chars().count() > inbound::MAX_TEXT_CHARS {
            return AnswerInboundStart::Done(
                json!({ "type": "inbound_reply", "ok": false, "error": format!("reply exceeds {} characters", inbound::MAX_TEXT_CHARS) }),
            );
        }
        if source == "helmr" {
            return AnswerInboundStart::Done(json!({
                "type": "inbound_reply",
                "ok": false,
                "error": "HelmR inbound is answered from the Dori chat or reply helper.",
            }));
        }
        let clean = inbound::sanitize_text(raw_text, inbound::MAX_TEXT_CHARS);
        match source {
            "paired-device" => {
                let device_id = row.get("originDeviceId").and_then(Value::as_str).unwrap_or("");
                let message_id = row.get("originMessageId").and_then(Value::as_str).unwrap_or("");
                let (final_status, error) =
                    match self.pairing.send_bot_reply(device_id, id, message_id, &clean) {
                        Ok(()) => ("delivered", None),
                        Err(error) => ("failed", Some(error)),
                    };
                AnswerInboundStart::Done(self.finish_inbound_answer(
                    id,
                    &clean,
                    action,
                    final_status,
                    error.as_deref(),
                ))
            }
            "dori" => {
                let response = json!({
                    "type": "inbound_reply",
                    "ok": true,
                    "pending": true,
                });
                AnswerInboundStart::SendDori(Box::new(PreparedDoriAnswer {
                    id: id.to_string(),
                    clean: clean.clone(),
                    action: action.to_string(),
                    plan: self.inbound.plan_dori_text_send(&clean, self.opts.dori_send_timeout),
                    response,
                }))
            }
            _ => AnswerInboundStart::Done(self.finish_inbound_answer(
                id,
                &clean,
                action,
                "delivered",
                None,
            )),
        }
    }

    fn finish_answer_inbound_route(
        &mut self,
        id: &str,
        clean: &str,
        action: &str,
        route: inbound::DoriRoute,
    ) -> Value {
        if let Some(row) = self.inbound.get(id) {
            let status = row.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "answered" | "ignored") {
                let snapshot = self.inbound.snapshot();
                let error = (status == "ignored")
                    .then_some("inbound item was ignored before the reply landed");
                return json!({
                    "type": "inbound_reply",
                    "ok": status == "answered",
                    "error": error,
                    "item": row,
                    "inbound": snapshot["inbound"].clone(),
                    "unread": snapshot["unread"].clone(),
                });
            }
        }
        let (final_status, error) = match route {
            inbound::DoriRoute::Delivered => ("delivered", None),
            inbound::DoriRoute::Queued => ("queued", None),
            inbound::DoriRoute::Failed(error) => ("failed", Some(error)),
        };
        self.finish_inbound_answer(id, clean, action, final_status, error.as_deref())
    }

    fn finish_inbound_answer(
        &mut self,
        id: &str,
        clean: &str,
        action: &str,
        final_status: &str,
        error: Option<&str>,
    ) -> Value {
        match self.inbound.mark_reply(id, clean, action, final_status, error) {
            Ok(item) => {
                self.broadcast_inbound();
                let snapshot = self.inbound.snapshot();
                let ok = final_status != "failed";
                json!({
                    "type": "inbound_reply",
                    "ok": ok,
                    "error": error,
                    "item": item,
                    "inbound": snapshot["inbound"].clone(),
                    "unread": snapshot["unread"].clone(),
                })
            }
            Err(error) => json!({ "type": "inbound_reply", "ok": false, "error": error }),
        }
    }

    fn default_project_root(&self) -> PathBuf {
        self.projects
            .iter()
            .find(|project| project.id == self.default_project_id)
            .or_else(|| self.projects.first())
            .map(projects::Project::root_path)
            .unwrap_or_else(|| self.project_root.clone())
    }

    fn project_root_for(&self, project_id: Option<&str>) -> Option<(PathBuf, String)> {
        projects::project_for_thread(&self.projects, project_id)
            .map(|project| (project.root_path(), project.title.clone()))
    }

    fn thread_workspace_root(&self, index: usize) -> PathBuf {
        let thread = &self.threads[index];
        if let Some(path) = thread.worktree_path.as_deref().filter(|path| !path.trim().is_empty()) {
            return PathBuf::from(path);
        }
        self.project_root_for(thread.project_id.as_deref())
            .map(|(root, _)| root)
            .unwrap_or_else(|| self.default_project_root())
    }

    /// Resolves a request's explicit `cwd` only when it names a real registered project root,
    /// a real thread worktree, or the default project root. This keeps every workspace RPC
    /// contained to workspaces the host actually owns.
    fn resolve_workspace_root(&self, cwd: Option<&str>) -> Result<PathBuf, String> {
        let Some(raw) = cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) else {
            return Ok(self.default_project_root());
        };
        let candidate = std::fs::canonicalize(raw)
            .map_err(|error| format!("The workspace folder cannot be resolved: {raw} ({error})"))?;
        let mut allowed: Vec<PathBuf> = self
            .projects
            .iter()
            .filter_map(|project| std::fs::canonicalize(&project.workspace_root).ok())
            .collect();
        for thread in &self.threads {
            if let Some(path) = thread.worktree_path.as_deref()
                && let Ok(resolved) = std::fs::canonicalize(path)
            {
                allowed.push(resolved);
            }
        }
        if allowed.contains(&candidate) {
            Ok(candidate)
        } else {
            Err("The requested folder is outside the host's registered projects and worktrees."
                .into())
        }
    }

    fn request_root(&self, request: &Value) -> Result<PathBuf, String> {
        if let Some(thread_id) = request.get("threadId").and_then(Value::as_str)
            && let Some(index) = self.thread_index(thread_id)
        {
            return Ok(self.thread_workspace_root(index));
        }
        self.resolve_workspace_root(request.get("cwd").and_then(Value::as_str))
    }

    fn load_threads(&mut self) {
        let path = self.opts.state_dir.join("threads.json");
        let Ok(bytes) = std::fs::read(&path) else { return };
        match serde_json::from_slice::<Vec<Thread>>(&bytes) {
            Ok(mut threads) => {
                let mut ids_assigned = false;
                // A host that crashed mid-turn must not reopen with an eternal spinner.
                for thread in &mut threads {
                    thread.running = false;
                    // Older threads.json files have no message ids: give every message a stable
                    // one derived from its place so threads survive a restart unchanged.
                    let mut used: BTreeSet<String> = thread
                        .messages
                        .iter()
                        .filter(|m| !m.id.is_empty())
                        .map(|m| m.id.clone())
                        .collect();
                    for (index, message) in thread.messages.iter_mut().enumerate() {
                        if message.parent_id.as_deref().is_some_and(|id| id.is_empty()) {
                            message.parent_id = None;
                            ids_assigned = true;
                        }
                        if message.id.is_empty() {
                            let at = if message.at > 0 { message.at } else { 0 };
                            let mut candidate = format!(
                                "legacy-{}-{}-{}-{}",
                                thread.id,
                                message.role,
                                at,
                                index + 1
                            );
                            let mut suffix = 2;
                            while used.contains(&candidate) {
                                candidate = format!(
                                    "legacy-{}-{}-{}-{}-{}",
                                    thread.id,
                                    message.role,
                                    at,
                                    index + 1,
                                    suffix
                                );
                                suffix += 1;
                            }
                            used.insert(candidate.clone());
                            message.id = candidate;
                            ids_assigned = true;
                        }
                    }
                    // Held queue entries are durable host state and can resume after a restart.
                    // Live OmO follow-ups only existed in the old engine process and are dropped.
                    thread.queued.retain(|entry| entry.held);
                    if thread.omo_session_id.is_none() {
                        thread.omo_session_id = Some(thread.id.clone());
                    }
                    if thread.project_id.is_none() {
                        thread.project_id = Some(self.default_project_id.clone());
                    }
                }
                self.next_thread_id = threads
                    .iter()
                    .filter_map(|t| t.id.strip_prefix("thr-").and_then(|n| n.parse::<u64>().ok()))
                    .max()
                    .unwrap_or(0)
                    + 1;
                self.threads = threads;
                if ids_assigned {
                    self.persist();
                }
            }
            Err(error) => eprintln!("helmr-host: ignoring unreadable {}: {error}", path.display()),
        }
    }

    fn settings_path(&self) -> PathBuf {
        self.opts.state_dir.join("settings.json")
    }

    fn load_host_settings(&mut self) {
        let loaded = std::fs::read(self.settings_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let Some(value) = loaded else {
            // Preserve the --permission-preset override used by earlier milestones when no
            // host-backed settings file exists yet.
            if let Some(preset) = self.opts.permission_preset.clone() {
                self.host_runtime_mode = runtime_mode_for_preset(&preset).to_string();
                self.host_permission_preset = Some(preset);
            }
            return;
        };
        if let Some(provider) =
            value.get("provider").and_then(Value::as_str).filter(|v| !v.is_empty())
        {
            self.host_provider = provider.to_string();
        }
        if let Some(model) = value.get("model").and_then(Value::as_str).filter(|v| !v.is_empty()) {
            self.host_model = model.to_string();
        }
        if let Some(mode) =
            value.get("runtimeMode").and_then(Value::as_str).filter(|v| !v.is_empty())
        {
            self.host_runtime_mode = if is_supported_runtime_mode(mode) {
                mode.to_string()
            } else {
                "approval-required".to_string()
            };
        }
        // The runtime mode is the source of truth; permissionPreset in the file is only a
        // record. An explicit --permission-preset remains a process-level force override so the
        // earlier milestone verification modes still work.
        self.host_permission_preset = self.opts.permission_preset.clone();
        if !value.get("runtimeMode").and_then(Value::as_str).is_some_and(|v| !v.is_empty()) {
            if let Some(preset) = value.get("permissionPreset").and_then(Value::as_str) {
                self.host_runtime_mode = runtime_mode_for_preset(preset).to_string();
            }
        }
        if let Some(mode) = value.get("defaultThreadEnvMode").and_then(Value::as_str)
            && matches!(mode, "local" | "worktree")
        {
            self.default_thread_env_mode = mode.to_string();
        }
    }

    fn persist_host_settings(&self) {
        let value = json!({
            "provider": self.host_provider,
            "model": self.host_model,
            "runtimeMode": self.host_runtime_mode,
            "permissionPreset": self.current_permission_preset(),
            "defaultThreadEnvMode": self.default_thread_env_mode,
        });
        if let Err(error) = secure_fs::secure_dir(&self.opts.state_dir) {
            eprintln!("helmr-host: cannot create state dir for settings: {error}");
            return;
        }
        let path = self.settings_path();
        match serde_json::to_vec_pretty(&value) {
            Ok(bytes) => {
                if let Err(error) = secure_fs::write_private(&path, &bytes) {
                    eprintln!("helmr-host: cannot write {}: {error}", path.display());
                }
            }
            Err(error) => eprintln!("helmr-host: cannot encode settings: {error}"),
        }
    }

    fn current_permission_preset(&self) -> String {
        self.opts
            .permission_preset
            .clone()
            .or_else(|| self.host_permission_preset.clone())
            .unwrap_or_else(|| preset_for_runtime_mode(&self.host_runtime_mode).to_string())
    }

    fn provider_catalog(&mut self) -> Value {
        if self.provider_catalog.is_none() {
            let value = match self.compute_provider_catalog() {
                Ok(providers) => json!({ "providers": providers, "error": Value::Null }),
                Err(error) => json!({ "providers": [], "error": error }),
            };
            self.provider_catalog = Some(value);
        }
        self.provider_catalog
            .clone()
            .unwrap_or_else(|| json!({ "providers": [], "error": "provider catalog unavailable" }))
    }

    fn catalog_response(&mut self) -> Value {
        let catalog = self.provider_catalog();
        json!({
            "type": "provider_catalog",
            "providers": catalog.get("providers").cloned().unwrap_or_else(|| json!([])),
            "error": catalog.get("error").cloned().unwrap_or(Value::Null),
            "defaultProvider": self.host_provider,
            "defaultModel": self.host_model,
            "runtimeMode": self.host_runtime_mode,
            "permissionPreset": self.current_permission_preset(),
            "provider": self.opts.provider,
            "model": self.opts.model,
        })
    }

    fn compute_provider_catalog(&mut self) -> Result<Vec<Value>, String> {
        let dir = self.prepare_omo_agent_dir()?;
        let auth_bytes = std::fs::read(dir.join("auth.json")).map_err(|_| {
            "isolated OmO auth.json is missing; no authenticated providers".to_string()
        })?;
        let auth: Value = serde_json::from_slice(&auth_bytes)
            .map_err(|_| "isolated OmO auth.json is not valid JSON".to_string())?;
        let auth_providers: BTreeSet<String> = auth
            .as_object()
            .map(|map| {
                map.iter()
                    .filter(|(_, value)| !value.is_null())
                    .map(|(key, _)| key.clone())
                    .collect()
            })
            .unwrap_or_default();
        if auth_providers.is_empty() {
            return Err("isolated OmO auth.json has no authenticated providers".into());
        }
        let mut command = Command::new(&self.opts.omo_bin);
        command
            .args(["--list-models"])
            .current_dir(&self.project_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in [
            "PI_SESSION_ID",
            "PI_SESSION_FILE",
            "PI_SESSION_CWD",
            "PI_GOAL_STORE_FILE",
            "PI_PROVIDER",
            "PI_MODEL",
            "PI_REASONING_LEVEL",
            "OMO_BROWSER_ENGINE",
            "HELMR_HOST_HUMAN_TOKEN",
            "HELMR_HOST_TOKEN",
            "HELMR_HOST_BOT_TOKENS",
            "HELMR_T3_TOKEN",
            "T3_TOKEN",
            "T3_URL",
        ] {
            command.env_remove(name);
        }
        command
            .env("OMO_CODING_AGENT_DIR", &dir)
            .env("SENPI_CODING_AGENT_DIR", &dir)
            .env("PI_CODING_AGENT_DIR", &dir)
            .env("PI_OFFLINE", "1")
            .env("PI_TELEMETRY", "0");
        let output = command.output().map_err(|error| {
            format!("could not run '{} --list-models': {error}", self.opts.omo_bin)
        })?;
        if !output.status.success() {
            return Err(format!(
                "'{} --list-models' failed with exit {:?}",
                self.opts.omo_bin,
                output.status.code()
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut models: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for line in stdout.lines() {
            let mut parts = line.split_whitespace();
            let (Some(provider), Some(model)) = (parts.next(), parts.next()) else { continue };
            if provider == "provider" && model == "model" {
                continue;
            }
            if !auth_providers.contains(provider) || provider == "opencode-go-alt" {
                continue;
            }
            models.entry(provider.to_string()).or_default().insert(model.to_string());
        }
        let mut ids: Vec<String> = models.keys().cloned().collect();
        ids.sort_by(|a, b| (a != &self.host_provider, a).cmp(&(b != &self.host_provider, b)));
        let providers: Vec<Value> = ids
            .into_iter()
            .map(|id| {
                let names: Vec<Value> = models[&id]
                    .iter()
                    .map(|model| {
                        json!({
                            "id": model,
                            "name": model,
                            "isDefault": id == self.host_provider && model == &self.host_model,
                        })
                    })
                    .collect();
                json!({
                    "id": id,
                    "name": provider_display_name(&id),
                    "models": names,
                })
            })
            .collect();
        if providers.is_empty() {
            return Err("OmO listed no models for the authenticated providers".into());
        }
        Ok(providers)
    }

    fn seed_thread(&mut self) {
        let id = format!("thr-{}", self.next_thread_id);
        self.next_thread_id += 1;
        let omo_session_id = Some(id.clone());
        self.threads.push(Thread {
            id,
            title: "New thread".into(),
            updated_at: now_ms(),
            messages: Vec::new(),
            running: false,
            archived_at: None,
            forked_from_thread_id: None,
            forked_from_run_id: None,
            provider: None,
            model: None,
            runtime_mode: None,
            omo_session_id,
            project_id: Some(self.default_project_id.clone()),
            branch: None,
            worktree_path: None,
            base_ref: None,
            queued: Vec::new(),
            last_visited_at: None,
            thread_reads: HashMap::new(),
        });
        self.persist();
    }

    fn review_history_path(&self) -> PathBuf {
        self.opts.state_dir.join("review-history.json")
    }

    fn load_review_history(&mut self) {
        let path = self.review_history_path();
        let Ok(bytes) = std::fs::read(&path) else { return };
        match serde_json::from_slice::<HashMap<String, Value>>(&bytes) {
            Ok(history) => {
                // Migrate older dialog-id-keyed and malformed entries without panicking.
                let mut loaded = HashMap::new();
                for (key, mut entry) in history {
                    let Some(object) = entry.as_object_mut() else {
                        eprintln!(
                            "helmr-host: skipping malformed review history entry {key}: not an object"
                        );
                        continue;
                    };
                    let Some(thread_id) = object
                        .get("threadId")
                        .and_then(Value::as_str)
                        .filter(|thread| !thread.trim().is_empty())
                        .map(str::to_string)
                    else {
                        eprintln!(
                            "helmr-host: dropping review history entry {key}: missing threadId"
                        );
                        continue;
                    };
                    let dialog_id = object
                        .get("dialogId")
                        .and_then(Value::as_str)
                        .filter(|dialog| !dialog.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or(key);
                    object.insert("dialogId".into(), json!(dialog_id));
                    loaded.insert(review_history_key(&thread_id, &dialog_id), entry);
                }
                self.review_history = loaded;
            }
            Err(error) => {
                eprintln!("helmr-host: cannot read review history {}: {error}", path.display())
            }
        }
    }

    fn persist_review_history(&self) {
        if let Err(error) = secure_fs::secure_dir(&self.opts.state_dir) {
            eprintln!("helmr-host: cannot create state dir: {error}");
            return;
        }
        let path = self.review_history_path();
        let tmp =
            self.opts.state_dir.join(format!("review-history.json.tmp-{}", std::process::id()));
        let bytes = match serde_json::to_vec_pretty(&self.review_history) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("helmr-host: cannot encode review history: {error}");
                return;
            }
        };
        if let Err(error) = secure_fs::write_private(&tmp, &bytes) {
            eprintln!("helmr-host: cannot write {}: {error}", tmp.display());
            return;
        }
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            if let Err(error) = std::fs::rename(&tmp, &path) {
                eprintln!("helmr-host: cannot replace {}: {error}", path.display());
            }
        }
    }

    /// Attaches the accepted review history of one thread to its detail reply, so a restarted
    /// shim can rebuild the read-only card and its once-only marker.
    fn with_reviews(&self, thread_id: &str, mut detail: Value) -> Value {
        let reviews: serde_json::Map<String, Value> = self
            .review_history
            .iter()
            .filter(|(_, entry)| entry.get("threadId").and_then(Value::as_str) == Some(thread_id))
            .map(|(key, entry)| {
                let dialog_id =
                    entry.get("dialogId").and_then(Value::as_str).unwrap_or(key.as_str());
                (dialog_id.to_string(), entry.clone())
            })
            .collect();
        detail["reviewHistory"] = Value::Object(reviews);
        detail
    }

    fn thread_detail(&self, index: usize) -> Value {
        let thread = &self.threads[index];
        self.with_reviews(&thread.id, thread.detail())
    }

    /// Drops the accepted review history of deleted threads so a reused thread id cannot
    /// reattach old comments.
    fn forget_review_history(&mut self, thread_ids: &[String]) {
        let before = self.review_history.len();
        self.review_history.retain(|_, entry| {
            entry
                .get("threadId")
                .and_then(Value::as_str)
                .is_none_or(|id| !thread_ids.iter().any(|removed| removed == id))
        });
        if self.review_history.len() != before {
            self.persist_review_history();
        }
    }

    fn persist(&self) -> bool {
        if let Err(error) = secure_fs::secure_dir(&self.opts.state_dir) {
            eprintln!("helmr-host: cannot create state dir: {error}");
            return false;
        }
        let path = self.opts.state_dir.join("threads.json");
        let tmp = self.opts.state_dir.join(format!("threads.json.tmp-{}", std::process::id()));
        let bytes = match serde_json::to_vec_pretty(&self.threads) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("helmr-host: cannot encode threads: {error}");
                return false;
            }
        };
        if let Err(error) = secure_fs::write_private(&tmp, &bytes) {
            eprintln!("helmr-host: cannot write {}: {error}", tmp.display());
            return false;
        }
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            if let Err(error) = std::fs::rename(&tmp, &path) {
                eprintln!("helmr-host: cannot replace {}: {error}", path.display());
                return false;
            }
        }
        true
    }

    fn thread_summaries(&self) -> Vec<Value> {
        self.threads.iter().map(Thread::summary).collect()
    }

    fn project_settings_overrides(&self) -> Value {
        let mut map = serde_json::Map::new();
        for project in &self.projects {
            let mut entry = serde_json::Map::new();
            if let Some(mode) = &project.default_thread_env_mode {
                entry.insert("defaultThreadEnvMode".into(), json!(mode));
            }
            if let (Some(provider), Some(model)) =
                (&project.default_provider, &project.default_model)
            {
                entry.insert(
                    "defaultModelSelection".into(),
                    json!({ "instanceId": provider, "model": model }),
                );
            }
            if let Some(mode) = &project.default_runtime_mode {
                entry.insert("defaultRuntimeMode".into(), json!(mode));
            }
            if !entry.is_empty() {
                map.insert(project.id.clone(), Value::Object(entry));
            }
        }
        Value::Object(map)
    }

    fn hello_message(&self) -> Value {
        json!({
            "type": "hello",
            "host": "helmr-host",
            "engine": self.engine,
            "engineLabel": if self.engine == "omo" { "OmO (real engine)" } else { "OmO fixture (deterministic)" },
            "project": { "id": self.default_project_id, "name": self.project_name, "root": self.project_root.display().to_string() },
            "projects": self.projects.iter().map(project_summary).collect::<Vec<_>>(),
            "provider": self.host_provider,
            "model": self.host_model,
            "runtimeMode": self.host_runtime_mode,
            "defaultThreadEnvMode": self.default_thread_env_mode,
            "projectSettingsOverrides": self.project_settings_overrides(),
            "threads": self.thread_summaries(),
        })
    }

    fn broadcast(&mut self, value: &Value) {
        let outbound = Outbound::from_broadcast(value);
        if self.log_events && logger::enabled() {
            let bytes = outbound.size();
            logger::info(&event_log_line(value, bytes));
        }
        self.clients.retain(|client| {
            if !client.human.load(Ordering::SeqCst) {
                return true;
            }
            if client.tx.is_closed() {
                return false;
            }
            let _ = client.tx.push(outbound.clone());
            true
        });
    }

    fn broadcast_event(&mut self, thread_id: &str, event: Value) {
        self.broadcast(&json!({ "type": "event", "threadId": thread_id, "event": event }));
    }

    fn broadcast_threads(&mut self) {
        let threads = self.thread_summaries();
        self.broadcast(&json!({ "type": "threads_changed", "threads": threads }));
    }

    fn thread_index(&self, thread_id: &str) -> Option<usize> {
        self.threads.iter().position(|thread| thread.id == thread_id)
    }

    fn apply_user_message(&mut self, index: usize, text: &str) {
        let at = now_ms();
        let thread = &mut self.threads[index];
        thread.messages.push(Message {
            role: "user".into(),
            text: text.to_string(),
            input_intent: Some("turn_start".into()),
            at,
            id: String::new(),
            parent_id: None,
            reply_id: None,
        });
        if thread.title == "New thread" || thread.title.trim().is_empty() {
            let words = collapse_ws(text);
            thread.title =
                if words.is_empty() { "New thread".into() } else { truncate_chars(&words, 44) };
        }
        thread.updated_at = at;
        thread.running = true;
    }

    fn append_assistant_delta(&mut self, delta: &str) {
        let Some(thread_id) = self.active_thread.clone() else { return };
        let Some(index) = self.thread_index(&thread_id) else { return };
        let thread = &mut self.threads[index];
        let last_is_assistant = thread.messages.last().is_some_and(|m| m.role == "assistant");
        let at = now_ms();
        if !self.current_assistant || !last_is_assistant {
            thread.messages.push(Message {
                role: "assistant".into(),
                text: String::new(),
                input_intent: None,
                at,
                id: String::new(),
                parent_id: None,
                reply_id: None,
            });
            self.current_assistant = true;
        }
        if let Some(last) = thread.messages.last_mut() {
            last.text.push_str(delta);
        }
        thread.updated_at = at;
        self.broadcast_event(&thread_id, json!({ "type": "text_delta", "delta": delta }));
    }

    fn finalize_assistant(&mut self, text: &str) {
        let Some(thread_id) = self.active_thread.clone() else { return };
        let current = self.current_assistant;
        if let Some(index) = self.thread_index(&thread_id) {
            let thread = &mut self.threads[index];
            let last_is_assistant = thread.messages.last().is_some_and(|m| m.role == "assistant");
            if current && last_is_assistant {
                if let Some(last) = thread.messages.last_mut() {
                    last.text = text.to_string();
                }
            } else {
                thread.messages.push(Message {
                    role: "assistant".into(),
                    text: text.to_string(),
                    input_intent: None,
                    at: now_ms(),
                    id: String::new(),
                    parent_id: None,
                    reply_id: None,
                });
            }
            thread.updated_at = now_ms();
        }
        self.current_assistant = false;
        self.broadcast_event(&thread_id, json!({ "type": "assistant_final", "text": text }));
    }

    fn finish_run(&mut self, reason: &str) {
        if !self.active_run {
            return;
        }
        let thread_id = self.active_thread.take();
        let mut autostart = false;
        if let Some(id) = &thread_id {
            if let Some(index) = self.thread_index(id) {
                let thread = &mut self.threads[index];
                thread.running = false;
                thread.updated_at = now_ms();
                if thread
                    .messages
                    .last()
                    .is_some_and(|m| m.role == "assistant" && m.text.trim().is_empty())
                {
                    thread.messages.pop();
                }
                match reason {
                    "completed" => {
                        autostart = !thread.queued.is_empty()
                            && thread.queued.iter().all(|entry| !entry.held);
                    }
                    "error" => {
                        for entry in &mut thread.queued {
                            entry.held = true;
                        }
                    }
                    "stopped" => {
                        thread.queued.retain(|entry| entry.held);
                    }
                    _ => thread.queued.clear(),
                }
            }
        }
        self.active_run = false;
        self.engine_started = false;
        self.stopping_run_seq = None;
        self.current_assistant = false;
        self.fixture = None;
        self.dialogs.clear();
        self.pending_feedback = None;
        self.pending_inputs.clear();
        self.pending_prompt = None;
        self.autostart_thread = if autostart { thread_id.clone() } else { None };
        self.persist();
        if let Some(id) = thread_id {
            self.broadcast_event(&id, json!({ "type": "run_finished", "reason": reason }));
            self.broadcast_queue_changed(&id);
        }
        self.broadcast_threads();
    }

    fn take_autostart(&mut self) -> Option<(String, QueuedTurn)> {
        let thread_id = self.autostart_thread.take()?;
        if self.active_run {
            self.autostart_thread = Some(thread_id);
            return None;
        }
        let index = self.thread_index(&thread_id)?;
        if self.threads[index].queued.is_empty()
            || self.threads[index].queued.iter().any(|entry| entry.held)
        {
            return None;
        }
        let item = self.threads[index].queued.remove(0);
        self.threads[index].updated_at = now_ms();
        self.persist();
        self.broadcast_queue_changed(&thread_id);
        Some((thread_id, item))
    }

    fn restore_autostart(&mut self, thread_id: &str, item: QueuedTurn, error: &str) {
        if let Some(index) = self.thread_index(thread_id) {
            let mut item = item;
            item.held = true;
            self.threads[index].queued.insert(0, item);
            self.threads[index].updated_at = now_ms();
            self.persist();
            self.broadcast_queue_changed(thread_id);
        }
        self.broadcast_event(
            thread_id,
            json!({
                "type": "notice",
                "text": format!("Could not start the next queued message: {error}"),
                "level": "error",
            }),
        );
    }

    fn fail_run(&mut self, message: &str) {
        let thread_id = self.active_thread.clone();
        if let Some(id) = &thread_id {
            self.broadcast_event(id, json!({ "type": "run_error", "message": message }));
        }
        self.finish_run("error");
    }

    fn stop_run(&mut self, thread_id: &str, hold_queue: bool) -> Result<(), String> {
        if self.thread_index(thread_id).is_none() {
            return Err(format!("unknown thread: {thread_id}"));
        }
        if hold_queue
            && let Some(index) = self.thread_index(thread_id)
            && !self.threads[index].queued.is_empty()
        {
            for entry in &mut self.threads[index].queued {
                entry.held = true;
            }
            self.threads[index].updated_at = now_ms();
            self.persist();
            self.broadcast_queue_changed(thread_id);
        }
        if !self.active_run || self.active_thread.as_deref() != Some(thread_id) {
            return Ok(());
        }
        if let Some(fixture) = &self.fixture {
            fixture.stop.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let abort =
            json!({ "type": "abort", "awaitIdle": true, "clearQueue": true, "graceMs": 5000 });
        match self.omo.as_mut() {
            Some(proc) => {
                if let Err(error) = write_json_line(&mut proc.stdin, &abort) {
                    let message = format!("could not send stop to OmO: {error}");
                    self.fail_run(&message);
                    return Err(message);
                }
                self.stopping_run_seq = Some(self.active_run_seq);
                Ok(())
            }
            None => {
                self.finish_run("stopped");
                Ok(())
            }
        }
    }

    fn decide(&mut self, request: &Value) -> Result<(), String> {
        let dialog_id = request.get("dialogId").and_then(Value::as_str).unwrap_or("");
        let requested_thread = request.get("threadId").and_then(Value::as_str);
        let index = self.dialogs.iter().position(|dialog| {
            dialog.id == dialog_id
                && requested_thread.is_none_or(|thread| {
                    dialog.thread_id.as_deref().is_none_or(|owner| owner == thread)
                })
        });
        let Some(index) = index else {
            let already = match requested_thread {
                Some(thread) => {
                    self.review_history.contains_key(&review_history_key(thread, dialog_id))
                }
                None => self
                    .review_history
                    .values()
                    .any(|entry| entry.get("dialogId").and_then(Value::as_str) == Some(dialog_id)),
            };
            if already {
                return Err("this review card was already submitted".into());
            }
            return Err("no pending dialog with that id".into());
        };
        let dialog_thread = self.dialogs[index]
            .thread_id
            .clone()
            .or_else(|| self.active_thread.clone())
            .unwrap_or_default();
        // The once-only guard is scoped to the thread that owns this pending dialog: two
        // threads may reuse the same OmO dialog id without blocking each other.
        if self.review_history.contains_key(&review_history_key(&dialog_thread, dialog_id)) {
            return Err("this review card was already submitted".into());
        }
        // A cancellation closes the card without an answer, so it has no version to compare.
        let cancelled = request.get("cancelled").and_then(Value::as_bool).unwrap_or(false);
        // A review answer is bound to the card version it was written for. A stale answer is
        // refused before the dialog is taken, so the card stays pending for the current version.
        if !cancelled && let Some(version) = self.dialogs[index].version.clone() {
            let written = request.get("cardVersion").and_then(Value::as_str).unwrap_or("");
            if written != version {
                return Err(format!(
                    "stale review card: this card is at version {version}, but the answer was written for {}",
                    if written.is_empty() { "an older version" } else { written }
                ));
            }
        }
        let dialog = self.dialogs.remove(index);
        let feedback = request
            .get("feedback")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        let mut response = json!({ "type": "extension_ui_response", "id": dialog.id });
        if cancelled {
            response["cancelled"] = json!(true);
        } else {
            match dialog.method.as_str() {
                "confirm" => {
                    let confirmed = request
                        .get("confirmed")
                        .and_then(Value::as_bool)
                        .ok_or("missing `confirmed` for a confirm dialog")?;
                    response["confirmed"] = json!(confirmed);
                }
                "question" => {
                    if let Some(answers) = request.get("answers") {
                        response["answers"] = answers.clone();
                    } else {
                        let value = request.get("value").cloned().unwrap_or(Value::Null);
                        if value.is_null() {
                            return Err("missing `answers` for the question dialog".into());
                        }
                        response["answers"] = value;
                    }
                    if let Some(comment) = request
                        .get("comment")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        response["comment"] = json!(comment);
                    }
                }
                "select" | "input" | "editor" => {
                    let value = request.get("value").cloned().unwrap_or(Value::Null);
                    if value.is_null() {
                        return Err("missing `value` for the dialog answer".into());
                    }
                    response["value"] = value;
                }
                other => return Err(format!("unsupported dialog method: {other}")),
            }
        }
        let wants_feedback = dialog.method == "select"
            && response.get("value").and_then(Value::as_str) == Some("Deny with feedback");
        if wants_feedback {
            if let Some(feedback) = feedback {
                self.pending_feedback = Some(feedback);
            }
        }
        if let Some(proc) = self.omo.as_mut() {
            write_json_line(&mut proc.stdin, &response)
                .map_err(|error| format!("could not answer OmO: {error}"))?;
        }
        if !cancelled && let Some(version) = dialog.version.clone() {
            // The submitted review is immutable history: kept once, never rewritten by a retry,
            // and only when an answer was actually accepted (not a cancelled/closed card).
            let answers = request
                .get("reviewAnswers")
                .cloned()
                .unwrap_or_else(|| response.get("answers").cloned().unwrap_or(Value::Null));
            let thread_id = dialog.thread_id.clone().or_else(|| self.active_thread.clone());
            let thread_key = thread_id.clone().unwrap_or_default();
            let mut entry = json!({
                "dialogId": dialog.id,
                "version": version,
                "answers": answers,
                "submittedAt": now_ms(),
                "questions": normalize_review_questions(&dialog.questions),
            });
            if let Some(thread_id) = thread_id {
                entry["threadId"] = json!(thread_id);
            }
            self.review_history.entry(review_history_key(&thread_key, &dialog.id)).or_insert(entry);
            self.persist_review_history();
        }
        if let Some(thread_id) = dialog.thread_id.clone().or_else(|| self.active_thread.clone()) {
            self.broadcast_event(
                &thread_id,
                json!({ "type": "dialog_closed", "dialogId": dialog.id }),
            );
        }
        Ok(())
    }

    fn omo_agent_dir(&self) -> PathBuf {
        self.opts.omo_agent_dir.clone().unwrap_or_else(|| self.opts.state_dir.join("omo-agent"))
    }

    fn omo_agent_source(&self) -> Option<PathBuf> {
        std::env::var_os("HELMR_OMO_SOURCE_AGENT_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("OMO_CODING_AGENT_DIR").map(PathBuf::from))
            .or_else(|| std::env::var_os("SENPI_CODING_AGENT_DIR").map(PathBuf::from))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|home| PathBuf::from(home).join(".omo").join("agent"))
            })
    }

    fn prepare_omo_agent_dir(&mut self) -> Result<PathBuf, String> {
        let source = self.omo_agent_source();
        self.prepare_omo_agent_dir_from(source)
    }

    fn prepare_omo_agent_dir_from(&mut self, source: Option<PathBuf>) -> Result<PathBuf, String> {
        let dir = self.omo_agent_dir();
        secure_fs::secure_dir(&dir).map_err(|error| {
            format!("cannot create isolated OmO agent dir {}: {error}", dir.display())
        })?;
        if self.omo_agent_prepared {
            return Ok(dir);
        }
        if let Some(source) = source.filter(|source| source.is_dir()) {
            // Only credentials and model catalogs are copied; sessions, projects, logs and state
            // never leave the user's OmO directory.
            for name in ["auth.json", "models.json", "models-store.json"] {
                let dst = dir.join(name);
                let src = source.join(name);
                if !dst.exists() && src.is_file() {
                    secure_fs::copy_private(&src, &dst).map_err(|error| {
                        format!("cannot copy {} into isolated dir: {error}", src.display())
                    })?;
                }
            }
        }
        let settings = dir.join("settings.json");
        if !settings.exists() {
            let provider = self.host_provider.clone();
            let model = self.host_model.clone();
            let json = json!({
                "theme": "dark",
                "defaultProvider": provider,
                "defaultModel": model,
                "contextFiles": { "agentDirOnly": true },
            });
            secure_fs::write_private(
                &settings,
                &serde_json::to_vec_pretty(&json).unwrap_or_default(),
            )
            .map_err(|error| format!("cannot write isolated settings.json: {error}"))?;
        }
        self.omo_agent_prepared = true;
        Ok(dir)
    }

    fn omo_session_dir(&self, thread_id: &str) -> PathBuf {
        self.opts.state_dir.join("sessions").join(session_storage_key(thread_id))
    }

    fn stop_omo_process(&mut self) {
        if let Some(mut proc) = self.omo.take() {
            let _ = proc.child.kill();
            let _ = proc.child.wait();
        }
        self.omo_thread_id = None;
        self.omo_session_id.clear();
        self.omo_provider.clear();
        self.omo_model.clear();
        self.omo_permission_preset.clear();
        self.pending_prompt = None;
    }

    fn ensure_omo(
        &mut self,
        mut feed: EngineFeed,
        provider: &str,
        model: &str,
        permission_preset: &str,
        thread_id: &str,
        session_id: &str,
        workspace_root: &std::path::Path,
    ) -> Result<(), String> {
        if self.omo.is_some() {
            return Ok(());
        }
        let agent_dir = self.prepare_omo_agent_dir()?;
        let session_dir = self.omo_session_dir(thread_id);
        secure_fs::secure_dir(&session_dir).map_err(|error| {
            format!("cannot create OmO session dir {}: {error}", session_dir.display())
        })?;
        self.next_omo_generation += 1;
        let generation = self.next_omo_generation;
        feed.generation = generation;
        let mut command = Command::new(&self.opts.omo_bin);
        let test_extension = std::env::var_os("HELMR_OMO_TEST_EXTENSION")
            .map(PathBuf::from)
            .filter(|path| path.is_file());
        command.args(["--mode", "rpc", "--session-dir"]).arg(&session_dir).args([
            "--session-id",
            session_id,
            // Isolated engine profile: no user extensions, skills or prompt templates are
            // discovered, so nothing outside the temp agent dir is read or written.
            "--no-extensions",
            "--no-skills",
            "--no-prompt-templates",
            "--provider",
            provider,
            "--model",
            model,
            "--permission-preset",
            permission_preset,
        ]);
        if let Some(extension) = &test_extension {
            // Explicit, isolated verification extension for real OmO dialog triggers. It is
            // never discovered from the user profile and only loads when the test env names it.
            command.arg("--extension").arg(extension);
        }
        command
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in [
            "PI_SESSION_ID",
            "PI_SESSION_FILE",
            "PI_SESSION_CWD",
            "PI_GOAL_STORE_FILE",
            "PI_PROVIDER",
            "PI_MODEL",
            "PI_REASONING_LEVEL",
            "OMO_BROWSER_ENGINE",
            "HELMR_HOST_HUMAN_TOKEN",
            "HELMR_HOST_TOKEN",
            "HELMR_HOST_BOT_TOKENS",
            "HELMR_T3_TOKEN",
            "T3_TOKEN",
            "T3_URL",
        ] {
            command.env_remove(name);
        }
        command
            .env("OMO_CODING_AGENT_DIR", &agent_dir)
            .env("SENPI_CODING_AGENT_DIR", &agent_dir)
            .env("PI_CODING_AGENT_DIR", &agent_dir)
            .env("PI_OFFLINE", "1")
            .env("PI_TELEMETRY", "0");
        let mut child = command.spawn().map_err(|error| {
            format!("could not start `{}` (is OmO on PATH?): {error}", self.opts.omo_bin)
        })?;
        let stdin = child.stdin.take().ok_or("OmO stdin was not piped")?;
        let stdout = child.stdout.take().ok_or("OmO stdout was not piped")?;
        let stderr = child.stderr.take().ok_or("OmO stderr was not piped")?;
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                logger::info(&format!("[omo] stderr bytes={}", line.len()));
            }
        });
        let auto_shared = feed.shared.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            let start_next = |shared: &Option<Arc<Shared>>| {
                if let Some(shared) = shared {
                    let Some((thread_id, item)) = ({
                        let mut core =
                            feed.core.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        core.take_autostart()
                    }) else {
                        return;
                    };
                    let result = shared.send(
                        &thread_id,
                        &item.text,
                        "prompt",
                        Some(item.message_id.clone()),
                        item.provider.clone(),
                        item.model.clone(),
                        item.runtime_mode.clone(),
                        &item.attachments,
                    );
                    if let Err(error) = result {
                        let mut core =
                            feed.core.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        core.restore_autostart(&thread_id, item, &error);
                    }
                }
            };
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(value) => {
                        {
                            let mut core =
                                feed.core.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                            core.on_omo_value(&value);
                        }
                        start_next(&auto_shared);
                    }
                    Err(error) => logger::info(&format!(
                        "[omo] non-json stdout ({error}): bytes={}",
                        trimmed.len()
                    )),
                }
            }
            let mut core = feed.core.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            core.on_omo_exit(feed.generation);
        });
        self.omo = Some(OmoProc { stdin, child, generation });
        self.omo_provider = provider.to_string();
        self.omo_model = model.to_string();
        self.omo_permission_preset = permission_preset.to_string();
        self.omo_thread_id = Some(thread_id.to_string());
        self.omo_session_id = session_id.to_string();
        eprintln!(
            "helmr-host: started OmO ({}) provider={provider} model={model} preset={permission_preset} session={session_id} dir={} cwd={} with isolated agent dir {}",
            self.opts.omo_bin,
            session_dir.display(),
            workspace_root.display(),
            agent_dir.display()
        );
        Ok(())
    }

    fn on_omo_exit(&mut self, generation: u64) {
        if self.omo.as_ref().map(|proc| proc.generation) != Some(generation) {
            return;
        }
        self.omo = None;
        self.omo_thread_id = None;
        self.omo_agent_prepared = false;
        if self.active_run && self.engine == "omo" {
            let message = "the OmO engine process exited before the turn finished";
            self.fail_run(message);
        }
    }

    fn attachment_key(id: &str) -> Result<String, String> {
        if id.is_empty()
            || id.len() > 128
            || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return Err("invalid attachment id".into());
        }
        Ok(id.to_string())
    }

    fn attachment_dir(&self) -> PathBuf {
        self.opts.state_dir.join("attachments")
    }

    fn attachment_put(&self, payload: &Value) -> Result<Value, String> {
        let id = payload
            .get("attachmentId")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing attachmentId".to_string())?;
        let key = Self::attachment_key(id)?;
        let raw_mime = payload.get("mimeType").and_then(Value::as_str).unwrap_or("");
        let Some(mime) = normalized_raster_mime(raw_mime) else {
            return Err(
                "HelmR passes only raster image attachments (png, jpeg, gif, webp, bmp) to OmO."
                    .into(),
            );
        };
        let data = payload
            .get("dataBase64")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing attachment bytes".to_string())?;
        let bytes = workspace::base64_decode(data)?;
        if bytes.len() > 10 * 1024 * 1024 {
            return Err("image attachment exceeds the 10 MiB limit".into());
        }
        if !raster_magic_matches(mime, &bytes) {
            return Err("attachment bytes do not match the declared raster image type".into());
        }
        let name = payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("image")
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>();
        let dir = self.attachment_dir();
        secure_fs::secure_dir(&dir)
            .map_err(|error| format!("could not create attachment storage: {error}"))?;
        secure_fs::write_private(&dir.join(format!("{key}.bin")), &bytes)
            .map_err(|error| format!("could not store image attachment: {error}"))?;
        let meta = json!({
            "attachmentId": key,
            "name": name,
            "mimeType": mime,
            "sizeBytes": bytes.len(),
        });
        secure_fs::write_private(&dir.join(format!("{key}.json")), meta.to_string().as_bytes())
            .map_err(|error| format!("could not store attachment metadata: {error}"))?;
        Ok(json!({
            "ok": true,
            "attachmentId": key,
            "sizeBytes": bytes.len(),
        }))
    }

    fn attachment_load(&self, id: &str) -> Result<(Value, Vec<u8>), String> {
        let key = Self::attachment_key(id)?;
        let dir = self.attachment_dir();
        let meta = std::fs::read_to_string(dir.join(format!("{key}.json")))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .ok_or_else(|| "image attachment was not found on this host".to_string())?;
        let bytes = std::fs::read(dir.join(format!("{key}.bin")))
            .map_err(|_| "image attachment bytes were not found on this host".to_string())?;
        Ok((meta, bytes))
    }

    fn attachment_get(&self, id: &str) -> Result<Value, String> {
        let (meta, bytes) = self.attachment_load(id)?;
        Ok(json!({
            "ok": true,
            "attachmentId": id,
            "name": meta.get("name").cloned().unwrap_or(json!("image")),
            "mimeType": meta.get("mimeType").cloned().unwrap_or(json!("image/png")),
            "sizeBytes": bytes.len(),
            "dataBase64": workspace::base64_encode(&bytes),
        }))
    }

    fn attachment_delete(&self, id: &str) -> Result<(), String> {
        let key = Self::attachment_key(id)?;
        let dir = self.attachment_dir();
        let _ = std::fs::remove_file(dir.join(format!("{key}.bin")));
        let _ = std::fs::remove_file(dir.join(format!("{key}.json")));
        Ok(())
    }

    fn attachment_images(&self, attachments: &[Value]) -> Result<Vec<Value>, String> {
        if attachments.is_empty() {
            return Ok(Vec::new());
        }
        if attachments.len() > 10 {
            return Err("too many image attachments for one message".into());
        }
        let mut images = Vec::new();
        let mut total = 0usize;
        for item in attachments {
            let kind =
                item.get("type").or_else(|| item.get("kind")).and_then(Value::as_str).unwrap_or("");
            if kind != "image" {
                return Err(
                    "Only image attachments are supported by the OmO RPC protocol; file attachments are disabled in HelmR."
                        .into(),
                );
            }
            let Some(id) =
                item.get("id").or_else(|| item.get("attachmentId")).and_then(Value::as_str)
            else {
                return Err("an image attachment is missing its id".into());
            };
            let (meta, bytes) = self.attachment_load(id)?;
            let Some(mime) =
                meta.get("mimeType").and_then(Value::as_str).and_then(normalized_raster_mime)
            else {
                return Err("only raster image attachments are supported by OmO".into());
            };
            if !raster_magic_matches(mime, &bytes) {
                return Err("attachment bytes do not match the stored raster image type".into());
            }
            total += bytes.len();
            if total > 20 * 1024 * 1024 {
                return Err("image attachments exceed the 20 MiB message limit".into());
            }
            images.push(json!({
                "type": "image",
                "data": workspace::base64_encode(&bytes),
                "mimeType": mime,
            }));
        }
        Ok(images)
    }

    fn queued_public(&self, thread_id: &str) -> Vec<Value> {
        self.thread_index(thread_id)
            .map(|index| {
                self.threads[index].queued.iter().map(QueuedTurn::public_json).collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    fn broadcast_queue_changed(&mut self, thread_id: &str) {
        let queued = self.queued_public(thread_id);
        self.broadcast_event(thread_id, json!({ "type": "queue_changed", "queued": queued }));
    }

    fn on_omo_value(&mut self, value: &Value) {
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "response" {
            let command_id = value.get("id").and_then(Value::as_str).unwrap_or("");
            if let Some(tx) = self.pending_queue_ops.remove(command_id) {
                let _ = tx.send(value.clone());
                return;
            }
        }
        match kind {
            "message_update" => {
                if !self.active_run {
                    return;
                }
                let Some(assistant) = value.get("assistantMessageEvent") else { return };
                if assistant.get("type").and_then(Value::as_str) == Some("text_delta") {
                    if let Some(delta) = assistant.get("delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            self.append_assistant_delta(delta);
                        }
                    }
                }
            }
            "tool_execution_start" => {
                if let Some(thread_id) = self.active_thread.clone() {
                    self.current_assistant = false;
                    let name = value.get("toolName").and_then(Value::as_str).unwrap_or("tool");
                    let call = value.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                    self.broadcast_event(
                        &thread_id,
                        json!({ "type": "tool_start", "name": name, "toolCallId": call }),
                    );
                }
            }
            "tool_execution_end" => {
                if let Some(thread_id) = self.active_thread.clone() {
                    let name = value.get("toolName").and_then(Value::as_str).unwrap_or("tool");
                    let failed = value.get("isError").and_then(Value::as_bool).unwrap_or(false);
                    self.broadcast_event(
                        &thread_id,
                        json!({ "type": "tool_end", "name": name, "isError": failed }),
                    );
                }
            }
            "message_start" => {
                let Some(message) = value.get("message") else { return };
                if message.get("role").and_then(Value::as_str) == Some("user") {
                    let text = assistant_text(message);
                    if !text.is_empty() {
                        self.on_omo_user_message(&text);
                    }
                }
            }
            "message_end" => {
                let Some(message) = value.get("message") else { return };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    return;
                }
                let provider_error = message
                    .get("errorMessage")
                    .or_else(|| value.get("errorMessage"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        (message.get("stopReason").and_then(Value::as_str) == Some("error"))
                            .then(|| "provider returned an error".to_string())
                    });
                if let Some(error) = provider_error {
                    if self.active_run {
                        self.fail_run(&format!("OmO provider error: {error}"));
                    }
                    return;
                }
                let text = assistant_text(message);
                if self.active_run && !text.is_empty() {
                    self.finalize_assistant(&text);
                } else {
                    self.current_assistant = false;
                }
            }
            "agent_start" | "turn_start" => {
                if self.active_run {
                    self.engine_started = true;
                }
            }
            "agent_end" => {
                if value.get("aborted").and_then(Value::as_bool) == Some(true) && self.active_run {
                    self.finish_run("stopped");
                }
            }
            "agent_settled" | "agent_idle" => {
                if self.active_run && self.engine_started && self.engine == "omo" {
                    self.finish_run("completed");
                }
            }
            "response" => {
                let command = value.get("command").and_then(Value::as_str).unwrap_or("");
                let success = value.get("success").and_then(Value::as_bool).unwrap_or(false);
                if matches!(command, "set_model" | "set_permission_preset") {
                    if let Some(mut pending) = self.pending_prompt.take() {
                        if !success {
                            let message = response_error(value);
                            self.fail_run(&format!(
                                "OmO could not apply model or permissions: {message}"
                            ));
                            return;
                        }
                        if command == "set_model" {
                            pending.need_model = false;
                            self.omo_provider = pending.target_provider.clone();
                            self.omo_model = pending.target_model.clone();
                            eprintln!(
                                "helmr-host: applied OmO model switch provider={} model={}",
                                self.omo_provider, self.omo_model
                            );
                        } else {
                            pending.need_preset = false;
                            self.omo_permission_preset = pending.target_preset.clone();
                            eprintln!(
                                "helmr-host: applied OmO permission preset={}",
                                self.omo_permission_preset
                            );
                        }
                        if pending.need_model || pending.need_preset {
                            self.pending_prompt = Some(pending);
                        } else {
                            let mut prompt = json!({
                                "id": pending.command_id,
                                "type": "prompt",
                                "message": pending.text,
                            });
                            if !pending.images.is_empty() {
                                prompt["images"] = json!(pending.images);
                            }
                            let write = match self.omo.as_mut() {
                                Some(proc) => write_json_line(&mut proc.stdin, &prompt),
                                None => Err(std::io::Error::other("OmO process is not running")),
                            };
                            if let Err(error) = write {
                                self.fail_run(&format!("could not write to OmO: {error}"));
                            }
                        }
                    }
                    return;
                }
                match command {
                    "prompt" if !success => {
                        let message = response_error(value);
                        if self.active_run {
                            self.fail_run(&message);
                        }
                    }
                    "abort" if success && self.active_run => {
                        // `awaitIdle` answers after the turn is idle (or the grace window passed).
                        // Only let it finish the run it was requested for; a late answer must not
                        // end a newer turn started in the meantime.
                        if self.stopping_run_seq == Some(self.active_run_seq) {
                            self.finish_run("stopped");
                        }
                    }
                    "steer" | "follow_up" if !success => {
                        let command_id = value.get("id").and_then(Value::as_str).unwrap_or("");
                        let refused = self
                            .pending_inputs
                            .iter()
                            .position(|input| input.id == command_id)
                            .and_then(|index| self.pending_inputs.remove(index));
                        if let Some(input) = refused {
                            let message = response_error(value);
                            if input.mode == "follow_up" {
                                if let Some(thread_id) = self.active_thread.clone() {
                                    self.broadcast_event(
                                        &thread_id,
                                        json!({
                                            "type": "queued_message_failed",
                                            "messageId": input.message_id,
                                            "error": message,
                                        }),
                                    );
                                }
                            } else if let Some(thread_id) = self.active_thread.clone() {
                                self.broadcast_event(
                                    &thread_id,
                                    json!({
                                        "type": "notice",
                                        "text": format!("OmO refused steer: {message}"),
                                        "level": "error",
                                    }),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            "queue_update" => {
                // HelmR owns queued follow-ups locally, so OmO's queue is not the source of
                // truth any more. Keep logging provider updates without overwriting our queue.
                let ordered =
                    value.get("ordered").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                eprintln!("helmr-host: ignored OmO queue_update entries={ordered}");
            }
            "pending_input_update" => {}
            "extension_ui_request" => self.on_extension_ui(value),
            "auto_retry_start" => {
                if let Some(thread_id) = self.active_thread.clone() {
                    let attempt = value.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                    self.broadcast_event(
                        &thread_id,
                        json!({ "type": "notice", "text": format!("Retrying OmO request (attempt {attempt})…") }),
                    );
                }
            }
            "extension_error" => {
                if let Some(thread_id) = self.active_thread.clone() {
                    let text =
                        value.get("error").or_else(|| value.get("message")).and_then(Value::as_str);
                    if let Some(text) = text {
                        self.broadcast_event(
                            &thread_id,
                            json!({ "type": "notice", "text": format!("OmO extension: {}", truncate_chars(text, 180)) }),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn on_omo_user_message(&mut self, text: &str) {
        let Some(index) =
            self.pending_inputs.iter().position(|input| input.text.trim() == text.trim())
        else {
            return;
        };
        let Some(input) = self.pending_inputs.remove(index) else { return };
        let Some(thread_id) = self.active_thread.clone() else { return };
        let intent = if input.mode == "steer" { "steer" } else { "queued_turn" };
        if let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == thread_id) {
            if input.mode == "follow_up" {
                thread
                    .queued
                    .retain(|entry| Some(entry.message_id.as_str()) != input.message_id.as_deref());
            }
            thread.messages.push(Message {
                role: "user".into(),
                text: text.to_string(),
                input_intent: Some(intent.into()),
                at: now_ms(),
                id: String::new(),
                parent_id: None,
                reply_id: None,
            });
            thread.updated_at = now_ms();
        }
        self.persist();
        if input.mode == "steer" {
            self.broadcast_event(
                &thread_id,
                json!({
                    "type": "user_message",
                    "text": text,
                    "inputIntent": "steer",
                    "messageId": input.message_id,
                }),
            );
        } else {
            self.broadcast_event(
                &thread_id,
                json!({
                    "type": "queued_turn_started",
                    "text": text,
                    "messageId": input.message_id,
                    "inputIntent": "queued_turn",
                }),
            );
        }
        self.broadcast_threads();
    }

    fn on_extension_ui(&mut self, value: &Value) {
        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
        if matches!(method, "input" | "editor") {
            if let Some(feedback) = self.pending_feedback.take() {
                let id = value.get("id").and_then(Value::as_str).unwrap_or("");
                if !id.is_empty() {
                    let response = json!({
                        "type": "extension_ui_response",
                        "id": id,
                        "value": feedback,
                    });
                    if let Some(proc) = self.omo.as_mut() {
                        let _ = write_json_line(&mut proc.stdin, &response);
                    }
                }
                return;
            }
        }
        match method {
            "select" | "confirm" | "input" | "editor" | "question" => {
                let id = value.get("id").and_then(Value::as_str).unwrap_or("");
                if id.is_empty() {
                    return;
                }
                let title = value.get("title").and_then(Value::as_str).unwrap_or("Decision needed");
                let message = value.get("message").and_then(Value::as_str);
                let options: Vec<String> = value
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items.iter().filter_map(Value::as_str).map(str::to_string).collect()
                    })
                    .unwrap_or_default();
                let version =
                    value.get("questions").and_then(Value::as_array).and_then(|questions| {
                        questions.iter().find_map(|question| {
                            question
                                .get("version")
                                .and_then(Value::as_str)
                                .filter(|version| !version.trim().is_empty())
                                .map(str::to_string)
                        })
                    });
                let pending = PendingDialog {
                    id: id.to_string(),
                    method: method.to_string(),
                    version,
                    thread_id: self.active_thread.clone(),
                    questions: value.get("questions").cloned().unwrap_or(Value::Null),
                };
                // The same card can be reissued at a newer version under the same dialog id in
                // the same thread: replace that pending entry so decide validates against the
                // version on show. A pending dialog in another thread is a separate card.
                if let Some(existing) = self
                    .dialogs
                    .iter_mut()
                    .find(|dialog| dialog.id == pending.id && dialog.thread_id == pending.thread_id)
                {
                    *existing = pending;
                } else {
                    self.dialogs.push(pending);
                }
                if let Some(thread_id) = self.active_thread.clone() {
                    self.broadcast_event(
                        &thread_id,
                        json!({
                            "type": "dialog",
                            "dialogId": id,
                            "method": method,
                            "title": title,
                            "message": message,
                            "options": options,
                            "requestId": value.get("requestId").cloned(),
                            "toolCallId": value.get("toolCallId").cloned(),
                            "questions": value.get("questions").cloned(),
                            "placeholder": value.get("placeholder").cloned(),
                            "prefill": value.get("prefill").cloned(),
                            "secret": value.get("secret").cloned(),
                            "permissionRequest": value.get("permissionRequest").cloned(),
                        }),
                    );
                }
            }
            "notify" => {
                if let Some(thread_id) = self.active_thread.clone() {
                    let message = value.get("message").and_then(Value::as_str).unwrap_or("");
                    let level = value.get("notifyType").and_then(Value::as_str).unwrap_or("info");
                    if !message.is_empty() {
                        self.broadcast_event(
                            &thread_id,
                            json!({ "type": "notice", "text": truncate_chars(message, 180), "level": level }),
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Shared host state and engine bridge

/// Cloneable reference to the shared core used by background threads.
#[derive(Clone)]
struct Shared {
    core: Arc<Mutex<Core>>,
    terminals: Arc<Mutex<terminal::TerminalManager>>,
    dori_send_queue: Arc<DoriSendQueue>,
}

/// Reference passed to the OmO stdout reader thread.
struct EngineFeed {
    core: Arc<Mutex<Core>>,
    generation: u64,
    shared: Option<Arc<Shared>>,
}

impl Shared {
    fn new(opts: Options) -> Self {
        let core = Arc::new(Mutex::new(Core::new(opts)));
        let dori_send_queue = Arc::new(DoriSendQueue::new());
        let worker_queue = Arc::clone(&dori_send_queue);
        let worker_core = Arc::clone(&core);
        let _ = std::thread::Builder::new()
            .name("helmr-dori-send-queue".into())
            .spawn(move || run_dori_send_worker(worker_core, worker_queue));
        let broadcast_core = Arc::clone(&core);
        let broadcast: terminal::Broadcast = Arc::new(move |value: Value| {
            let mut core = broadcast_core.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            core.broadcast(&value);
        });
        let terminals = Arc::new(Mutex::new(terminal::TerminalManager::new(broadcast)));
        let pairing = core.lock().unwrap_or_else(|p| p.into_inner()).pairing.clone();
        let weak = Arc::downgrade(&core);
        pairing.set_message_handler(Arc::new(move |device_id, payload| {
            let core = weak.upgrade().ok_or("helmr host is shutting down")?;
            let mut core = core.lock().unwrap_or_else(|p| p.into_inner());
            core.on_paired_frame(device_id, payload)
        }));
        let watcher_core = Arc::clone(&core);
        let _ =
            std::thread::Builder::new().name("helmr-dori-reply-watcher".into()).spawn(move || {
                let mut retry_worker: Option<std::thread::JoinHandle<()>> = None;
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    if retry_worker.as_ref().is_some_and(|handle| handle.is_finished())
                        && let Some(handle) = retry_worker.take()
                    {
                        let _ = handle.join();
                    }
                    let compaction = {
                        let mut core = watcher_core.lock().unwrap_or_else(|p| p.into_inner());
                        let (_, compaction) = core.poll_dori_replies_state();
                        compaction
                    };
                    if let Some(compaction) = compaction
                        && compaction.run()
                    {
                        let mut core = watcher_core.lock().unwrap_or_else(|p| p.into_inner());
                        core.inbound.finish_outbox_compaction();
                    }
                    if retry_worker.is_some() {
                        continue;
                    }
                    let batch = {
                        let mut core = watcher_core.lock().unwrap_or_else(|p| p.into_inner());
                        core.prepare_dori_retry_batch(now_ms())
                    };
                    let Some(batch) = batch else { continue };
                    let core_for_worker = Arc::clone(&watcher_core);
                    let worker_batch = batch.clone();
                    let spawned = std::thread::Builder::new()
                        .name("helmr-dori-retry".into())
                        .spawn(move || {
                            let results = worker_batch
                                .jobs
                                .iter()
                                .map(|job| DoriPushResult {
                                    id: job.id.clone(),
                                    route: job
                                        .plan
                                        .as_ref()
                                        .map(|plan| plan.execute())
                                        .map_err(|e| e.clone()),
                                })
                                .collect();
                            let mut core =
                                core_for_worker.lock().unwrap_or_else(|p| p.into_inner());
                            core.finish_dori_retry_batch(worker_batch, results);
                        });
                    match spawned {
                        Ok(handle) => retry_worker = Some(handle),
                        Err(error) => {
                            let results = batch
                                .jobs
                                .iter()
                                .map(|job| DoriPushResult {
                                    id: job.id.clone(),
                                    route: Err(format!(
                                        "could not start dori retry worker: {error}"
                                    )),
                                })
                                .collect();
                            let mut core = watcher_core.lock().unwrap_or_else(|p| p.into_inner());
                            core.finish_dori_retry_batch(batch, results);
                        }
                    }
                }
            });
        Self { core, terminals, dori_send_queue }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn send(
        self: &Arc<Self>,
        thread_id: &str,
        text: &str,
        mode: &str,
        message_id: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        runtime_mode: Option<String>,
        attachments: &[Value],
    ) -> Result<(), String> {
        if let Some(mode) = runtime_mode.as_deref() {
            let mode = mode.trim();
            if !mode.is_empty() && !is_supported_runtime_mode(mode) {
                return Err(format!("unsupported runtimeMode: {mode}"));
            }
        }
        let text = text.trim().to_string();
        if text.is_empty() && attachments.is_empty() {
            return Err("the message is empty".into());
        }
        let mut mode = match mode {
            "steer" => "steer",
            "restart" => "restart",
            "follow_up" | "queue" | "queue_after_active" => "follow_up",
            _ => "prompt",
        };
        if mode == "restart" {
            let active_here = {
                let core = self.lock();
                core.active_run && core.active_thread.as_deref() == Some(thread_id)
            };
            if active_here {
                self.lock().stop_run(thread_id, false)?;
                let shared = Arc::clone(self);
                let thread_id = thread_id.to_string();
                let text = text.clone();
                let message_id = message_id.clone();
                let provider = provider.clone();
                let model = model.clone();
                let runtime_mode = runtime_mode.clone();
                let attachments = attachments.to_vec();
                std::thread::spawn(move || {
                    let deadline = std::time::Instant::now() + Duration::from_secs(15);
                    loop {
                        let idle = {
                            let core = shared.lock();
                            !(core.active_run
                                && core.active_thread.as_deref() == Some(thread_id.as_str()))
                        };
                        if idle {
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            let mut core = shared.lock();
                            core.broadcast_event(
                                &thread_id,
                                json!({
                                    "type": "notice",
                                    "text": "Restart-to-send timed out waiting for the running turn to stop.",
                                    "level": "error",
                                }),
                            );
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if let Err(error) = shared.send(
                        &thread_id,
                        &text,
                        "prompt",
                        message_id,
                        provider,
                        model,
                        runtime_mode,
                        &attachments,
                    ) {
                        let mut core = shared.lock();
                        core.broadcast_event(
                            &thread_id,
                            json!({
                                "type": "notice",
                                "text": format!("Restart-to-send could not start the new turn: {error}"),
                                "level": "error",
                            }),
                        );
                    }
                });
                return Ok(());
            }
            mode = "prompt";
        }
        let mut core = self.lock();
        let Some(index) = core.thread_index(thread_id) else {
            return Err(format!("unknown thread: {thread_id}"));
        };
        let images = core.attachment_images(attachments)?;
        let nonempty =
            |value: Option<String>| value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let desired_provider = nonempty(provider)
            .or_else(|| core.threads[index].provider.clone())
            .unwrap_or_else(|| core.host_provider.clone());
        let desired_model = nonempty(model)
            .or_else(|| core.threads[index].model.clone())
            .unwrap_or_else(|| core.host_model.clone());
        let desired_runtime =
            nonempty(runtime_mode).filter(|mode| is_supported_runtime_mode(mode)).or_else(|| {
                core.threads[index]
                    .runtime_mode
                    .clone()
                    .filter(|mode| is_supported_runtime_mode(mode))
            });
        let desired_preset = if let Some(preset) = core.opts.permission_preset.clone() {
            preset
        } else if let Some(mode) = desired_runtime.as_deref() {
            preset_for_runtime_mode(mode).to_string()
        } else {
            core.current_permission_preset()
        };
        if core.active_run {
            if core.active_thread.as_deref() != Some(thread_id) {
                return Err("another thread is running; stop it first".into());
            }
            if core.engine == "fixture" {
                return Err("queue/steer requires the real OmO engine".into());
            }
            if mode == "prompt" {
                return Err("a turn is already running; use steer or queue it".into());
            }
            let generated_id = format!("qmsg-{}-{}", thread_id, core.next_input_id);
            let message_id = message_id.filter(|id| !id.trim().is_empty()).unwrap_or(generated_id);
            if mode == "follow_up" {
                // The host owns the queue so every entry keeps its own model, runtime and images
                // until it is actually sent; OmO only sees the prompt when its turn starts.
                let order = core.next_queue_order;
                core.next_queue_order += 1000;
                core.threads[index].queued.push(QueuedTurn {
                    message_id: message_id.clone(),
                    text: text.clone(),
                    attachments: attachments.to_vec(),
                    provider: Some(desired_provider.clone()),
                    model: Some(desired_model.clone()),
                    runtime_mode: desired_runtime.clone(),
                    created_at: now_ms(),
                    omo_queued_id: None,
                    omo_client_message_id: Some(message_id.clone()),
                    revision: Some(1),
                    enqueue_order: Some(order),
                    held: false,
                });
                core.persist();
                core.broadcast_event(
                    thread_id,
                    json!({
                        "type": "queued_message",
                        "text": text,
                        "messageId": message_id,
                        "attachments": attachments,
                        "inputIntent": "queued_turn",
                    }),
                );
                core.broadcast_queue_changed(thread_id);
                return Ok(());
            }
            let command_id = format!("q{}", core.next_input_id);
            core.next_input_id += 1;
            core.pending_inputs.push_back(PendingInput {
                id: command_id.clone(),
                mode: mode.to_string(),
                text: text.clone(),
                message_id: Some(message_id.clone()),
            });
            let mut command = json!({
                "id": command_id,
                "type": "steer",
                "message": text.clone(),
                "clientMessageId": message_id.clone(),
            });
            if !images.is_empty() {
                command["images"] = json!(images);
            }
            let write = match core.omo.as_mut() {
                Some(proc) => write_json_line(&mut proc.stdin, &command),
                None => Err(std::io::Error::other("OmO process is not running")),
            };
            if let Err(error) = write {
                core.pending_inputs.pop_back();
                return Err(format!("could not write to OmO: {error}"));
            }
            return Ok(());
        }
        let session_id =
            core.threads[index].omo_session_id.clone().unwrap_or_else(|| thread_id.to_string());
        core.threads[index].omo_session_id = Some(session_id.clone());
        if core.omo.is_some() && core.omo_thread_id.as_deref() != Some(thread_id) {
            eprintln!(
                "helmr-host: switching OmO session to thread {thread_id} session={session_id}"
            );
            core.stop_omo_process();
        }
        let command_id = format!("p{}", core.next_input_id);
        core.next_input_id += 1;
        if core.engine == "fixture" {
            core.run_seq += 1;
            let seq = core.run_seq;
            let stop = Arc::new(AtomicBool::new(false));
            core.fixture = Some(FixtureRun { seq, stop: Arc::clone(&stop) });
            core.apply_user_message(index, &text);
            core.active_thread = Some(thread_id.to_string());
            core.active_run = true;
            core.active_run_seq = seq;
            core.stopping_run_seq = None;
            core.engine_started = false;
            core.current_assistant = false;
            core.persist();
            core.broadcast_event(thread_id, json!({ "type": "user_message", "text": text }));
            core.broadcast_event(thread_id, json!({ "type": "run_started" }));
            core.broadcast_threads();
            drop(core);
            let feed = Shared {
                core: Arc::clone(&self.core),
                terminals: Arc::clone(&self.terminals),
                dori_send_queue: Arc::clone(&self.dori_send_queue),
            };
            let thread_id = thread_id.to_string();
            std::thread::spawn(move || fixture_worker(feed, thread_id, seq, stop));
            return Ok(());
        }
        // Real OmO: start it if needed, apply model/permission switches through OmO's RPC
        // before sending the prompt, then let the normal run/event path continue.
        let mut write_prompt_now = true;
        let workspace_root = core.thread_workspace_root(index);
        if core.omo.is_none() {
            let feed = EngineFeed {
                core: Arc::clone(&self.core),
                generation: 0,
                shared: Some(Arc::clone(self)),
            };
            core.ensure_omo(
                feed,
                &desired_provider,
                &desired_model,
                &desired_preset,
                thread_id,
                &session_id,
                &workspace_root,
            )?;
        } else {
            let need_model =
                core.omo_provider != desired_provider || core.omo_model != desired_model;
            let need_preset = core.omo_permission_preset != desired_preset;
            if need_model || need_preset {
                let mut setup_error = None;
                if need_model {
                    let command = json!({
                        "type": "set_model",
                        "provider": desired_provider,
                        "modelId": desired_model,
                        "scope": "session",
                    });
                    if let Some(proc) = core.omo.as_mut() {
                        if let Err(error) = write_json_line(&mut proc.stdin, &command) {
                            setup_error = Some(format!("could not switch OmO model: {error}"));
                        }
                    }
                }
                if setup_error.is_none() && need_preset {
                    let command = json!({
                        "type": "set_permission_preset",
                        "permissionPreset": desired_preset,
                    });
                    if let Some(proc) = core.omo.as_mut() {
                        if let Err(error) = write_json_line(&mut proc.stdin, &command) {
                            setup_error =
                                Some(format!("could not switch OmO permission preset: {error}"));
                        }
                    }
                }
                if let Some(error) = setup_error {
                    return Err(error);
                }
                core.pending_prompt = Some(PendingPrompt {
                    text: text.clone(),
                    images: images.clone(),
                    command_id: command_id.clone(),
                    need_model,
                    need_preset,
                    target_provider: desired_provider.clone(),
                    target_model: desired_model.clone(),
                    target_preset: desired_preset.clone(),
                });
                write_prompt_now = false;
            }
        }
        if write_prompt_now {
            let mut prompt = json!({ "id": command_id, "type": "prompt", "message": text });
            if !images.is_empty() {
                prompt["images"] = json!(images);
            }
            let write = match core.omo.as_mut() {
                Some(proc) => write_json_line(&mut proc.stdin, &prompt),
                None => Err(std::io::Error::other("OmO process is not running")),
            };
            if let Err(error) = write {
                if let Some(mut proc) = core.omo.take() {
                    let _ = proc.child.kill();
                    let _ = proc.child.wait();
                }
                return Err(format!("could not write to OmO: {error}"));
            }
        }
        core.apply_user_message(index, &text);
        core.active_thread = Some(thread_id.to_string());
        core.active_run = true;
        core.run_seq += 1;
        core.active_run_seq = core.run_seq;
        core.stopping_run_seq = None;
        core.engine_started = false;
        core.current_assistant = false;
        core.persist();
        core.broadcast_event(thread_id, json!({ "type": "user_message", "text": text }));
        core.broadcast_event(thread_id, json!({ "type": "run_started" }));
        core.broadcast_threads();
        Ok(())
    }

    fn queue_edit(
        self: &Arc<Self>,
        thread_id: &str,
        message_id: &str,
        text: &str,
        attachments: Option<&[Value]>,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Result<Value, String> {
        let text = text.trim().to_string();
        let mut core = self.lock();
        let Some(index) = core.thread_index(thread_id) else {
            return Err(format!("unknown thread: {thread_id}"));
        };
        let Some(qindex) =
            core.threads[index].queued.iter().position(|entry| entry.message_id == message_id)
        else {
            return Err(format!("unknown queued message: {message_id}"));
        };
        if let Some(attachments) = attachments {
            core.attachment_images(attachments)?;
        }
        let entry = &mut core.threads[index].queued[qindex];
        let next_attachments_empty = attachments.is_none_or(|items| items.is_empty());
        if text.is_empty() && next_attachments_empty && entry.attachments.is_empty() {
            return Err("the edited queued message is empty".into());
        }
        entry.text = text;
        if let Some(attachments) = attachments {
            entry.attachments = attachments.to_vec();
        }
        if let Some(provider) = provider.map(str::trim).filter(|value| !value.is_empty()) {
            entry.provider = Some(provider.to_string());
        }
        if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
            entry.model = Some(model.to_string());
        }
        entry.revision = Some(entry.revision.unwrap_or(0) + 1);
        core.threads[index].updated_at = now_ms();
        core.persist();
        core.broadcast_queue_changed(thread_id);
        let queued = core.queued_public(thread_id);
        Ok(json!({ "type": "queue_op_result", "ok": true, "queued": queued }))
    }

    fn queue_cancel(self: &Arc<Self>, thread_id: &str, message_id: &str) -> Result<Value, String> {
        let mut core = self.lock();
        let Some(index) = core.thread_index(thread_id) else {
            return Err(format!("unknown thread: {thread_id}"));
        };
        let before = core.threads[index].queued.len();
        core.threads[index].queued.retain(|entry| entry.message_id != message_id);
        if core.threads[index].queued.len() == before {
            return Err(format!("unknown queued message: {message_id}"));
        }
        core.threads[index].updated_at = now_ms();
        core.persist();
        core.broadcast_queue_changed(thread_id);
        let queued = core.queued_public(thread_id);
        Ok(json!({ "type": "queue_op_result", "ok": true, "queued": queued }))
    }

    fn queue_promote(self: &Arc<Self>, thread_id: &str, message_id: &str) -> Result<Value, String> {
        let (entry, index, qindex, active_here) = {
            let core = self.lock();
            let Some(index) = core.thread_index(thread_id) else {
                return Err(format!("unknown thread: {thread_id}"));
            };
            let Some(qindex) =
                core.threads[index].queued.iter().position(|entry| entry.message_id == message_id)
            else {
                return Err(format!("unknown queued message: {message_id}"));
            };
            if core.active_run && core.active_thread.as_deref() != Some(thread_id) {
                return Err("another thread is running; stop it first".into());
            }
            (
                core.threads[index].queued[qindex].clone(),
                index,
                qindex,
                core.active_run && core.active_thread.as_deref() == Some(thread_id),
            )
        };
        if active_here {
            let mut core = self.lock();
            let images = match core.attachment_images(&entry.attachments) {
                Ok(images) => images,
                Err(message) => {
                    return Ok(json!({
                        "type": "queue_op_result",
                        "ok": false,
                        "error": message,
                        "queued": core.queued_public(thread_id),
                    }));
                }
            };
            core.threads[index].queued.remove(qindex);
            let command_id = format!("q{}", core.next_input_id);
            core.next_input_id += 1;
            core.pending_inputs.push_back(PendingInput {
                id: command_id.clone(),
                mode: "steer".into(),
                text: entry.text.clone(),
                message_id: Some(message_id.to_string()),
            });
            let mut command = json!({
                "id": command_id,
                "type": "steer",
                "message": entry.text,
                "clientMessageId": message_id,
            });
            if !images.is_empty() {
                command["images"] = json!(images);
            }
            let write = match core.omo.as_mut() {
                Some(proc) => write_json_line(&mut proc.stdin, &command),
                None => Err(std::io::Error::other("OmO process is not running")),
            };
            if let Err(error) = write {
                core.pending_inputs.pop_back();
                let restore_at = qindex.min(core.threads[index].queued.len());
                core.threads[index].queued.insert(restore_at, entry);
                return Ok(json!({
                    "type": "queue_op_result",
                    "ok": false,
                    "error": format!("could not send steer to OmO: {error}"),
                    "queued": core.queued_public(thread_id),
                }));
            }
            core.threads[index].updated_at = now_ms();
            core.persist();
            core.broadcast_queue_changed(thread_id);
            let queued = core.queued_public(thread_id);
            return Ok(json!({ "type": "queue_op_result", "ok": true, "queued": queued }));
        }
        {
            let mut core = self.lock();
            core.threads[index].queued.remove(qindex);
            core.threads[index].updated_at = now_ms();
            core.persist();
            core.broadcast_queue_changed(thread_id);
        }
        if let Err(error) = self.send(
            thread_id,
            &entry.text,
            "prompt",
            Some(entry.message_id.clone()),
            entry.provider.clone(),
            entry.model.clone(),
            entry.runtime_mode.clone(),
            &entry.attachments,
        ) {
            let mut core = self.lock();
            if let Some(index) = core.thread_index(thread_id) {
                let restore_at = qindex.min(core.threads[index].queued.len());
                core.threads[index].queued.insert(restore_at, entry);
                core.persist();
                core.broadcast_queue_changed(thread_id);
            }
            return Ok(json!({
                "type": "queue_op_result",
                "ok": false,
                "error": error,
                "queued": core.queued_public(thread_id),
            }));
        }
        let queued = self.lock().queued_public(thread_id);
        Ok(json!({ "type": "queue_op_result", "ok": true, "queued": queued }))
    }

    fn queue_resume(self: &Arc<Self>, thread_id: &str) -> Result<Value, String> {
        let (entry, position, prior_held) = {
            let mut core = self.lock();
            let Some(index) = core.thread_index(thread_id) else {
                return Err(format!("unknown thread: {thread_id}"));
            };
            if core.active_run && core.active_thread.as_deref() != Some(thread_id) {
                return Err("another thread is running; stop it first".into());
            }
            if core.active_run {
                return Err("a turn is already running; stop it before resuming the queue".into());
            }
            let Some(position) = core.threads[index]
                .queued
                .iter()
                .position(|entry| entry.held)
                .or_else(|| (!core.threads[index].queued.is_empty()).then_some(0))
            else {
                return Err("there is no held queue to resume".into());
            };
            let prior_held: Vec<(String, bool)> = core.threads[index]
                .queued
                .iter()
                .map(|entry| (entry.message_id.clone(), entry.held))
                .collect();
            for entry in &mut core.threads[index].queued {
                entry.held = false;
            }
            let entry = core.threads[index].queued.remove(position);
            core.threads[index].updated_at = now_ms();
            core.persist();
            core.broadcast_queue_changed(thread_id);
            (entry, position, prior_held)
        };
        if let Err(error) = self.send(
            thread_id,
            &entry.text,
            "prompt",
            Some(entry.message_id.clone()),
            entry.provider.clone(),
            entry.model.clone(),
            entry.runtime_mode.clone(),
            &entry.attachments,
        ) {
            let mut core = self.lock();
            if let Some(index) = core.thread_index(thread_id) {
                let mut entry = entry;
                entry.held = prior_held
                    .iter()
                    .find(|(id, _)| id == &entry.message_id)
                    .map(|(_, held)| *held)
                    .unwrap_or(true);
                let restore_at = position.min(core.threads[index].queued.len());
                core.threads[index].queued.insert(restore_at, entry);
                for entry in &mut core.threads[index].queued {
                    if let Some((_, held)) =
                        prior_held.iter().find(|(id, _)| id == &entry.message_id)
                    {
                        entry.held = *held;
                    }
                }
                core.persist();
                core.broadcast_queue_changed(thread_id);
            }
            return Err(error);
        }
        let queued = self.lock().queued_public(thread_id);
        Ok(json!({ "type": "queue_op_result", "ok": true, "queued": queued }))
    }

    fn queue_reorder(
        self: &Arc<Self>,
        thread_id: &str,
        message_id: &str,
        before: Option<&str>,
    ) -> Result<Value, String> {
        let mut core = self.lock();
        let Some(index) = core.thread_index(thread_id) else {
            return Err(format!("unknown thread: {thread_id}"));
        };
        let Some(position) =
            core.threads[index].queued.iter().position(|entry| entry.message_id == message_id)
        else {
            return Err(format!("unknown queued message: {message_id}"));
        };
        if before == Some(message_id) {
            let queued = core.queued_public(thread_id);
            return Ok(json!({ "type": "queue_op_result", "ok": true, "queued": queued }));
        }
        let mut entry = core.threads[index].queued.remove(position);
        let insert_at = match before {
            Some(before) => core.threads[index]
                .queued
                .iter()
                .position(|entry| entry.message_id == before)
                .ok_or_else(|| format!("unknown queued message to move before: {before}"))?,
            None => core.threads[index].queued.len(),
        };
        entry.revision = Some(entry.revision.unwrap_or(0) + 1);
        core.threads[index].queued.insert(insert_at, entry);
        for (position, entry) in core.threads[index].queued.iter_mut().enumerate() {
            entry.enqueue_order = Some((position as i64 + 1) * 1000);
        }
        core.threads[index].updated_at = now_ms();
        core.persist();
        core.broadcast_queue_changed(thread_id);
        let queued = core.queued_public(thread_id);
        Ok(json!({ "type": "queue_op_result", "ok": true, "queued": queued }))
    }
}

fn fixture_worker(shared: Shared, thread_id: String, seq: u64, stop: Arc<AtomicBool>) {
    let reply = "This is a deterministic fixture stream from the HelmR host. \
                 It proves the Rune UI -> localhost JSON protocol -> host thread store path \
                 without calling a model. The real OmO engine test is separate.";
    let mut chunks: Vec<String> = Vec::new();
    let mut rest = reply;
    while !rest.is_empty() {
        let cut = rest.char_indices().nth(7).map(|(i, _)| i).unwrap_or(rest.len());
        let (head, tail) = rest.split_at(cut);
        chunks.push(head.to_string());
        rest = tail;
    }
    for chunk in chunks {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(90));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut core = shared.lock();
        let current = core.fixture.as_ref().map(|run| run.seq) == Some(seq);
        if !current || !core.active_run || core.active_thread.as_deref() != Some(thread_id.as_str())
        {
            return;
        }
        core.append_assistant_delta(&chunk);
    }
    let mut core = shared.lock();
    if core.fixture.as_ref().map(|run| run.seq) != Some(seq) {
        return;
    }
    let stopped = stop.load(Ordering::Relaxed);
    core.finish_run(if stopped { "stopped" } else { "completed" });
}

fn assistant_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn response_error(value: &Value) -> String {
    let error = value.get("error").or_else(|| value.get("message"));
    if let Some(text) = error.and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(error) = error {
        return error.to_string();
    }
    for key in ["errorMessage", "detail", "code"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            return text.to_string();
        }
    }
    "OmO refused the request".into()
}

// ---------------------------------------------------------------------------------------------
// TCP server

fn serve(shared: Arc<Shared>, listener: TcpListener) {
    eprintln!("helmr-host: ready; waiting for clients");
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    if let Err(error) = handle_client(shared, stream) {
                        eprintln!("helmr-host: client error: {error}");
                    }
                });
            }
            Err(error) => eprintln!("helmr-host: accept error: {error}"),
        }
    }
}

/// Bounds concurrent forge reads across clients (each may spawn several CLI processes).
const FORGE_READ_CONCURRENCY: usize = 4;
const FORGE_QUEUE_CAPACITY: usize = FORGE_READ_CONCURRENCY * 4;

type ForgeJob = Box<dyn FnOnce() + Send + 'static>;

/// Fixed worker pool with a bounded pending queue. Forge requests never spawn one thread each;
/// a full queue rejects immediately with a classified timeout instead of growing without bound.
struct ForgePool {
    queue: Mutex<VecDeque<ForgeJob>>,
    ready: Condvar,
    capacity: usize,
}

impl ForgePool {
    fn start(workers: usize, capacity: usize) -> Arc<Self> {
        let pool =
            Arc::new(Self { queue: Mutex::new(VecDeque::new()), ready: Condvar::new(), capacity });
        for index in 0..workers {
            let worker = Arc::clone(&pool);
            std::thread::Builder::new()
                .name(format!("helmr-forge-{index}"))
                .spawn(move || worker.run())
                .expect("forge worker thread");
        }
        pool
    }

    fn run(&self) {
        loop {
            let job = {
                let mut queue =
                    self.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                loop {
                    if let Some(job) = queue.pop_front() {
                        break job;
                    }
                    queue =
                        self.ready.wait(queue).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            job();
        }
    }

    fn try_submit(&self, job: ForgeJob) -> Result<(), ForgeJob> {
        let mut queue = self.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.len() >= self.capacity {
            return Err(job);
        }
        queue.push_back(job);
        self.ready.notify_all();
        Ok(())
    }
}

static FORGE_POOL: OnceLock<Arc<ForgePool>> = OnceLock::new();

fn forge_pool() -> &'static Arc<ForgePool> {
    FORGE_POOL.get_or_init(|| ForgePool::start(FORGE_READ_CONCURRENCY, FORGE_QUEUE_CAPACITY))
}

struct ForgeGate {
    active: Mutex<usize>,
    ready: Condvar,
}

impl ForgeGate {
    const fn new() -> Self {
        Self { active: Mutex::new(0), ready: Condvar::new() }
    }

    #[cfg(test)]
    fn acquire(&self) -> ForgePermit<'_> {
        self.acquire_until(Instant::now() + Duration::from_secs(30))
            .expect("the test gate always releases permits")
    }

    fn acquire_until(&self, deadline: Instant) -> Option<ForgePermit<'_>> {
        let mut active = self.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if *active < FORGE_READ_CONCURRENCY {
                *active += 1;
                return Some(ForgePermit { gate: self });
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self
                .ready
                .wait_timeout(active, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active = guard;
        }
    }
}

struct ForgePermit<'a> {
    gate: &'a ForgeGate,
}

impl Drop for ForgePermit<'_> {
    fn drop(&mut self) {
        let mut active = self.gate.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        self.gate.ready.notify_one();
    }
}

static FORGE_READ_GATE: ForgeGate = ForgeGate::new();

type ClientOut = Arc<Mutex<Option<ClientSender>>>;

fn send_client(out: &ClientOut, line: String) {
    if let Some(tx) = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
        let _ = tx.send_response(line);
    }
}

#[cfg(test)]
fn forge_read_permit() -> ForgePermit<'static> {
    FORGE_READ_GATE.acquire()
}

fn forge_read_permit_until(deadline: Instant) -> Option<ForgePermit<'static>> {
    FORGE_READ_GATE.acquire_until(deadline)
}

fn is_forge_read(kind: &str) -> bool {
    matches!(
        kind,
        "github_pr_list"
            | "github_pr_list_stats"
            | "github_pr_view"
            | "github_pr_file_contents"
            | "github_pr_diff"
            | "github_issue_list"
            | "github_issue_detail"
            | "github_issue_comments"
    )
}

fn handle_client(shared: Arc<Shared>, stream: TcpStream) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut writer = stream.try_clone()?;
    let shutdown_stream = stream.try_clone()?;
    let (tx, rx) = ClientSender::channel();
    tx.set_shutdown_stream(shutdown_stream);
    let out: ClientOut = Arc::new(Mutex::new(Some(tx.clone())));
    let human = Arc::new(AtomicBool::new(false));
    let client_id = {
        let mut core = shared.lock();
        let client_id = core.next_client_id;
        core.next_client_id += 1;
        core.clients.push(ClientSink { id: client_id, tx: tx.clone(), human: Arc::clone(&human) });
        client_id
    };
    let _ = tx.send_response(minimal_hello().to_string());
    drop(tx);
    let write_thread = std::thread::spawn(move || {
        let _ = writer.set_write_timeout(Some(Duration::from_secs(1)));
        while let Some(lines) = rx.recv_batch() {
            let mut failed = None;
            for line in &lines {
                if let Err(error) =
                    writer.write_all(line.as_bytes()).and_then(|_| writer.write_all(b"\n"))
                {
                    failed = Some(error);
                    break;
                }
            }
            if failed.is_none()
                && let Err(error) = writer.flush()
            {
                failed = Some(error);
            }
            if let Some(error) = failed {
                eprintln!("helmr-host: client write failed: {error}");
                rx.shutdown_socket();
                break;
            }
        }
    });
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let mut shutdown = false;
    let mut principal = git_permissions::Principal::Anonymous;
    let mut auth_rate = AuthRate::new();
    let mut stream = stream;
    let mut pending: Vec<u8> = Vec::new();
    let mut frames: VecDeque<String> = VecDeque::new();
    let mut eof = false;
    let mut chunk = [0u8; 4096];
    loop {
        if frames.is_empty() {
            if eof {
                break;
            }
            match stream.read(&mut chunk) {
                Ok(0) => {
                    eof = true;
                    if pending.is_empty() {
                        break;
                    }
                    pending.push(b'\n');
                }
                Ok(read) => pending.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    let closed = out
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_ref()
                        .is_none_or(ClientSender::is_closed);
                    if closed {
                        break;
                    }
                    continue;
                }
                Err(_) => break,
            }
            let mut start = 0usize;
            let mut complete = Vec::new();
            let mut invalid = false;
            while let Some(offset) = pending[start..].iter().position(|byte| *byte == b'\n') {
                let end = start + offset;
                match String::from_utf8(pending[start..end].to_vec()) {
                    Ok(text) => complete.push(text),
                    Err(_) => {
                        invalid = true;
                        break;
                    }
                }
                start = end + 1;
            }
            if invalid {
                break;
            }
            if start > 0 {
                pending.drain(..start);
            }
            if eof && complete.is_empty() {
                break;
            }
            frames.extend(complete);
            if frames.is_empty() {
                continue;
            }
        }
        let line = frames.pop_front().unwrap_or_default();
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                let error_line =
                    json!({ "type": "error", "message": format!("invalid JSON: {error}") });
                send_client(&out, error_line.to_string());
                continue;
            }
        };
        let kind = request.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "authenticate" {
            let token = request.get("token").and_then(Value::as_str).unwrap_or("");
            let mut response = if principal != git_permissions::Principal::Anonymous {
                json!({ "type": "error", "message": "connection is already authenticated" })
            } else if !auth_rate.attempt_allowed() {
                json!({ "type": "authenticated", "ok": false, "error": "too many failed authentication attempts; try again later" })
            } else if let Some(resolved) = resolve_principal(&shared, token) {
                let is_human = resolved.is_human();
                let role = if is_human { "human" } else { "bot" };
                principal = resolved;
                if is_human {
                    human.store(true, Ordering::SeqCst);
                }
                json!({ "type": "authenticated", "ok": true, "role": role, "actor": principal.actor() })
            } else {
                auth_rate.note_failure();
                json!({ "type": "authenticated", "ok": false, "error": "invalid token" })
            };
            if let Some(id) = request.get("id") {
                response["id"] = id.clone();
            }
            send_client(&out, response.to_string());
            continue;
        }
        if is_forge_read(kind) {
            // Forge reads wait on an external CLI; run them beside the connection loop so a slow
            // GitLab call never blocks unrelated RPCs (local git_status, terminals) on this client.
            // Workers hold only the shared output handle, so a shutdown never waits on them.
            let deadline = Instant::now() + gitlab::FORGE_DEADLINE;
            let shared = Arc::clone(&shared);
            let out = Arc::clone(&out);
            let request = request.clone();
            let full_out = Arc::clone(&out);
            let full_request = request.clone();
            let request_principal = principal.clone();
            let job: ForgeJob = Box::new(move || {
                let Some(_permit) = forge_read_permit_until(deadline) else {
                    let mut response = json!({
                        "type": "forge_result",
                        "ok": false,
                        "reason": "timeout",
                        "message": "The forge read waited past its time budget.",
                    });
                    if let Some(id) = request.get("id") {
                        response["id"] = id.clone();
                    }
                    send_client(&out, response.to_string());
                    return;
                };
                if let Some(response) =
                    dispatch_until_as(&shared, &request, &request_principal, Some(deadline))
                {
                    send_client(&out, response.to_string());
                }
            });
            if forge_pool().try_submit(job).is_err() {
                let mut response = json!({
                    "type": "forge_result",
                    "ok": false,
                    "reason": "timeout",
                    "message": "The forge worker queue is full; try again.",
                });
                if let Some(id) = full_request.get("id") {
                    response["id"] = id.clone();
                }
                send_client(&full_out, response.to_string());
            }
        } else if let Some(response) = dispatch_until_as(&shared, &request, &principal, None) {
            send_client(&out, response.to_string());
        }
        if kind == "shutdown" && principal.is_human() {
            shutdown = true;
            break;
        }
    }
    {
        let mut core = shared.lock();
        core.clients.retain(|client| client.id != client_id);
    }
    out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    let _ = write_thread.join();
    if shutdown {
        // Let the ack leave the writer thread before the process goes away.
        std::thread::sleep(Duration::from_millis(80));
        logger::shutdown();
        std::process::exit(0);
    }
    Ok(())
}

fn request_root_or_error(shared: &Arc<Shared>, request: &Value) -> Result<PathBuf, Value> {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    shared.lock().request_root(request).map_err(|message| {
        json!({
            "id": id,
            "type": "workspace_error",
            "failure": "workspace_path_outside_root",
            "operation": "workspace",
            "message": message,
        })
    })
}

fn resolve_principal(shared: &Arc<Shared>, token: &str) -> Option<git_permissions::Principal> {
    if token.is_empty() {
        return None;
    }
    let core = shared.lock();
    if let Some(human) = core.opts.human_token.as_deref()
        && token_matches(human, token)
    {
        return Some(git_permissions::Principal::Human);
    }
    core.opts
        .bot_tokens
        .iter()
        .find(|(_, bot_token)| token_matches(bot_token, token))
        .map(|(actor, _)| git_permissions::Principal::Bot(actor.clone()))
}

fn token_matches(expected: &str, presented: &str) -> bool {
    if expected.is_empty() || expected.len() != presented.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(presented.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

const AUTH_WINDOW: Duration = Duration::from_secs(60);
const AUTH_MAX_FAILURES: u32 = 10;

struct AuthRate {
    window_start: Instant,
    failures: u32,
}

impl AuthRate {
    fn new() -> Self {
        Self { window_start: Instant::now(), failures: 0 }
    }

    fn attempt_allowed(&mut self) -> bool {
        if self.window_start.elapsed() >= AUTH_WINDOW {
            self.window_start = Instant::now();
            self.failures = 0;
        }
        self.failures < AUTH_MAX_FAILURES
    }

    fn note_failure(&mut self) {
        if self.window_start.elapsed() >= AUTH_WINDOW {
            self.window_start = Instant::now();
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
    }
}

struct GitGate {
    state_dir: PathBuf,
    principal: git_permissions::Principal,
    repo: String,
    cwd: PathBuf,
    scope: String,
    approval_id: Option<String>,
}

fn git_repo_key(kind: &str, request: &Value, cwd: &std::path::Path) -> String {
    let initializes = kind == "git_init"
        || (kind == "git_approval_grant"
            && request.get("action").and_then(Value::as_str) == Some("init"));
    if initializes {
        git_permissions::canonical_repo(cwd)
    } else {
        git_permissions::canonical_repo(&git_support::repo_root(cwd))
    }
}

fn git_gate(
    shared: &Arc<Shared>,
    request: &Value,
    root: &std::path::Path,
    kind: &str,
    principal: &git_permissions::Principal,
) -> Result<GitGate, Value> {
    let state_dir = shared.lock().opts.state_dir.clone();
    let cwd = match git_support::workspace_cwd(root, request) {
        Ok(cwd) => cwd,
        Err(message) => {
            let mut response = json!({ "ok": false, "type": "error", "message": message });
            if let Some(id) = request.get("id") {
                response["id"] = id.clone();
            }
            return Err(response);
        }
    };
    let repo = git_repo_key(kind, request, &cwd);
    let scope =
        git_permissions::scope_for_request(kind, request).unwrap_or("repo.write").to_string();
    let approval_id = git_permissions::authorize(
        &state_dir,
        principal,
        &repo,
        &scope,
        request.get("approvalId").and_then(Value::as_str),
    )
    .map_err(|mut denial| {
        if let Some(id) = request.get("id") {
            denial["id"] = id.clone();
        }
        denial
    })?;
    Ok(GitGate { state_dir, principal: principal.clone(), repo, cwd, scope, approval_id })
}

impl GitGate {
    fn finish_result(&self, response: &mut Value) {
        let ok = response.get("ok").and_then(Value::as_bool) != Some(false)
            && !matches!(
                response.get("type").and_then(Value::as_str),
                Some("error") | Some("workspace_error") | Some("git_permission_denied")
            )
            && response.get("denied").and_then(Value::as_bool) != Some(true)
            && response.get("failure").is_none()
            && response.get("error").is_none();
        if let Err(error) = git_permissions::finish(
            &self.state_dir,
            &self.principal,
            &self.repo,
            &self.scope,
            self.approval_id.as_deref(),
            if ok { "ok" } else { "error" },
        ) {
            response["auditError"] = json!(error);
        }
    }
}

/// Review history identity is per thread and dialog: OmO dialog ids are only scoped to their
/// own session/thread, so two threads can legitimately reuse the same id.
fn review_history_key(thread_id: &str, dialog_id: &str) -> String {
    format!("{thread_id}\u{1f}{dialog_id}")
}

/// Normalizes OmO-shaped review questions into the camelCase Question model the T3 UI and the
/// restarted shim read: snake_case flags, string options, and `attachment_id` shots all survive
/// persistence.
fn normalize_review_questions(raw: &Value) -> Value {
    let pick = |value: &Value, keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let shot = |value: &Value| -> Option<Value> {
        let id = pick(value, &["id"])?;
        let mut out = json!({
            "id": id,
            "group": pick(value, &["group"]).unwrap_or_else(|| "shots".into()),
            "label": pick(value, &["label", "name"]).unwrap_or_else(|| value["id"].as_str().unwrap_or("").to_string()),
        });
        if let Some(caption) = pick(value, &["caption"]) {
            out["caption"] = json!(caption);
        }
        if let Some(attachment) = pick(value, &["attachmentId", "attachment_id"]) {
            out["attachmentId"] = json!(attachment);
        }
        if let Some(url) = pick(value, &["url"]) {
            out["url"] = json!(url);
        }
        if let Some(alt) = pick(value, &["alt"]) {
            out["alt"] = json!(alt);
        }
        Some(out)
    };
    let Some(items) = raw.as_array() else { return json!([]) };
    let questions: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let id = pick(question, &["id"]).unwrap_or_else(|| format!("q{}", index + 1));
            let options: Vec<Value> = question
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .map(|option| {
                            let Some(option) = option.as_object() else {
                                let label = option.as_str().unwrap_or("Option");
                                return json!({
                                    "label": label,
                                    "description": "",
                                    "value": label.trim()
                                });
                            };
                            let label =
                                option.get("label").and_then(Value::as_str).unwrap_or("Option");
                            let mut t3 = json!({
                                "label": label,
                                "description": option.get("description").and_then(Value::as_str).unwrap_or("")
                            });
                            for key in ["value", "recommended", "reference"] {
                                if let Some(value) = option.get(key).filter(|value| !value.is_null()) {
                                    t3[key] = value.clone();
                                }
                            }
                            if t3.get("value").is_none() && !label.trim().is_empty() {
                                t3["value"] = json!(label.trim());
                            }
                            if let Some(shots) = option.get("shots").and_then(Value::as_array) {
                                let shots: Vec<Value> = shots.iter().filter_map(&shot).collect();
                                if !shots.is_empty() {
                                    t3["shots"] = json!(shots);
                                }
                            }
                            t3
                        })
                        .collect()
                })
                .unwrap_or_default();
            let multi = question
                .get("multiSelect")
                .or_else(|| question.get("multi_select"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let allow_custom = question
                .get("allowCustomAnswer")
                .or_else(|| question.get("allow_custom_answer"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut built = json!({
                "id": id,
                "header": pick(question, &["header"]).unwrap_or_else(|| "Question".into()),
                "question": pick(question, &["question", "message"]).unwrap_or_default(),
                "options": options,
                "multiSelect": multi,
                "allowCustomAnswer": allow_custom
            });
            if let Some(version) = pick(question, &["version"]) {
                built["version"] = json!(version);
            }
            if let Some(required) = question.get("required").and_then(Value::as_bool) {
                built["required"] = json!(required);
            }
            built
        })
        .collect();
    Value::Array(questions)
}

fn delete_project_now<F>(
    core: &mut Core,
    project_id: &str,
    owned_threads: &[String],
    principal: &git_permissions::Principal,
    reply: &F,
) -> Value
where
    F: Fn(&Core, bool, Option<String>, Option<String>) -> Value,
{
    let mut removed_ids = Vec::new();
    let mut cleanups = Vec::new();
    for thread_id in owned_threads {
        let Some(index) = core.thread_index(thread_id) else { continue };
        if core.omo_thread_id.as_deref() == Some(thread_id) {
            core.stop_omo_process();
        }
        let removed = core.threads.remove(index);
        let shared_worktree = removed.worktree_path.as_deref().is_some_and(|path| {
            core.threads.iter().any(|thread| thread.worktree_path.as_deref() == Some(path))
        });
        let cleanup = match (removed.worktree_path.as_deref(), shared_worktree) {
            (Some(_), true) => json!({ "removed": false, "reason": "shared_by_another_thread" }),
            (Some(path), false) => {
                let project_root = core
                    .project_root_for(removed.project_id.as_deref())
                    .map(|(root, _)| root)
                    .unwrap_or_else(|| core.default_project_root());
                let mut result =
                    worktree::cleanup_worktree(&project_root, &core.opts.state_dir, path);
                let repo = git_permissions::canonical_repo(&git_support::repo_root(&project_root));
                let removed_ok = result.get("removed").and_then(Value::as_bool) == Some(true);
                let reason = result.get("reason").and_then(Value::as_str).map(str::to_string);
                if let Err(error) = git_permissions::record_audit(
                    &core.opts.state_dir,
                    principal.actor(),
                    "repo.worktree.remove",
                    &repo,
                    None,
                    if removed_ok { "ok" } else { "error" },
                    reason.as_deref(),
                ) {
                    result["auditError"] = json!(error);
                }
                eprintln!(
                    "helmr-host: project delete thread={thread_id} worktree cleanup={result}"
                );
                result
            }
            (None, _) => json!({ "removed": false, "reason": "none" }),
        };
        let dir = core.omo_session_dir(&removed.id);
        let sessions_root = core.opts.state_dir.join("sessions");
        if dir.starts_with(&sessions_root)
            && let Err(error) = std::fs::remove_dir_all(&dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("helmr-host: could not remove session dir {}: {error}", dir.display());
        }
        cleanups.push(json!({ "threadId": thread_id, "cleanup": cleanup }));
        removed_ids.push(thread_id.clone());
    }
    core.forget_review_history(&removed_ids);
    let removed_project = match projects::remove_project(&mut core.projects, project_id) {
        Ok(removed) => removed,
        Err(error) => return reply(core, false, None, Some(error)),
    };
    if let Err(error) = projects::persist(&core.opts.state_dir, &core.projects) {
        return reply(core, false, None, Some(error));
    }
    if core.default_project_id == project_id
        && let Some(first) = core.projects.first()
    {
        core.default_project_id = first.id.clone();
        core.project_root = first.root_path();
        core.project_name = first.title.clone();
    }
    core.persist();
    core.broadcast_threads();
    eprintln!(
        "helmr-host: project removed id={} folder kept at {} threadsRemoved={}",
        removed_project.id,
        removed_project.workspace_root,
        removed_ids.len()
    );
    let mut value = reply(core, true, Some(removed_project.id), None);
    value["removedThreadIds"] = json!(removed_ids);
    value["worktreeCleanup"] = json!(cleanups);
    value["defaultProjectId"] = json!(core.default_project_id);
    value
}

fn project_summary(project: &projects::Project) -> Value {
    let mut summary = project.summary();
    summary["repositoryIdentity"] =
        forge::repository_identity_for(&project.root_path()).unwrap_or(Value::Null);
    summary
}

fn run_dori_send_worker(core: Arc<Mutex<Core>>, queue: Arc<DoriSendQueue>) {
    loop {
        match queue.next() {
            DoriSendJob::Answer(prepared) => {
                let route = prepared.plan.execute();
                let mut core = core.lock().unwrap_or_else(|p| p.into_inner());
                core.finish_answer_inbound_route(
                    &prepared.id,
                    &prepared.clean,
                    &prepared.action,
                    route,
                );
            }
            DoriSendJob::Chat(prepared) => {
                let route =
                    prepared.plan.as_ref().map(|plan| plan.execute()).map_err(|e| e.clone());
                let mut core = core.lock().unwrap_or_else(|p| p.into_inner());
                let _ = core.finish_dori_chat_send(prepared, route);
            }
        }
    }
}

fn enqueue_dori_answer(
    shared: &Arc<Shared>,
    prepared: PreparedDoriAnswer,
    reservation: DoriSendReservation,
) -> Value {
    let response = prepared.response.clone();
    shared.dori_send_queue.submit(reservation, DoriSendJob::Answer(prepared));
    response
}

fn enqueue_dori_chat(
    shared: &Arc<Shared>,
    prepared: PreparedDoriChatSend,
    reservation: DoriSendReservation,
) -> Value {
    let response = prepared.pending_response();
    shared.dori_send_queue.submit(reservation, DoriSendJob::Chat(prepared));
    response
}

#[cfg(test)]
fn dispatch(shared: &Arc<Shared>, request: &Value) -> Option<Value> {
    dispatch_until_as(shared, request, &git_permissions::Principal::Human, None)
}

#[cfg(test)]
fn dispatch_as(
    shared: &Arc<Shared>,
    request: &Value,
    principal: &git_permissions::Principal,
) -> Option<Value> {
    dispatch_until_as(shared, request, principal, None)
}

fn bot_allowed(kind: &str) -> bool {
    matches!(
        kind,
        "ping"
            | "git_status"
            | "git_list_refs"
            | "git_branch_commits"
            | "git_run_action"
            | "git_stage"
            | "git_unstage"
            | "git_init"
            | "git_approval_grant"
            | "workspace_write_file"
            | "create_thread"
    )
}

fn principal_allowed(kind: &str, principal: &git_permissions::Principal) -> bool {
    match principal {
        git_permissions::Principal::Human => true,
        git_permissions::Principal::Anonymous => kind == "ping",
        git_permissions::Principal::Bot(_) => bot_allowed(kind),
    }
}

fn permission_denied_response(request: &Value, reason: &str, message: String) -> Value {
    let mut value = json!({
        "ok": false,
        "denied": true,
        "type": "permission_denied",
        "phase": "permission",
        "reason": reason,
        "message": message,
    });
    if let Some(id) = request.get("id") {
        value["id"] = id.clone();
    }
    value
}

fn error_response(request: &Value, message: String) -> Value {
    let mut value = json!({ "type": "error", "message": message });
    if let Some(id) = request.get("id") {
        value["id"] = id.clone();
    }
    value
}

fn audit_worktree_denial(
    core: &Core,
    request: &Value,
    kind: &str,
    principal: &git_permissions::Principal,
) {
    let project_id = match kind {
        "delete_thread" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let Some(index) = core.thread_index(thread_id) else { return };
            let thread = &core.threads[index];
            if thread.worktree_path.is_none() {
                return;
            }
            thread.project_id.clone()
        }
        "project_delete" => {
            let project_id = request.get("projectId").and_then(Value::as_str).unwrap_or("");
            if !core.threads.iter().any(|thread| {
                thread.project_id.as_deref() == Some(project_id) && thread.worktree_path.is_some()
            }) {
                return;
            }
            Some(project_id.to_string())
        }
        _ => return,
    };
    let project_root = core
        .project_root_for(project_id.as_deref())
        .map(|(root, _)| root)
        .unwrap_or_else(|| core.default_project_root());
    let repo = git_permissions::canonical_repo(&git_support::repo_root(&project_root));
    let _ = git_permissions::record_audit(
        &core.opts.state_dir,
        principal.actor(),
        "repo.worktree.remove",
        &repo,
        None,
        "denied",
        Some("human_required"),
    );
}

fn dispatch_until_as(
    shared: &Arc<Shared>,
    request: &Value,
    principal: &git_permissions::Principal,
    deadline: Option<Instant>,
) -> Option<Value> {
    let id = request.get("id").cloned();
    let kind = request.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "shutdown" && !principal.is_human() {
        return Some(error_response(request, "shutdown requires the local human owner".into()));
    }
    if !principal_allowed(kind, principal) {
        if matches!(kind, "delete_thread" | "project_delete") {
            let core = shared.lock();
            audit_worktree_denial(&core, request, kind, principal);
        }
        return Some(permission_denied_response(
            request,
            "human_required",
            format!("{kind} requires the local human owner"),
        ));
    }
    let mut response = match kind {
        "ping" => json!({ "type": "pong" }),
        "hello" => {
            let core = shared.lock();
            core.hello_message()
        }
        "list_threads" => {
            let core = shared.lock();
            json!({
                "type": "threads",
                "project": { "id": core.default_project_id, "name": core.project_name, "root": core.project_root.display().to_string() },
                "projects": core.projects.iter().map(project_summary).collect::<Vec<_>>(),
                "engine": core.engine,
                "threads": core.thread_summaries(),
            })
        }
        "project_create" | "project_update" | "project_delete" => {
            let mut core = shared.lock();
            let reply =
                |core: &Core, ok: bool, project_id: Option<String>, message: Option<String>| {
                    let mut value = json!({
                        "type": "projects_result",
                        "ok": ok,
                        "projectId": project_id,
                        "projects": core.projects.iter().map(project_summary).collect::<Vec<_>>(),
                    });
                    if let Some(message) = message {
                        value["message"] = json!(message);
                    }
                    value
                };
            match kind {
                "project_create" => {
                    let root = request.get("workspaceRoot").and_then(Value::as_str).unwrap_or("");
                    let title = request.get("title").and_then(Value::as_str);
                    let requested_id = request.get("projectId").and_then(Value::as_str);
                    match projects::create_project(&mut core.projects, requested_id, title, root) {
                        Ok(project_id) => {
                            match projects::persist(&core.opts.state_dir, &core.projects) {
                                Ok(()) => {
                                    eprintln!(
                                        "helmr-host: project created id={project_id} root={root}"
                                    );
                                    let view = core.projects.iter().find(|p| p.id == project_id).map(|p| json!({"id": p.id, "title": p.title, "workspaceRoot": p.workspace_root}));
                                    let mut value = reply(&core, true, Some(project_id), None);
                                    value["project"] = view.unwrap_or(Value::Null);
                                    value
                                }
                                Err(error) => reply(&core, false, None, Some(error)),
                            }
                        }
                        Err(error) => reply(&core, false, None, Some(error)),
                    }
                }
                "project_update" => {
                    let project_id = request.get("projectId").and_then(Value::as_str).unwrap_or("");
                    match projects::update_project(&mut core.projects, project_id, request) {
                        Ok(()) => match projects::persist(&core.opts.state_dir, &core.projects) {
                            Ok(()) => {
                                if project_id == core.default_project_id
                                    && let Some((root, title)) = core
                                        .projects
                                        .iter()
                                        .find(|p| p.id == project_id)
                                        .map(|p| (p.root_path(), p.title.clone()))
                                {
                                    core.project_root = root;
                                    core.project_name = title;
                                }
                                reply(&core, true, Some(project_id.to_string()), None)
                            }
                            Err(error) => reply(&core, false, None, Some(error)),
                        },
                        Err(error) => reply(&core, false, None, Some(error)),
                    }
                }
                _ => {
                    let project_id = request.get("projectId").and_then(Value::as_str).unwrap_or("");
                    let Some(project_index) = core.projects.iter().position(|p| p.id == project_id)
                    else {
                        return Some(
                            json!({"id": request.get("id").cloned().unwrap_or(Value::Null), "type": "error", "message": format!("Unknown project: {project_id}")}),
                        );
                    };
                    let _ = project_index;
                    let owned_threads: Vec<String> = core
                        .threads
                        .iter()
                        .filter(|thread| thread.project_id.as_deref() == Some(project_id))
                        .map(|thread| thread.id.clone())
                        .collect();
                    if !principal.is_human()
                        && core.threads.iter().any(|thread| {
                            thread.project_id.as_deref() == Some(project_id)
                                && thread.worktree_path.is_some()
                        })
                    {
                        let project_root = core
                            .project_root_for(Some(project_id))
                            .map(|(root, _)| root)
                            .unwrap_or_else(|| core.default_project_root());
                        let repo =
                            git_permissions::canonical_repo(&git_support::repo_root(&project_root));
                        let audit = git_permissions::record_audit(
                            &core.opts.state_dir,
                            principal.actor(),
                            "repo.worktree.remove",
                            &repo,
                            None,
                            "denied",
                            Some("approval_required"),
                        );
                        let (reason, message) = match audit {
                            Ok(()) => (
                                "approval_required",
                                "Deleting a project with worktrees requires the local human owner."
                                    .to_string(),
                            ),
                            Err(error) => (
                                "audit_unavailable",
                                format!(
                                    "Deleting a project with worktrees was denied and audit failed: {error}"
                                ),
                            ),
                        };
                        return Some(json!({
                            "id": request.get("id").cloned().unwrap_or(Value::Null),
                            "type": "git_permission_denied",
                            "ok": false,
                            "denied": true,
                            "phase": "permission",
                            "reason": reason,
                            "message": message
                        }));
                    }
                    if !principal.is_human() {
                        return Some(permission_denied_response(
                            request,
                            "human_required",
                            "project_delete requires the local human owner".into(),
                        ));
                    }
                    if core.threads.iter().any(|thread| {
                        thread.project_id.as_deref() == Some(project_id) && thread.running
                    }) {
                        reply(
                            &core,
                            false,
                            None,
                            Some("Stop running turns in this project before deleting it.".into()),
                        )
                    } else if core.projects.len() <= 1 {
                        reply(
                            &core,
                            false,
                            None,
                            Some("The last HelmR project cannot be deleted.".into()),
                        )
                    } else if !owned_threads.is_empty()
                        && !request.get("force").and_then(Value::as_bool).unwrap_or(false)
                    {
                        reply(&core, false, None, Some("The project still has threads; confirm project deletion in T3 first.".into()))
                    } else if let Some(expected) =
                        request.get("expectedThreadIds").and_then(Value::as_array)
                    {
                        let mut expected_ids: Vec<&str> =
                            expected.iter().filter_map(Value::as_str).collect();
                        let mut actual_ids: Vec<&str> =
                            owned_threads.iter().map(String::as_str).collect();
                        expected_ids.sort_unstable();
                        actual_ids.sort_unstable();
                        if expected_ids != actual_ids {
                            reply(&core, false, None, Some("The project's threads changed since confirmation; refresh and try again.".into()))
                        } else {
                            delete_project_now(
                                &mut core,
                                project_id,
                                &owned_threads,
                                principal,
                                &reply,
                            )
                        }
                    } else {
                        delete_project_now(&mut core, project_id, &owned_threads, principal, &reply)
                    }
                }
            }
        }
        "create_thread" => {
            let title = request
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .unwrap_or("New thread")
                .to_string();
            let requested = request
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
            let state_dir = shared.lock().opts.state_dir.clone();
            let mut core = shared.lock();
            if let Some(existing) = requested.as_ref().and_then(|id| core.thread_index(id)) {
                if !principal.is_human() {
                    return Some(permission_denied_response(
                        request,
                        "human_required",
                        "create_thread with an existing threadId requires the local human owner"
                            .into(),
                    ));
                }
                let detail = core.thread_detail(existing);
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "thread",
                    "thread": detail
                }));
            }
            let id = match requested {
                Some(id) => id,
                None => {
                    let id = format!("thr-{}", core.next_thread_id);
                    core.next_thread_id += 1;
                    id
                }
            };
            let opt = |key: &str| {
                request
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
            };
            if let Some(mode) = opt("runtimeMode") {
                if !is_supported_runtime_mode(&mode) {
                    return Some(error_response(
                        request,
                        format!("unsupported runtimeMode: {mode}"),
                    ));
                }
                if !principal.is_human() && mode == "full-access" {
                    return Some(permission_denied_response(
                        request,
                        "human_required",
                        "create_thread with runtimeMode full-access requires the local human owner"
                            .into(),
                    ));
                }
            }
            let project_id = opt("projectId")
                .or_else(|| Some(core.default_project_id.clone()))
                .unwrap_or_default();
            let Some((project_root, _)) = core.project_root_for(Some(&project_id)) else {
                return Some(
                    json!({ "id": request.get("id").cloned().unwrap_or(Value::Null), "type": "error", "message": format!("unknown project: {project_id}") }),
                );
            };
            let strategy = request.get("workspaceStrategy").filter(|value| value.is_object());
            let strategy_kind = strategy
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("root");
            let strategy_branch = strategy
                .and_then(|value| value.get("branch"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| opt("branch"));
            let mut branch = strategy_branch.clone();
            let mut worktree_path: Option<String> = None;
            let mut base_ref: Option<String> = None;
            match strategy_kind {
                "worktree" => {
                    let base = strategy
                        .and_then(|value| value.get("baseRef"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let start_from_origin = strategy
                        .and_then(|value| value.get("startFromOrigin"))
                        .and_then(Value::as_bool)
                        .or_else(|| request.get("startFromOrigin").and_then(Value::as_bool))
                        .unwrap_or(false);
                    eprintln!(
                        "helmr-host: creating worktree project={project_id} base={:?} branch={:?} startFromOrigin={start_from_origin}",
                        base, strategy_branch
                    );
                    let repo =
                        git_permissions::canonical_repo(&git_support::repo_root(&project_root));
                    let scope = git_permissions::scope_for_action("branch", false);
                    let approval_id = match git_permissions::authorize(
                        &state_dir,
                        principal,
                        &repo,
                        scope,
                        request.get("approvalId").and_then(Value::as_str),
                    ) {
                        Ok(approval_id) => approval_id,
                        Err(mut denial) => {
                            if let Some(id) = request.get("id") {
                                denial["id"] = id.clone();
                            }
                            return Some(denial);
                        }
                    };
                    let created = worktree::create_worktree(
                        &project_root,
                        &core.opts.state_dir,
                        &project_id,
                        &id,
                        &title,
                        base.as_deref(),
                        strategy_branch.as_deref(),
                        start_from_origin,
                    );
                    let outcome = if created.is_ok() { "ok" } else { "error" };
                    if let Err(error) = git_permissions::finish(
                        &state_dir,
                        principal,
                        &repo,
                        scope,
                        approval_id.as_deref(),
                        outcome,
                    ) {
                        eprintln!("helmr-host: worktree audit failed: {error}");
                    }
                    match created {
                        Ok(record) => {
                            branch = Some(record.branch);
                            worktree_path = Some(record.path);
                            base_ref = record.base_ref;
                        }
                        Err(message) => {
                            return Some(
                                json!({ "id": request.get("id").cloned().unwrap_or(Value::Null), "type": "error", "message": message }),
                            );
                        }
                    }
                }
                "existing_worktree" => {
                    let raw_path = strategy
                        .and_then(|value| value.get("worktreePath"))
                        .and_then(Value::as_str)
                        .or_else(|| request.get("worktreePath").and_then(Value::as_str))
                        .unwrap_or("");
                    match worktree::validate_existing_worktree(
                        &project_root,
                        raw_path,
                        strategy_branch.as_deref(),
                    ) {
                        Ok(record) => {
                            branch = Some(record.branch);
                            worktree_path = Some(record.path);
                            base_ref = record.base_ref;
                        }
                        Err(message) => {
                            return Some(json!({ "type": "error", "message": message }));
                        }
                    }
                }
                _ => {
                    if let Some(path) = opt("worktreePath").or_else(|| {
                        strategy
                            .and_then(|value| value.get("worktreePath"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    }) {
                        match worktree::validate_existing_worktree(
                            &project_root,
                            &path,
                            branch.as_deref(),
                        ) {
                            Ok(record) => {
                                branch = Some(record.branch);
                                worktree_path = Some(record.path);
                            }
                            Err(message) => {
                                return Some(json!({ "type": "error", "message": message }));
                            }
                        }
                    }
                }
            }
            let project_defaults =
                core.projects.iter().find(|project| project.id == project_id).cloned();
            let omo_session_id = Some(id.clone());
            let thread = Thread {
                id,
                title,
                updated_at: now_ms(),
                messages: Vec::new(),
                running: false,
                archived_at: None,
                forked_from_thread_id: None,
                forked_from_run_id: None,
                provider: opt("provider")
                    .or_else(|| project_defaults.as_ref().and_then(|p| p.default_provider.clone())),
                model: opt("model")
                    .or_else(|| project_defaults.as_ref().and_then(|p| p.default_model.clone())),
                runtime_mode: opt("runtimeMode").or_else(|| {
                    project_defaults
                        .as_ref()
                        .and_then(|p| p.default_runtime_mode.clone())
                        .filter(|mode| is_supported_runtime_mode(mode))
                }),
                omo_session_id,
                project_id: Some(project_id),
                branch,
                worktree_path,
                base_ref,
                queued: Vec::new(),
                last_visited_at: None,
                thread_reads: HashMap::new(),
            };
            let detail = core.with_reviews(&thread.id, thread.detail());
            eprintln!(
                "helmr-host: thread created id={} project={} branch={:?} worktree={:?}",
                detail["id"], detail["projectId"], detail["branch"], detail["worktreePath"]
            );
            core.threads.push(thread);
            core.persist();
            core.broadcast_threads();
            json!({ "type": "thread", "thread": detail })
        }
        "open_thread" => {
            let core = shared.lock();
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            match core.thread_index(thread_id) {
                Some(index) => {
                    json!({ "type": "thread_detail", "thread": core.thread_detail(index) })
                }
                None => {
                    json!({ "type": "error", "message": format!("unknown thread: {thread_id}") })
                }
            }
        }
        "dori_status" => {
            let mut core = shared.lock();
            core.dori_status_reply()
        }
        "dori_activity" => {
            let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
            let core = shared.lock();
            core.inbound.dori_activity(limit)
        }
        "dori_skills" => {
            let core = shared.lock();
            core.inbound.dori_skills()
        }
        "thread_visit" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let visited_at =
                request.get("visitedAt").and_then(Value::as_u64).unwrap_or_else(now_ms);
            let mut core = shared.lock();
            if core.mark_thread_visited(thread_id, visited_at) {
                let last_visited = core
                    .thread_index(thread_id)
                    .and_then(|index| core.threads[index].last_visited_at);
                json!({
                    "type": "thread_visit",
                    "ok": true,
                    "threadId": thread_id,
                    "lastVisitedAt": last_visited,
                })
            } else {
                json!({
                    "type": "thread_visit",
                    "ok": false,
                    "error": format!("unknown thread: {thread_id}"),
                })
            }
        }
        "usage_summary" => {
            let sessions = shared.lock().opts.state_dir.join("sessions");
            usage_report::summary(&sessions, request)
        }
        "dori_chat_send" => {
            let text = request.get("text").and_then(Value::as_str).unwrap_or("");
            let message_id = request.get("messageId").and_then(Value::as_str);
            match shared.dori_send_queue.try_reserve() {
                None => json!({
                    "type": "dori_chat_send",
                    "ok": false,
                    "error": format!(
                        "Dori send queue is full (limit {DORI_SEND_QUEUE_DEPTH}); try again"
                    ),
                }),
                Some(reservation) => {
                    let start = {
                        let mut core = shared.lock();
                        core.start_dori_chat_send_in_thread(text, message_id, None)
                    };
                    match start {
                        Ok(DoriChatStart::Immediate(value)) => value,
                        Ok(DoriChatStart::Ready(prepared)) => {
                            enqueue_dori_chat(shared, prepared, reservation)
                        }
                        Err(error) => {
                            json!({ "type": "dori_chat_send", "ok": false, "error": error })
                        }
                    }
                }
            }
        }
        "dori_thread_send" => {
            let parent_id = request.get("parentId").and_then(Value::as_str).unwrap_or("");
            let text = request.get("text").and_then(Value::as_str).unwrap_or("");
            let message_id = request.get("messageId").and_then(Value::as_str);
            if parent_id.trim().is_empty() {
                json!({ "type": "dori_thread_send", "ok": false, "error": "parentId is required" })
            } else {
                match shared.dori_send_queue.try_reserve() {
                    None => json!({
                        "type": "dori_thread_send",
                        "ok": false,
                        "error": format!(
                            "Dori send queue is full (limit {DORI_SEND_QUEUE_DEPTH}); try again"
                        ),
                    }),
                    Some(reservation) => {
                        let start = {
                            let mut core = shared.lock();
                            core.start_dori_chat_send_in_thread(text, message_id, Some(parent_id))
                        };
                        match start {
                            Ok(DoriChatStart::Immediate(value)) => value,
                            Ok(DoriChatStart::Ready(prepared)) => {
                                enqueue_dori_chat(shared, prepared, reservation)
                            }
                            Err(error) => {
                                json!({ "type": "dori_thread_send", "ok": false, "error": error })
                            }
                        }
                    }
                }
            }
        }
        "dori_thread_visit" => {
            let parent_id = request.get("parentId").and_then(Value::as_str).unwrap_or("");
            let visited_at =
                request.get("visitedAt").and_then(Value::as_u64).unwrap_or_else(now_ms);
            let mut core = shared.lock();
            if core.mark_dori_thread_visited(parent_id, visited_at) {
                core.broadcast_dori_threads(&[parent_id.to_string()]);
                let read_at = core
                    .dori_thread()
                    .and_then(|thread| thread.thread_reads.get(parent_id).copied());
                json!({
                    "type": "dori_thread_visit",
                    "ok": true,
                    "parentId": parent_id,
                    "readAt": read_at,
                })
            } else {
                json!({
                    "type": "dori_thread_visit",
                    "ok": false,
                    "error": format!("unknown thread parent: {parent_id}"),
                })
            }
        }
        "dori_threads" => {
            let core = shared.lock();
            json!({ "type": "dori_threads", "threads": core.dori_threads_snapshot() })
        }
        "inbound_list" => {
            let core = shared.lock();
            let mut value = json!({ "type": "inbound_list" });
            if let Some(target) = value.as_object_mut() {
                let snapshot = core.inbound.snapshot();
                for (key, value) in snapshot.as_object().into_iter().flatten() {
                    target.insert(key.clone(), value.clone());
                }
            }
            value
        }
        "inbound_sync_dori" => {
            let limit = request.get("limit").and_then(Value::as_u64).map(|n| n as usize);
            let mut core = shared.lock();
            match core.inbound.sync_dori_inbound(limit) {
                Ok(mut value) => {
                    core.broadcast_inbound();
                    value["type"] = json!("inbound_sync");
                    value["ok"] = json!(true);
                    value
                }
                Err(error) => json!({ "type": "inbound_sync", "ok": false, "error": error }),
            }
        }
        "inbound_add" => {
            let mut core = shared.lock();
            match core.inbound.add(request) {
                Ok((item, duplicate)) => {
                    core.broadcast_inbound();
                    let snapshot = core.inbound.snapshot();
                    json!({
                        "type": "inbound_result",
                        "ok": true,
                        "duplicate": duplicate,
                        "item": item,
                        "inbound": snapshot["inbound"],
                        "unread": snapshot["unread"],
                    })
                }
                Err(error) => json!({ "type": "inbound_result", "ok": false, "error": error }),
            }
        }
        "inbound_seen" => {
            let id = request
                .get("itemId")
                .or_else(|| request.get("inboundId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut core = shared.lock();
            match core.inbound.mark_seen(id) {
                Ok(item) => {
                    core.broadcast_inbound();
                    let snapshot = core.inbound.snapshot();
                    json!({
                        "type": "inbound_result",
                        "ok": true,
                        "item": item,
                        "inbound": snapshot["inbound"],
                        "unread": snapshot["unread"],
                    })
                }
                Err(error) => json!({ "type": "inbound_result", "ok": false, "error": error }),
            }
        }
        "inbound_ignore" => {
            let id = request
                .get("itemId")
                .or_else(|| request.get("inboundId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut core = shared.lock();
            match core.inbound.mark_ignored(id) {
                Ok(item) => {
                    core.broadcast_inbound();
                    let snapshot = core.inbound.snapshot();
                    json!({
                        "type": "inbound_result",
                        "ok": true,
                        "item": item,
                        "inbound": snapshot["inbound"],
                        "unread": snapshot["unread"],
                    })
                }
                Err(error) => json!({ "type": "inbound_result", "ok": false, "error": error }),
            }
        }
        "inbound_reply" => {
            let id = request
                .get("itemId")
                .or_else(|| request.get("inboundId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = request.get("text").and_then(Value::as_str).unwrap_or("");
            let action = request.get("action").and_then(Value::as_str).unwrap_or("reply");
            let start = shared.lock().start_answer_inbound(id, text, action);
            match start {
                AnswerInboundStart::Done(value) => value,
                AnswerInboundStart::SendDori(prepared) => {
                    match shared.dori_send_queue.try_reserve() {
                        Some(reservation) => enqueue_dori_answer(shared, *prepared, reservation),
                        None => json!({
                            "type": "inbound_reply",
                            "ok": false,
                            "error": format!(
                                "Dori send queue is full (limit {DORI_SEND_QUEUE_DEPTH}); try again"
                            ),
                        }),
                    }
                }
            }
        }
        "inbound_outbox" | "device_outbound" => {
            let core = shared.lock();
            json!({ "type": "inbound_outbox", "outbound": core.inbound.outbound() })
        }
        "device_send_message" => {
            let device_id = request.get("deviceId").and_then(Value::as_str).unwrap_or("");
            let text = request.get("text").and_then(Value::as_str).unwrap_or("");
            let message_id = request
                .get("messageId")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!("helmr-{}-{}", now_ms(), shared.lock().inbound.outbound().len() + 1)
                });
            let mut reply = json!({
                "type": "device_message_result",
                "deviceId": device_id,
                "messageId": message_id,
            });
            if text.trim().is_empty() {
                reply["ok"] = json!(false);
                reply["error"] = json!("message text is empty");
                reply
            } else if text.chars().count() > inbound::MAX_TEXT_CHARS {
                reply["ok"] = json!(false);
                reply["error"] =
                    json!(format!("message exceeds {} characters", inbound::MAX_TEXT_CHARS));
                reply
            } else {
                let clean = inbound::sanitize_text(text, inbound::MAX_TEXT_CHARS);
                let mut core = shared.lock();
                match core.pairing.send_bot_message(device_id, &message_id, &clean) {
                    Ok(()) => {
                        core.inbound.record_outbound(json!({
                            "kind": "paired-message",
                            "deviceId": device_id,
                            "messageId": message_id,
                            "text": clean,
                            "status": "sent",
                        }));
                        reply["ok"] = json!(true);
                        reply
                    }
                    Err(error) => {
                        reply["ok"] = json!(false);
                        reply["error"] = json!(error);
                        reply
                    }
                }
            }
        }
        "remote_status" => match remote_status::read_remote_status() {
            Ok(status) => status,
            Err(message) => json!({ "type": "error", "message": message }),
        },
        "pair_status" => shared.lock().pairing.status(),
        "pair_start" => {
            let pairing = shared.lock().pairing.clone();
            let ttl = request.get("ttlSecs").and_then(Value::as_u64);
            match pairing.start_accept(ttl) {
                Ok(status) => status,
                Err(message) => json!({ "type": "error", "message": message }),
            }
        }
        "pair_cancel" => shared.lock().pairing.cancel(),
        "pair_discover" => {
            let pairing = shared.lock().pairing.clone();
            let timeout = request.get("timeoutMs").and_then(Value::as_u64);
            pairing.discover(timeout)
        }
        "pair_connect" => {
            let pairing = shared.lock().pairing.clone();
            let address = request.get("address").and_then(Value::as_str).unwrap_or("");
            let code = request.get("code").and_then(Value::as_str).unwrap_or("");
            let name = request.get("name").and_then(Value::as_str);
            match pairing.connect(address, code, name) {
                Ok(status) => status,
                Err(message) => json!({ "type": "error", "message": message }),
            }
        }
        "pair_approve" => shared.lock().pairing.approve(),
        "pair_reject" => shared.lock().pairing.reject(),
        "devices_list" => shared.lock().pairing.devices_list(),
        "device_status" => {
            let pairing = shared.lock().pairing.clone();
            let ping = request.get("ping").and_then(Value::as_bool).unwrap_or(false);
            pairing.device_status(ping)
        }
        "device_unpair" => {
            let pairing = shared.lock().pairing.clone();
            let device_id = request
                .get("deviceId")
                .or_else(|| request.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            pairing.unpair(device_id)
        }
        "workspace_list_entries" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let directory = request.get("directoryPath").and_then(Value::as_str).unwrap_or("");
            workspace::list_entries(&root, directory)
        }
        "workspace_read_file" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let relative = request.get("relativePath").and_then(Value::as_str).unwrap_or("");
            workspace::read_file(&root, relative)
        }
        "workspace_search_entries" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let query = request.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            workspace::search_entries(&root, query, limit)
        }
        "workspace_search_contents" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let query = request.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let case_sensitive =
                request.get("caseSensitive").and_then(Value::as_bool).unwrap_or(false);
            let whole_word = request.get("wholeWord").and_then(Value::as_bool).unwrap_or(false);
            let use_regex = request.get("useRegex").and_then(Value::as_bool).unwrap_or(false);
            workspace::search_contents(&root, query, limit, case_sensitive, whole_word, use_regex)
        }
        "workspace_write_file" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let state_dir = shared.lock().opts.state_dir.clone();
            let repo = git_permissions::canonical_repo(&git_support::repo_root(&root));
            let approval_id = match git_permissions::authorize(
                &state_dir,
                principal,
                &repo,
                "file.write",
                request.get("approvalId").and_then(Value::as_str),
            ) {
                Ok(approval_id) => approval_id,
                Err(mut denial) => {
                    if let Some(id) = request.get("id") {
                        denial["id"] = id.clone();
                    }
                    return Some(denial);
                }
            };
            let relative = request.get("relativePath").and_then(Value::as_str).unwrap_or("");
            let contents = request.get("contents").and_then(Value::as_str).unwrap_or("");
            let revisions: Option<Vec<String>> = request
                .get("ifRevisions")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect());
            let mut result = workspace::write_file(&root, relative, contents, revisions.as_deref());
            let ok = result.get("ok").and_then(Value::as_bool) != Some(false)
                && !matches!(
                    result.get("type").and_then(Value::as_str),
                    Some("error") | Some("workspace_error")
                )
                && result.get("failure").is_none();
            if let Err(error) = git_permissions::finish(
                &state_dir,
                principal,
                &repo,
                "file.write",
                approval_id.as_deref(),
                if ok { "ok" } else { "error" },
            ) {
                result["auditError"] = json!(error);
            }
            result
        }
        "terminal_attach" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let terminal_id = request.get("terminalId").and_then(Value::as_str).unwrap_or("");
            let cols = request.get("cols").and_then(Value::as_u64).unwrap_or(80) as u16;
            let rows = request.get("rows").and_then(Value::as_u64).unwrap_or(24) as u16;
            let restart =
                request.get("restartIfNotRunning").and_then(Value::as_bool).unwrap_or(true);
            let resume = request.get("resume").and_then(Value::as_bool).unwrap_or(false);
            let after_sequence = request.get("afterSequence").and_then(Value::as_u64);
            let expected_generation = request.get("sessionGeneration").and_then(Value::as_str);
            let max_history_bytes =
                request.get("maxHistoryBytes").and_then(Value::as_u64).map(|v| v as usize);
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let mut terminals =
                shared.terminals.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            match terminals.attach(
                thread_id,
                terminal_id,
                cols,
                rows,
                &root,
                restart,
                resume,
                after_sequence,
                expected_generation,
                max_history_bytes,
            ) {
                Ok(event) => json!({ "type": "terminal_attach", "event": event }),
                Err(message) => json!({ "type": "error", "message": message }),
            }
        }
        "terminal_list" => {
            let terminals =
                shared.terminals.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            json!({ "type": "terminal_list", "terminals": terminals.list() })
        }
        "terminal_write" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let terminal_id = request.get("terminalId").and_then(Value::as_str).unwrap_or("");
            let data = request.get("data").and_then(Value::as_str).unwrap_or("");
            let terminals =
                shared.terminals.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            match terminals.write(thread_id, terminal_id, data) {
                Ok(()) => json!({ "type": "terminal_write", "ok": true }),
                Err(message) => json!({ "type": "error", "message": message }),
            }
        }
        "terminal_resize" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let terminal_id = request.get("terminalId").and_then(Value::as_str).unwrap_or("");
            let cols = request.get("cols").and_then(Value::as_u64).unwrap_or(80) as u16;
            let rows = request.get("rows").and_then(Value::as_u64).unwrap_or(24) as u16;
            let terminals =
                shared.terminals.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            match terminals.resize(thread_id, terminal_id, cols, rows) {
                Ok(()) => json!({ "type": "terminal_resize", "ok": true }),
                Err(message) => json!({ "type": "error", "message": message }),
            }
        }
        "terminal_close" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let terminal_id = request.get("terminalId").and_then(Value::as_str).unwrap_or("");
            let mut terminals =
                shared.terminals.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = terminals.close(thread_id, terminal_id);
            json!({ "type": "terminal_close", "ok": true })
        }
        "git_stage" | "git_unstage" | "git_branch_commits" | "git_run_action" | "git_init" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let gate = match git_gate(shared, request, &root, kind, principal) {
                Ok(gate) => gate,
                Err(denial) => return Some(denial),
            };
            let mut result = match kind {
                "git_stage" => git_support::stage_files(&root, request),
                "git_unstage" => git_support::unstage_files(&root, request),
                "git_branch_commits" => git_support::branch_commits(&root, request),
                "git_run_action" => git_support::run_stacked_action(&root, request),
                _ => git_support::init_repo(&root, request),
            };
            gate.finish_result(&mut result);
            result
        }
        "git_approval_grant" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let cwd = match git_support::workspace_cwd(&root, request) {
                Ok(cwd) => cwd,
                Err(message) => {
                    let mut response = json!({
                        "ok": false,
                        "type": "git_approval_grant",
                        "denied": true,
                        "reason": "invalid_cwd",
                        "message": message,
                    });
                    if let Some(id) = request.get("id") {
                        response["id"] = id.clone();
                    }
                    return Some(response);
                }
            };
            let state_dir = shared.lock().opts.state_dir.clone();
            let repo = git_repo_key("git_approval_grant", request, &cwd);
            git_permissions::grant(&state_dir, principal, request, &repo)
        }
        "github_pr_list"
        | "github_pr_list_stats"
        | "github_pr_view"
        | "github_pr_file_contents"
        | "github_pr_diff"
        | "github_issue_list"
        | "github_issue_detail"
        | "github_issue_comments" => {
            let projects = {
                let core = shared.lock();
                core.projects.clone()
            };
            let mut request = request.clone();
            if kind == "github_issue_comments" {
                request["type"] = json!("github_issue_detail");
            }
            match deadline {
                Some(deadline) => forge::handle_until(&projects, &request, deadline),
                None => forge::handle(&projects, &request),
            }
        }
        "git_status" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let gate = match git_gate(shared, request, &root, kind, principal) {
                Ok(gate) => gate,
                Err(denial) => return Some(denial),
            };
            let mut result = match git_support::status_with_remote(&gate.cwd) {
                Ok((local, remote)) => {
                    json!({ "type": "vcs_status", "local": local, "remote": remote })
                }
                Err(message) => json!({ "type": "error", "message": message }),
            };
            gate.finish_result(&mut result);
            result
        }
        "git_diff_preview" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let gate = match git_gate(shared, request, &root, kind, principal) {
                Ok(gate) => gate,
                Err(denial) => return Some(denial),
            };
            let mut result = git_support::diff_preview(&gate.cwd, request);
            gate.finish_result(&mut result);
            result
        }
        "git_file_contents" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let gate = match git_gate(shared, request, &root, kind, principal) {
                Ok(gate) => gate,
                Err(denial) => return Some(denial),
            };
            let mut result = git_support::diff_file_contents(&gate.cwd, request);
            gate.finish_result(&mut result);
            result
        }
        "git_list_refs" => {
            let root = match request_root_or_error(shared, request) {
                Ok(root) => root,
                Err(error) => return Some(error),
            };
            let gate = match git_gate(shared, request, &root, kind, principal) {
                Ok(gate) => gate,
                Err(denial) => return Some(denial),
            };
            let mut result = worktree::ref_listing(&gate.cwd, &gate.cwd);
            gate.finish_result(&mut result);
            result
        }
        "provider_catalog" => shared.lock().catalog_response(),
        "update_settings" => {
            let patch = request.get("patch").cloned().unwrap_or(Value::Null);
            let mut core = shared.lock();
            let mut changed = false;
            if let Some(selection) =
                patch.get("defaultModelSelection").filter(|value| value.is_object())
            {
                let provider =
                    selection.get("instanceId").and_then(Value::as_str).unwrap_or("").trim();
                let model = selection.get("model").and_then(Value::as_str).unwrap_or("").trim();
                if !provider.is_empty() && !model.is_empty() {
                    core.host_provider = provider.to_string();
                    core.host_model = model.to_string();
                    changed = true;
                }
            }
            if let Some(mode) = patch.get("defaultRuntimeMode").and_then(Value::as_str) {
                if is_supported_runtime_mode(mode) {
                    core.host_runtime_mode = mode.to_string();
                    changed = true;
                }
            }
            if let Some(mode) = patch.get("defaultThreadEnvMode").and_then(Value::as_str)
                && matches!(mode, "local" | "worktree")
            {
                core.default_thread_env_mode = mode.to_string();
                changed = true;
            }
            let mut projects_changed = false;
            if let Some(overrides) =
                patch.get("projectSettingsOverrides").and_then(Value::as_object)
            {
                for (project_id, value) in overrides {
                    if !core.projects.iter().any(|p| &p.id == project_id) {
                        continue;
                    }
                    let patch = if value.is_null() {
                        json!({
                            "defaultThreadEnvMode": null,
                            "defaultModelSelection": null,
                            "defaultRuntimeMode": null,
                        })
                    } else {
                        let mut patch = serde_json::Map::new();
                        for key in
                            ["defaultThreadEnvMode", "defaultModelSelection", "defaultRuntimeMode"]
                        {
                            if let Some(entry) = value.get(key) {
                                patch.insert(key.to_string(), entry.clone());
                            }
                        }
                        Value::Object(patch)
                    };
                    if patch.as_object().is_some_and(|entry| !entry.is_empty()) {
                        match projects::update_project(&mut core.projects, project_id, &patch) {
                            Ok(()) => projects_changed = true,
                            Err(error) => eprintln!(
                                "helmr-host: rejected project settings for {project_id}: {error}"
                            ),
                        }
                    }
                }
            }
            if projects_changed {
                if let Err(error) = projects::persist(&core.opts.state_dir, &core.projects) {
                    eprintln!("helmr-host: could not persist project settings overrides: {error}");
                } else {
                    eprintln!("helmr-host: project settings overrides updated");
                }
            }
            if changed {
                core.persist_host_settings();
                eprintln!(
                    "helmr-host: settings updated provider={} model={} runtimeMode={} permissionPreset={} defaultThreadEnvMode={}",
                    core.host_provider,
                    core.host_model,
                    core.host_runtime_mode,
                    core.current_permission_preset(),
                    core.default_thread_env_mode
                );
            }
            json!({
                "type": "host_settings",
                "changed": changed || projects_changed,
                "provider": core.host_provider,
                "model": core.host_model,
                "runtimeMode": core.host_runtime_mode,
                "permissionPreset": core.current_permission_preset(),
                "defaultThreadEnvMode": core.default_thread_env_mode,
                "projectSettingsOverrides": core.project_settings_overrides(),
            })
        }
        "update_thread_settings" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let mut core = shared.lock();
            let Some(index) = core.thread_index(thread_id) else {
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "error",
                    "message": format!("unknown thread: {thread_id}"),
                }));
            };
            let requested_runtime_mode = request
                .get("runtimeMode")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty());
            if let Some(mode) = requested_runtime_mode
                && !is_supported_runtime_mode(mode)
            {
                return Some(error_response(request, format!("unsupported runtimeMode: {mode}")));
            }
            if let Some(provider) = request
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                core.threads[index].provider = Some(provider.to_string());
            }
            if let Some(model) = request
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                core.threads[index].model = Some(model.to_string());
            }
            if let Some(mode) = requested_runtime_mode {
                core.threads[index].runtime_mode = Some(mode.to_string());
            }
            core.threads[index].updated_at = now_ms();
            let detail = core.thread_detail(index);
            core.persist();
            core.broadcast_threads();
            json!({ "type": "thread", "thread": detail })
        }
        "queue_edit" | "queue_cancel" | "queue_promote" | "queue_reorder" | "queue_resume" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let message_id = request.get("messageId").and_then(Value::as_str).unwrap_or("");
            let result = match kind {
                "queue_edit" => {
                    let text = request.get("text").and_then(Value::as_str).unwrap_or("");
                    let attachments = request.get("attachments").and_then(Value::as_array);
                    let provider = request.get("provider").and_then(Value::as_str);
                    let model = request.get("model").and_then(Value::as_str);
                    shared.queue_edit(
                        thread_id,
                        message_id,
                        text,
                        attachments.map(Vec::as_slice),
                        provider,
                        model,
                    )
                }
                "queue_cancel" => shared.queue_cancel(thread_id, message_id),
                "queue_promote" => shared.queue_promote(thread_id, message_id),
                "queue_resume" => shared.queue_resume(thread_id),
                _ => {
                    let before = request.get("beforeMessageId").and_then(Value::as_str);
                    shared.queue_reorder(thread_id, message_id, before)
                }
            };
            match result {
                Ok(reply) => reply,
                Err(message) => json!({
                    "type": "queue_op_result",
                    "ok": false,
                    "error": message,
                    "queued": shared.lock().queued_public(thread_id),
                }),
            }
        }
        "attachment_put" => {
            let core = shared.lock();
            match core.attachment_put(request) {
                Ok(reply) => reply,
                Err(message) => {
                    json!({ "type": "attachment_error", "ok": false, "error": message })
                }
            }
        }
        "attachment_get" => {
            let core = shared.lock();
            let id = request.get("attachmentId").and_then(Value::as_str).unwrap_or("");
            match core.attachment_get(id) {
                Ok(reply) => reply,
                Err(message) => {
                    json!({ "type": "attachment_error", "ok": false, "error": message })
                }
            }
        }
        "attachment_delete" => {
            let core = shared.lock();
            let id = request.get("attachmentId").and_then(Value::as_str).unwrap_or("");
            match core.attachment_delete(id) {
                Ok(()) => json!({ "ok": true, "attachmentId": id }),
                Err(message) => {
                    json!({ "type": "attachment_error", "ok": false, "error": message })
                }
            }
        }
        "send" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let text = request.get("text").and_then(Value::as_str).unwrap_or("");
            let mode = request.get("mode").and_then(Value::as_str).unwrap_or("prompt");
            let attachments =
                request.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default();
            let message_id = request
                .get("messageId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
            let nonempty = |key: &str| {
                request
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            };
            let provider = nonempty("provider");
            let model = nonempty("model");
            let runtime_mode = nonempty("runtimeMode");
            if thread_id == inbound::DORI_BOT_THREAD {
                match shared.dori_send_queue.try_reserve() {
                    None => json!({
                        "type": "send_result",
                        "ok": false,
                        "error": format!(
                            "Dori send queue is full (limit {DORI_SEND_QUEUE_DEPTH}); try again"
                        ),
                    }),
                    Some(reservation) => {
                        let start = {
                            let mut core = shared.lock();
                            core.start_dori_chat_send_in_thread(text, message_id.as_deref(), None)
                        };
                        match start {
                            Ok(DoriChatStart::Immediate(_)) => {
                                json!({ "type": "send_result", "ok": true })
                            }
                            Ok(DoriChatStart::Ready(prepared)) => {
                                let _ = enqueue_dori_chat(shared, prepared, reservation);
                                json!({ "type": "send_result", "ok": true })
                            }
                            Err(message) => {
                                json!({ "type": "send_result", "ok": false, "error": message })
                            }
                        }
                    }
                }
            } else {
                match shared.send(
                    thread_id,
                    text,
                    mode,
                    message_id,
                    provider,
                    model,
                    runtime_mode,
                    &attachments,
                ) {
                    Ok(()) => json!({ "type": "send_result", "ok": true }),
                    Err(message) => {
                        json!({ "type": "send_result", "ok": false, "error": message })
                    }
                }
            }
        }
        "rename_thread" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let title =
                request.get("title").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if title.is_empty() {
                json!({ "type": "error", "message": "a rename needs a non-empty title" })
            } else {
                let mut core = shared.lock();
                let Some(index) = core.thread_index(thread_id) else {
                    return Some(json!({
                        "id": request.get("id").cloned().unwrap_or(Value::Null),
                        "type": "error",
                        "message": format!("unknown thread: {thread_id}"),
                    }));
                };
                core.threads[index].title = title;
                core.threads[index].updated_at = now_ms();
                let detail = core.thread_detail(index);
                core.persist();
                core.broadcast_threads();
                json!({ "type": "thread", "thread": detail })
            }
        }
        "archive_thread" | "unarchive_thread" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let archive = kind == "archive_thread";
            let mut core = shared.lock();
            let Some(index) = core.thread_index(thread_id) else {
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "error",
                    "message": format!("unknown thread: {thread_id}"),
                }));
            };
            if archive && core.threads[index].running {
                json!({ "type": "error", "message": "cannot archive a running thread" })
            } else {
                core.threads[index].archived_at = archive.then(now_ms);
                core.threads[index].updated_at = now_ms();
                let detail = core.thread_detail(index);
                core.persist();
                core.broadcast_threads();
                json!({ "type": "thread", "thread": detail })
            }
        }
        "delete_thread" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let mut core = shared.lock();
            let Some(index) = core.thread_index(thread_id) else {
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "error",
                    "message": format!("unknown thread: {thread_id}"),
                }));
            };
            if core.threads[index].worktree_path.is_some() && !principal.is_human() {
                let project_root = core
                    .project_root_for(core.threads[index].project_id.as_deref())
                    .map(|(root, _)| root)
                    .unwrap_or_else(|| core.default_project_root());
                let repo = git_permissions::canonical_repo(&git_support::repo_root(&project_root));
                let audit = git_permissions::record_audit(
                    &core.opts.state_dir,
                    principal.actor(),
                    "repo.worktree.remove",
                    &repo,
                    None,
                    "denied",
                    Some("approval_required"),
                );
                let (reason, message) = match audit {
                    Ok(()) => (
                        "approval_required",
                        "Removing a thread worktree requires the local human owner.".to_string(),
                    ),
                    Err(error) => (
                        "audit_unavailable",
                        format!("Removing a thread worktree was denied and audit failed: {error}"),
                    ),
                };
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "git_permission_denied",
                    "ok": false,
                    "denied": true,
                    "phase": "permission",
                    "reason": reason,
                    "message": message
                }));
            }
            if core.threads[index].running {
                json!({ "type": "error", "message": "cannot delete a running thread" })
            } else {
                if core.omo_thread_id.as_deref() == Some(thread_id) {
                    core.stop_omo_process();
                }
                let removed = core.threads.remove(index);
                let shared_worktree = removed.worktree_path.as_deref().is_some_and(|path| {
                    core.threads.iter().any(|thread| thread.worktree_path.as_deref() == Some(path))
                });
                let cleanup = match (removed.worktree_path.as_deref(), shared_worktree) {
                    (Some(_), true) => {
                        json!({"removed": false, "reason": "shared_by_another_thread"})
                    }
                    (Some(path), false) => {
                        let project_root = core
                            .project_root_for(removed.project_id.as_deref())
                            .map(|(root, _)| root)
                            .unwrap_or_else(|| core.default_project_root());
                        let mut result =
                            worktree::cleanup_worktree(&project_root, &core.opts.state_dir, path);
                        let repo =
                            git_permissions::canonical_repo(&git_support::repo_root(&project_root));
                        let removed_ok =
                            result.get("removed").and_then(Value::as_bool) == Some(true);
                        let reason =
                            result.get("reason").and_then(Value::as_str).map(str::to_string);
                        if let Err(error) = git_permissions::record_audit(
                            &core.opts.state_dir,
                            principal.actor(),
                            "repo.worktree.remove",
                            &repo,
                            None,
                            if removed_ok { "ok" } else { "error" },
                            reason.as_deref(),
                        ) {
                            result["auditError"] = json!(error);
                        }
                        eprintln!(
                            "helmr-host: thread delete id={thread_id} worktree cleanup={result}"
                        );
                        result
                    }
                    (None, _) => json!({"removed": false, "reason": "none"}),
                };
                let dir = core.omo_session_dir(&removed.id);
                let sessions_root = core.opts.state_dir.join("sessions");
                if dir.starts_with(&sessions_root)
                    && let Err(error) = std::fs::remove_dir_all(&dir)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    eprintln!(
                        "helmr-host: could not remove session dir {}: {error}",
                        dir.display()
                    );
                }
                core.forget_review_history(std::slice::from_ref(&removed.id));
                core.persist();
                core.broadcast_threads();
                json!({ "type": "thread_deleted", "threadId": thread_id, "worktreeCleanup": cleanup })
            }
        }
        "fork_thread" => {
            let source_id = request.get("sourceThreadId").and_then(Value::as_str).unwrap_or("");
            let target_id = request
                .get("targetThreadId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let mut core = shared.lock();
                    let id = format!("thr-{}", core.next_thread_id);
                    core.next_thread_id += 1;
                    id
                });
            let source_run = request
                .get("sourceRunId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
            let count = request.get("messageCount").and_then(Value::as_u64).map(|n| n as usize);
            let title = request.get("title").and_then(Value::as_str).map(str::trim).unwrap_or("");
            let mut core = shared.lock();
            if let Some(index) = core.thread_index(&target_id) {
                let detail = core.thread_detail(index);
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "thread",
                    "thread": detail,
                }));
            }
            let Some(source_index) = core.thread_index(source_id) else {
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "error",
                    "message": format!("unknown thread: {source_id}"),
                }));
            };
            let source = core.threads[source_index].clone();
            let messages: Vec<Message> = match count {
                Some(limit) => source.messages.iter().take(limit).cloned().collect(),
                None => source.messages.clone(),
            };
            let full_head = count.is_none_or(|limit| limit >= source.messages.len());
            let source_session_id =
                source.omo_session_id.clone().unwrap_or_else(|| source.id.clone());
            let mut target_session_id = target_id.clone();
            let mut copied_session = false;
            if full_head {
                let source_dir = core.omo_session_dir(&source.id);
                let target_dir = core.omo_session_dir(&target_id);
                if source_dir.is_dir() {
                    let _ = std::fs::remove_dir_all(&target_dir);
                    match copy_session_dir(&source_dir, &target_dir, &source_session_id) {
                        Ok(()) => {
                            target_session_id = source_session_id.clone();
                            copied_session = true;
                        }
                        Err(error) => eprintln!(
                            "helmr-host: could not copy OmO session for fork {target_id}: {error}"
                        ),
                    }
                }
            }
            eprintln!(
                "helmr-host: forked {target_id} from {} fullHead={full_head} sessionCopied={copied_session}",
                source.id
            );
            let title =
                if title.is_empty() { format!("{} fork", source.title) } else { title.to_string() };
            let omo_session_id = Some(target_session_id);
            let thread = Thread {
                id: target_id,
                title,
                updated_at: now_ms(),
                messages,
                running: false,
                archived_at: None,
                forked_from_thread_id: Some(source.id.clone()),
                forked_from_run_id: source_run,
                provider: source.provider.clone(),
                model: source.model.clone(),
                runtime_mode: source.runtime_mode.clone(),
                omo_session_id,
                project_id: source.project_id.clone(),
                branch: source.branch.clone(),
                worktree_path: source.worktree_path.clone(),
                base_ref: source.base_ref.clone(),
                queued: Vec::new(),
                last_visited_at: None,
                thread_reads: HashMap::new(),
            };
            let detail = core.with_reviews(&thread.id, thread.detail());
            core.threads.push(thread);
            core.persist();
            core.broadcast_threads();
            json!({ "type": "thread", "thread": detail })
        }
        "stop" => {
            let thread_id = request.get("threadId").and_then(Value::as_str).unwrap_or("");
            let hold_queue = request.get("holdQueue").and_then(Value::as_bool).unwrap_or(false);
            match shared.lock().stop_run(thread_id, hold_queue) {
                Ok(()) => json!({ "type": "stop_result", "ok": true }),
                Err(message) => json!({ "type": "stop_result", "ok": false, "error": message }),
            }
        }
        "decide" => match shared.lock().decide(request) {
            Ok(()) => json!({ "type": "decide_result", "ok": true }),
            Err(message) => json!({ "type": "decide_result", "ok": false, "error": message }),
        },
        "shutdown" => {
            if !principal.is_human() {
                return Some(json!({
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "type": "error",
                    "message": "shutdown requires the local human owner"
                }));
            }
            shared.terminals.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).close_all();
            let mut core = shared.lock();
            core.pairing.shutdown();
            if let Some(mut proc) = core.omo.take() {
                let _ = proc.child.kill();
                let _ = proc.child.wait();
            }
            json!({ "type": "shutdown_result", "ok": true })
        }
        other => json!({ "type": "error", "message": format!("unknown request type: {other}") }),
    };
    if let (Some(id), Some(object)) = (id, response.as_object_mut()) {
        object.insert("id".into(), id);
    }
    Some(response)
}

fn main() {
    let opts = match parse_args() {
        Ok(opts) => opts,
        Err(error) => {
            eprintln!("helmr-host: {error}\n");
            print_help();
            std::process::exit(2);
        }
    };
    scrub_host_token_env();
    if let Err(error) = secure_fs::secure_dir(&opts.state_dir) {
        eprintln!("helmr-host: cannot create state dir {}: {error}", opts.state_dir.display());
        std::process::exit(1);
    }
    logger::init(&opts.state_dir.join("helmr-host.log"), logger::DEFAULT_MAX_BYTES);
    let listener = match TcpListener::bind(&opts.addr) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("helmr-host: cannot bind {}: {error}", opts.addr);
            std::process::exit(1);
        }
    };
    let addr = listener.local_addr().expect("bound listener has a local address");
    let exit_on_stdin_eof = opts.exit_on_stdin_eof;
    let shared = Arc::new(Shared::new(opts));
    {
        // When a cold auth probe finishes (glab auth status), re-read project identities and push
        // fresh summaries so the shim/UI adopt newly recognised self-managed GitLab hosts.
        let hook_shared = Arc::clone(&shared);
        gitlab::set_auth_refresh_hook(move || {
            let projects: Vec<projects::Project> = {
                let core = hook_shared.lock();
                core.projects.clone()
            };
            let summaries: Vec<Value> = projects.iter().map(project_summary).collect();
            let event = json!({ "type": "projects_updated", "projects": summaries });
            let mut core = hook_shared.lock();
            core.broadcast(&event);
        });
    }
    {
        let core = shared.lock();
        let host_info = json!({
            "addr": addr.to_string(),
            "engine": core.engine,
            "project": core.project_name,
            "stateDir": core.opts.state_dir.display().to_string(),
            "omoAgentDir": core.omo_agent_dir().display().to_string(),
            "pid": std::process::id(),
        });
        let host_file = core.opts.state_dir.join("host.json");
        let _ = secure_fs::write_private(
            &host_file,
            &serde_json::to_vec_pretty(&host_info).unwrap_or_default(),
        );
    }
    let (engine, state_dir) = {
        let core = shared.lock();
        (core.engine, core.opts.state_dir.display().to_string())
    };
    println!("helmr-host listening on {} (tcp) engine={} state={}", addr, engine, state_dir);
    let _ = std::io::stdout().flush();
    if exit_on_stdin_eof {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 64];
            loop {
                match std::io::stdin().read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            shared.terminals.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).close_all();
            if let Ok(mut core) = shared.core.lock() {
                if let Some(mut proc) = core.omo.take() {
                    let _ = proc.child.kill();
                    let _ = proc.child.wait();
                }
            }
            logger::shutdown();
            std::process::exit(0);
        });
    }
    serve(shared, listener);
    logger::shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_options(name: &str) -> Options {
        Options {
            addr: DEFAULT_ADDR.into(),
            state_dir: std::env::temp_dir()
                .join(format!("helmr-host-test-{name}-{}", std::process::id())),
            cwd: std::env::temp_dir(),
            fixture: true,
            omo_bin: "omo".into(),
            omo_agent_dir: None,
            provider: DEFAULT_PROVIDER.into(),
            model: DEFAULT_MODEL.into(),
            permission_preset: None,
            exit_on_stdin_eof: false,
            no_seed_thread: false,
            dori_home: std::env::temp_dir()
                .join(format!("helmr-host-test-dori-{name}-{}", std::process::id())),
            dori_bin: "dori".into(),
            dori_bridge_target: None,
            dori_send_timeout: inbound::DORI_SEND_TIMEOUT,
            human_token: None,
            bot_tokens: Vec::new(),
        }
    }

    #[test]
    fn project_delete_removes_owned_threads_persists_registry_and_switches_default() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-project-delete-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let dir_a = base.join("workspace-a");
        let dir_b = base.join("workspace-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let mut opts = test_options("project-delete");
        opts.state_dir = base.join("state");
        opts.cwd = dir_a.clone();
        opts.no_seed_thread = true;
        let mut core = Core::new(opts);
        core.projects[0].default_thread_env_mode = Some("worktree".into());
        assert_eq!(
            core.project_settings_overrides()["helmr-project"]["defaultThreadEnvMode"],
            "worktree"
        );
        core.projects[0].default_thread_env_mode = None;
        let second = projects::create_project(
            &mut core.projects,
            None,
            Some("Workspace B"),
            &dir_b.to_string_lossy(),
        )
        .unwrap();
        let thread: Thread = serde_json::from_value(json!({
            "id": "thr-del-1",
            "title": "Owned thread",
            "updated_at": 1,
            "messages": [],
            "running": false,
            "project_id": "helmr-project"
        }))
        .unwrap();
        core.threads.push(thread);
        let reply = |core: &Core, ok: bool, project_id: Option<String>, message: Option<String>| {
            json!({
                "ok": ok,
                "projectId": project_id,
                "projects": core.projects.iter().map(project_summary).collect::<Vec<_>>(),
                "message": message
            })
        };
        let removed = delete_project_now(
            &mut core,
            "helmr-project",
            &["thr-del-1".to_string()],
            &git_permissions::Principal::Human,
            &reply,
        );
        assert_eq!(removed["ok"], true);
        assert_eq!(removed["removedThreadIds"], json!(["thr-del-1"]));
        assert!(core.threads.is_empty());
        assert_eq!(core.projects.len(), 1);
        assert_eq!(core.projects[0].id, second);
        assert_eq!(core.default_project_id, second);
        assert!(dir_a.exists(), "project folder must be kept on disk");
        let persisted: Vec<projects::Project> = serde_json::from_slice(
            &std::fs::read(base.join("state").join("projects.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].id, second);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn runtime_modes_map_to_real_omo_presets() {
        assert_eq!(preset_for_runtime_mode("approval-required"), "ask");
        assert_eq!(preset_for_runtime_mode("auto-accept-edits"), "accept-edits");
        assert_eq!(preset_for_runtime_mode("auto"), "auto");
        assert_eq!(preset_for_runtime_mode("full-access"), "full-access");
        assert_eq!(runtime_mode_for_preset("ask"), "approval-required");
        assert_eq!(runtime_mode_for_preset("read-only"), "approval-required");
        assert_eq!(runtime_mode_for_preset("accept-edits"), "auto-accept-edits");
    }

    #[test]
    fn thread_settings_default_from_old_threads_json() {
        let legacy: Thread = serde_json::from_str(
            r#"{"id":"thr-1","title":"Old","updated_at":1,"messages":[],"running":false}"#,
        )
        .unwrap();
        assert!(legacy.provider.is_none());
        assert!(legacy.model.is_none());
        assert!(legacy.runtime_mode.is_none());
    }

    #[test]
    fn assistant_text_joins_text_blocks_and_ignores_thinking() {
        let message = json!({
            "role": "assistant",
            "content": [
                { "type": "thinking", "thinking": "hidden" },
                { "type": "text", "text": "PO" },
                { "type": "text", "text": "NG" }
            ]
        });
        assert_eq!(assistant_text(&message), "PONG");
    }

    #[test]
    fn assistant_text_accepts_a_plain_string() {
        assert_eq!(assistant_text(&json!({ "content": "hello" })), "hello");
    }

    #[test]
    fn thread_title_comes_from_the_first_message() {
        let opts = test_options("title");
        let mut core = Core::new(opts);
        let index = core.thread_index("thr-1").expect("seeded thread");
        core.apply_user_message(index, "  Explain   the plan  ");
        assert_eq!(core.threads[index].title, "Explain the plan");
        assert!(core.threads[index].running);
        assert_eq!(core.threads[index].messages.len(), 1);
        core.active_thread = Some("thr-1".into());
        core.active_run = true;
        core.finish_run("completed");
        assert!(!core.threads[index].running);
        let _ = std::fs::remove_dir_all(&core.opts.state_dir);
    }

    #[test]
    fn no_seed_starts_with_no_threads() {
        let mut opts = test_options("no-seed");
        opts.no_seed_thread = true;
        let core = Core::new(opts);
        assert!(core.threads.is_empty());
        let _ = std::fs::remove_dir_all(&core.opts.state_dir);
    }

    #[test]
    fn project_settings_overrides_persist_and_feed_new_threads() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-project-defaults-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut opts = test_options("project-defaults");
        opts.state_dir = base.join("state");
        opts.cwd = workspace.clone();
        opts.no_seed_thread = true;
        let shared = Arc::new(Shared::new(opts));
        let reply = dispatch_as(
            &shared,
            &json!({
                "type": "update_settings",
                "patch": {
                    "projectSettingsOverrides": {
                        "helmr-project": {
                            "defaultModelSelection": {"instanceId":"project-provider","model":"project-model"},
                            "defaultRuntimeMode": "auto"
                        }
                    }
                }
            }),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(
            reply["projectSettingsOverrides"]["helmr-project"]["defaultModelSelection"]["model"],
            "project-model"
        );
        let persisted_projects: Vec<projects::Project> = serde_json::from_slice(
            &std::fs::read(base.join("state").join("projects.json")).unwrap(),
        )
        .unwrap();
        let project =
            persisted_projects.iter().find(|project| project.id == "helmr-project").unwrap();
        assert_eq!(project.default_provider.as_deref(), Some("project-provider"));
        assert_eq!(project.default_model.as_deref(), Some("project-model"));
        assert_eq!(project.default_runtime_mode.as_deref(), Some("auto"));
        let created = dispatch_as(
            &shared,
            &json!({"type": "create_thread", "threadId": "thr-defaults", "title": "Defaults"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["thread"]["provider"], "project-provider");
        assert_eq!(created["thread"]["model"], "project-model");
        assert_eq!(created["thread"]["runtimeMode"], "auto");
        // A fresh host loading the same state still uses the persisted project defaults.
        let mut opts2 = test_options("project-defaults-reload");
        opts2.state_dir = base.join("state");
        opts2.cwd = workspace;
        opts2.no_seed_thread = true;
        let reloaded = Arc::new(Shared::new(opts2));
        let created = dispatch_as(
            &reloaded,
            &json!({"type": "create_thread", "threadId": "thr-after-restart", "title": "After"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["thread"]["model"], "project-model");
        assert_eq!(created["thread"]["runtimeMode"], "auto");
        let cleared = dispatch_as(
            &reloaded,
            &json!({
                "type": "update_settings",
                "patch": {"projectSettingsOverrides": {"helmr-project": null}}
            }),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert!(cleared["projectSettingsOverrides"].get("helmr-project").is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_queue_keeps_per_item_settings_held_state_and_durability() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-local-queue-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut opts = test_options("local-queue");
        opts.state_dir = base.join("state");
        opts.cwd = workspace.clone();
        opts.no_seed_thread = true;
        let shared = Arc::new(Shared::new(opts));
        let created = dispatch_as(
            &shared,
            &json!({"type": "create_thread", "threadId": "thr-q", "title": "Queue"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["thread"]["id"], "thr-q");
        {
            let mut core = shared.lock();
            core.engine = "omo";
            core.active_thread = Some("thr-q".into());
            core.active_run = true;
            core.run_seq = 1;
            core.active_run_seq = 1;
            if let Some(index) = core.thread_index("thr-q") {
                core.threads[index].running = true;
            }
        }
        shared
            .send(
                "thr-q",
                "ONE",
                "follow_up",
                Some("m1".into()),
                Some("p-one".into()),
                Some("model-one".into()),
                Some("auto".into()),
                &[],
            )
            .unwrap();
        shared
            .send(
                "thr-q",
                "TWO",
                "follow_up",
                Some("m2".into()),
                Some("p-two".into()),
                Some("model-two".into()),
                Some("approval-required".into()),
                &[],
            )
            .unwrap();
        {
            let core = shared.lock();
            let queued = &core.threads[core.thread_index("thr-q").unwrap()].queued;
            assert_eq!(queued.len(), 2);
            assert_eq!(queued[0].message_id, "m1");
            assert_eq!(queued[0].model.as_deref(), Some("model-one"));
            assert_eq!(queued[0].runtime_mode.as_deref(), Some("auto"));
            assert_eq!(queued[1].model.as_deref(), Some("model-two"));
        }
        let edited = shared
            .queue_edit("thr-q", "m1", "ONE edited", None, Some("p-new"), Some("model-new"))
            .unwrap();
        assert_eq!(edited["ok"], true);
        assert_eq!(edited["queued"][0]["text"], "ONE edited");
        assert_eq!(edited["queued"][0]["model"], "model-new");
        let reordered = shared.queue_reorder("thr-q", "m2", Some("m1")).unwrap();
        assert_eq!(reordered["queued"][0]["messageId"], "m2");
        assert_eq!(reordered["queued"][1]["messageId"], "m1");
        shared.lock().stop_run("thr-q", true).unwrap();
        {
            let core = shared.lock();
            assert!(!core.active_run);
            let queued = &core.threads[core.thread_index("thr-q").unwrap()].queued;
            assert_eq!(queued.len(), 2);
            assert!(queued.iter().all(|entry| entry.held));
            assert!(queued.iter().all(|entry| entry.public_json()["queueHeld"] == true));
        }
        let persisted: Value = serde_json::from_slice(
            &std::fs::read(base.join("state").join("threads.json")).unwrap(),
        )
        .unwrap();
        let saved_queue = persisted[0]["queued"].as_array().unwrap();
        assert_eq!(saved_queue.len(), 2);
        assert_eq!(saved_queue[0]["held"], true);
        let mut opts2 = test_options("local-queue-reload");
        opts2.state_dir = base.join("state");
        opts2.cwd = workspace;
        opts2.no_seed_thread = true;
        opts2.omo_bin = "definitely-missing-helmr-omo".into();
        let reloaded = Arc::new(Shared::new(opts2));
        {
            let mut core = reloaded.lock();
            core.engine = "omo";
            let index = core.thread_index("thr-q").unwrap();
            let queued = &core.threads[index].queued;
            assert_eq!(queued.len(), 2, "held queue survives a host restart");
            assert!(queued.iter().all(|entry| entry.held));
        }
        assert!(reloaded.queue_resume("thr-q").is_err());
        {
            let core = reloaded.lock();
            let queued = &core.threads[core.thread_index("thr-q").unwrap()].queued;
            assert_eq!(queued.len(), 2, "failed resume restores the held queue");
            assert!(queued.iter().all(|entry| entry.held));
        }
        let cancelled = reloaded.queue_cancel("thr-q", "m2").unwrap();
        assert_eq!(cancelled["queued"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stop_without_a_running_turn_is_a_noop() {
        let mut core = Core::new(test_options("stop"));
        assert!(core.stop_run("thr-1", false).is_ok());
        assert!(core.stop_run("missing", false).is_err());
        let _ = std::fs::remove_dir_all(&core.opts.state_dir);
    }

    #[test]
    fn streamed_deltas_build_one_assistant_message() {
        let mut core = Core::new(test_options("stream"));
        let index = core.thread_index("thr-1").expect("seeded thread");
        core.apply_user_message(index, "hi");
        core.active_thread = Some("thr-1".into());
        core.active_run = true;
        core.append_assistant_delta("PO");
        core.append_assistant_delta("NG");
        assert_eq!(core.threads[index].messages.len(), 2);
        assert_eq!(core.threads[index].messages[1].text, "PONG");
        core.finalize_assistant("PONG");
        assert_eq!(core.threads[index].messages.len(), 2);
        core.finish_run("completed");
        assert!(!core.threads[index].running);
        let _ = std::fs::remove_dir_all(&core.opts.state_dir);
    }

    #[test]
    fn late_idle_from_the_previous_turn_does_not_end_a_new_turn() {
        let mut core = Core::new(test_options("stale"));
        core.engine = "omo";
        let index = core.thread_index("thr-1").expect("seeded thread");
        core.apply_user_message(index, "first");
        core.active_thread = Some("thr-1".into());
        core.active_run = true;
        core.engine_started = false;
        core.on_omo_value(&json!({ "type": "agent_start", "runId": "r1" }));
        core.on_omo_value(&json!({ "type": "agent_settled" }));
        assert!(!core.active_run);

        // The next prompt is sent before the previous turn's trailing `agent_idle` arrives.
        core.apply_user_message(index, "second");
        core.active_thread = Some("thr-1".into());
        core.active_run = true;
        core.engine_started = false;
        core.on_omo_value(&json!({ "type": "agent_idle" }));
        assert!(core.active_run, "stale idle must not finish the new turn");
        core.on_omo_value(&json!({ "type": "agent_start", "runId": "r2" }));
        assert!(core.engine_started);
        core.on_omo_value(&json!({ "type": "agent_idle" }));
        assert!(!core.active_run);
        let _ = std::fs::remove_dir_all(&core.opts.state_dir);
    }

    #[test]
    fn late_abort_response_does_not_end_a_new_turn() {
        let mut core = Core::new(test_options("stale-abort"));
        core.engine = "omo";
        let index = core.thread_index("thr-1").expect("seeded thread");
        core.apply_user_message(index, "first");
        core.active_thread = Some("thr-1".into());
        core.active_run = true;
        core.run_seq = 1;
        core.active_run_seq = 1;
        core.stopping_run_seq = Some(1);
        core.on_omo_value(&json!({ "type": "agent_end", "aborted": true }));
        assert!(!core.active_run);

        core.apply_user_message(index, "second");
        core.active_thread = Some("thr-1".into());
        core.active_run = true;
        core.run_seq = 2;
        core.active_run_seq = 2;
        core.stopping_run_seq = None;
        core.engine_started = false;
        core.on_omo_value(&json!({ "type": "response", "command": "abort", "success": true }));
        assert!(core.active_run, "the previous run's abort answer must not end the new turn");
        let _ = std::fs::remove_dir_all(&core.opts.state_dir);
    }
    #[test]
    fn session_storage_key_is_safe_and_stable() {
        assert_eq!(session_storage_key("thr-A_1"), "thr-A_1");
        let unsafe_key = session_storage_key("../evil:name");
        assert_eq!(unsafe_key, session_storage_key("../evil:name"));
        assert!(
            !unsafe_key.contains('/') && !unsafe_key.contains('\\') && !unsafe_key.contains(':')
        );
        assert!(!session_storage_key("").is_empty());
    }

    #[test]
    fn copy_session_dir_carries_only_session_files() {
        let base = std::env::temp_dir().join(format!("helmr-host-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let source = base.join("source");
        let target = base.join("target");
        std::fs::create_dir_all(source.join("2026-01-01T00-00-00-000Z_thr-s-artifacts")).unwrap();
        std::fs::write(source.join("2026-01-01T00-00-00-000Z_thr-s.jsonl"), "jsonl").unwrap();
        std::fs::write(
            source.join("2026-01-01T00-00-00-000Z_thr-s-artifacts").join("note.txt"),
            "artifact",
        )
        .unwrap();
        std::fs::write(source.join("session-holders"), "unrelated").unwrap();
        copy_session_dir(&source, &target, "thr-s").unwrap();
        assert!(target.join("2026-01-01T00-00-00-000Z_thr-s.jsonl").is_file());
        assert!(target.join("2026-01-01T00-00-00-000Z_thr-s-artifacts").join("note.txt").is_file());
        assert!(!target.join("session-holders").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn queued_turns_default_empty_on_old_threads_and_round_trip() {
        let legacy: Thread = serde_json::from_str(
            r#"{"id":"thr-1","title":"Old","updated_at":1,"messages":[],"running":false}"#,
        )
        .unwrap();
        assert!(legacy.omo_session_id.is_none());
        assert!(legacy.queued.is_empty());
        let entry = QueuedTurn {
            message_id: "m1".into(),
            text: "queued".into(),
            attachments: Vec::new(),
            provider: Some("opencode-go".into()),
            model: Some("deepseek-v4.1-flash".into()),
            runtime_mode: Some("full-access".into()),
            created_at: 10,
            omo_queued_id: Some("q_1".into()),
            omo_client_message_id: Some("m1".into()),
            revision: Some(2),
            enqueue_order: Some(1000),
            held: true,
        };
        let bytes = serde_json::to_vec(&entry).unwrap();
        let back: QueuedTurn = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.message_id, "m1");
        assert_eq!(back.omo_queued_id.as_deref(), Some("q_1"));
        assert_eq!(back.enqueue_order, Some(1000));
        assert!(back.held);
        assert_eq!(entry.public_json()["queueHeld"], true);
    }

    #[test]
    fn dori_chat_send_is_idempotent_and_keeps_raw_ids_out_of_the_chat() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-dedupe-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(base.join("state")).unwrap();
        let mut opts = test_options("dori-dedupe");
        opts.state_dir = base.join("state");
        opts.dori_home = base.join("missing-dori-home");
        opts.dori_bridge_target = None;
        let mut core = Core::new(opts);
        let count = |core: &Core, role: &str| {
            core.dori_thread().map_or(0, |thread| {
                thread.messages.iter().filter(|message| message.role == role).count()
            })
        };

        let first = core.dori_chat_send("Hello Dori", Some("msg-1")).unwrap();
        assert_eq!(first["ok"], true);
        assert_eq!(first["duplicate"], false);
        assert_eq!(first["status"], "failed");
        let inbound_id = first["inboundId"].as_str().unwrap().to_string();
        assert_eq!(count(&core, "user"), 1);
        assert_eq!(count(&core, "assistant"), 1, "only the Dori status seed, no status bubble");
        assert_eq!(core.inbound.list().len(), 1);
        let thread = core.dori_thread().unwrap();
        assert!(thread.messages[0].text.starts_with("Dori status"));
        assert!(thread.messages.iter().all(|message| !message.text.contains(&inbound_id)));

        // Same message again (and same text under a new id inside the dedupe window): no bubble,
        // no second inbound row and no second send.
        let again = core.dori_chat_send("Hello Dori", Some("msg-1")).unwrap();
        assert_eq!(again["duplicate"], true);
        assert_eq!(again["inboundId"], first["inboundId"]);
        let same_text = core.dori_chat_send("Hello Dori", Some("msg-2")).unwrap();
        assert_eq!(same_text["duplicate"], true);
        assert_eq!(count(&core, "user"), 1);
        assert_eq!(count(&core, "assistant"), 1);
        assert_eq!(core.inbound.list().len(), 1);

        // The reply helper outbox produces exactly one Dori bubble, and replaying the same
        // message after the reply still adds nothing to the chat or the inbound store.
        let entry = json!({
            "replyId": "reply-1",
            "inboundId": inbound_id,
            "text": "Got it",
            "at": 123,
        });
        std::fs::write(
            core.inbound.reply_outbox_path(),
            format!("{}\n", serde_json::to_string(&entry).unwrap()),
        )
        .unwrap();
        assert_eq!(core.poll_dori_replies(), 1);
        assert_eq!(count(&core, "assistant"), 2, "status seed plus one Dori reply");
        let answered = core.dori_chat_send("Hello Dori", Some("msg-1")).unwrap();
        assert_eq!(answered["duplicate"], true);
        assert_eq!(answered["status"], "answered");
        assert_eq!(count(&core, "user"), 1);
        assert_eq!(count(&core, "assistant"), 2);
        assert_eq!(core.inbound.list().len(), 1);

        // A different message adds one user bubble and one inbound row, never a status bubble.
        let next = core.dori_chat_send("Second question", Some("msg-3")).unwrap();
        assert_eq!(next["duplicate"], false);
        assert_ne!(next["inboundId"], first["inboundId"]);
        assert_eq!(count(&core, "user"), 2);
        assert_eq!(count(&core, "assistant"), 2);
        assert_eq!(core.inbound.list().len(), 2);
        let thread = core.dori_thread().unwrap();
        assert!(
            thread.messages.iter().all(|message| !message.text.contains("inb-")),
            "raw inbound ids stay out of the chat"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_chat_send_offline_push_fails_honestly_and_keeps_no_fake_reply() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-offline-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1","duty":"hc:t2"}"#).unwrap();
        let missing_bin = dori_home.join("missing-dori.exe");
        let mut opts = test_options("dori-offline");
        opts.state_dir = state_dir.join("host");
        opts.dori_home = dori_home.clone();
        opts.dori_bin = missing_bin.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        let mut core = Core::new(opts);

        let sent = core.dori_chat_send("Offline ping", Some("msg-offline")).unwrap();
        assert_eq!(sent["ok"], true);
        assert_eq!(sent["duplicate"], false);
        assert_eq!(sent["status"], "failed");
        assert_eq!(sent["target"], "lead");
        let inbound_id = sent["inboundId"].as_str().unwrap().to_string();
        let rows = core.inbound.list();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row["id"], inbound_id.as_str());
        assert_eq!(row["status"], "seen");
        assert_eq!(row["doriPushStatus"], "failed");
        assert!(
            row["doriPushError"].as_str().unwrap().contains("could not run"),
            "failed push records the real reason: {row}"
        );
        assert!(
            row["reply"].is_null() && row["replyStatus"].is_null(),
            "no reply is fabricated for a failed push"
        );
        assert!(
            dori_home.join("state/inbound").join(format!("{inbound_id}.json")).is_file(),
            "the Dori inbound record still exists for the lead"
        );
        let thread = core.dori_thread().unwrap();
        let users: Vec<_> = thread.messages.iter().filter(|m| m.role == "user").collect();
        let assistants: Vec<_> = thread.messages.iter().filter(|m| m.role == "assistant").collect();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].text, "Offline ping");
        assert_eq!(assistants.len(), 1, "only the status seed; no technical bubble or fake reply");
        assert!(assistants[0].text.starts_with("Dori status"));

        // A repeated click after a failed push stays idempotent: one row, one outbound record.
        let again = core.dori_chat_send("Offline ping", Some("msg-offline")).unwrap();
        assert_eq!(again["duplicate"], true);
        assert_eq!(again["status"], "failed");
        assert_eq!(core.inbound.list().len(), 1);
        assert_eq!(core.inbound.outbound().len(), 1);
        assert_eq!(core.inbound.outbound()[0]["status"], "failed");

        // Unknown-id and empty-text helper output is skipped without touching the chat or row.
        let junk = format!(
            "{}\n{}\n",
            json!({"replyId": "r-unknown", "inboundId": "inb-unknown", "text": "ignored", "at": 1}),
            json!({"replyId": "r-blank", "inboundId": inbound_id, "text": "   ", "at": 2}),
        );
        std::fs::write(core.inbound.reply_outbox_path(), junk).unwrap();
        assert_eq!(core.poll_dori_replies(), 0);
        let thread = core.dori_thread().unwrap();
        assert_eq!(
            thread.messages.iter().filter(|m| m.role == "assistant").count(),
            1,
            "junk outbox lines add no bubble"
        );
        assert_eq!(core.inbound.get(&inbound_id).unwrap()["status"], "seen");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Builds a tiny real executable that behaves like an online Dori CLI for the retry test.
    /// Batch scripts cannot receive the multi-line HelmR payload on Windows, so use rustc.
    fn build_fake_dori_exe(path: &std::path::Path) {
        let source = path.with_extension("rs");
        std::fs::write(&source, "fn main() { println!(\"DELIVERED\"); }\n").unwrap();
        let rustc = option_env!("RUSTC").unwrap_or("rustc");
        let output =
            std::process::Command::new(rustc).arg(&source).arg("-o").arg(path).output().unwrap();
        assert!(
            output.status.success(),
            "compile fake dori: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn dori_fake_exe_path(dori_home: &std::path::Path) -> std::path::PathBuf {
        dori_home.join(if cfg!(windows) { "fake-dori.exe" } else { "fake-dori" })
    }

    #[test]
    fn offline_dori_push_retries_with_backoff_and_recovers() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-retry-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state").join("host");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let script = dori_fake_exe_path(&dori_home);
        let mut opts = test_options("dori-retry");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        let mut core = Core::new(opts);

        let root = core.dori_chat_send("Offline root", Some("msg-offline-root")).unwrap();
        assert_eq!(root["status"], "failed");
        let root_inbound = root["inboundId"].as_str().unwrap().to_string();
        let thread = core
            .dori_thread_send("msg-offline-root", "Offline thread", Some("msg-offline-thread"))
            .unwrap();
        assert_eq!(thread["status"], "failed");
        let thread_inbound = thread["inboundId"].as_str().unwrap().to_string();

        let row = core.inbound.get(&root_inbound).unwrap();
        assert_eq!(row["doriPushStatus"], "failed");
        assert_eq!(row["doriPushAttempts"], 1, "the initial failure is recorded");
        let root_due = row["doriPushNextAt"].as_u64().expect("first retry is scheduled");
        assert!(root_due >= 10_000, "first backoff is real: {root_due}");
        let thread_row = core.inbound.get(&thread_inbound).unwrap();
        assert_eq!(thread_row["parentId"], "msg-offline-root");
        assert_eq!(thread_row["doriPushAttempts"], 1, "thread pushes follow the same policy");
        let thread_due = thread_row["doriPushNextAt"].as_u64().expect("thread retry is scheduled");
        let due = root_due.max(thread_due);

        // The retry schedule is written to disk with the row, so a restart keeps it.
        let stored: Value =
            serde_json::from_slice(&std::fs::read(state_dir.join("bot-inbound.json")).unwrap())
                .unwrap();
        let stored_row = stored["inbound"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == root_inbound.as_str())
            .unwrap();
        assert_eq!(stored_row["doriPushAttempts"], 1);
        assert_eq!(stored_row["doriPushNextAt"], root_due);

        // Before either backoff is due nothing is retried.
        assert_eq!(core.retry_failed_dori_pushes(root_due.min(thread_due).saturating_sub(1)), 0);
        assert_eq!(core.inbound.get(&root_inbound).unwrap()["doriPushStatus"], "failed");

        // Dori becomes reachable: both due rows deliver, with no fabricated reply.
        build_fake_dori_exe(&script);
        assert_eq!(core.retry_failed_dori_pushes(due), 2);
        for id in [&root_inbound, &thread_inbound] {
            let row = core.inbound.get(id).unwrap();
            assert_eq!(row["doriPushStatus"], "delivered");
            assert!(row["doriPushError"].is_null());
            assert!(row["doriPushNextAt"].is_null(), "no retry remains after delivery");
            assert_eq!(row["status"], "seen", "delivery to Dori is not an answer");
            assert!(row["reply"].is_null() && row["replyStatus"].is_null());
        }
        assert_eq!(
            core.inbound.outbound().iter().filter(|row| row["status"] == "delivered").count(),
            2,
            "the outbound log follows the recovered pushes"
        );
        let dori_thread = core.dori_thread().unwrap();
        assert_eq!(dori_thread.messages.iter().filter(|m| m.role == "user").count(), 2);
        assert_eq!(
            dori_thread.messages.iter().filter(|m| m.role == "assistant").count(),
            1,
            "only the Dori status seed; no fake reply"
        );
        assert_eq!(core.retry_failed_dori_pushes(due + 10_000_000), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn offline_dori_push_stops_after_three_retries_and_keeps_the_real_error() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-retry-exhaust-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state").join("host");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let missing =
            dori_home.join(if cfg!(windows) { "missing-dori.exe" } else { "missing-dori" });
        let mut opts = test_options("dori-retry-exhaust");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = missing.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        let mut core = Core::new(opts);

        let sent = core.dori_chat_send("Still offline", Some("msg-still-offline")).unwrap();
        assert_eq!(sent["status"], "failed");
        let id = sent["inboundId"].as_str().unwrap().to_string();
        let mut due = core.inbound.get(&id).unwrap()["doriPushNextAt"].as_u64().unwrap();
        for attempt in 2..=4 {
            assert_eq!(core.retry_failed_dori_pushes(due), 0, "still offline at attempt {attempt}");
            let row = core.inbound.get(&id).unwrap();
            assert_eq!(row["doriPushAttempts"], attempt);
            if attempt < 4 {
                let next = row["doriPushNextAt"].as_u64().expect("next backoff is scheduled");
                assert!(next > due, "backoff grows between attempts");
                due = next;
            }
        }
        let row = core.inbound.get(&id).unwrap();
        assert!(row["doriPushNextAt"].is_null(), "the policy is bounded");
        assert_eq!(row["doriPushStatus"], "failed");
        assert!(
            row["doriPushError"].as_str().unwrap().contains("could not run"),
            "the last real error is kept: {row}"
        );
        assert_eq!(core.retry_failed_dori_pushes(due + 10_000_000), 0);
        let thread = core.dori_thread().unwrap();
        assert_eq!(thread.messages.iter().filter(|m| m.role == "user").count(), 1);
        assert_eq!(thread.messages.iter().filter(|m| m.role == "assistant").count(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn watcher_retry_worker_runs_off_core_and_only_once() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-retry-worker-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state").join("host");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let script = dori_fake_exe_path(&dori_home);
        let marker = base.join("retry-marker.txt");
        let mut opts = test_options("retry-worker-watch");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        opts.dori_send_timeout = Duration::from_secs(3);
        let shared = Arc::new(Shared::new(opts));
        let sent = dispatch(
            &shared,
            &json!({"type": "dori_chat_send", "text": "Retry path", "messageId": "msg-retry-watch"}),
        )
        .unwrap();
        let inbound_id = sent["inboundId"].as_str().expect("inbound id").to_string();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let row = shared.lock().inbound.get(&inbound_id).unwrap_or(Value::Null);
            if row.get("doriPushStatus").and_then(Value::as_str) == Some("failed") {
                break;
            }
            assert!(Instant::now() < deadline, "initial dori push failure recorded: {row}");
            std::thread::sleep(Duration::from_millis(20));
        }
        let source = format!(
            r#"fn main() {{
  if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open({:?}) {{
    use std::io::Write;
    let _ = writeln!(file, "run");
  }}
  std::thread::sleep(std::time::Duration::from_millis(800));
  println!("DELIVERED");
}}
"#,
            marker.to_string_lossy()
        );
        build_fake_dori_from_source(&script, &source);
        {
            let mut core = shared.lock();
            core.inbound.schedule_push_retry(&inbound_id, 0);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "watcher did not spawn the retry worker");
            std::thread::sleep(Duration::from_millis(20));
        }
        let ping_started = Instant::now();
        let pong = dispatch(&shared, &json!({"type": "ping"})).unwrap();
        let ping_elapsed = ping_started.elapsed();
        assert_eq!(pong["type"], "pong");
        assert!(
            ping_elapsed < Duration::from_millis(400),
            "retry worker held Core while dori slept: {ping_elapsed:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let row = shared.lock().inbound.get(&inbound_id).unwrap_or(Value::Null);
            if row.get("doriPushStatus").and_then(Value::as_str) == Some("delivered") {
                break;
            }
            assert!(Instant::now() < deadline, "retry worker did not deliver: {row}");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        let runs = std::fs::read_to_string(&marker).unwrap_or_default().lines().count();
        assert_eq!(runs, 1, "single retry worker ran once");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_thread_persists_message_times_in_order_across_restart() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-history-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("dori-history");
            opts.state_dir = state_dir.clone();
            opts.dori_home = base.join("missing-dori-home");
            opts.dori_bridge_target = None;
            opts
        };
        let mut core = Core::new(make_options());
        let sent = core.dori_chat_send("First question", Some("msg-history-1")).unwrap();
        let inbound_id = sent["inboundId"].as_str().unwrap().to_string();
        let reply_at = now_ms().max(2);
        let entry = json!({
            "replyId": "reply-history-1",
            "inboundId": inbound_id,
            "text": "First answer",
            "at": reply_at,
        });
        std::fs::write(
            core.inbound.reply_outbox_path(),
            format!("{}\n", serde_json::to_string(&entry).unwrap()),
        )
        .unwrap();
        assert_eq!(core.poll_dori_replies(), 1);

        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(state_dir.join("threads.json")).unwrap())
                .unwrap();
        let disk_thread =
            on_disk.as_array().unwrap().iter().find(|thread| thread["id"] == "bot-dori").unwrap();
        let disk_messages = disk_thread["messages"].as_array().unwrap();
        assert_eq!(disk_messages.len(), 3, "seed + one user + one reply");
        assert_eq!(disk_messages[1]["role"], "user");
        assert_eq!(disk_messages[1]["text"], "First question");
        assert_eq!(disk_messages[2]["role"], "assistant");
        assert_eq!(disk_messages[2]["text"], "First answer");
        let seed_at = disk_messages[0]["at"].as_u64().expect("seed message carries its time");
        let user_at = disk_messages[1]["at"].as_u64().expect("user message carries its time");
        let reply_on_disk = disk_messages[2]["at"].as_u64().expect("reply carries its time");
        assert!(seed_at > 0 && user_at >= seed_at, "seed and user times are real");
        assert!(reply_on_disk >= user_at, "reply time follows the user's message");

        // Restart: the same ordered messages and times load from threads.json.
        let reopened = Core::new(make_options());
        let thread = reopened.dori_thread().expect("bot-dori survives restart");
        let roles: Vec<(&str, &str)> =
            thread.messages.iter().map(|m| (m.role.as_str(), m.text.as_str())).collect();
        assert_eq!(
            roles,
            [
                ("assistant", thread.messages[0].text.as_str()),
                ("user", "First question"),
                ("assistant", "First answer")
            ]
        );
        assert!(thread.messages[0].text.starts_with("Dori status"));
        let reloaded: Value =
            serde_json::from_slice(&std::fs::read(state_dir.join("threads.json")).unwrap())
                .unwrap();
        let reloaded_thread =
            reloaded.as_array().unwrap().iter().find(|thread| thread["id"] == "bot-dori").unwrap();
        assert_eq!(reloaded_thread["messages"][1]["at"].as_u64(), Some(user_at));
        assert_eq!(reloaded_thread["messages"][2]["at"].as_u64(), Some(reply_on_disk));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_unread_counts_real_replies_until_thread_visit_and_persists() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-unread-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("dori-unread");
            opts.state_dir = state_dir.clone();
            opts.dori_home = base.join("missing-dori-home");
            opts.dori_bridge_target = None;
            opts
        };
        let mut core = Core::new(make_options());
        let send_and_reply = |core: &mut Core, text: &str, msg: &str, reply: &str, at: u64| {
            let sent = core.dori_chat_send(text, Some(msg)).unwrap();
            let inbound_id = sent["inboundId"].as_str().unwrap().to_string();
            let entry = json!({"replyId": format!("reply-{msg}"), "inboundId": inbound_id, "text": reply, "at": at});
            let path = core.inbound.reply_outbox_path();
            let mut body = std::fs::read_to_string(&path).unwrap_or_default();
            body.push_str(&serde_json::to_string(&entry).unwrap());
            body.push('\n');
            std::fs::write(&path, body).unwrap();
            assert_eq!(core.poll_dori_replies(), 1, "one new reply applied for {msg}");
        };
        let first_at = now_ms().max(1);
        send_and_reply(&mut core, "Ping", "msg-unread-1", "Pong", first_at);
        let status = core.dori_status_reply();
        assert_eq!(status["lastReply"], "Pong");
        assert_eq!(status["lastReplyAt"], first_at);
        assert_eq!(status["unreadReplies"], 1, "a reply nobody read yet is unread");

        // Sending a new message does not by itself create unread replies.
        let second_sent = core.dori_chat_send("Ping two", Some("msg-unread-2")).unwrap();
        assert_eq!(core.dori_status_reply()["unreadReplies"], 1);
        let second_inbound = second_sent["inboundId"].as_str().unwrap().to_string();
        let second_at = (first_at + 1).max(now_ms());
        let second_entry = json!({"replyId":"reply-msg-unread-2","inboundId": second_inbound, "text":"Pong two", "at": second_at});
        let path = core.inbound.reply_outbox_path();
        let mut body = std::fs::read_to_string(&path).unwrap_or_default();
        body.push_str(&serde_json::to_string(&second_entry).unwrap());
        body.push('\n');
        std::fs::write(&path, body).unwrap();
        assert_eq!(core.poll_dori_replies(), 1);
        let status = core.dori_status_reply();
        assert_eq!(status["lastReply"], "Pong two");
        assert_eq!(status["lastReplyAt"], second_at);
        assert_eq!(status["unreadReplies"], 2, "both unseen replies count");

        // Opening the thread records the visit; the marker never moves backwards.
        let visit_at = second_at.max(now_ms());
        assert!(core.mark_thread_visited("bot-dori", visit_at));
        assert_eq!(core.dori_status_reply()["unreadReplies"], 0);
        assert!(core.mark_thread_visited("bot-dori", 1));
        assert_eq!(core.dori_status_reply()["unreadReplies"], 0);
        assert!(!core.mark_thread_visited("thr-missing", visit_at));

        // Restart: history, reply time and the read marker all persist.
        let mut reopened = Core::new(make_options());
        let status = reopened.dori_status_reply();
        assert_eq!(status["unreadReplies"], 0, "read state survives a restart");
        assert_eq!(status["lastReply"], "Pong two");
        assert_eq!(status["lastReplyAt"], second_at);
        let disk: Value =
            serde_json::from_slice(&std::fs::read(state_dir.join("threads.json")).unwrap())
                .unwrap();
        let disk_thread =
            disk.as_array().unwrap().iter().find(|thread| thread["id"] == "bot-dori").unwrap();
        assert_eq!(disk_thread["last_visited_at"].as_u64(), Some(visit_at));

        // A reply arriving after the visit counts again, from the persisted marker.
        let third_at = (second_at + 2).max(now_ms());
        send_and_reply(&mut reopened, "Ping three", "msg-unread-3", "Pong three", third_at);
        let status = reopened.dori_status_reply();
        assert_eq!(status["unreadReplies"], 1);
        assert_eq!(status["lastReply"], "Pong three");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_thread_replies_persist_parent_order_and_stay_out_of_the_main_timeline() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-threads-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("dori-threads");
            opts.state_dir = state_dir.clone();
            opts.dori_home = base.join("missing-dori-home");
            opts.dori_bridge_target = None;
            opts
        };
        let mut core = Core::new(make_options());
        let send_and_reply = |core: &mut Core, text: &str, msg: &str, reply: &str, at: u64| {
            let sent = core.dori_chat_send(text, Some(msg)).unwrap();
            let inbound_id = sent["inboundId"].as_str().unwrap().to_string();
            let entry = json!({"replyId": format!("reply-{msg}"), "inboundId": inbound_id, "text": reply, "at": at});
            let path = core.inbound.reply_outbox_path();
            let mut body = std::fs::read_to_string(&path).unwrap_or_default();
            body.push_str(&serde_json::to_string(&entry).unwrap());
            body.push('\n');
            std::fs::write(&path, body).unwrap();
            assert_eq!(core.poll_dori_replies(), 1, "one reply applied for {msg}");
        };
        let root_at = now_ms().max(1);
        send_and_reply(&mut core, "Root question", "msg-root", "Root answer", root_at);

        let thread_sent =
            core.dori_thread_send("msg-root", "Thread question", Some("msg-t1")).unwrap();
        assert_eq!(thread_sent["ok"], true);
        assert_eq!(thread_sent["parentId"], "msg-root");
        let thread_inbound = thread_sent["inboundId"].as_str().unwrap().to_string();
        let row = core.inbound.get(&thread_inbound).unwrap();
        assert_eq!(row["parentId"], "msg-root", "inbound row remembers the thread parent");
        let reply_at = now_ms().max(root_at) + 5_000;
        let entry = json!({"replyId": "reply-thread-1", "inboundId": thread_inbound, "text": "Thread answer", "at": reply_at});
        let path = core.inbound.reply_outbox_path();
        let mut body = std::fs::read_to_string(&path).unwrap_or_default();
        body.push_str(&serde_json::to_string(&entry).unwrap());
        body.push('\n');
        std::fs::write(&path, body).unwrap();
        assert_eq!(core.poll_dori_replies(), 1);

        let snapshot = core.dori_threads_snapshot();
        let groups = snapshot.as_array().unwrap();
        let group = groups
            .iter()
            .find(|group| group["parentId"] == "msg-root")
            .expect("root message has a thread group");
        let replies = group["replies"].as_array().unwrap();
        assert_eq!(group["replyCount"], 2, "user reply and Dori's thread answer");
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["role"], "user");
        assert_eq!(replies[0]["id"], "msg-t1");
        assert!(replies[0].get("text").is_none(), "thread snapshot omits reply text");
        assert_eq!(replies[1]["role"], "assistant");
        assert_eq!(replies[1]["at"], reply_at, "reply time is kept");
        assert!(replies[1].get("text").is_none(), "thread snapshot omits reply text");
        assert_eq!(group["lastReplyAt"], reply_at);
        assert_eq!(
            group["unread"], 1,
            "Dori's thread answer is unseen; the user's own reply was sent read"
        );
        assert_eq!(group["replies"][0]["parentId"], "msg-root");
        assert_eq!(group["replies"][1]["parentId"], "msg-root");

        // A live thread event broadcasts only the changed parent group, never every root, and
        // carries no reply text: per-event payload does not grow with total Dori history.
        let (tx, rx) = ClientSender::channel();
        core.clients.push(ClientSink { id: 999, tx, human: Arc::new(AtomicBool::new(true)) });
        core.broadcast_dori_threads(&["msg-root".to_string()]);
        let line = rx.recv_timeout(Duration::from_secs(1)).expect("thread delta broadcast");
        let event: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["type"], "dori_threads_changed");
        let delta = event["threads"].as_array().unwrap();
        assert_eq!(delta.len(), 1, "only the changed parent is broadcast, not every root");
        assert_eq!(delta[0]["parentId"], "msg-root");
        assert_eq!(delta[0]["replyCount"], 2);
        assert!(delta[0]["replies"][0].get("text").is_none(), "delta omits reply text");
        assert!(rx.try_recv().is_err(), "one delta per broadcast");
        core.clients.retain(|client| client.id != 999);

        // The main DM timeline's unread and last-reply stay root-level; thread replies show on
        // their parent thread instead of double-counting the DM badge.
        let status = core.dori_status_reply();
        assert_eq!(status["lastReply"], "Root answer", "thread reply stays out of the DM snippet");
        assert_eq!(status["unreadReplies"], 1, "only the root reply counts for DM unread");
        let main_texts: Vec<String> = core
            .dori_thread()
            .unwrap()
            .messages
            .iter()
            .filter(|m| m.parent_id.is_none())
            .map(|m| m.text.clone())
            .collect();
        assert!(main_texts.contains(&"Root answer".to_string()));
        assert!(!main_texts.contains(&"Thread question".to_string()));
        assert!(!main_texts.contains(&"Thread answer".to_string()));

        // Duplicate reply id, unknown parent and a reply-to-a-reply are all refused cleanly.
        let again = core.dori_thread_send("msg-root", "Thread question", Some("msg-t1")).unwrap();
        assert_eq!(again["duplicate"], true, "duplicate thread send is idempotent");
        assert!(core.dori_thread_send("missing", "x", Some("msg-x")).is_err());
        assert!(core.dori_thread_send("reply-reply-thread-1", "x", Some("msg-x2")).is_err());
        let thread_count = core
            .dori_thread()
            .unwrap()
            .messages
            .iter()
            .filter(|m| m.parent_id.as_deref() == Some("msg-root"))
            .count();
        assert_eq!(thread_count, 2, "the duplicate and refused sends added no message");

        // Restart: ids, parent links, order and times load from threads.json unchanged.
        let reopened = Core::new(make_options());
        let thread = reopened.dori_thread().unwrap();
        let root = thread.messages.iter().find(|m| m.id == "msg-root").expect("root id persists");
        assert_eq!(root.parent_id, None);
        let reply = thread.messages.iter().find(|m| m.text == "Thread answer").unwrap();
        assert_eq!(reply.parent_id.as_deref(), Some("msg-root"));
        assert_eq!(reply.at, reply_at);
        let reopened_groups = reopened.dori_threads_snapshot();
        let reopened_group = reopened_groups
            .as_array()
            .unwrap()
            .iter()
            .find(|group| group["parentId"] == "msg-root")
            .unwrap();
        assert_eq!(reopened_group["replyCount"], 2, "reply relation survives a restart");
        assert_eq!(reopened_group["lastReplyAt"], reply_at);
        assert_eq!(reopened_group["replies"][0]["role"], "user");
        assert_eq!(reopened_group["replies"][1]["role"], "assistant");
        assert_eq!(reopened_group["replies"][1]["at"], reply_at);
        assert!(reopened_group["replies"][0].get("text").is_none());
        let disk: Value =
            serde_json::from_slice(&std::fs::read(state_dir.join("threads.json")).unwrap())
                .unwrap();
        let disk_thread = disk.as_array().unwrap().iter().find(|t| t["id"] == "bot-dori").unwrap();
        let disk_reply = disk_thread["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["text"] == "Thread answer")
            .unwrap();
        assert_eq!(disk_reply["parent_id"], "msg-root");
        assert!(disk_reply["id"].as_str().is_some_and(|id| !id.is_empty()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_thread_read_clears_unread_and_persists_across_restart() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-thread-read-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("dori-thread-read");
            opts.state_dir = state_dir.clone();
            opts.dori_home = base.join("missing-dori-home");
            opts.dori_bridge_target = None;
            opts
        };
        let mut core = Core::new(make_options());
        let root = core.dori_chat_send("Root", Some("msg-root")).unwrap();
        let root_inbound = root["inboundId"].as_str().unwrap().to_string();
        let thread = core.dori_thread_send("msg-root", "Thread ping", Some("msg-t1")).unwrap();
        let thread_inbound = thread["inboundId"].as_str().unwrap().to_string();
        let reply_at = now_ms().max(1) + 5_000;
        let entry = json!({"replyId": "reply-thread-read", "inboundId": thread_inbound, "text": "Thread pong", "at": reply_at});
        let path = core.inbound.reply_outbox_path();
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&entry).unwrap())).unwrap();
        assert_eq!(core.poll_dori_replies(), 1);
        let _ = root_inbound;
        let group = |core: &Core| {
            core.dori_threads_snapshot()
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["parentId"] == "msg-root")
                .cloned()
                .unwrap()
        };
        assert_eq!(group(&core)["unread"], 1, "Dori's thread answer is unseen before opening");
        assert!(core.mark_dori_thread_visited("msg-root", reply_at));
        assert_eq!(group(&core)["unread"], 0, "opening the thread clears its unread");
        assert_eq!(group(&core)["readAt"], reply_at);
        assert!(core.mark_dori_thread_visited("msg-root", 1));
        assert_eq!(group(&core)["readAt"], reply_at, "the thread read marker only moves forward");
        assert!(!core.mark_dori_thread_visited("missing", reply_at));

        let mut reopened = Core::new(make_options());
        assert_eq!(group(&reopened)["unread"], 0, "thread read state survives a restart");
        assert_eq!(group(&reopened)["readAt"], reply_at);
        let later =
            reopened.dori_thread_send("msg-root", "Thread ping two", Some("msg-t2")).unwrap();
        let later_inbound = later["inboundId"].as_str().unwrap().to_string();
        let later_at = reply_at + 100;
        let entry = json!({"replyId": "reply-thread-read-2", "inboundId": later_inbound, "text": "Thread pong two", "at": later_at});
        let path = reopened.inbound.reply_outbox_path();
        let mut body = std::fs::read_to_string(&path).unwrap_or_default();
        body.push_str(&serde_json::to_string(&entry).unwrap());
        body.push('\n');
        std::fs::write(&path, body).unwrap();
        assert_eq!(reopened.poll_dori_replies(), 1);
        assert_eq!(group(&reopened)["unread"], 1, "a reply after the visit counts again");
        assert_eq!(group(&reopened)["lastReplyAt"], later_at);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_thread_reply_failure_keeps_the_thread_honest_and_idempotent() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-thread-offline-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(state_dir.join("host")).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1","duty":"hc:t2"}"#).unwrap();
        let missing_bin = dori_home.join("missing-dori.exe");
        let mut opts = test_options("dori-thread-offline");
        opts.state_dir = state_dir.join("host");
        opts.dori_home = dori_home.clone();
        opts.dori_bin = missing_bin.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        let mut core = Core::new(opts);
        let root = core.dori_chat_send("Root", Some("msg-root")).unwrap();
        assert_eq!(root["status"], "failed");
        let sent =
            core.dori_thread_send("msg-root", "Thread offline ping", Some("msg-t-off")).unwrap();
        assert_eq!(sent["ok"], true);
        assert_eq!(sent["status"], "failed", "the failed push is reported honestly");
        let inbound_id = sent["inboundId"].as_str().unwrap().to_string();
        let row = core.inbound.get(&inbound_id).unwrap();
        assert_eq!(row["parentId"], "msg-root");
        assert_eq!(row["doriPushStatus"], "failed");
        assert!(row["reply"].is_null() && row["replyStatus"].is_null(), "no fake thread reply");
        let thread = core.dori_thread().unwrap();
        let assistant_thread_replies = thread
            .messages
            .iter()
            .filter(|m| m.role == "assistant" && m.parent_id.is_some())
            .count();
        assert_eq!(assistant_thread_replies, 0, "no fake Dori bubble in the thread");
        let group = core
            .dori_threads_snapshot()
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["parentId"] == "msg-root")
            .cloned()
            .unwrap();
        assert_eq!(group["replyCount"], 1, "only the user's thread message exists");
        assert_eq!(group["unread"], 0, "the user is in the thread as they send");
        let again =
            core.dori_thread_send("msg-root", "Thread offline ping", Some("msg-t-off")).unwrap();
        assert_eq!(again["duplicate"], true, "a retried thread send stays idempotent");
        assert_eq!(core.inbound.list().len(), 2, "root + one thread reply inbound row");
        let user_thread_replies = core
            .dori_thread()
            .unwrap()
            .messages
            .iter()
            .filter(|m| m.role == "user" && m.parent_id.as_deref() == Some("msg-root"))
            .count();
        assert_eq!(user_thread_replies, 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_review_card_is_version_bound_once_only_and_read_only_on_the_host() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-review-card-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let mut opts = test_options("review-card");
        opts.state_dir = base.join("state");
        opts.no_seed_thread = true;
        let mut core = Core::new(opts);
        core.active_thread = Some("thr-review".into());
        let projects_before = serde_json::to_string(&core.projects).unwrap();
        let threads_before = serde_json::to_string(&core.threads).unwrap();

        let questions = json!([{
            "id": "design", "header": "Design review", "question": "Pick a design",
            "version": "v2", "multiSelect": true,
            "options": [
                { "label": "A. Auto", "value": "A", "recommended": true,
                  "shots": [{ "id": "a-dark", "group": "Dark", "attachmentId": "att-a" }] },
                { "label": "D. Reference", "value": "D", "reference": true }
            ]
        }]);
        core.on_extension_ui(&json!({
            "id": "dialog-review", "method": "question", "title": "Design review",
            "questions": questions
        }));
        assert_eq!(core.dialogs.len(), 1);
        assert_eq!(core.dialogs[0].version.as_deref(), Some("v2"), "the host keeps the version");

        let answers = json!({ "design": { "version": "v2", "picked": ["A"], "none": false,
            "comment": "Calmer", "notes": { "A": "Keep the spacing" } } });

        // An answer written for an older version is refused and the card stays pending.
        let stale = core.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v1",
            "answers": { "design": { "selected": ["A"] } }, "reviewAnswers": answers
        }));
        assert!(stale.unwrap_err().contains("stale review card"));
        assert_eq!(core.dialogs.len(), 1, "the card is not consumed by a stale answer");
        assert!(core.review_history.is_empty());

        // The answer for the card's current version is accepted and kept read-only.
        core.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v2",
            "answers": { "design": { "selected": ["A"], "text": "Calmer" } },
            "reviewAnswers": answers
        }))
        .unwrap();
        assert!(core.dialogs.is_empty());
        let key = review_history_key("thr-review", "dialog-review");
        let kept = core.review_history.get(&key).expect("kept history");
        assert_eq!(kept["version"], "v2");
        assert_eq!(kept["answers"], answers);
        let submitted_at = kept["submittedAt"].clone();

        // Another submission for the same card is refused and does not rewrite history.
        let again = core.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v2",
            "answers": { "design": { "selected": ["D"] } },
            "reviewAnswers": { "design": { "version": "v2", "picked": ["D"] } }
        }));
        assert!(again.unwrap_err().contains("already submitted"));
        assert_eq!(core.review_history[&key]["answers"], answers);
        assert_eq!(core.review_history[&key]["submittedAt"], submitted_at);

        // Answering a design review does not touch Git state or ask for any approval.
        assert_eq!(serde_json::to_string(&core.projects).unwrap(), projects_before);
        assert_eq!(serde_json::to_string(&core.threads).unwrap(), threads_before);
        assert!(core.pending_feedback.is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_submitted_review_survives_a_host_restart_and_reopen() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-review-persist-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("review-persist");
            opts.state_dir = state_dir.clone();
            opts.no_seed_thread = true;
            opts
        };
        let mut core = Core::new(make_options());
        core.seed_thread();
        let thread_id = core.threads[0].id.clone();
        core.active_thread = Some(thread_id.clone());

        let questions = json!([{
            "id": "design", "header": "Design review", "question": "Pick a design",
            "version": "v2", "multiSelect": true,
            "options": [
                { "label": "A. Auto", "value": "A", "recommended": true },
                { "label": "D. Reference", "value": "D", "reference": true }
            ]
        }]);
        core.on_extension_ui(&json!({
            "id": "dialog-review", "method": "question", "title": "Design review",
            "questions": questions
        }));
        let review_answers = json!({ "design": {
            "version": "v2", "picked": ["A"], "none": false,
            "comment": "Calmer", "notes": { "A": "Keep the spacing" }
        } });
        core.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v2",
            "answers": { "design": { "selected": ["A"], "text": "Calmer" } },
            "reviewAnswers": review_answers
        }))
        .unwrap();
        assert!(state_dir.join("review-history.json").is_file(), "history is written to disk");

        // A full host restart reads the accepted review back from disk.
        let reopened = Core::new(make_options());
        let key = review_history_key(&thread_id, "dialog-review");
        let kept =
            reopened.review_history.get(&key).expect("the accepted review survives a restart");
        assert_eq!(kept["version"], "v2");
        assert_eq!(kept["answers"], review_answers);
        assert_eq!(kept["threadId"], thread_id.as_str());
        assert_eq!(kept["questions"][0]["id"], "design");
        assert_eq!(kept["questions"][0]["multiSelect"], true);
        assert_eq!(kept["questions"][0]["allowCustomAnswer"], true);
        assert_eq!(kept["questions"][0]["options"][0]["description"], "");

        let index = reopened.thread_index(&thread_id).expect("the thread persisted");
        let detail = reopened.thread_detail(index);
        assert_eq!(detail["reviewHistory"]["dialog-review"]["version"], "v2");
        assert_eq!(
            detail["reviewHistory"]["dialog-review"]["answers"], review_answers,
            "reopening the thread returns the review to the shim for read-only history"
        );

        // Resubmission is refused from the persisted history, even after the restart.
        let mut reopened = reopened;
        let again = reopened.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v2",
            "reviewAnswers": { "design": { "version": "v2", "picked": ["A"] } }
        }));
        assert!(again.unwrap_err().contains("already submitted"));
        assert_eq!(reopened.review_history[&key]["answers"], review_answers);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_cancelled_review_decision_records_no_history() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-review-cancel-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut opts = test_options("review-cancel");
        opts.state_dir = state_dir.clone();
        opts.no_seed_thread = true;
        let mut core = Core::new(opts);
        core.seed_thread();
        let thread_id = core.threads[0].id.clone();
        core.active_thread = Some(thread_id.clone());
        core.on_extension_ui(&json!({
            "id": "dialog-cancel", "method": "question", "title": "Design review",
            "questions": [{
                "id": "design", "header": "Design", "question": "Pick",
                "version": "v2", "multiSelect": true,
                "options": [{ "label": "A", "value": "A" }]
            }]
        }));
        // A cancellation carries no answer version; it must close without being called stale.
        core.decide(&json!({
            "dialogId": "dialog-cancel", "cancelled": true
        }))
        .unwrap();
        assert!(core.dialogs.is_empty(), "a cancelled card is closed");
        assert!(core.review_history.is_empty(), "a cancelled card is not an answer");
        assert!(
            !state_dir.join("review-history.json").exists(),
            "nothing is persisted for a cancelled card"
        );
        let history = &core.thread_detail(0)["reviewHistory"];
        assert_eq!(history, &json!({}), "the timeline has no answered card to show");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_reissued_review_card_uses_the_new_version_and_persists_normalized_questions() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-review-reissue-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("review-reissue");
            opts.state_dir = state_dir.clone();
            opts.no_seed_thread = true;
            opts
        };
        let mut core = Core::new(make_options());
        core.seed_thread();
        let thread_id = core.threads[0].id.clone();
        core.active_thread = Some(thread_id.clone());
        // Raw OmO-shaped questions: snake_case flags, a string option, and attachment_id shot.
        let raw = |version: &str| {
            json!([{
                "id": "design", "header": "Design review", "question": "Pick a design",
                "version": version, "multi_select": true, "allow_custom_answer": true,
                "options": [
                    { "label": "A. Auto", "value": "A", "recommended": true,
                      "shots": [{ "id": "a-shot", "group": "Desktop", "label": "A desktop",
                                  "attachment_id": "att-raw-a" }] },
                    " B. One picker ",
                    { "label": "D. Reference", "value": "D", "reference": true }
                ]
            }])
        };
        core.on_extension_ui(&json!({
            "id": "dialog-review", "method": "question", "title": "Design review",
            "questions": raw("v2")
        }));
        // The same dialog id is reissued at v3: the pending dialog is replaced, not duplicated.
        core.on_extension_ui(&json!({
            "id": "dialog-review", "method": "question", "title": "Design review",
            "questions": raw("v3")
        }));
        assert_eq!(core.dialogs.len(), 1, "one pending dialog for the reissued card");
        assert_eq!(core.dialogs[0].version.as_deref(), Some("v3"));

        let v2 = core.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v2",
            "reviewAnswers": { "design": { "version": "v2", "picked": ["A"] } }
        }));
        let stale = v2.unwrap_err();
        assert!(stale.contains("version v3"), ">= {stale}");
        assert_eq!(core.dialogs.len(), 1, "a stale v2 answer does not consume the v3 card");
        assert!(core.review_history.is_empty());

        let answers = json!({ "design": {
            "version": "v3", "picked": ["B. One picker"], "none": false,
            "comment": "Calmer", "notes": { "B. One picker": "Keep one button" }
        } });
        core.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v3",
            "answers": { "design": { "selected": ["B. One picker"], "text": "Calmer" } },
            "reviewAnswers": answers
        }))
        .unwrap();
        assert!(core.dialogs.is_empty(), "the v3 card is consumed once");
        let again = core.decide(&json!({
            "dialogId": "dialog-review", "cardVersion": "v3",
            "reviewAnswers": answers
        }));
        assert!(again.unwrap_err().contains("already submitted"));

        // Restart: the persisted history carries normalized camelCase questions.
        let reopened = Core::new(make_options());
        let key = review_history_key(&thread_id, "dialog-review");
        let kept = reopened.review_history.get(&key).expect("kept history");
        assert_eq!(kept["version"], "v3");
        assert_eq!(kept["answers"], answers);
        let question = &kept["questions"][0];
        assert_eq!(question["multiSelect"], true);
        assert_eq!(question["allowCustomAnswer"], true);
        assert_eq!(question["options"][1]["label"], " B. One picker ");
        assert_eq!(question["options"][1]["value"], "B. One picker");
        assert_eq!(question["options"][0]["shots"][0]["attachmentId"], "att-raw-a");
        assert!(question["options"][0]["shots"][0].get("attachment_id").is_none());
        let index = reopened.thread_index(&thread_id).expect("thread persisted");
        assert_eq!(
            reopened.thread_detail(index)["reviewHistory"]["dialog-review"]["version"],
            "v3"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn two_threads_can_share_a_dialog_id_without_crossing_history() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-review-shared-id-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("review-shared-id");
            opts.state_dir = state_dir.clone();
            opts.no_seed_thread = true;
            opts
        };
        let question = json!({
            "id": "design", "header": "Design", "question": "Pick",
            "version": "v2", "multiSelect": true,
            "options": [{ "label": "A", "value": "A" }]
        });
        let mut core = Core::new(make_options());
        for thread_id in ["thr-a", "thr-b"] {
            let thread: Thread = serde_json::from_value(json!({
                "id": thread_id, "title": thread_id, "updated_at": 1, "messages": [],
                "running": false, "project_id": "helmr-project"
            }))
            .unwrap();
            core.threads.push(thread);
        }
        core.persist();
        for thread_id in ["thr-a", "thr-b"] {
            core.active_thread = Some(thread_id.to_string());
            core.on_extension_ui(&json!({
                "id": "dialog-shared", "method": "question", "title": "Design review",
                "questions": [question.clone()]
            }));
        }
        assert_eq!(core.dialogs.len(), 2, "both threads may carry the same dialog id");
        let answer = |from: &str| {
            json!({ "design": {
                "version": "v2", "picked": ["A"], "none": false,
                "comment": from, "notes": {}
            } })
        };
        core.decide(&json!({
            "dialogId": "dialog-shared", "threadId": "thr-a", "cardVersion": "v2",
            "answers": { "design": { "selected": ["A"], "text": "from a" } },
            "reviewAnswers": answer("from a")
        }))
        .unwrap();
        assert_eq!(core.dialogs.len(), 1, "only thread A's pending dialog is consumed");
        assert_eq!(core.review_history.len(), 1);
        core.decide(&json!({
            "dialogId": "dialog-shared", "threadId": "thr-b", "cardVersion": "v2",
            "answers": { "design": { "selected": ["A"], "text": "from b" } },
            "reviewAnswers": answer("from b")
        }))
        .unwrap();
        assert!(core.dialogs.is_empty());
        assert_eq!(core.review_history.len(), 2);
        let index_a = core.thread_index("thr-a").unwrap();
        let index_b = core.thread_index("thr-b").unwrap();
        assert_eq!(
            core.thread_detail(index_a)["reviewHistory"]["dialog-shared"]["answers"]["design"]["comment"],
            "from a"
        );
        assert_eq!(
            core.thread_detail(index_b)["reviewHistory"]["dialog-shared"]["answers"]["design"]["comment"],
            "from b"
        );
        assert!(core.review_history.contains_key(&review_history_key("thr-a", "dialog-shared")));
        assert!(core.review_history.contains_key(&review_history_key("thr-b", "dialog-shared")));
        let duplicate = core.decide(&json!({
            "dialogId": "dialog-shared", "threadId": "thr-a", "cardVersion": "v2",
            "reviewAnswers": answer("again")
        }));
        assert!(duplicate.unwrap_err().contains("already submitted"));
        // A thread with no history and no pending dialog must not inherit another thread's
        // already-submitted answer for the same dialog id.
        let unrelated = core.decide(&json!({
            "dialogId": "dialog-shared", "threadId": "thr-other", "cardVersion": "v2",
            "reviewAnswers": answer("other")
        }));
        let error = unrelated.unwrap_err();
        assert!(error.contains("no pending dialog"), "{error}");

        let reopened = Core::new(make_options());
        assert_eq!(reopened.review_history.len(), 2);
        let index_a = reopened.thread_index("thr-a").unwrap();
        let index_b = reopened.thread_index("thr-b").unwrap();
        assert_eq!(
            reopened.thread_detail(index_a)["reviewHistory"]["dialog-shared"]["answers"]["design"]
                ["comment"],
            "from a"
        );
        assert_eq!(
            reopened.thread_detail(index_b)["reviewHistory"]["dialog-shared"]["answers"]["design"]
                ["comment"],
            "from b"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn load_review_history_skips_malformed_and_drops_entries_without_thread_id() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-review-load-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let file = json!({
            "legacy-dialog": {
                "version": "v2", "answers": { "design": { "version": "v2", "picked": ["A"] } },
                "submittedAt": 123, "questions": [], "threadId": "thr-legacy"
            },
            "no-thread": {
                "version": "v2", "answers": {}, "submittedAt": 124, "questions": []
            },
            "non-object-number": 1,
            "non-object-array": [],
            "scoped": {
                "dialogId": "dialog-new", "threadId": "thr-new", "version": "v3",
                "answers": {}, "submittedAt": 125, "questions": []
            }
        });
        std::fs::write(
            state_dir.join("review-history.json"),
            serde_json::to_vec_pretty(&file).unwrap(),
        )
        .unwrap();
        let mut opts = test_options("review-load");
        opts.state_dir = state_dir;
        opts.no_seed_thread = true;
        let core = Core::new(opts);
        assert_eq!(core.review_history.len(), 2, "malformed and threadless entries are skipped");
        let legacy = core
            .review_history
            .get(&review_history_key("thr-legacy", "legacy-dialog"))
            .expect("legacy dialog-keyed entry migrated under its thread");
        assert_eq!(legacy["dialogId"], "legacy-dialog");
        assert_eq!(legacy["threadId"], "thr-legacy");
        assert!(
            core.review_history.contains_key(&review_history_key("thr-new", "dialog-new")),
            "a scoped entry loads under its thread and dialog"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn deleting_threads_forgets_review_history_and_reuse_starts_empty() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-review-delete-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let dir_a = base.join("workspace-a");
        let dir_b = base.join("workspace-b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let state_dir = base.join("state");
        let mut opts = test_options("review-delete");
        opts.state_dir = state_dir.clone();
        opts.cwd = dir_a.clone();
        opts.no_seed_thread = true;
        let shared = Arc::new(Shared::new(opts));
        let add_review = |core: &mut Core, thread_id: &str, dialog_id: &str| {
            let thread: Thread = serde_json::from_value(json!({
                "id": thread_id, "title": "Owned", "updated_at": 1, "messages": [],
                "running": false, "project_id": "helmr-project"
            }))
            .unwrap();
            core.threads.push(thread);
            core.active_thread = Some(thread_id.to_string());
            core.on_extension_ui(&json!({
                "id": dialog_id, "method": "question", "title": "Design review",
                "questions": [{
                    "id": "design", "header": "Design", "question": "Pick",
                    "version": "v2", "multiSelect": true,
                    "options": [{ "label": "A", "value": "A" }]
                }]
            }));
            core.decide(&json!({
                "dialogId": dialog_id, "cardVersion": "v2",
                "answers": { "design": { "selected": ["A"] } },
                "reviewAnswers": { "design": { "version": "v2", "picked": ["A"], "none": false } }
            }))
            .unwrap();
        };

        {
            let mut core = shared.lock();
            add_review(&mut core, "thr-reuse", "dialog-reuse");
        }
        assert!(
            shared
                .lock()
                .review_history
                .contains_key(&review_history_key("thr-reuse", "dialog-reuse"))
        );
        let deleted = dispatch_as(
            &shared,
            &json!({"id": 1, "type": "delete_thread", "threadId": "thr-reuse"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(deleted["type"], "thread_deleted");
        assert!(shared.lock().review_history.is_empty(), "delete_thread forgets the review");
        let on_disk: HashMap<String, Value> =
            serde_json::from_slice(&std::fs::read(state_dir.join("review-history.json")).unwrap())
                .unwrap();
        assert!(on_disk.is_empty(), "the deletion is persisted to disk");

        // A recreated thread with the same client-supplied id gets no old comments back.
        let created = dispatch_as(
            &shared,
            &json!({"id": 2, "type": "create_thread", "threadId": "thr-reuse", "title": "Again"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["type"], "thread");
        assert_eq!(created["thread"]["reviewHistory"], json!({}));

        // Project deletion has the same cleanup.
        {
            let mut core = shared.lock();
            projects::create_project(
                &mut core.projects,
                None,
                Some("Workspace B"),
                &dir_b.to_string_lossy(),
            )
            .unwrap();
            add_review(&mut core, "thr-proj", "dialog-proj");
        }
        assert!(
            shared
                .lock()
                .review_history
                .contains_key(&review_history_key("thr-proj", "dialog-proj"))
        );
        let reply = |_core: &Core,
                     ok: bool,
                     project_id: Option<String>,
                     message: Option<String>| {
            json!({ "ok": ok, "projectId": project_id, "message": message })
        };
        {
            let mut core = shared.lock();
            let removed = delete_project_now(
                &mut core,
                "helmr-project",
                &["thr-proj".to_string()],
                &git_permissions::Principal::Human,
                &reply,
            );
            assert_eq!(removed["ok"], true);
            assert!(
                core.review_history.is_empty(),
                "project deletion forgets its threads' reviews"
            );
        }
        let on_disk: HashMap<String, Value> =
            serde_json::from_slice(&std::fs::read(state_dir.join("review-history.json")).unwrap())
                .unwrap();
        assert!(on_disk.is_empty(), "the project deletion is persisted to disk");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn forge_read_gate_caps_concurrency_and_releases_permits() {
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..(FORGE_READ_CONCURRENCY * 2) {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            handles.push(std::thread::spawn(move || {
                let _permit = forge_read_permit();
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(
            peak.load(Ordering::SeqCst) <= FORGE_READ_CONCURRENCY,
            "peak {} exceeded cap {}",
            peak.load(Ordering::SeqCst),
            FORGE_READ_CONCURRENCY
        );
        assert_eq!(
            *FORGE_READ_GATE.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            0,
            "all permits released"
        );
        let _permit = forge_read_permit();
    }

    #[test]
    fn connection_output_closes_without_waiting_for_forge_worker() {
        let (tx, rx) = ClientSender::channel();
        let out: ClientOut = Arc::new(Mutex::new(Some(tx)));
        let worker_out = Arc::clone(&out);
        let (release, wait) = mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            wait.recv().unwrap();
            send_client(&worker_out, "late".to_string());
        });
        out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        let writer = std::thread::spawn(move || rx.recv_batch());
        let result = writer.join().unwrap();
        assert!(result.is_none(), "channel closes while an in-flight worker still runs");
        release.send(()).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn forge_gate_waits_no_longer_than_the_operation_deadline() {
        let gate = Arc::new(ForgeGate::new());
        let mut slow = Vec::new();
        for _ in 0..FORGE_READ_CONCURRENCY {
            let gate = Arc::clone(&gate);
            slow.push(std::thread::spawn(move || {
                let _permit = gate.acquire();
                std::thread::sleep(Duration::from_millis(120));
            }));
        }
        for _ in 0..200 {
            if *gate.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                == FORGE_READ_CONCURRENCY
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let started = Instant::now();
        let deadline = started + Duration::from_millis(30);
        assert!(
            gate.acquire_until(deadline).is_none(),
            "a fifth read must time out instead of queueing past its deadline"
        );
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(20), "waited {waited:?}");
        assert!(waited < Duration::from_millis(300), "bounded wait {waited:?}");
        for thread in slow {
            thread.join().unwrap();
        }
        assert!(
            gate.acquire_until(Instant::now() + Duration::from_millis(50)).is_some(),
            "permits are released after the slow reads finish"
        );
    }

    #[test]
    fn forge_pool_bounds_workers_and_rejects_when_the_queue_is_full() {
        let pool = ForgePool::start(2, 1);
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let blocking_job = |active: Arc<std::sync::atomic::AtomicUsize>,
                            started: Arc<std::sync::atomic::AtomicUsize>,
                            release: Arc<(Mutex<bool>, Condvar)>|
         -> ForgeJob {
            Box::new(move || {
                active.fetch_add(1, Ordering::SeqCst);
                started.fetch_add(1, Ordering::SeqCst);
                let (lock, cv) = &*release;
                let mut done = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*done {
                    done = cv.wait(done).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                active.fetch_sub(1, Ordering::SeqCst);
            })
        };
        assert!(
            pool.try_submit(blocking_job(
                Arc::clone(&active),
                Arc::clone(&started),
                Arc::clone(&release)
            ))
            .is_ok()
        );
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            pool.try_submit(blocking_job(
                Arc::clone(&active),
                Arc::clone(&started),
                Arc::clone(&release)
            ))
            .is_ok()
        );
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(active.load(Ordering::SeqCst), 2, "both fixed workers are busy");
        assert!(
            pool.try_submit(blocking_job(
                Arc::clone(&active),
                Arc::clone(&started),
                Arc::clone(&release)
            ))
            .is_ok(),
            "one pending job fits in the bounded queue"
        );
        assert!(
            pool.try_submit(Box::new(|| {})).is_err(),
            "a burst beyond workers + queue is rejected instead of spawning more threads"
        );
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            cv.notify_all();
        }
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(started.load(Ordering::SeqCst), 3, "the queued job runs after a worker frees");
    }

    #[test]
    fn forge_list_stats_dispatch_reaches_host_handler() {
        let opts = test_options("forge-list-stats-dispatch");
        let shared = Arc::new(Shared::new(opts));
        let response = dispatch_as(
            &shared,
            &json!({"id": 7, "type": "github_pr_list_stats", "refs": []}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(response["id"], 7);
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["type"], "forge_result", "{response}");
        assert_eq!(response["provider"], "gitlab", "{response}");
        assert_eq!(response["stats"], json!([]), "{response}");
        assert!(
            !response["message"].as_str().unwrap_or("").contains("unknown request type"),
            "{response}"
        );
    }

    #[test]
    fn host_credentials_are_removed_from_process_env_before_children_spawn() {
        unsafe {
            std::env::set_var("HELMR_HOST_HUMAN_TOKEN", "human-env-secret");
            std::env::set_var("HELMR_HOST_TOKEN", "host-env-secret");
            std::env::set_var("HELMR_HOST_BOT_TOKENS", "dori-bot=bot-env-secret");
            std::env::set_var("HELMR_T3_TOKEN", "shim-env-secret");
            std::env::set_var("T3_TOKEN", "t3-env-secret");
            std::env::set_var("T3_URL", "http://127.0.0.1:9");
        }
        scrub_host_token_env();
        assert!(std::env::var_os("HELMR_HOST_HUMAN_TOKEN").is_none());
        assert!(std::env::var_os("HELMR_HOST_TOKEN").is_none());
        assert!(std::env::var_os("HELMR_HOST_BOT_TOKENS").is_none());
        assert!(std::env::var_os("HELMR_T3_TOKEN").is_none());
        assert!(std::env::var_os("T3_TOKEN").is_none());
        assert!(std::env::var_os("T3_URL").is_none());
        let output = if cfg!(windows) {
            Command::new("cmd").args(["/C", "set"]).output()
        } else {
            Command::new("sh").args(["-c", "env"]).output()
        }
        .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!text.contains("HELMR_HOST_HUMAN_TOKEN"), "child inherited human token");
        assert!(!text.contains("HELMR_HOST_TOKEN"), "child inherited host token");
        assert!(!text.contains("HELMR_HOST_BOT_TOKENS"), "child inherited bot token");
        assert!(!text.contains("HELMR_T3_TOKEN"), "child inherited shim adapter token");
        assert!(!text.contains("T3_TOKEN"), "child inherited T3 token");
        assert!(!text.contains("T3_URL"), "child inherited T3 url");
        assert!(!text.contains("human-env-secret"));
        assert!(!text.contains("host-env-secret"));
        assert!(!text.contains("bot-env-secret"));
        assert!(!text.contains("shim-env-secret"));
        assert!(!text.contains("t3-env-secret"));
    }

    #[test]
    fn help_args_are_recognized_before_env_validation() {
        assert!(args_request_help(&["--help".into()]));
        assert!(args_request_help(&["-h".into()]));
        assert!(!args_request_help(&["--fixture".into()]));
    }

    #[test]
    fn bot_token_parsing_rejects_empty_human_and_anonymous_actors() {
        for bad in ["", "=", "dori-bot=", "=token", "local-owner=token", "anonymous=token"] {
            assert!(parse_bot_token(bad).is_err(), "{bad:?} must be rejected");
        }
        assert_eq!(
            parse_bot_token("dori-bot=secret").unwrap(),
            ("dori-bot".to_string(), "secret".to_string())
        );
        assert_eq!(
            parse_bot_tokens("dori-bot=a, helper=b").unwrap(),
            vec![
                ("dori-bot".to_string(), "a".to_string()),
                ("helper".to_string(), "b".to_string())
            ]
        );
        assert!(parse_bot_tokens("").unwrap().is_empty());
        assert!(parse_bot_tokens("dori-bot=a,local-owner=b").is_err());
        assert!(parse_bot_tokens("dori-bot=a,anonymous=b").is_err());
    }

    fn build_fake_dori_from_source(path: &std::path::Path, source: &str) {
        std::fs::write(path.with_extension("rs"), source).unwrap();
        let rustc = option_env!("RUSTC").unwrap_or("rustc");
        let output = std::process::Command::new(rustc)
            .arg(path.with_extension("rs"))
            .arg("-o")
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "compile fake dori: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn dori_send_does_not_stall_rpc_or_hold_core_lock() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-latency-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let marker = base.join("marker.txt");
        let script = dori_fake_exe_path(&dori_home);
        let source = format!(
            r#"use std::io::Write;
fn main() {{
  let marker = {:?};
  for i in 0..200u64 {{
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&marker) {{
      let _ = writeln!(f, "{{}}", i);
    }}
    std::thread::sleep(std::time::Duration::from_millis(10));
  }}
  println!("DELIVERED");
}}
"#,
            marker.to_string_lossy()
        );
        build_fake_dori_from_source(&script, &source);
        let mut opts = test_options("dori-latency");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        let shared = Arc::new(Shared::new(opts));

        let send_shared = Arc::clone(&shared);
        let send_started = Instant::now();
        let send_thread = std::thread::spawn(move || {
            let reply = dispatch(
                &send_shared,
                &json!({"type":"dori_chat_send","text":"Slow hello","messageId":"msg-slow"}),
            )
            .expect("dori send reply");
            (reply, send_started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(30));
        let mut ping_latencies = Vec::new();
        let mut list_latencies = Vec::new();
        while ping_latencies.len() < 100 || list_latencies.len() < 12 {
            let started = Instant::now();
            let pong = dispatch(&shared, &json!({"type":"ping"})).unwrap();
            assert_eq!(pong["type"], "pong");
            ping_latencies.push(started.elapsed());
            if ping_latencies.len() % 8 == 0 && list_latencies.len() < 12 {
                let started = Instant::now();
                let listed = dispatch(&shared, &json!({"type":"list_threads"})).unwrap();
                assert_eq!(listed["type"], "threads");
                list_latencies.push(started.elapsed());
            }
        }
        ping_latencies.sort();
        list_latencies.sort();
        let p99_of = |values: &[Duration]| {
            values[(values.len() * 99 / 100).min(values.len().saturating_sub(1))]
        };
        let ping_p99 = p99_of(&ping_latencies);
        let list_p99 = p99_of(&list_latencies);
        let (reply, send_elapsed) = send_thread.join().unwrap();
        println!(
            "bench dori send lock latency: ping_samples={} ping_p50={:?} ping_p99={:?} list_samples={} list_p50={:?} list_p99={:?} send_reply={:?}",
            ping_latencies.len(),
            ping_latencies[ping_latencies.len() / 2],
            ping_p99,
            list_latencies.len(),
            list_latencies[list_latencies.len() / 2],
            list_p99,
            send_elapsed
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(
            send_elapsed < Duration::from_millis(500),
            "dori send reply waited on the sleeping subprocess: {send_elapsed:?}"
        );
        assert!(
            ping_p99 < Duration::from_millis(100),
            "ping p99 stalled behind sleeping dori: ping_p99={ping_p99:?} reply={reply}"
        );
        assert!(
            list_p99 < Duration::from_millis(1000),
            "list_threads p99 stalled toward the dori timeout: list_p99={list_p99:?} reply={reply}"
        );
        // The worker keeps the real send alive and records the delivered status after re-locking.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let row = shared.lock().inbound.list().into_iter().next().unwrap_or(Value::Null);
            if row.get("doriPushStatus").and_then(Value::as_str) == Some("delivered") {
                break;
            }
            assert!(Instant::now() < deadline, "delivered push was not recorded: {row}");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reply_outbox_seeded_5k_compacts_and_idles_bounded() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-outbox-5k-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("outbox-5k");
            opts.state_dir = state_dir.clone();
            opts.dori_home = base.join("missing-dori-home");
            opts.dori_bridge_target = None;
            opts
        };
        let mut core = Core::new(make_options());
        let first = core.dori_chat_send("One", Some("msg-5k-1")).unwrap();
        let first_id = first["inboundId"].as_str().unwrap().to_string();
        let second = core.dori_chat_send("Two", Some("msg-5k-2")).unwrap();
        let second_id = second["inboundId"].as_str().unwrap().to_string();
        let third = core.dori_chat_send("Three", Some("msg-5k-3")).unwrap();
        let third_id = third["inboundId"].as_str().unwrap().to_string();
        let at = now_ms().max(1);
        let mut body = String::new();
        body.push_str(
            &serde_json::to_string(
                &json!({"replyId":"r-1","inboundId":first_id,"text":"Answer one","at":at}),
            )
            .unwrap(),
        );
        body.push('\n');
        body.push_str(
            &serde_json::to_string(
                &json!({"replyId":"r-2","inboundId":second_id,"text":"Answer two","at":at}),
            )
            .unwrap(),
        );
        body.push('\n');
        for index in 0..4998u64 {
            let entry = json!({
                "replyId": format!("stale-{index}"),
                "inboundId": first_id,
                "text": format!("stale line {index}"),
                "at": at,
            });
            body.push_str(&serde_json::to_string(&entry).unwrap());
            body.push('\n');
        }
        let path = core.inbound.reply_outbox_path();
        std::fs::write(&path, body).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > 400_000);
        let writes_before = core.inbound.save_writes();
        assert_eq!(core.poll_dori_replies(), 2, "only the two unanswered replies apply");
        assert!(
            core.inbound.save_writes() - writes_before <= 1,
            "a 5k-line batch is coalesced into at most one inbound store save"
        );
        let compacted = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        assert_eq!(compacted, 0, "applied 5k-line outbox is compacted, not kept stale");
        assert_eq!(core.poll_dori_replies(), 0, "idle poll finds nothing new");
        let reads_before_idle = core.inbound.outbox_reads();
        let idle_started = Instant::now();
        for _ in 0..100 {
            assert_eq!(core.poll_dori_replies(), 0);
        }
        let idle = idle_started.elapsed();
        println!("bench reply outbox idle: 100 polls in {idle:?}");
        assert_eq!(
            core.inbound.outbox_reads(),
            reads_before_idle,
            "idle polls do not read the outbox file"
        );
        assert!(idle < Duration::from_millis(500), "idle polling is not bounded: {idle:?}");
        let next = json!({"replyId":"r-3","inboundId":third_id,"text":"Answer three","at":at});
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&next).unwrap())).unwrap();
        assert_eq!(core.poll_dori_replies(), 1, "a new tail line is applied incrementally");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_send_hard_timeout_kills_sleeping_child() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-timeout-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let marker = base.join("ticks.txt");
        let script = dori_fake_exe_path(&dori_home);
        let source = format!(
            r#"use std::io::Write;
fn main() {{
  let marker = {:?};
  for i in 0..80u64 {{
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&marker) {{
      let _ = writeln!(f, "{{}}", i);
    }}
    std::thread::sleep(std::time::Duration::from_millis(20));
  }}
  println!("DELIVERED");
}}
"#,
            marker.to_string_lossy()
        );
        build_fake_dori_from_source(&script, &source);
        let mut opts = test_options("dori-timeout");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        opts.dori_send_timeout = Duration::from_millis(250);
        let shared = Arc::new(Shared::new(opts));
        let started = Instant::now();
        let reply = dispatch(
            &shared,
            &json!({"type":"dori_chat_send","text":"Hang","messageId":"msg-hang"}),
        )
        .unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        let deadline = Instant::now() + Duration::from_secs(3);
        let row = loop {
            let row = shared.lock().inbound.list().into_iter().next().unwrap_or(Value::Null);
            if row.get("doriPushStatus").and_then(Value::as_str) == Some("failed") {
                break row;
            }
            assert!(Instant::now() < deadline, "timeout failure was not recorded: {row}");
            std::thread::sleep(Duration::from_millis(20));
        };
        let elapsed = started.elapsed();
        assert!(
            row.get("doriPushError")
                .and_then(Value::as_str)
                .is_some_and(|error| error.contains("timed out")),
            "timeout reason is recorded: {row}"
        );
        assert!(row["doriPushNextAt"].is_u64(), "failed timeout schedules retry visibility: {row}");
        assert!(elapsed < Duration::from_secs(2), "hard timeout bounded the send: {elapsed:?}");
        let ticks_after_kill = std::fs::read_to_string(&marker).unwrap_or_default().lines().count();
        std::thread::sleep(Duration::from_millis(200));
        let ticks_later = std::fs::read_to_string(&marker).unwrap_or_default().lines().count();
        assert_eq!(ticks_later, ticks_after_kill, "the killed dori child stopped running");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn client_queue_coalesces_text_and_preserves_terminal_sequences() {
        let (tx, rx) = ClientSender::channel();
        for index in 0..5000usize {
            assert!(tx.push(Outbound::from_broadcast(&json!({
                "type": "event",
                "threadId": "t1",
                "event": { "type": "text_delta", "delta": format!("{index},") },
            }))));
        }
        let (items, bytes) = tx.pending();
        assert!(items <= CLIENT_QUEUE_MAX_ITEMS, "bounded queue items: {items}");
        assert!(bytes <= CLIENT_QUEUE_MAX_BYTES, "bounded queue bytes: {bytes}");
        let line = rx.recv_timeout(Duration::from_secs(1)).expect("coalesced text delta");
        let event: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["type"], "event");
        assert_eq!(event["threadId"], "t1");
        assert_eq!(event["event"]["type"], "text_delta");
        let expected: String = (0..5000usize).map(|index| format!("{index},")).collect();
        assert_eq!(event["event"]["delta"], expected, "every delta byte survives coalescing");

        for seq in 1..=200u64 {
            assert!(tx.push(Outbound::from_broadcast(&json!({
                "type": "terminal_event",
                "threadId": "t1",
                "terminalId": "term1",
                "event": { "type": "output", "data": format!("chunk{seq};"), "sequence": seq },
            }))));
        }
        for seq in 1..=200u64 {
            let line = rx.recv_timeout(Duration::from_secs(1)).expect("terminal output event");
            let event: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["type"], "terminal_event");
            assert_eq!(event["threadId"], "t1");
            assert_eq!(event["terminalId"], "term1");
            assert_eq!(event["event"]["type"], "output");
            assert_eq!(event["event"]["sequence"], seq, "terminal sequence stays one per frame");
            assert_eq!(event["event"]["data"], format!("chunk{seq};"));
        }
        assert!(rx.try_recv().is_err(), "terminal chunks were not coalesced");

        let (bounded_tx, _bounded_rx) = ClientSender::channel();
        let chunk = "y".repeat(1024 * 1024);
        let mut accepted = 0usize;
        for _ in 0..4 {
            if bounded_tx.push(Outbound::from_broadcast(&json!({
                "type": "event",
                "threadId": "t2",
                "event": { "type": "text_delta", "delta": chunk },
            }))) {
                accepted += 1;
            } else {
                break;
            }
        }
        let (_, queued_bytes) = bounded_tx.pending();
        assert_eq!(accepted, 1, "oversized coalescing stops at the byte bound");
        assert!(
            queued_bytes <= CLIENT_QUEUE_MAX_BYTES,
            "coalescing stays within the byte bound: {queued_bytes}"
        );
    }

    #[test]
    fn client_queue_bounds_plain_events_and_drops_overflow_without_closing() {
        let (tx, rx) = ClientSender::channel();
        let mut accepted = 0usize;
        for index in 0..(CLIENT_QUEUE_MAX_ITEMS + 10) {
            if tx.send_line(json!({"type": "threads_changed", "index": index}).to_string()) {
                accepted += 1;
            } else {
                break;
            }
        }
        assert_eq!(accepted, CLIENT_QUEUE_MAX_ITEMS, "queue item bound drops overflow");
        let (items, bytes) = tx.pending();
        assert!(items <= CLIENT_QUEUE_MAX_ITEMS, "queue items bounded: {items}");
        assert!(bytes <= CLIENT_QUEUE_MAX_BYTES, "queue bytes bounded: {bytes}");
        let mut received = 0usize;
        while rx.recv_timeout(Duration::from_millis(200)).is_some() {
            received += 1;
        }
        assert_eq!(received, accepted, "admitted events are drained");
        assert!(!tx.is_closed(), "overflow drops broadcasts without closing the connection");
        assert!(tx.send_line("{\"type\":\"late\"}".to_string()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), "{\"type\":\"late\"}");
    }

    #[test]
    fn terminal_overflow_emits_resync_signal_without_dropping_silently() {
        let (tx, rx) = ClientSender::channel();
        let mut accepted = 0usize;
        for seq in 1..=(CLIENT_QUEUE_MAX_ITEMS as u64 + 10) {
            let pushed = tx.push(Outbound::from_broadcast(&json!({
                "type": "terminal_event",
                "threadId": "t1",
                "terminalId": "term1",
                "event": { "type": "output", "data": format!("chunk{seq};"), "sequence": seq },
            })));
            if pushed {
                accepted += 1;
            } else {
                break;
            }
        }
        assert_eq!(accepted, CLIENT_QUEUE_MAX_ITEMS);
        assert!(!tx.is_closed(), "terminal overflow keeps connection open for resync");
        let mut resync = None;
        let mut outputs = 0usize;
        while let Some(line) = rx.recv_timeout(Duration::from_secs(1)) {
            let event: Value = serde_json::from_str(&line).unwrap();
            if event["type"] == "terminal_event" && event["event"]["type"] == "resync" {
                resync = Some(event);
                break;
            }
            assert_eq!(event["event"]["type"], "output");
            outputs += 1;
        }
        let resync = resync.expect("overflow must emit a terminal resync signal");
        assert_eq!(resync["threadId"], "t1");
        assert_eq!(resync["terminalId"], "term1");
        assert!(outputs >= CLIENT_QUEUE_MAX_ITEMS - 1, "resync fits within bounded queue");
        assert!(tx.push(Outbound::from_broadcast(&json!({
            "type": "terminal_event",
            "threadId": "t1",
            "terminalId": "term1",
            "event": { "type": "output", "data": "after;", "sequence": 9999 },
        }))));
        let after: Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(1)).unwrap()).unwrap();
        assert_eq!(after["event"]["sequence"], 9999);
    }

    #[test]
    fn direct_response_evicting_terminal_output_emits_resync() {
        let (tx, rx) = ClientSender::channel();
        for seq in 1..=(CLIENT_QUEUE_MAX_ITEMS as u64) {
            assert!(tx.push(Outbound::from_broadcast(&json!({
                "type": "terminal_event",
                "threadId": "t1",
                "terminalId": "term1",
                "event": { "type": "output", "data": format!("chunk{seq};"), "sequence": seq },
            }))));
        }
        let response = json!({"type": "direct_response", "id": 77}).to_string();
        assert!(tx.send_response(response.clone()), "direct response admitted by evicting output");
        let mut saw_response = false;
        let mut resync = None;
        let mut outputs = 0usize;
        for _ in 0..=CLIENT_QUEUE_MAX_ITEMS + 2 {
            let Some(line) = rx.recv_timeout(Duration::from_secs(1)) else { break };
            let value: Value = serde_json::from_str(&line).unwrap();
            if line == response {
                saw_response = true;
            } else if value["type"] == "terminal_event" && value["event"]["type"] == "resync" {
                resync = Some(value);
            } else {
                outputs += 1;
            }
            if saw_response && resync.is_some() {
                break;
            }
        }
        assert!(saw_response, "direct response is delivered");
        let resync = resync.expect("evicted terminal output must trigger resync");
        assert_eq!(resync["threadId"], "t1");
        assert_eq!(resync["terminalId"], "term1");
        assert_eq!(outputs, CLIENT_QUEUE_MAX_ITEMS - 1, "one queued output was evicted");
        assert!(!tx.is_closed(), "eviction keeps the connection open for resync");
    }

    #[test]
    fn direct_backlog_is_bounded_and_closes_stalled_client() {
        let (tx, rx) = ClientSender::channel();
        for index in 0..CLIENT_DIRECT_MAX_ITEMS {
            assert!(tx.send_response(json!({"type": "r", "index": index}).to_string()));
        }
        assert!(
            !tx.send_response(json!({"type": "overflow"}).to_string()),
            "direct backlog cap rejects more queued responses"
        );
        assert!(tx.is_closed(), "stalled direct response backlog closes the queue");
        assert!(rx.recv_timeout(Duration::from_secs(1)).is_some(), "queued responses remain");
        let (bytes_tx, _bytes_rx) = ClientSender::channel();
        let huge = json!({
            "type": "inbound_list",
            "data": "q".repeat(CLIENT_QUEUE_MAX_BYTES),
        })
        .to_string();
        let mut accepted = 0usize;
        for _ in 0..8 {
            if bytes_tx.send_response(huge.clone()) {
                accepted += 1;
            } else {
                break;
            }
        }
        assert!(accepted >= 1, "one oversized direct response is admitted");
        assert!(accepted <= 4, "direct byte cap bounds oversized response backlog: {accepted}");
        assert!(bytes_tx.is_closed(), "stalled oversized direct backlog closes the queue");
    }

    #[test]
    fn outbox_lock_wait_and_compaction_run_outside_core_and_clear_stale_lock() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-outbox-offlock-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let mut opts = test_options("outbox-offlock");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bridge_target = Some("lead".into());
        let mut core = Core::new(opts);
        let (row, _) = core.inbound.add_helmr_chat("Lock wait", Some("msg-lock-wait")).unwrap();
        let id = row["id"].as_str().unwrap().to_string();
        let outbox = core.inbound.reply_outbox_path();
        let line = serde_json::to_string(&json!({
            "replyId": "lock-wait-1",
            "inboundId": id,
            "text": "wait reply",
            "at": 10,
        }))
        .unwrap();
        std::fs::write(&outbox, format!("{line}\n")).unwrap();
        let lock_path = state_dir.join("dori-replies.lock");
        let lock_file =
            std::fs::OpenOptions::new().write(true).create_new(true).open(&lock_path).unwrap();
        drop(lock_file);
        let started = Instant::now();
        let (applied, compaction) = core.poll_dori_replies_locked();
        assert_eq!(applied, 1);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "lock wait and compaction must run outside Core: {:?}",
            started.elapsed()
        );
        let compaction = compaction.expect("compaction requested");
        assert!(std::fs::metadata(&outbox).unwrap().len() > 0, "not compacted yet");
        let worker = std::thread::spawn(move || {
            let started = Instant::now();
            (compaction.run(), started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(20));
        let ping_started = Instant::now();
        let (again, _) = core.poll_dori_replies_locked();
        assert_eq!(again, 0);
        assert!(
            ping_started.elapsed() < Duration::from_millis(100),
            "Core stays available while compaction waits on the appender lock: {:?}",
            ping_started.elapsed()
        );
        let (compacted, waited) = worker.join().unwrap();
        assert!(!compacted, "fresh appender lock defers compaction");
        assert!(waited >= Duration::from_millis(400), "compaction waited for lock: {waited:?}");
        assert!(std::fs::metadata(&outbox).unwrap().len() > 0);
        let lock_file = std::fs::OpenOptions::new().write(true).open(&lock_path).unwrap();
        lock_file.set_modified(SystemTime::now() - Duration::from_secs(31)).unwrap();
        drop(lock_file);
        let compaction = core.inbound.pending_outbox_compaction().expect("pending compaction");
        assert!(compaction.run(), "stale lock is removed and compaction succeeds");
        core.inbound.finish_outbox_compaction();
        assert_eq!(std::fs::metadata(&outbox).unwrap().len(), 0);
        assert!(!lock_path.exists(), "compaction cleaned up its lock");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reply_message_id_dedupe_uses_exact_reply_id_not_prefix() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-reply-prefix-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let mut opts = test_options("reply-prefix");
        opts.state_dir = state_dir;
        opts.dori_home = dori_home;
        opts.dori_bridge_target = Some("lead".into());
        let mut core = Core::new(opts);
        let (row, _) = core.inbound.add_helmr_chat("Prefix", Some("msg-prefix")).unwrap();
        let id = row["id"].as_str().unwrap().to_string();
        core.ensure_dori_bot_thread();
        if let Some(index) = core.thread_index(inbound::DORI_BOT_THREAD) {
            core.threads[index].messages.push(Message {
                role: "assistant".into(),
                text: "other".into(),
                input_intent: None,
                at: 1,
                id: "reply-abc-def".into(),
                parent_id: None,
                reply_id: None,
            });
            core.threads[index].messages.push(Message {
                role: "user".into(),
                text: "unrelated user message".into(),
                input_intent: Some("turn_start".into()),
                at: 2,
                id: "reply-abc".into(),
                parent_id: None,
                reply_id: None,
            });
        }
        let outbox = core.inbound.reply_outbox_path();
        let line = serde_json::to_string(&json!({
            "replyId": "abc",
            "inboundId": id,
            "text": "exact reply",
            "at": 20,
        }))
        .unwrap();
        std::fs::write(&outbox, format!("{line}\n")).unwrap();
        assert_eq!(core.poll_dori_replies(), 1);
        let thread = core.dori_thread().unwrap();
        let exact: Vec<&Message> =
            thread.messages.iter().filter(|m| m.text == "exact reply").collect();
        assert_eq!(exact.len(), 1, "reply abc is not deduped against reply-abc-def");
        assert_eq!(exact[0].reply_id.as_deref(), Some("abc"));
        assert_eq!(exact[0].role, "assistant");
        assert_ne!(exact[0].id, "reply-abc", "user message id reply-abc is not the reply");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn empty_outbox_retries_pending_thread_persist() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-outbox-pending-persist-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let mut opts = test_options("outbox-pending-persist");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home;
        opts.dori_bridge_target = Some("lead".into());
        let mut core = Core::new(opts);
        core.ensure_dori_bot_thread();
        core.outbox_threads_pending = true;
        let (applied, compaction) = core.poll_dori_replies_locked();
        assert_eq!(applied, 0);
        assert!(!core.outbox_threads_pending, "empty outbox retries pending thread persist");
        assert!(compaction.is_none());
        assert!(state_dir.join("threads.json").is_file(), "threads persisted on retry");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn client_queue_delivers_one_oversized_frame_and_bounds_followup_backlog() {
        let (tx, rx) = ClientSender::channel();
        let huge = "z".repeat(CLIENT_QUEUE_MAX_BYTES + 1);
        let huge_line = json!({"type": "huge", "data": huge}).to_string();
        assert!(tx.send_line(huge_line.clone()));
        assert!(tx.pending().1 > CLIENT_QUEUE_MAX_BYTES, "one-off large frame is queued");
        assert!(tx.send_line("{\"type\":\"after\"}".to_string()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), huge_line);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), "{\"type\":\"after\"}");
        assert!(!tx.is_closed(), "delivering a single oversized frame keeps the connection open");
        let huge2 = "q".repeat(CLIENT_QUEUE_MAX_BYTES + 1);
        assert!(tx.send_line(huge2));
        let chunk = "a".repeat(900 * 1024);
        assert!(tx.send_line(format!("1{chunk}")));
        assert!(tx.send_line(format!("2{chunk}")));
        assert!(!tx.send_line(format!("3{chunk}")), "follow-up backlog stays byte-bounded");
        assert!(!tx.is_closed(), "dropped broadcast keeps the connection open");
        for _ in 0..3 {
            assert!(rx.recv_timeout(Duration::from_secs(1)).is_some());
        }
        assert!(tx.send_line("{\"type\":\"after-overflow\"}".to_string()));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "{\"type\":\"after-overflow\"}"
        );
    }

    #[test]
    fn terminal_attach_boundary_does_not_merge_pre_snapshot_output() {
        let (tx, rx) = ClientSender::channel();
        let output = |sequence: u64, data: &str| {
            Outbound::from_broadcast(&json!({
                "type": "terminal_event",
                "threadId": "t1",
                "terminalId": "term1",
                "event": { "type": "output", "data": data, "sequence": sequence },
            }))
        };
        assert!(tx.push(output(1, "pre")));
        assert!(tx.push(output(2, "post")));
        let snapshot = json!({
            "id": 9,
            "type": "terminal_attach",
            "event": { "type": "snapshot", "snapshot": { "history": "pre", "sequence": 1 } }
        });
        assert!(tx.send_response(snapshot.to_string()));
        let mut events = Vec::new();
        let mut snapshot_sequence = None;
        let mut history = String::new();
        for _ in 0..3 {
            let line = rx.recv_timeout(Duration::from_secs(1)).expect("queued frame");
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["type"] == "terminal_event" {
                events.push(value["event"].clone());
            } else if value["type"] == "terminal_attach" {
                snapshot_sequence = value["event"]["snapshot"]["sequence"].as_u64();
                history =
                    value["event"]["snapshot"]["history"].as_str().unwrap_or_default().to_string();
            }
        }
        assert_eq!(events.len(), 2, "attach boundary keeps terminal chunks separate");
        assert_eq!(events[0]["sequence"], 1);
        assert_eq!(events[0]["data"], "pre");
        assert_eq!(events[1]["sequence"], 2);
        assert_eq!(events[1]["data"], "post");
        assert_eq!(snapshot_sequence, Some(1));
        let snapshot_sequence = snapshot_sequence.unwrap_or(0);
        let after_snapshot: String = events
            .iter()
            .filter(|event| event["sequence"].as_u64().unwrap_or(0) > snapshot_sequence)
            .filter_map(|event| event["data"].as_str())
            .collect();
        assert_eq!(format!("{history}{after_snapshot}"), "prepost");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn oversized_response_is_admitted_with_small_broadcast_queued() {
        let (tx, rx) = ClientSender::channel();
        let broadcast = json!({"type": "threads_changed", "threads": []}).to_string();
        assert!(
            tx.push(Outbound::from_broadcast(&json!({"type": "threads_changed", "threads": []})))
        );
        let huge = "q".repeat(CLIENT_QUEUE_MAX_BYTES + 1024);
        let huge_line = format!("{{\"type\":\"inbound_list\",\"data\":\"{huge}\"}}");
        assert!(
            tx.send_response(huge_line.clone()),
            "direct response admitted with broadcast queued"
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), broadcast);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), huge_line);
        assert!(!tx.is_closed());
    }

    #[test]
    fn oversized_inbound_list_response_is_delivered_and_connection_stays_open() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-large-inbound-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        let rows: Vec<Value> = (0..600usize)
            .map(|index| {
                json!({
                    "id": format!("inb-{}", index + 1),
                    "source": "dori",
                    "channel": "direct",
                    "sender": "Dori",
                    "text": "x".repeat(4000),
                    "status": "new",
                    "receivedAt": 1000 + index as u64,
                })
            })
            .collect();
        let stored = json!({"inbound": rows, "outbound": [], "next_id": 600, "replies": []});
        std::fs::write(state_dir.join("bot-inbound.json"), serde_json::to_vec(&stored).unwrap())
            .unwrap();
        let mut opts = test_options("large-inbound");
        opts.state_dir = state_dir;
        opts.dori_home = dori_home;
        opts.dori_bridge_target = Some("lead".into());
        opts.human_token = Some("human-secret".into());
        let shared = Arc::new(Shared::new(opts));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_shared = Arc::clone(&shared);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = handle_client(server_shared, stream);
        });
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let hello = read_host_value(&mut reader);
        assert_eq!(hello["type"], "hello");
        authenticate_test_host(&mut reader, &mut writer, "human-secret");
        writer
            .write_all(format!("{}\n", json!({"id": 10, "type": "inbound_list"})).as_bytes())
            .unwrap();
        writer.flush().unwrap();
        let mut raw = String::new();
        let response = loop {
            raw.clear();
            let read = reader.read_line(&mut raw).expect("read large inbound_list line");
            assert!(read > 0, "connection closed before the oversized response arrived");
            let value: Value = serde_json::from_str(raw.trim()).expect("valid host JSON line");
            if value.get("id").and_then(Value::as_u64) == Some(10) {
                break value;
            }
        };
        assert_eq!(response["type"], "inbound_list");
        assert_eq!(response["inbound"].as_array().unwrap().len(), 600);
        assert!(
            raw.len() > CLIENT_QUEUE_MAX_BYTES,
            "response exceeds the old 2MiB frame cap: {} bytes",
            raw.len()
        );
        writer.write_all(format!("{}\n", json!({"id": 11, "type": "ping"})).as_bytes()).unwrap();
        writer.flush().unwrap();
        let pong = read_host_until_id(&mut reader, 11);
        assert_eq!(pong["type"], "pong", "connection remains open after >2MiB response");
        drop(reader);
        drop(writer);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dori_sends_run_in_submission_order_through_fifo_worker() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-fifo-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state").join("host");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let marker = base.join("runs.txt");
        let script = dori_fake_exe_path(&dori_home);
        let source = format!(
            r#"use std::io::Write;
fn main() {{
  let payload = std::env::args().nth(4).unwrap_or_default();
  let label = if payload.contains("first") {{
    "first"
  }} else if payload.contains("second") {{
    "second"
  }} else if payload.contains("third") {{
    "third"
  }} else if payload.contains("fourth") {{
    "fourth"
  }} else if payload.contains("fifth") {{
    "fifth"
  }} else {{
    "sixth"
  }};
  if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open({:?}) {{
    let _ = writeln!(file, "start {{label}}");
  }}
  let delay = if label == "first" {{ 700 }} else {{ 20 }};
  std::thread::sleep(std::time::Duration::from_millis(delay));
  if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open({:?}) {{
    let _ = writeln!(file, "end {{label}}");
  }}
  println!("DELIVERED");
}}
"#,
            marker.to_string_lossy(),
            marker.to_string_lossy()
        );
        build_fake_dori_from_source(&script, &source);
        let mut opts = test_options("dori-fifo");
        opts.state_dir = state_dir;
        opts.dori_home = dori_home;
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        opts.dori_send_timeout = Duration::from_secs(4);
        let shared = Arc::new(Shared::new(opts));
        let labels = ["first", "second", "third", "fourth", "fifth", "sixth"];
        let mut accepted = Vec::new();
        for (index, label) in labels.iter().enumerate() {
            let reply = dispatch(
                &shared,
                &json!({
                    "type": "dori_chat_send",
                    "text": format!("{label} message"),
                    "messageId": format!("msg-order-{index}"),
                }),
            )
            .unwrap();
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(reply["status"], "pending", "{reply}");
            accepted.push(reply["inboundId"].as_str().expect("inboundId").to_string());
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let delivered = {
                let core = shared.lock();
                accepted.iter().all(|id| {
                    core.inbound.get(id).is_some_and(|row| {
                        row.get("doriPushStatus").and_then(Value::as_str) == Some("delivered")
                    })
                })
            };
            if delivered {
                break;
            }
            assert!(Instant::now() < deadline, "queued Dori sends did not deliver");
            std::thread::sleep(Duration::from_millis(20));
        }
        let lines: Vec<String> = std::fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        let expected: Vec<String> = labels
            .iter()
            .flat_map(|label| [format!("start {label}"), format!("end {label}")])
            .collect();
        assert_eq!(lines, expected, "single FIFO worker preserves submission order");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn timed_out_dori_send_reports_queued_when_inbox_has_text() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-timeout-queued-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let script = dori_fake_exe_path(&dori_home);
        let source = r#"fn main() {
  let payload = std::env::args().nth(4).unwrap_or_default();
  let home = std::env::var("DORI_HOME").unwrap();
  let dir = std::path::Path::new(&home).join("inbox");
  let _ = std::fs::create_dir_all(&dir);
  let line = format!("{{\"text\":{}}}", format!("{:?}", payload));
  let _ = std::fs::write(dir.join("queued.jsonl"), format!("{}\n", line));
  std::thread::sleep(std::time::Duration::from_millis(1500));
}
"#;
        build_fake_dori_from_source(&script, source);
        let mut opts = test_options("dori-timeout-queued");
        opts.state_dir = state_dir;
        opts.dori_home = dori_home;
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        opts.dori_send_timeout = Duration::from_millis(800);
        let mut core = Core::new(opts);
        let sent = core.dori_chat_send("Queued before hang", Some("msg-queued-hang")).unwrap();
        assert_eq!(sent["status"], "queued", "hung-but-enqueued send is queued: {sent}");
        let row = core.inbound.get(sent["inboundId"].as_str().unwrap()).unwrap();
        assert_eq!(row["doriPushStatus"], "queued");
        assert!(row["doriPushNextAt"].is_null(), "queued send is not retried: {row}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn event_hot_path_benchmark_measures_events_and_bytes() {
        let mut opts = test_options("event-bench");
        opts.no_seed_thread = true;
        let mut core = Core::new(opts);
        let (tx, rx) = ClientSender::channel();
        core.clients.push(ClientSink { id: 1, tx, human: Arc::new(AtomicBool::new(true)) });
        core.log_events = false;
        let count = 20_000usize;
        let delta = "x".repeat(64);
        let started = Instant::now();
        for _ in 0..count {
            core.broadcast_event("thr-bench", json!({ "type": "text_delta", "delta": delta }));
        }
        let enqueue_elapsed = started.elapsed();
        let (queued_items, queued_bytes) = core.clients[0].tx.pending();
        assert!(queued_items <= CLIENT_QUEUE_MAX_ITEMS);
        assert!(queued_bytes <= CLIENT_QUEUE_MAX_BYTES);
        let recv_started = Instant::now();
        let line = rx.recv_timeout(Duration::from_secs(2)).expect("coalesced line");
        let drain_elapsed = recv_started.elapsed();
        let event: Value = serde_json::from_str(&line).unwrap();
        let events_per_sec = count as f64 / enqueue_elapsed.as_secs_f64();
        let bytes_per_sec = line.len() as f64 / drain_elapsed.as_secs_f64();
        println!(
            "bench event hot path: {count} events enqueued in {enqueue_elapsed:?} ({events_per_sec:.0} events/s), {queued_items} queued item(s), encoded {} bytes in {drain_elapsed:?} ({bytes_per_sec:.0} bytes/s)",
            line.len()
        );
        assert_eq!(event["event"]["delta"].as_str().unwrap().len(), count * delta.len());
        assert!(events_per_sec > 2_000.0, "event hot path too slow: {events_per_sec:.0}/s");
        assert!(line.len() >= count * delta.len(), "encoded payload keeps every byte");
        let _ = std::fs::remove_dir_all(&core.opts.state_dir);
    }

    #[test]
    fn dori_send_timeout_kills_grandchild_holding_pipes() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-grandchild-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let marker = base.join("ticks.txt");
        let script = dori_fake_exe_path(&dori_home);
        let source = format!(
            r#"use std::io::Write;
fn main() {{
  let args: Vec<String> = std::env::args().collect();
  let marker = {:?};
  if args.iter().any(|arg| arg == "--grandchild") {{
    for i in 0..200u64 {{
      if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&marker) {{
        let _ = writeln!(f, "g{{}}", i);
      }}
      std::thread::sleep(std::time::Duration::from_millis(20));
    }}
    return;
  }}
  let exe = std::env::current_exe().unwrap();
  let _child = std::process::Command::new(exe).arg("--grandchild").spawn().unwrap();
  for i in 0..200u64 {{
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&marker) {{
      let _ = writeln!(f, "p{{}}", i);
    }}
    std::thread::sleep(std::time::Duration::from_millis(20));
  }}
  println!("DELIVERED");
}}
"#,
            marker.to_string_lossy()
        );
        build_fake_dori_from_source(&script, &source);
        let mut opts = test_options("dori-grandchild");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        opts.dori_send_timeout = Duration::from_millis(800);
        let shared = Arc::new(Shared::new(opts));
        let started = Instant::now();
        let reply = dispatch(
            &shared,
            &json!({"type":"dori_chat_send","text":"Tree hang","messageId":"msg-tree"}),
        )
        .unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        let deadline = Instant::now() + Duration::from_secs(3);
        let row = loop {
            let row = shared.lock().inbound.list().into_iter().next().unwrap_or(Value::Null);
            if row.get("doriPushStatus").and_then(Value::as_str) == Some("failed") {
                break row;
            }
            assert!(Instant::now() < deadline, "tree timeout failure was not recorded: {row}");
            std::thread::sleep(Duration::from_millis(20));
        };
        let elapsed = started.elapsed();
        assert!(
            row.get("doriPushError")
                .and_then(Value::as_str)
                .is_some_and(|error| error.contains("timed out")),
            "tree timeout reason is recorded: {row}"
        );
        assert!(
            row["doriPushNextAt"].is_u64(),
            "failed tree timeout schedules retry visibility: {row}"
        );
        assert!(elapsed < Duration::from_secs(2), "run returned within timeout bound: {elapsed:?}");
        let ticks = std::fs::read_to_string(&marker).unwrap_or_default();
        assert!(ticks.lines().any(|line| line.starts_with('g')), "grandchild ran: {ticks}");
        let ticks_after = ticks.lines().count();
        std::thread::sleep(Duration::from_millis(200));
        let ticks_later = std::fs::read_to_string(&marker).unwrap_or_default().lines().count();
        assert_eq!(ticks_later, ticks_after, "grandchild was killed with the process tree");
        println!(
            "bench tree kill: failure_recorded_in={elapsed:?} grandchild_ticks={ticks_after} after_wait={ticks_later}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    fn read_host_value(reader: &mut BufReader<TcpStream>) -> Value {
        let mut line = String::new();
        let read = reader.read_line(&mut line).expect("read helmr-host line");
        assert!(read > 0, "helmr-host closed the connection unexpectedly");
        serde_json::from_str(line.trim()).expect("valid host JSON line")
    }

    fn read_host_until_id(reader: &mut BufReader<TcpStream>, id: u64) -> Value {
        loop {
            let value = read_host_value(reader);
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }

    fn authenticate_test_host(
        reader: &mut BufReader<TcpStream>,
        writer: &mut TcpStream,
        token: &str,
    ) {
        writer
            .write_all(
                format!("{}\n", json!({"id": 900, "type": "authenticate", "token": token}))
                    .as_bytes(),
            )
            .unwrap();
        writer.flush().unwrap();
        let auth = read_host_until_id(reader, 900);
        assert_eq!(auth["ok"], true, "test host auth failed: {auth}");
    }

    #[test]
    fn inbound_reply_dori_worker_keeps_real_connection_responsive() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-reply-tcp-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let script = dori_fake_exe_path(&dori_home);
        let source = r#"fn main() {
  std::thread::sleep(std::time::Duration::from_millis(1200));
  println!("DELIVERED");
}
"#;
        build_fake_dori_from_source(&script, source);
        let mut opts = test_options("dori-reply-tcp");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        opts.human_token = Some("human-secret".into());
        let shared = Arc::new(Shared::new(opts));
        let added = dispatch(
            &shared,
            &json!({
                "type": "inbound_add",
                "source":"dori",
                "channel":"direct",
                "sender":"Dori",
                "text":"Need an answer"
            }),
        )
        .unwrap();
        let inbound_id = added["item"]["id"].as_str().unwrap().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_shared = Arc::clone(&shared);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = handle_client(server_shared, stream);
        });
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let hello = read_host_value(&mut reader);
        assert_eq!(hello["type"], "hello");
        authenticate_test_host(&mut reader, &mut writer, "human-secret");
        let started = Instant::now();
        writer
            .write_all(
                format!(
                    "{}
",
                    json!({"id":1,"type":"inbound_reply","itemId": inbound_id,"text":"Reply via TCP","action":"reply"})
                )
                .as_bytes(),
            )
            .unwrap();
        writer.flush().unwrap();
        let reply = read_host_until_id(&mut reader, 1);
        let reply_elapsed = started.elapsed();
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["pending"], true, "{reply}");
        assert!(reply.get("item").is_none(), "pending reply carries no stale item: {reply}");
        assert!(reply.get("inbound").is_none(), "pending reply carries no stale snapshot: {reply}");
        assert!(
            reply.get("unread").is_none(),
            "pending reply carries no stale unread count: {reply}"
        );
        assert!(
            reply_elapsed < Duration::from_millis(500),
            "reply RPC stalled on dori: {reply_elapsed:?}"
        );
        let ping_started = Instant::now();
        writer
            .write_all(
                format!(
                    "{}
",
                    json!({"id":2,"type":"ping"})
                )
                .as_bytes(),
            )
            .unwrap();
        writer.flush().unwrap();
        let pong = read_host_until_id(&mut reader, 2);
        let ping_elapsed = ping_started.elapsed();
        assert_eq!(pong["type"], "pong");
        assert!(
            ping_elapsed < Duration::from_millis(500),
            "ping stalled behind dori reply: {ping_elapsed:?}"
        );
        println!(
            "bench inbound_reply tcp: reply_rpc={reply_elapsed:?} same_connection_ping={ping_elapsed:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let row = shared.lock().inbound.get(&inbound_id).unwrap_or(Value::Null);
            if row.get("replyStatus").and_then(Value::as_str) == Some("delivered") {
                assert_eq!(row["reply"], "Reply via TCP");
                break;
            }
            assert!(Instant::now() < deadline, "async dori reply was not recorded: {row}");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(reader);
        drop(writer);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fast_dori_answer_does_not_get_overwritten_by_pending_reply_frame() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-pending-order-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let missing =
            dori_home.join(if cfg!(windows) { "missing-dori.exe" } else { "missing-dori" });
        let mut opts = test_options("pending-order");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = missing.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        opts.human_token = Some("human-secret".into());
        let shared = Arc::new(Shared::new(opts));
        let added = dispatch(
            &shared,
            &json!({
                "type": "inbound_add",
                "source": "dori",
                "channel": "direct",
                "sender": "Dori",
                "text": "Fast answer race"
            }),
        )
        .unwrap();
        let inbound_id = added["item"]["id"].as_str().unwrap().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_shared = Arc::clone(&shared);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = handle_client(server_shared, stream);
        });
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let hello = read_host_value(&mut reader);
        assert_eq!(hello["type"], "hello");
        authenticate_test_host(&mut reader, &mut writer, "human-secret");
        writer
            .write_all(
                format!(
                    "{}
",
                    json!({"id": 1, "type": "inbound_reply", "itemId": inbound_id, "text": "Fast reply", "action": "reply"})
                )
                .as_bytes(),
            )
            .unwrap();
        writer.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut pending_seen = false;
        let mut fresh_seen = false;
        let mut displayed = Vec::new();
        while Instant::now() < deadline && !(pending_seen && fresh_seen) {
            let value = read_host_value(&mut reader);
            if let Some(list) = value.get("inbound").and_then(Value::as_array) {
                displayed = list.clone();
            }
            let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "inbound_reply"
                && value.get("id").and_then(Value::as_u64) == Some(1)
                && value.get("pending").and_then(Value::as_bool) == Some(true)
            {
                assert!(
                    value.get("inbound").is_none(),
                    "pending reply has fresh-looking snapshot: {value}"
                );
                pending_seen = true;
            }
            if kind == "inbound_changed" {
                let fresh = displayed.iter().any(|row| {
                    row.get("id").and_then(Value::as_str) == Some(inbound_id.as_str())
                        && row.get("replyStatus").and_then(Value::as_str) == Some("failed")
                });
                if fresh {
                    fresh_seen = true;
                }
            }
        }
        assert!(pending_seen, "pending reply frame was delivered");
        assert!(fresh_seen, "worker completion broadcast was delivered");
        let row = displayed
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(inbound_id.as_str()))
            .expect("displayed inbound row");
        assert_eq!(
            row["reply"], "Fast reply",
            "pending reply frame must not regress fresh row: {row}"
        );
        assert_eq!(row["replyStatus"], "failed", "fresh worker state stays visible: {row}");
        drop(reader);
        drop(writer);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inbound_ignore_wins_over_pending_dori_reply() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-first-wins-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let marker = base.join("done.txt");
        let script = dori_fake_exe_path(&dori_home);
        let source = format!(
            r#"fn main() {{
  std::thread::sleep(std::time::Duration::from_millis(600));
  let _ = std::fs::write({:?}, "done");
  println!("DELIVERED");
}}
"#,
            marker.to_string_lossy()
        );
        build_fake_dori_from_source(&script, &source);
        let mut opts = test_options("dori-first-wins");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        let shared = Arc::new(Shared::new(opts));
        let added = dispatch(
            &shared,
            &json!({
                "type": "inbound_add",
                "source":"dori",
                "channel":"direct",
                "sender":"Dori",
                "text":"Ignore race"
            }),
        )
        .unwrap();
        let inbound_id = added["item"]["id"].as_str().unwrap().to_string();
        let reply = dispatch(
            &shared,
            &json!({"type":"inbound_reply","itemId": inbound_id,"text":"Late reply","action":"reply"}),
        )
        .unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["pending"], true, "{reply}");
        let ignored =
            dispatch(&shared, &json!({"type":"inbound_ignore","itemId": inbound_id})).unwrap();
        assert_eq!(ignored["ok"], true, "{ignored}");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "fake dori did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        let row = shared.lock().inbound.get(&inbound_id).unwrap();
        assert_eq!(row["status"], "ignored", "ignored row keeps its state: {row}");
        assert!(row["reply"].is_null(), "late Dori reply did not overwrite ignored row: {row}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reply_outbox_retains_entry_when_inbound_save_fails_until_reopen() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-outbox-save-fail-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_options = || {
            let mut opts = test_options("outbox-save-fail");
            opts.state_dir = state_dir.clone();
            opts.dori_home = base.join("missing-dori-home");
            opts.dori_bridge_target = None;
            opts
        };
        let mut core = Core::new(make_options());
        let sent = core.dori_chat_send("Need durable reply", Some("msg-save-fail")).unwrap();
        let inbound_id = sent["inboundId"].as_str().unwrap().to_string();
        let path = core.inbound.reply_outbox_path();
        let entry = json!({
            "replyId": "sf-1",
            "inboundId": inbound_id,
            "text": "Persist me",
            "at": 50,
        });
        std::fs::write(&path, format!("{}\n", serde_json::to_string(&entry).unwrap())).unwrap();
        core.inbound.set_fail_saves(true);
        assert_eq!(core.poll_dori_replies(), 1);
        assert!(
            std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) > 0,
            "outbox is kept when the inbound save fails"
        );
        drop(core);
        let mut reopened = Core::new(make_options());
        assert_eq!(reopened.poll_dori_replies(), 1, "reopen replays the retained outbox line");
        let row = reopened
            .inbound
            .list()
            .into_iter()
            .find(|row| row["id"] == inbound_id.as_str())
            .unwrap();
        assert_eq!(row["status"], "answered");
        assert_eq!(row["reply"], "Persist me");
        assert_eq!(row["replyStatus"], "delivered");
        let thread = reopened.dori_thread().unwrap();
        let bubbles = thread.messages.iter().filter(|m| m.text == "Persist me").count();
        assert_eq!(bubbles, 1, "replayed reply adds no duplicate chat bubble");
        assert_eq!(std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn overlapping_dori_sends_keep_thread_running_until_all_finish() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-dori-overlap-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let dori_home = base.join("dori-home");
        std::fs::create_dir_all(dori_home.join("state/inbound")).unwrap();
        std::fs::write(dori_home.join("roles.json"), r#"{"lead":"hc:t1"}"#).unwrap();
        let script = dori_fake_exe_path(&dori_home);
        let source = r#"fn main() {
  let text = std::env::args().collect::<Vec<_>>().join(" ");
  let delay = if text.contains("quick") { 150 } else { 1200 };
  std::thread::sleep(std::time::Duration::from_millis(delay));
  println!("DELIVERED");
}
"#;
        build_fake_dori_from_source(&script, source);
        let mut opts = test_options("dori-overlap");
        opts.state_dir = state_dir.clone();
        opts.dori_home = dori_home.clone();
        opts.dori_bin = script.to_string_lossy().into_owned();
        opts.dori_bridge_target = Some("lead".into());
        let shared = Arc::new(Shared::new(opts));
        let quick = dispatch(
            &shared,
            &json!({"type":"dori_chat_send","text":"quick message","messageId":"msg-quick"}),
        )
        .unwrap();
        assert_eq!(quick["status"], "pending");
        let quick_id = quick["inboundId"].as_str().unwrap().to_string();
        let slow = dispatch(
            &shared,
            &json!({"type":"dori_chat_send","text":"slow message","messageId":"msg-slow"}),
        )
        .unwrap();
        assert_eq!(slow["status"], "pending");
        let slow_id = slow["inboundId"].as_str().unwrap().to_string();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let row = shared.lock().inbound.get(&quick_id).unwrap_or(Value::Null);
            if row.get("doriPushStatus").and_then(Value::as_str) == Some("delivered") {
                break;
            }
            assert!(Instant::now() < deadline, "quick dori send did not finish: {row}");
            std::thread::sleep(Duration::from_millis(10));
        }
        let slow_row = shared.lock().inbound.get(&slow_id).unwrap_or(Value::Null);
        assert_ne!(
            slow_row.get("doriPushStatus").and_then(Value::as_str),
            Some("delivered"),
            "slow send should still be pending: {slow_row}"
        );
        assert!(
            shared.lock().dori_thread().unwrap().running,
            "thread stays running while the slow dori send is still pending"
        );
        loop {
            if !shared.lock().dori_thread().unwrap().running {
                break;
            }
            assert!(Instant::now() < deadline, "thread never finished after all sends");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn server_overflow_drops_broadcasts_without_closing_connection() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-overflow-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut opts = test_options("overflow");
        opts.state_dir = state_dir.clone();
        opts.no_seed_thread = true;
        opts.dori_home = base.join("missing-dori-home");
        let shared = Arc::new(Shared::new(opts));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_shared = Arc::clone(&shared);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = handle_client(server_shared, stream);
        });
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut hello_reader = BufReader::new(stream.try_clone().unwrap());
        let hello = read_host_value(&mut hello_reader);
        assert_eq!(hello["type"], "hello");
        let mut writer = stream.try_clone().unwrap();
        let reader_stream = stream.try_clone().unwrap();
        let (pong_tx, pong_rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(reader_stream);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(value) = serde_json::from_str::<Value>(line.trim())
                            && value.get("id").and_then(Value::as_u64) == Some(77)
                        {
                            let _ = pong_tx.send(value);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        });
        let sender = {
            let core = shared.lock();
            assert_eq!(core.clients.len(), 1);
            core.clients[0].tx.clone()
        };
        let chunk = "x".repeat(4 * 1024);
        let broadcast = format!("{{\"type\":\"blob\",\"data\":\"{chunk}\"}}");
        let mut overflowed = false;
        for _ in 0..20_000 {
            if !sender.send_line(broadcast.clone()) {
                overflowed = true;
                break;
            }
        }
        assert!(overflowed, "broadcast backlog dropped overflow");
        writer
            .write_all(
                format!(
                    "{}
",
                    json!({"id": 77, "type": "ping"})
                )
                .as_bytes(),
            )
            .unwrap();
        writer.flush().unwrap();
        let pong = pong_rx.recv_timeout(Duration::from_secs(8)).expect("pong after overflow");
        assert_eq!(pong["type"], "pong", "RPC response survives broadcast overflow: {pong}");
        assert_eq!(
            shared.lock().clients.len(),
            1,
            "overflow keeps the client in the broadcast list"
        );
        let _ = reader.join();
        drop(sender);
        drop(hello_reader);
        drop(writer);
        drop(stream);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn client_partial_request_survives_read_timeout() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-partial-frame-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state_dir = base.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut opts = test_options("partial-frame");
        opts.state_dir = state_dir.clone();
        opts.no_seed_thread = true;
        opts.dori_home = base.join("missing-dori-home");
        let shared = Arc::new(Shared::new(opts));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_shared = Arc::clone(&shared);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = handle_client(server_shared, stream);
        });
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let hello = read_host_value(&mut reader);
        assert_eq!(hello["type"], "hello");
        let request = json!({"id": 11, "type": "ping"}).to_string();
        let split = request.len() / 2;
        writer.write_all(&request.as_bytes()[..split]).unwrap();
        writer.flush().unwrap();
        std::thread::sleep(Duration::from_millis(400));
        writer.write_all(&request.as_bytes()[split..]).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        let pong = read_host_until_id(&mut reader, 11);
        assert_eq!(pong["type"], "pong");
        drop(reader);
        drop(writer);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    fn assert_user_only(path: &std::path::Path) {
        let output = Command::new("icacls").arg(path).output().expect("run icacls");
        assert!(output.status.success(), "icacls failed for {}: {output:?}", path.display());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let ace_lines: Vec<&str> =
            stdout.lines().map(str::trim).filter(|line| line.contains(":(")).collect();
        assert_eq!(
            ace_lines.len(),
            1,
            "expected exactly one current-user ACE for {}: {stdout}",
            path.display()
        );
        let line = ace_lines[0];
        assert!(line.contains("(F)"), "current user needs full access: {stdout}");
        assert!(!line.contains("(I)"), "inherited ACEs must be removed: {stdout}");
        let lower = line.to_ascii_lowercase();
        assert!(
            !lower.contains("everyone")
                && !lower.contains("builtin")
                && !lower.contains("authenticated users")
                && !lower.contains("nt authority"),
            "foreign principal in ACL: {stdout}"
        );
    }

    #[cfg(unix)]
    fn assert_user_only(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        let expected = if meta.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(mode, expected, "mode for {}", path.display());
    }

    #[test]
    fn event_log_line_redacts_payloads() {
        let value = json!({
            "type": "user_message",
            "threadId": "thr-1",
            "text": "SECRET_PAYLOAD_never_log_me",
            "event": {"type": "assistant_final", "text": "also secret"}
        });
        let line = event_log_line(&value, 4096);
        assert!(line.contains("type=user_message"), "{line}");
        assert!(line.contains("thread=thr-1"), "{line}");
        assert!(line.contains("bytes=4096"), "{line}");
        assert!(!line.contains("SECRET_PAYLOAD"), "{line}");
        assert!(!line.contains("also secret"), "{line}");
        let anonymous_event =
            event_log_line(&json!({"type": "assistant_final", "text": "hidden"}), 42);
        assert_eq!(anonymous_event, "helmr-host: event type=assistant_final thread=- bytes=42");
        let injected = event_log_line(
            &json!({"type": "event\nforged", "threadId": "thr\r\nhelmr-host: forged"}),
            7,
        );
        assert!(!injected.contains('\n') && !injected.contains('\r'), "{injected}");
        assert!(injected.contains("thread=thrhelmr-host: forged"), "{injected}");
    }

    #[test]
    fn preauth_hello_is_minimal_and_full_hello_requires_auth() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-min-hello-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut opts = test_options("min-hello");
        opts.state_dir = base.join("state");
        opts.cwd = workspace.clone();
        opts.no_seed_thread = true;
        opts.human_token = Some("human-secret".into());
        opts.bot_tokens = vec![("dori-bot".into(), "bot-secret".into())];
        let shared = Arc::new(Shared::new(opts));
        let created = dispatch_as(
            &shared,
            &json!({"type": "create_thread", "threadId": "thr-hello", "title": "Hello Thread"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["thread"]["id"], "thr-hello");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::clone(&shared);
        std::thread::spawn(move || serve(server, listener));

        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["authRequired"], true);
        for key in ["threads", "projects", "project", "provider", "model", "runtimeMode"] {
            assert!(hello.get(key).is_none(), "pre-auth hello leaked {key}: {hello}");
        }
        let workspace_text = workspace.canonicalize().unwrap().display().to_string();
        assert!(!line.contains(&workspace_text), "pre-auth hello leaked workspace: {line}");
        assert!(!line.contains("Hello Thread"), "pre-auth hello leaked thread: {line}");

        let mut rpc = |request: Value| -> Value {
            let mut out = request.to_string();
            out.push('\n');
            writer.write_all(out.as_bytes()).unwrap();
            writer.flush().unwrap();
            loop {
                let mut response = String::new();
                reader.read_line(&mut response).unwrap();
                let value: Value = serde_json::from_str(response.trim()).unwrap();
                if value.get("id") == request.get("id") {
                    return value;
                }
            }
        };
        let anonymous_hello = rpc(json!({"id": 1, "type": "hello"}));
        assert_eq!(anonymous_hello["denied"], true, "{anonymous_hello}");
        assert_eq!(anonymous_hello["reason"], "human_required", "{anonymous_hello}");
        assert!(anonymous_hello.get("threads").is_none());
        assert!(anonymous_hello.get("projects").is_none());
        let auth = rpc(json!({"id": 2, "type": "authenticate", "token": "human-secret"}));
        assert_eq!(auth["ok"], true, "{auth}");
        let full = rpc(json!({"id": 3, "type": "hello"}));
        assert_eq!(full["type"], "hello", "{full}");
        assert_eq!(full["project"]["root"], workspace_text, "{full}");
        assert!(
            full["threads"].as_array().unwrap().iter().any(|thread| thread["id"] == "thr-hello"),
            "full hello after auth must include threads: {full}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unauthenticated_connection_receives_no_broadcasts_until_authenticated() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-unauth-broadcast-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut opts = test_options("unauth-broadcast");
        opts.state_dir = base.join("state");
        opts.cwd = workspace;
        opts.no_seed_thread = true;
        opts.human_token = Some("human-secret".into());
        let shared = Arc::new(Shared::new(opts));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::clone(&shared);
        std::thread::spawn(move || serve(server, listener));

        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut hello = String::new();
        reader.read_line(&mut hello).unwrap();
        assert_eq!(serde_json::from_str::<Value>(hello.trim()).unwrap()["type"], "hello");
        reader.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();

        let created = dispatch_as(
            &shared,
            &json!({"type": "create_thread", "threadId": "thr-secret", "title": "Secret thread"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["type"], "thread", "{created}");
        let mut leaked = String::new();
        let read = reader.read_line(&mut leaked);
        assert!(
            read.is_err() || read.unwrap() == 0,
            "unauthenticated client received broadcast: {leaked:?}"
        );
        assert!(!leaked.contains("thr-secret"), "{leaked}");

        reader.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut auth_line =
            json!({"id": 1, "type": "authenticate", "token": "human-secret"}).to_string();
        auth_line.push('\n');
        writer.write_all(auth_line.as_bytes()).unwrap();
        writer.flush().unwrap();
        loop {
            let mut response = String::new();
            reader.read_line(&mut response).unwrap();
            let value: Value = serde_json::from_str(response.trim()).unwrap();
            if value.get("id") == Some(&json!(1)) {
                assert_eq!(value["ok"], true, "{value}");
                break;
            }
        }
        let created = dispatch_as(
            &shared,
            &json!({"type": "create_thread", "threadId": "thr-after", "title": "After"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["type"], "thread", "{created}");
        let mut observed = String::new();
        loop {
            observed.clear();
            reader.read_line(&mut observed).unwrap();
            if observed.contains("threads_changed") {
                break;
            }
        }
        assert!(observed.contains("threads_changed"), "{observed}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bot_connection_receives_no_broadcasts_after_authentication() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-bot-broadcast-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut opts = test_options("bot-broadcast");
        opts.state_dir = base.join("state");
        opts.cwd = workspace;
        opts.no_seed_thread = true;
        opts.human_token = Some("human-secret".into());
        opts.bot_tokens = vec![("dori-bot".into(), "bot-secret".into())];
        let shared = Arc::new(Shared::new(opts));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::clone(&shared);
        std::thread::spawn(move || serve(server, listener));

        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut hello = String::new();
        reader.read_line(&mut hello).unwrap();
        assert_eq!(serde_json::from_str::<Value>(hello.trim()).unwrap()["type"], "hello");

        let mut auth_line =
            json!({"id": 1, "type": "authenticate", "token": "bot-secret"}).to_string();
        auth_line.push('\n');
        writer.write_all(auth_line.as_bytes()).unwrap();
        writer.flush().unwrap();
        loop {
            let mut response = String::new();
            reader.read_line(&mut response).unwrap();
            let value: Value = serde_json::from_str(response.trim()).unwrap();
            if value.get("id") == Some(&json!(1)) {
                assert_eq!(value["ok"], true, "{value}");
                assert_eq!(value["role"], "bot", "{value}");
                break;
            }
        }

        let created = dispatch_as(
            &shared,
            &json!({"type": "create_thread", "threadId": "thr-secret", "title": "TOP_SECRET_THREAD"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["type"], "thread", "{created}");
        shared.lock().broadcast_event(
            "thr-secret",
            json!({"type": "user_message", "text": "TOP_SECRET_MESSAGE_BODY"}),
        );

        reader.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut leaked = String::new();
        let read = reader.read_line(&mut leaked);
        assert!(read.is_err() || read.unwrap() == 0, "bot client received broadcast: {leaked:?}");
        assert!(!leaked.contains("TOP_SECRET"), "{leaked}");

        reader.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ping = json!({"id": 2, "type": "ping"}).to_string();
        ping.push('\n');
        writer.write_all(ping.as_bytes()).unwrap();
        writer.flush().unwrap();
        let mut pong = String::new();
        reader.read_line(&mut pong).unwrap();
        let value: Value = serde_json::from_str(pong.trim()).unwrap();
        assert_eq!(value["type"], "pong", "{value}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn secure_tree_tightens_existing_state_dir_contents() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-secure-tree-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let nested = base.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("secret.json");
        std::fs::write(&file, "{}").unwrap();
        secure_fs::secure_tree(&base).unwrap();
        assert_user_only(&base);
        assert_user_only(&nested);
        assert_user_only(&file);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn state_files_device_key_and_auth_copy_are_user_only() {
        let base = std::env::temp_dir().join(format!(
            "helmr-host-secure-state-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut opts = test_options("secure-state");
        opts.state_dir = base.join("state");
        opts.cwd = workspace;
        opts.no_seed_thread = true;
        opts.dori_home = base.join("dori-home");
        let shared = Arc::new(Shared::new(opts));
        let state_dir = base.join("state");
        assert_user_only(&state_dir);

        let created = dispatch_as(
            &shared,
            &json!({"type": "create_thread", "threadId": "thr-sec", "title": "Sec"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(created["thread"]["id"], "thr-sec");
        let added = dispatch_as(
            &shared,
            &json!({"type": "inbound_add", "source": "helmr", "text": "hi", "messageId": "m1"}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(added["ok"], true, "{added}");
        let settings = dispatch_as(
            &shared,
            &json!({"type": "update_settings", "patch": {"defaultRuntimeMode": "auto"}}),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(settings["type"], "host_settings", "{settings}");
        let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let put = dispatch_as(
            &shared,
            &json!({
                "type": "attachment_put",
                "attachmentId": "att-test1",
                "name": "shot.png",
                "mimeType": "image/png",
                "dataBase64": workspace::base64_encode(&png)
            }),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(put["ok"], true, "{put}");

        let source_dir = base.join("source-agent");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("auth.json"), "{\"fake\":true}").unwrap();
        std::fs::write(source_dir.join("models.json"), "{}").unwrap();
        {
            let mut core = shared.lock();
            let agent_dir = core.prepare_omo_agent_dir_from(Some(source_dir)).unwrap();
            assert_eq!(agent_dir, state_dir.join("omo-agent"));
        }

        for relative in [
            "threads.json",
            "bot-inbound.json",
            "settings.json",
            "projects.json",
            "device-identity.json",
            "helmr-reply.cjs",
            "attachments/att-test1.bin",
            "attachments/att-test1.json",
            "omo-agent/auth.json",
            "omo-agent/models.json",
            "omo-agent/settings.json",
        ] {
            let path = state_dir.join(relative);
            assert!(path.is_file(), "missing state file {relative}");
            assert_user_only(&path);
        }
        assert_user_only(&state_dir.join("attachments"));
        assert_user_only(&state_dir.join("omo-agent"));
        let identity: Value =
            serde_json::from_slice(&std::fs::read(state_dir.join("device-identity.json")).unwrap())
                .unwrap();
        assert!(
            identity
                .get("privateKeyPkcs8")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.is_empty()),
            "device identity must contain its private key: {identity}"
        );

        let svg = dispatch_as(
            &shared,
            &json!({
                "type": "attachment_put",
                "attachmentId": "att-svg1",
                "name": "x.svg",
                "mimeType": "image/svg+xml",
                "dataBase64": workspace::base64_encode(b"<svg></svg>")
            }),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(svg["ok"], false, "svg must be refused: {svg}");
        let bad_magic = dispatch_as(
            &shared,
            &json!({
                "type": "attachment_put",
                "attachmentId": "att-bad1",
                "name": "x.png",
                "mimeType": "image/png",
                "dataBase64": workspace::base64_encode(&[0xFF, 0xD8, 0xFF, 0xE0])
            }),
            &git_permissions::Principal::Human,
        )
        .unwrap();
        assert_eq!(bad_magic["ok"], false, "mismatched magic must be refused: {bad_magic}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
