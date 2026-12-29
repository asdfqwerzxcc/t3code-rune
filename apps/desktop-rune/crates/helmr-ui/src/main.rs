//! HelmR's minimal Rune UI slice: thread list, live conversation stream, composer, Send and Stop.
//!
//! The UI is a normal Rune app (`rune::App::run`), so `--snap out.png` captures it headlessly.
//! It connects to `helmr-host` over a localhost newline-delimited JSON TCP socket. The host owns
//! the threads and drives the real OmO engine (`--fixture` on the host swaps in a deterministic
//! fixture stream for transport tests).
//!
//! The OmO mark is the official upstream icon, embedded from `assets/omo-icon-light.svg`
//! (source and license notice: `assets/OMO_ICON_SOURCE.md`).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::tok;
use rune::{
    AppHandle, AppSpec, Color, Cx, El, Pixels, ScrollSpec, TextEdit, TextStyle, Tx, col, el, row,
    text, text_input,
};
use serde_json::{Value, json};

const ICON_SVG: &[u8] = include_bytes!("../assets/omo-icon-light.svg");

// ---------------------------------------------------------------------------------------------
// View model

#[derive(Clone)]
struct ThreadSummary {
    id: String,
    title: String,
    status: String,
    preview: String,
}

#[derive(Clone)]
struct ChatMessage {
    role: String,
    text: String,
}

#[derive(Clone)]
struct Dialog {
    id: String,
    method: String,
    title: String,
    message: Option<String>,
    options: Vec<String>,
}

struct UiState {
    handle: AppHandle<UiState>,
    host_addr: String,
    token: String,
    authenticated: bool,
    connected: bool,
    conn_error: Option<String>,
    engine: String,
    engine_label: String,
    provider: String,
    model: String,
    project_name: String,
    project_root: String,
    threads: Vec<ThreadSummary>,
    active_thread: Option<String>,
    messages: Vec<ChatMessage>,
    running: bool,
    stopping: bool,
    activity: Option<String>,
    dialog: Option<Dialog>,
    notice: Option<String>,
    error: Option<String>,
    draft: TextEdit,
    draft_version: u64,
    writer: Option<Arc<Mutex<TcpStream>>>,
    next_id: u64,
    icon: Pixels,
}

fn load_icon() -> Pixels {
    match rune::image::svg_rgba(ICON_SVG, 96) {
        Ok((width, height, rgba)) => Pixels::from_rgba(width, height, rgba),
        Err(error) => {
            eprintln!("helmr-ui: could not rasterize the OmO icon: {error}");
            Pixels::new()
        }
    }
}

fn placeholder_state() -> UiState {
    unreachable!("UiState is created through App::init")
}

fn main() {
    if std::env::args().any(|arg| arg == "--check") {
        match check_host() {
            Ok(()) => println!("helmr-ui check ok"),
            Err(error) => {
                eprintln!("helmr-ui check failed: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    let spec = AppSpec::new("Helmr — OmO on a Rust host", (1180.0, 780.0), placeholder_state, view);
    let app = rune::App::new(spec);
    let handle = app.handle();
    app.init(move || UiState::new(handle)).run();
}

fn check_host() -> Result<(), String> {
    let addr = std::env::var("HELMR_HOST_ADDR").unwrap_or_else(|_| "127.0.0.1:3765".into());
    let token = host_token().ok_or("set HELMR_HOST_HUMAN_TOKEN to check helmr-ui")?;
    let stream = TcpStream::connect(&addr).map_err(|error| format!("connect {addr}: {error}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let hello: Value = serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
    if hello.get("type").and_then(Value::as_str) != Some("hello") {
        return Err(format!("expected hello, got {hello}"));
    }
    let mut send = |request: Value| -> Result<Value, String> {
        let mut line = request.to_string();
        line.push('\n');
        writer.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
        loop {
            let mut reply = String::new();
            reader.read_line(&mut reply).map_err(|e| e.to_string())?;
            if reply.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(reply.trim()).map_err(|e| e.to_string())?;
            if value.get("id") == request.get("id") {
                return Ok(value);
            }
        }
    };
    let auth = send(json!({"id": 1, "type": "authenticate", "token": token}))?;
    if auth.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("host rejected authentication: {auth}"));
    }
    let full = send(json!({"id": 2, "type": "hello"}))?;
    if full.get("type").and_then(Value::as_str) != Some("hello")
        || !full.get("threads").is_some_and(Value::is_array)
    {
        return Err(format!("host did not return the full hello: {full}"));
    }
    Ok(())
}

fn host_token() -> Option<String> {
    std::env::var("HELMR_HOST_HUMAN_TOKEN")
        .or_else(|_| std::env::var("HELMR_HOST_TOKEN"))
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

impl UiState {
    fn new(handle: AppHandle<UiState>) -> Self {
        let host_addr =
            std::env::var("HELMR_HOST_ADDR").unwrap_or_else(|_| "127.0.0.1:3765".into());
        let token = host_token();
        let state = Self {
            handle: handle.clone(),
            host_addr: host_addr.clone(),
            token: token.clone().unwrap_or_default(),
            authenticated: false,
            connected: false,
            conn_error: token.is_none().then(|| {
                "Set HELMR_HOST_HUMAN_TOKEN to authenticate helmr-ui with helmr-host".to_string()
            }),
            engine: "omo".into(),
            engine_label: "OmO".into(),
            provider: String::new(),
            model: String::new(),
            project_name: "helmr-slice".into(),
            project_root: String::new(),
            threads: Vec::new(),
            active_thread: None,
            messages: Vec::new(),
            running: false,
            stopping: false,
            activity: None,
            dialog: None,
            notice: None,
            error: None,
            draft: TextEdit::new(""),
            draft_version: 0,
            writer: None,
            next_id: 1,
            icon: load_icon(),
        };
        if token.is_some() {
            std::thread::spawn(move || connect_loop(host_addr, handle));
        }
        state
    }

    fn host_send(&mut self, kind: &str, mut body: Value) {
        self.next_id += 1;
        if let Some(object) = body.as_object_mut() {
            object.insert("id".into(), json!(self.next_id));
            object.insert("type".into(), json!(kind));
        }
        let mut line = body.to_string();
        line.push('\n');
        if let Some(writer) = &self.writer {
            if let Ok(mut writer) = writer.lock() {
                let _ = writer.write_all(line.as_bytes());
                let _ = writer.write_all(b"\n");
                let _ = writer.flush();
            }
        }
    }

    fn on_host(&mut self, value: Value) {
        if value.get("denied").and_then(Value::as_bool) == Some(true) {
            self.error = Some(non_empty(
                string_field(&value, "message"),
                "This action requires the local human owner",
            ));
            self.running = false;
            self.stopping = false;
            self.activity = None;
            return;
        }
        let kind = string_field(&value, "type");
        match kind.as_str() {
            "authenticated" => {
                if value.get("ok").and_then(Value::as_bool) == Some(true) {
                    self.authenticated = true;
                    self.connected = true;
                    self.conn_error = None;
                    self.host_send("hello", json!({}));
                } else {
                    self.authenticated = false;
                    self.connected = false;
                    self.conn_error = Some(non_empty(
                        string_field(&value, "error"),
                        "HelmR host rejected authentication",
                    ));
                }
            }
            "hello" => {
                if !self.authenticated {
                    return;
                }
                self.connected = true;
                self.conn_error = None;
                self.engine = string_field(&value, "engine");
                self.engine_label = string_field(&value, "engineLabel");
                if self.engine_label.is_empty() {
                    self.engine_label = "OmO".into();
                }
                self.provider = string_field(&value, "provider");
                self.model = string_field(&value, "model");
                if let Some(project) = value.get("project") {
                    self.project_name = string_field(project, "name");
                    self.project_root = string_field(project, "root");
                }
                self.set_threads(value.get("threads"));
                self.ensure_active_thread();
            }
            "threads" => {
                self.set_threads(value.get("threads"));
                if let Some(project) = value.get("project") {
                    let name = string_field(project, "name");
                    if !name.is_empty() {
                        self.project_name = name;
                    }
                }
                self.ensure_active_thread();
            }
            "threads_changed" => {
                self.set_threads(value.get("threads"));
                if let Some(active) = self.active_thread.clone() {
                    if !self.threads.iter().any(|thread| thread.id == active) {
                        self.active_thread = None;
                        self.messages.clear();
                    }
                }
                self.ensure_active_thread();
            }
            "thread" => {
                if let Some(thread) = value.get("thread") {
                    let id = string_field(thread, "id");
                    if !id.is_empty() {
                        self.active_thread = Some(id.clone());
                        self.messages.clear();
                        self.running = false;
                        self.stopping = false;
                        self.activity = None;
                        self.dialog = None;
                        self.error = None;
                        self.host_send("open_thread", json!({ "threadId": id }));
                    }
                }
            }
            "thread_detail" => {
                if let Some(thread) = value.get("thread") {
                    let id = string_field(thread, "id");
                    if self.active_thread.as_deref() == Some(id.as_str()) {
                        self.messages = parse_messages(thread.get("messages"));
                        self.running = string_field(thread, "status") == "running";
                        if !self.running {
                            self.stopping = false;
                            self.activity = None;
                        }
                    }
                }
            }
            "send_result" => {
                if value.get("ok").and_then(Value::as_bool) == Some(false) {
                    self.error = Some(non_empty(string_field(&value, "error"), "Send failed"));
                    self.running = false;
                    self.activity = None;
                }
            }
            "stop_result" => {
                if value.get("ok").and_then(Value::as_bool) == Some(false) {
                    self.error = Some(non_empty(string_field(&value, "error"), "Stop failed"));
                    self.stopping = false;
                } else if self.running {
                    self.stopping = true;
                    self.activity = Some("Stopping OmO…".into());
                }
            }
            "decide_result" => {
                if value.get("ok").and_then(Value::as_bool) == Some(false) {
                    self.error = Some(non_empty(string_field(&value, "error"), "Decision failed"));
                }
            }
            "event" => {
                let thread_id = string_field(&value, "threadId");
                if self.active_thread.as_deref() == Some(thread_id.as_str()) {
                    if let Some(event) = value.get("event") {
                        self.on_event(event);
                    }
                }
            }
            "error" => {
                self.error = Some(non_empty(string_field(&value, "message"), "Host error"));
            }
            _ => {}
        }
    }

    fn set_threads(&mut self, value: Option<&Value>) {
        let Some(items) = value.and_then(Value::as_array) else { return };
        self.threads = items
            .iter()
            .map(|item| ThreadSummary {
                id: string_field(item, "id"),
                title: non_empty(string_field(item, "title"), "New thread"),
                status: string_field(item, "status"),
                preview: string_field(item, "preview"),
            })
            .collect();
    }

    fn ensure_active_thread(&mut self) {
        let still_there = self
            .active_thread
            .as_ref()
            .is_some_and(|active| self.threads.iter().any(|thread| &thread.id == active));
        if still_there {
            return;
        }
        if let Some(first) = self.threads.first() {
            let id = first.id.clone();
            self.select_thread(&id);
        }
    }

    fn select_thread(&mut self, id: &str) {
        self.active_thread = Some(id.to_string());
        self.messages.clear();
        self.running = false;
        self.stopping = false;
        self.activity = None;
        self.dialog = None;
        self.error = None;
        self.notice = None;
        self.host_send("open_thread", json!({ "threadId": id }));
    }

    fn on_event(&mut self, event: &Value) {
        match string_field(event, "type").as_str() {
            "user_message" => {
                self.messages
                    .push(ChatMessage { role: "user".into(), text: string_field(event, "text") });
                self.running = true;
                self.stopping = false;
                self.dialog = None;
                self.error = None;
                self.notice = None;
                self.activity = Some("Sending to OmO…".into());
            }
            "run_started" => {
                self.running = true;
                self.stopping = false;
                self.error = None;
                self.activity = Some("OmO is thinking…".into());
            }
            "text_delta" => {
                let delta = string_field(event, "delta");
                if delta.is_empty() {
                    return;
                }
                let appended = if let Some(last) = self.messages.last_mut() {
                    if last.role == "assistant" {
                        last.text.push_str(&delta);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !appended {
                    self.messages.push(ChatMessage { role: "assistant".into(), text: delta });
                }
                self.activity = Some("OmO is writing…".into());
            }
            "assistant_final" => {
                let text = string_field(event, "text");
                if text.is_empty() {
                    return;
                }
                let replaced = if let Some(last) = self.messages.last_mut() {
                    if last.role == "assistant" {
                        last.text = text.clone();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !replaced {
                    self.messages.push(ChatMessage { role: "assistant".into(), text });
                }
            }
            "tool_start" => {
                self.activity = Some(format!("Using tool: {}", string_field(event, "name")));
            }
            "tool_end" => {
                self.activity = Some("OmO is thinking…".into());
            }
            "run_finished" => {
                self.running = false;
                self.stopping = false;
                self.activity = None;
                self.dialog = None;
                if string_field(event, "reason") == "stopped" {
                    self.notice = Some("Stopped by you.".into());
                }
            }
            "run_error" => {
                self.running = false;
                self.stopping = false;
                self.activity = None;
                self.error = Some(non_empty(string_field(event, "message"), "OmO failed"));
            }
            "notice" => {
                let text = string_field(event, "text");
                if !text.is_empty() {
                    self.notice = Some(text);
                }
            }
            "dialog" => {
                let options = event
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items.iter().filter_map(Value::as_str).map(str::to_string).collect()
                    })
                    .unwrap_or_default();
                let message = event.get("message").and_then(Value::as_str).map(str::to_string);
                self.dialog = Some(Dialog {
                    id: string_field(event, "dialogId"),
                    method: string_field(event, "method"),
                    title: non_empty(string_field(event, "title"), "Decision needed"),
                    message,
                    options,
                });
                self.activity = Some("Waiting for your decision…".into());
            }
            "dialog_closed" => {
                let id = string_field(event, "dialogId");
                if self.dialog.as_ref().is_some_and(|dialog| dialog.id == id) {
                    self.dialog = None;
                }
            }
            _ => {}
        }
    }

    fn submit(&mut self) {
        if !self.connected || self.running {
            return;
        }
        let text = self.draft.text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(thread_id) = self.active_thread.clone() else { return };
        self.error = None;
        self.notice = None;
        self.host_send("send", json!({ "threadId": thread_id, "text": text }));
        self.draft = TextEdit::new("");
        self.draft_version = self.draft_version.wrapping_add(1);
    }

    fn stop(&mut self) {
        if !self.running || self.stopping {
            return;
        }
        let Some(thread_id) = self.active_thread.clone() else { return };
        self.stopping = true;
        self.activity = Some("Stopping OmO…".into());
        self.host_send("stop", json!({ "threadId": thread_id }));
    }

    fn new_thread(&mut self) {
        if self.connected {
            self.host_send("create_thread", json!({}));
        }
    }

    fn open_thread_click(&mut self, id: &str) {
        if self.active_thread.as_deref() != Some(id) {
            self.select_thread(id);
        }
    }

    fn answer_select(&mut self, option: &str) {
        let Some(dialog) = &self.dialog else { return };
        let id = dialog.id.clone();
        let body = if dialog.method == "confirm" {
            json!({ "dialogId": id, "confirmed": option == "Yes" })
        } else {
            json!({ "dialogId": id, "value": option })
        };
        self.host_send("decide", body);
    }

    fn answer_confirm(&mut self, confirmed: bool) {
        let Some(dialog) = &self.dialog else { return };
        let id = dialog.id.clone();
        self.host_send("decide", json!({ "dialogId": id, "confirmed": confirmed }));
    }

    fn cancel_dialog(&mut self) {
        let Some(dialog) = &self.dialog else { return };
        let id = dialog.id.clone();
        self.host_send("decide", json!({ "dialogId": id, "cancelled": true }));
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn non_empty(value: String, fallback: &str) -> String {
    if value.is_empty() { fallback.to_string() } else { value }
}

fn parse_messages(value: Option<&Value>) -> Vec<ChatMessage> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| ChatMessage {
                    role: string_field(item, "role"),
                    text: string_field(item, "text"),
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Host connection

fn connect_loop(addr: String, handle: AppHandle<UiState>) {
    for _ in 0..600 {
        match TcpStream::connect(&addr) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let attached = stream.try_clone().ok();
                let _ = handle.update(move |state: &mut UiState, _tx: &mut Tx| {
                    state.on_connected(stream, attached);
                });
                return;
            }
            Err(error) => {
                let message = format!("Cannot reach HelmR host at {addr}: {error}");
                let _ = handle.update(move |state: &mut UiState, _tx: &mut Tx| {
                    if !state.connected {
                        state.conn_error = Some(message);
                    }
                });
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let message = format!("Gave up connecting to HelmR host at {addr}");
    let _ = handle.update(move |state: &mut UiState, _tx: &mut Tx| {
        if !state.connected {
            state.conn_error = Some(message);
        }
    });
}

impl UiState {
    fn on_connected(&mut self, reader: TcpStream, writer: Option<TcpStream>) {
        let Some(writer) = writer else {
            self.conn_error = Some("Could not split the host socket".into());
            return;
        };
        self.writer = Some(Arc::new(Mutex::new(writer)));
        self.authenticated = false;
        self.connected = false;
        self.conn_error = None;
        let handle = self.handle.clone();
        std::thread::spawn(move || read_loop(reader, handle));
        let token = self.token.clone();
        self.host_send("authenticate", json!({ "token": token }));
    }
}

fn read_loop(reader: TcpStream, handle: AppHandle<UiState>) {
    for line in BufReader::new(reader).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(value) => {
                let _ =
                    handle.update(move |state: &mut UiState, _tx: &mut Tx| state.on_host(value));
            }
            Err(error) => {
                let message = format!("Host sent invalid JSON: {error}");
                let _ = handle
                    .update(move |state: &mut UiState, _tx: &mut Tx| state.error = Some(message));
            }
        }
    }
    let _ = handle.update(|state: &mut UiState, _tx: &mut Tx| {
        state.connected = false;
        state.writer = None;
        state.running = false;
        state.stopping = false;
        state.activity = None;
        state.conn_error = Some(format!("Disconnected from HelmR host at {}", state.host_addr));
    });
}

// ---------------------------------------------------------------------------------------------
// View

struct Palette {
    bg: Color,
    sidebar: Color,
    card: Color,
    border: Color,
    text: Color,
    muted: Color,
    accent: Color,
    ok: Color,
    danger: Color,
    user_bubble: Color,
}

fn palette() -> Palette {
    let theme = tok::theme(true);
    Palette {
        bg: theme.bg,
        sidebar: theme.card,
        card: theme.card,
        border: theme.card_border,
        text: theme.text,
        muted: theme.text_secondary,
        accent: tok::accent(0, true),
        ok: Color::srgb_u8(0x3f, 0xb9, 0x50),
        danger: Color::srgb_u8(0xe0, 0x5a, 0x5a),
        user_bubble: tok::accent(0, true),
    }
}

fn view(state: &UiState, _cx: &mut Cx<UiState>) -> El {
    let p = palette();
    row().w_full().h_full().fill(p.bg).child(sidebar(state, &p)).child(main_column(state, &p))
}

fn sidebar(state: &UiState, p: &Palette) -> El {
    let brand = row()
        .w_full()
        .items_center()
        .gap(10.0)
        .child(
            el().w(36.0).h(36.0).radius(10.0).fill(p.bg).border(1.0, p.border).center().child(
                col()
                    .items_center()
                    .gap(1.0)
                    .child(text("H").font(TextStyle::new(17.0, 800.0)).color(p.text))
                    .child(el().w(10.0).h(2.0).radius(1.0).fill(p.accent)),
            ),
        )
        .child(
            col()
                .gap(1.0)
                .child(text("Helmr").font(TextStyle::new(17.0, 700.0)).color(p.text))
                .child(text("OmO on a Rust host").font(TextStyle::new(11.0, 500.0)).color(p.muted)),
        );

    let project = col()
        .w_full()
        .gap(2.0)
        .px(10.0)
        .py(8.0)
        .radius(9.0)
        .fill(p.card)
        .border(1.0, p.border)
        .child(text("LOCAL PROJECT").font(TextStyle::new(9.0, 700.0)).color(p.muted))
        .child(text(state.project_name.clone()).font(TextStyle::new(13.0, 600.0)).color(p.text));

    let new_thread = el()
        .key("new-thread")
        .role("button")
        .label("New thread")
        .px(9.0)
        .py(4.0)
        .radius(7.0)
        .fill(p.card)
        .border(1.0, p.border)
        .on_press(|state: &mut UiState, _tx: &mut Tx| state.new_thread())
        .child(text("+ New").font(TextStyle::new(11.0, 600.0)).color(p.muted));

    let threads_title = row()
        .w_full()
        .items_center()
        .justify_between()
        .child(text("THREADS").font(TextStyle::new(9.0, 700.0)).color(p.muted))
        .child(new_thread);

    let mut threads = col().w_full().gap(5.0);
    if state.threads.is_empty() {
        threads =
            threads.child(text("No threads yet").font(TextStyle::new(12.0, 400.0)).color(p.muted));
    }
    for thread in &state.threads {
        let active = state.active_thread.as_deref() == Some(thread.id.as_str());
        let running = thread.status == "running";
        let id = thread.id.clone();
        let preview = if !thread.preview.is_empty() {
            thread.preview.clone()
        } else if running {
            "Running…".into()
        } else {
            "No messages yet".into()
        };
        let item = col()
            .key(format!("thread-{}", thread.id))
            .role("button")
            .label(format!("{} thread", thread.title))
            .w_full()
            .gap(3.0)
            .px(10.0)
            .py(8.0)
            .radius(9.0)
            .fill(if active { p.bg } else { Color::TRANSPARENT })
            .border(if active { 1.0 } else { 0.0 }, p.border)
            .on_press(move |state: &mut UiState, _tx: &mut Tx| state.open_thread_click(&id))
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(7.0)
                    .child(el().w(17.0).h(17.0).pixels(&state.icon))
                    .child(
                        text(thread.title.clone())
                            .font(TextStyle::new(13.0, if active { 600.0 } else { 500.0 }))
                            .color(p.text)
                            .wrap()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(el().w(6.0).h(6.0).radius(3.0).fill(if running {
                        p.accent
                    } else {
                        Color::TRANSPARENT
                    })),
            )
            .child(text(preview).font(TextStyle::new(11.0, 400.0)).color(p.muted).wrap());
        threads = threads.child(item);
    }

    let (status_color, status_text) = if state.connected {
        (p.ok, format!("Host connected · {}", state.host_addr))
    } else {
        (
            p.danger,
            state
                .conn_error
                .clone()
                .unwrap_or_else(|| format!("Waiting for host at {}", state.host_addr)),
        )
    };
    let status = row()
        .w_full()
        .items_center()
        .gap(7.0)
        .child(el().w(7.0).h(7.0).radius(3.5).fill(status_color))
        .child(text(status_text).font(TextStyle::new(10.5, 500.0)).color(p.muted).wrap());

    col()
        .w(288.0)
        .h_full()
        .fill(p.sidebar)
        .px(16.0)
        .py(16.0)
        .gap(14.0)
        .child(brand)
        .child(project)
        .child(threads_title)
        .child(threads)
        .child(el().grow(1.0))
        .child(status)
}

fn main_column(state: &UiState, p: &Palette) -> El {
    let title = state
        .threads
        .iter()
        .find(|thread| state.active_thread.as_deref() == Some(thread.id.as_str()))
        .map(|thread| thread.title.clone())
        .unwrap_or_else(|| "Helmr".into());
    let running = state.threads.iter().any(|thread| {
        state.active_thread.as_deref() == Some(thread.id.as_str()) && thread.status == "running"
    });
    let engine_chip = row()
        .items_center()
        .gap(6.0)
        .px(10.0)
        .py(6.0)
        .radius(999.0)
        .fill(p.card)
        .border(1.0, p.border)
        .child(el().w(17.0).h(17.0).pixels(&state.icon))
        .child(
            text(format!("{} · {}", state.engine_label, state.engine))
                .font(TextStyle::new(11.0, 600.0))
                .color(p.text),
        );

    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .px(28.0)
        .py(16.0)
        .gap(16.0)
        .child(
            col()
                .gap(2.0)
                .child(text(title).font(TextStyle::new(17.0, 650.0)).color(p.text))
                .child(
                    text(if running { "OmO turn in progress" } else { "Conversation" })
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.muted),
                ),
        )
        .child(engine_chip);

    let stream = conversation(state, p);

    let mut bottom = col().w_full().gap(10.0).px(24.0).pb(20.0);
    if let Some(error) = &state.error {
        bottom = bottom.child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .px(12.0)
                .py(9.0)
                .radius(10.0)
                .fill(p.card)
                .border(1.0, p.danger)
                .child(el().w(7.0).h(7.0).radius(3.5).fill(p.danger))
                .child(text(error.clone()).font(TextStyle::new(12.0, 500.0)).color(p.text).wrap()),
        );
    }
    if let Some(dialog) = &state.dialog {
        bottom = bottom.child(dialog_card(dialog, p));
    }
    if let Some(notice) = &state.notice {
        bottom = bottom.child(
            text(notice.clone())
                .font(TextStyle::new(11.0, 500.0))
                .color(p.muted)
                .wrap()
                .max_w(860.0),
        );
    }
    bottom = bottom.child(composer(state, p));

    col()
        .w_full()
        .h_full()
        .grow(1.0)
        .min_w(0.0)
        .fill(p.bg)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(stream)
        .child(bottom)
}

fn conversation(state: &UiState, p: &Palette) -> El {
    let mut stream = col().w_full().gap(14.0).px(28.0).py(22.0);
    if state.messages.is_empty() {
        let waiting = !state.connected;
        let title = if waiting { "Waiting for HelmR host" } else { "Start a turn with OmO" };
        let subtitle = if waiting {
            state.conn_error.clone().unwrap_or_else(|| format!("Trying {}…", state.host_addr))
        } else if state.engine == "fixture" {
            "Fixture engine: proves the Rune UI ↔ localhost JSON host transport without a model call.".into()
        } else {
            "The HelmR Rust host owns this thread and streams the real OmO engine from an isolated temp config.".into()
        };
        let empty = col()
            .w_full()
            .py(110.0)
            .items_center()
            .gap(10.0)
            .child(
                el().w(56.0)
                    .h(56.0)
                    .radius(16.0)
                    .fill(p.card)
                    .border(1.0, p.border)
                    .center()
                    .child(el().w(36.0).h(36.0).pixels(&state.icon)),
            )
            .child(text(title).font(TextStyle::new(17.0, 650.0)).color(p.text))
            .child(
                text(subtitle).font(TextStyle::new(12.5, 400.0)).color(p.muted).wrap().max_w(520.0),
            );
        return scroll_viewport(stream.child(empty));
    }
    for message in &state.messages {
        stream = stream.child(message_row(state, message, p));
    }
    let last_is_assistant =
        state.messages.last().is_some_and(|message| message.role == "assistant");
    if state.running && !last_is_assistant {
        let label = state.activity.clone().unwrap_or_else(|| "OmO is thinking…".into());
        stream = stream.child(assistant_row(state, &label, p));
    } else if state.running && state.activity.is_some() {
        stream = stream.child(activity_row(state.activity.as_deref().unwrap_or(""), p));
    }
    scroll_viewport(stream)
}

fn scroll_viewport(content: El) -> El {
    col()
        .key("conversation")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::stick_bottom())
        .child(content)
}

fn message_row(state: &UiState, message: &ChatMessage, p: &Palette) -> El {
    if message.role == "user" {
        return row().w_full().justify_end().child(
            col().max_w(600.0).px(14.0).py(10.0).radius(14.0).fill(p.user_bubble).child(
                text(message.text.clone())
                    .font(TextStyle::new(14.0, 450.0))
                    .color(Color::WHITE)
                    .wrap()
                    .selectable(true),
            ),
        );
    }
    assistant_row(state, &message.text, p)
}

fn assistant_row(state: &UiState, body: &str, p: &Palette) -> El {
    let shown = if body.is_empty() { "…".to_string() } else { body.to_string() };
    row()
        .w_full()
        .items_start()
        .gap(10.0)
        .child(
            el().w(28.0)
                .h(28.0)
                .radius(9.0)
                .fill(p.card)
                .border(1.0, p.border)
                .center()
                .child(el().w(19.0).h(19.0).pixels(&state.icon)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .max_w(720.0)
                .gap(3.0)
                .child(text("OmO").font(TextStyle::new(11.0, 700.0)).color(p.muted))
                .child(
                    text(shown)
                        .font(TextStyle::new(14.0, 400.0))
                        .color(p.text)
                        .wrap()
                        .selectable(true),
                ),
        )
}

fn activity_row(label: &str, p: &Palette) -> El {
    row()
        .w_full()
        .items_center()
        .gap(7.0)
        .px(38.0)
        .child(el().w(6.0).h(6.0).radius(3.0).fill(p.accent))
        .child(text(label.to_string()).font(TextStyle::new(11.5, 500.0)).color(p.muted))
}

fn dialog_card(dialog: &Dialog, p: &Palette) -> El {
    let mut card = col()
        .w_full()
        .gap(10.0)
        .px(14.0)
        .py(12.0)
        .radius(12.0)
        .fill(p.card)
        .border(1.0, p.accent)
        .child(text(dialog.title.clone()).font(TextStyle::new(13.5, 650.0)).color(p.text).wrap());
    if let Some(message) = &dialog.message {
        card = card
            .child(text(message.clone()).font(TextStyle::new(12.0, 400.0)).color(p.muted).wrap());
    }
    let mut actions = row().w_full().items_center().gap(8.0);
    if dialog.method == "confirm" {
        let allow = el()
            .key("dialog-yes")
            .role("button")
            .label("Approve")
            .px(12.0)
            .py(7.0)
            .radius(8.0)
            .fill(p.accent)
            .on_press(|state: &mut UiState, _tx: &mut Tx| state.answer_confirm(true))
            .child(text("Approve").font(TextStyle::new(12.0, 600.0)).color(Color::WHITE));
        let deny = el()
            .key("dialog-no")
            .role("button")
            .label("Deny")
            .px(12.0)
            .py(7.0)
            .radius(8.0)
            .fill(p.bg)
            .border(1.0, p.border)
            .on_press(|state: &mut UiState, _tx: &mut Tx| state.answer_confirm(false))
            .child(text("Deny").font(TextStyle::new(12.0, 600.0)).color(p.text));
        actions = actions.child(allow).child(deny);
    } else if !dialog.options.is_empty() {
        for (index, option) in dialog.options.iter().enumerate() {
            let value = option.clone();
            let primary = index == 0;
            let button = el()
                .key(format!("dialog-option-{index}"))
                .role("button")
                .label(option.clone())
                .px(12.0)
                .py(7.0)
                .radius(8.0)
                .fill(if primary { p.accent } else { p.bg })
                .border(1.0, p.border)
                .on_press(move |state: &mut UiState, _tx: &mut Tx| state.answer_select(&value))
                .child(text(option.clone()).font(TextStyle::new(12.0, 600.0)).color(if primary {
                    Color::WHITE
                } else {
                    p.text
                }));
            actions = actions.child(button);
        }
    }
    let cancel = el()
        .key("dialog-cancel")
        .role("button")
        .label("Dismiss")
        .px(12.0)
        .py(7.0)
        .radius(8.0)
        .fill(Color::TRANSPARENT)
        .border(1.0, p.border)
        .on_press(|state: &mut UiState, _tx: &mut Tx| state.cancel_dialog())
        .child(text("Dismiss").font(TextStyle::new(12.0, 500.0)).color(p.muted));
    card.child(actions.child(cancel))
}

fn composer(state: &UiState, p: &Palette) -> El {
    let _ = state.draft_version;
    let field = text_input(&state.draft, TextStyle::new(15.0, 400.0))
        .key("composer-input")
        .label("Message OmO")
        .w_full()
        .h(46.0)
        .px(12.0)
        .py(10.0)
        .color(p.text)
        .placeholder("Ask OmO…", p.muted)
        .on_edit(|state: &mut UiState| &mut state.draft)
        .on_input_change(|state: &mut UiState, _tx: &mut Tx| {
            state.draft_version = state.draft_version.wrapping_add(1);
        })
        .on_submit(|state: &mut UiState, _tx: &mut Tx| state.submit());

    let can_send = state.connected && !state.running && !state.draft.text.trim().is_empty();
    let send = el()
        .key("send-button")
        .role("button")
        .label("Send")
        .px(15.0)
        .py(8.0)
        .radius(9.0)
        .fill(if can_send { p.accent } else { p.sidebar })
        .border(1.0, p.border)
        .on_press(|state: &mut UiState, _tx: &mut Tx| state.submit())
        .child(text("Send").font(TextStyle::new(13.0, 650.0)).color(if can_send {
            Color::WHITE
        } else {
            p.muted
        }));

    let mut actions = row().items_center().gap(8.0);
    if state.running {
        let stop = el()
            .key("stop-button")
            .role("button")
            .label("Stop")
            .px(15.0)
            .py(8.0)
            .radius(9.0)
            .fill(p.sidebar)
            .border(1.0, p.danger)
            .on_press(|state: &mut UiState, _tx: &mut Tx| state.stop())
            .child(
                text(if state.stopping { "Stopping…" } else { "Stop" })
                    .font(TextStyle::new(13.0, 650.0))
                    .color(p.danger),
            );
        actions = actions.child(stop);
    }
    actions = actions.child(send);

    let agent_badge = row()
        .items_center()
        .gap(7.0)
        .child(el().w(18.0).h(18.0).pixels(&state.icon))
        .child(text("OmO").font(TextStyle::new(12.0, 700.0)).color(p.text))
        .child(
            text(format!("{}/{}", state.provider, state.model))
                .font(TextStyle::new(11.0, 450.0))
                .color(p.muted),
        );

    col()
        .w_full()
        .radius(16.0)
        .fill(p.card)
        .border(1.0, p.border)
        .px(12.0)
        .py(11.0)
        .gap(9.0)
        .child(field)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(10.0)
                .child(agent_badge)
                .child(actions),
        )
}
