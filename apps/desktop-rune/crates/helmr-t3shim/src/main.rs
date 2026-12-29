//! A minimal T3-RPC compatible local adapter backed by `helmr-host`.
//!
//! The real T3 Code Rune UI (`t3-store`, `t3-sidebar`, `t3-timeline`, `t3-composer`, ...) speaks
//! Effect RPC over a WebSocket and signs in through three small HTTP endpoints. This binary serves
//! those endpoints on localhost and translates the handful of orchestration calls the main UI
//! needs into the JSONL protocol of `helmr-host`, which owns thread state and runs the real OmO
//! engine. It is a side-by-side HelmR adapter: no T3 Node server is started or changed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use helmr_t3shim::diff_page::{build_pr_diff_page, diff_route_request};
use serde_json::{Value, json};
use tungstenite::Message;

const ENV_ID: &str = "helmr-host";
const HISTORY_WINDOW: usize = 8;
const PROJECT_ID: &str = "helmr-project";
const OMO: &str = "omo";

// ---------------------------------------------------------------------------------------------
// Options and entry point

struct Opts {
    addr: String,
    host_addr: String,
    token: String,
    host_token: String,
    exit_on_stdin_eof: bool,
}

fn print_help() {
    println!(
        "helmr-t3shim — T3-RPC compatible localhost adapter for helmr-host\n\n\
         USAGE:\n  helmr-t3shim --host-addr 127.0.0.1:PORT [--addr 127.0.0.1:PORT] [--token TOKEN] [--exit-on-stdin-eof]\n\n\
         OPTIONS:\n  --host-addr ADDR       helmr-host TCP JSONL address (required)\n  --addr ADDR            localhost address to serve HTTP + WebSocket (default 127.0.0.1:0)\n  --token TOKEN          bearer/ticket token accepted by the adapter (required; or HELMR_T3_TOKEN)\n  --exit-on-stdin-eof    exit when stdin closes (app shutdown)\n  -h, --help             show this help\n\n\
         ENV:\n  HELMR_T3_TOKEN         adapter token (required when --token is absent)\n  HELMR_HOST_TOKEN       host connection token (required; human owner role)"
    );
}

fn resolve_adapter_token(flag: Option<String>, env: Option<String>) -> Result<String, String> {
    let candidate =
        flag.or(env).map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
    candidate
        .ok_or_else(|| "an adapter token is required via --token or HELMR_T3_TOKEN".to_string())
}

fn resolve_host_token_env(env: Option<String>) -> Result<String, String> {
    env.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "a host token is required via HELMR_HOST_TOKEN".to_string())
}

fn args_request_help(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

fn parse_args_from(
    raw_args: Vec<String>,
    t3_env: Option<String>,
    host_env: Option<String>,
) -> Result<Opts, String> {
    let host_token = resolve_host_token_env(host_env)?;
    let mut opts = Opts {
        addr: "127.0.0.1:0".into(),
        host_addr: String::new(),
        token: String::new(),
        host_token,
        exit_on_stdin_eof: false,
    };
    let mut args = raw_args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => opts.addr = args.next().ok_or("--addr needs a value")?,
            "--host-addr" => opts.host_addr = args.next().ok_or("--host-addr needs a value")?,
            "--token" => opts.token = args.next().ok_or("--token needs a value")?,
            "--exit-on-stdin-eof" => opts.exit_on_stdin_eof = true,
            "-h" | "--help" => return Err("--help".into()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if opts.host_addr.trim().is_empty() {
        return Err("--host-addr is required".into());
    }
    let flag = if opts.token.trim().is_empty() { None } else { Some(opts.token) };
    opts.token = resolve_adapter_token(flag, t3_env)?;
    Ok(opts)
}

fn parse_args() -> Result<Opts, String> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if args_request_help(&raw_args) {
        print_help();
        std::process::exit(0);
    }
    parse_args_from(
        raw_args,
        std::env::var("HELMR_T3_TOKEN").ok(),
        std::env::var("HELMR_HOST_TOKEN").ok(),
    )
}

fn main() {
    let opts = match parse_args() {
        Ok(opts) => opts,
        Err(error) => {
            eprintln!("helmr-t3shim: {error}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(opts) {
        eprintln!("helmr-t3shim: {error}");
        std::process::exit(1);
    }
}

fn run(opts: Opts) -> Result<(), String> {
    let host_stream = TcpStream::connect(&opts.host_addr).map_err(|error| {
        format!("could not connect to helmr-host at {}: {error}", opts.host_addr)
    })?;
    let _ = host_stream.set_nodelay(true);
    let mut reader = BufReader::new(
        host_stream
            .try_clone()
            .map_err(|error| format!("could not clone helmr-host socket: {error}"))?,
    );
    let mut first = String::new();
    reader
        .read_line(&mut first)
        .map_err(|error| format!("could not read helmr-host hello: {error}"))?;
    let hello: Value = serde_json::from_str(first.trim())
        .map_err(|error| format!("invalid helmr-host hello: {error}"))?;
    if hello.get("type").and_then(Value::as_str) != Some("hello") {
        return Err(format!("helmr-host did not send hello: {first}"));
    }
    let host = Arc::new(Host::new(&host_stream)?);
    let state = Arc::new(Mutex::new(ShimState::new(&hello, &opts.token)));

    {
        let host = Arc::clone(&host);
        let state = Arc::clone(&state);
        std::thread::Builder::new()
            .name("helmr-host-reader".into())
            .spawn(move || host_reader(reader, host, state))
            .map_err(|error| format!("could not start host reader: {error}"))?;
    }
    authenticate_host(&host, &opts.host_token)?;
    let full_hello = host.call(json!({ "type": "hello" }))?;
    state.lock().unwrap_or_else(PoisonError::into_inner).apply_hello(&full_hello);
    {
        let host = Arc::clone(&host);
        let state = Arc::clone(&state);
        let _ = std::thread::Builder::new().name("helmr-dori-status".into()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                poll_dori_status(&state, &host);
            }
        });
    }

    let listener = TcpListener::bind(&opts.addr)
        .map_err(|error| format!("could not bind {}: {error}", opts.addr))?;
    let local = listener
        .local_addr()
        .map_err(|error| format!("could not read listener address: {error}"))?;
    println!("helmr-t3shim listening on http://{local}");
    let _ = std::io::stdout().flush();

    if opts.exit_on_stdin_eof {
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match std::io::stdin().read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            std::process::exit(0);
        });
    }

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state = Arc::clone(&state);
                let host = Arc::clone(&host);
                std::thread::spawn(move || {
                    if let Err(error) = handle_http(stream, state, host) {
                        eprintln!("helmr-t3shim: connection error: {error}");
                    }
                });
            }
            Err(error) => eprintln!("helmr-t3shim: accept error: {error}"),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// helmr-host client

struct Host {
    writer: Mutex<TcpStream>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    next_id: AtomicU64,
}

impl Host {
    fn new(stream: &TcpStream) -> Result<Self, String> {
        Ok(Self {
            writer: Mutex::new(
                stream
                    .try_clone()
                    .map_err(|error| format!("could not clone host writer: {error}"))?,
            ),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        })
    }

    fn call(&self, mut request: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        request["id"] = json!(id);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap_or_else(PoisonError::into_inner).insert(id, tx);
        {
            let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
            let mut line = request.to_string();
            line.push('\n');
            if let Err(error) = writer.write_all(line.as_bytes()).and_then(|_| writer.flush()) {
                self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                return Err(format!("could not write to helmr-host: {error}"));
            }
        }
        match rx.recv_timeout(Duration::from_secs(25)) {
            Ok(value) => {
                let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
                let denied = value.get("denied").and_then(Value::as_bool) == Some(true);
                if kind == "error" || kind == "git_permission_denied" || denied {
                    let reason = value.get("reason").and_then(Value::as_str).unwrap_or("");
                    let message = value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused the request");
                    if reason.is_empty() {
                        Err(message.to_string())
                    } else {
                        Err(format!("{reason}: {message}"))
                    }
                } else {
                    Ok(value)
                }
            }
            Err(_) => {
                self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                Err("helmr-host did not answer in time".into())
            }
        }
    }
}

fn host_reader(reader: BufReader<TcpStream>, host: Arc<Host>, state: Arc<Mutex<ShimState>>) {
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            let waiting = host.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
            if let Some(tx) = waiting {
                let _ = tx.send(value);
                continue;
            }
        }
        if value.get("type").and_then(Value::as_str) == Some("terminal_event")
            && value.get("event").and_then(|event| event.get("type")).and_then(Value::as_str)
                == Some("resync")
        {
            let thread_id = value.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
            let terminal_id =
                value.get("terminalId").and_then(Value::as_str).unwrap_or("").to_string();
            spawn_terminal_resync(Arc::clone(&host), Arc::clone(&state), thread_id, terminal_id);
            continue;
        }
        let frames = {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.on_host_push(&value);
            state.take_frames()
        };
        deliver(frames);
    }
    eprintln!("helmr-t3shim: helmr-host connection closed");
}

fn deliver(frames: Vec<(mpsc::Sender<Value>, Value)>) {
    for (tx, frame) in frames {
        let _ = tx.send(frame);
    }
}

fn spawn_terminal_resync(
    host: Arc<Host>,
    state: Arc<Mutex<ShimState>>,
    thread_id: String,
    terminal_id: String,
) {
    let key = (thread_id.clone(), terminal_id.clone());
    let pending_key = format!("{thread_id}\u{1f}{terminal_id}");
    {
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.terminal_resyncs.insert(key.clone()) {
            return;
        }
        if guard.pending_terminal.contains_key(&pending_key) {
            guard.terminal_resyncs.remove(&key);
            return;
        }
        guard.pending_terminal.insert(pending_key.clone(), Vec::new());
    }
    std::thread::spawn(move || {
        let request = json!({
            "type": "terminal_attach",
            "threadId": thread_id,
            "terminalId": terminal_id,
            "cols": 80,
            "rows": 24,
            "restartIfNotRunning": false,
            "resume": false,
        });
        let result = host.call(request);
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        let buffered = guard.pending_terminal.remove(&pending_key).unwrap_or_default();
        guard.terminal_resyncs.remove(&key);
        match result {
            Ok(reply) => {
                let snapshot = reply
                    .get("event")
                    .cloned()
                    .filter(|event| event.get("type").and_then(Value::as_str) == Some("snapshot"));
                if let Some(snapshot) = snapshot {
                    let snapshot_sequence = snapshot
                        .get("snapshot")
                        .and_then(|snapshot| snapshot.get("sequence"))
                        .and_then(Value::as_u64);
                    guard.deliver_terminal(&thread_id, &terminal_id, snapshot);
                    for event in buffered {
                        let covered = snapshot_sequence.is_some_and(|sequence| {
                            event.get("type").and_then(Value::as_str) == Some("output")
                                && event
                                    .get("sequence")
                                    .and_then(Value::as_u64)
                                    .is_some_and(|event_sequence| event_sequence <= sequence)
                        });
                        if !covered {
                            guard.deliver_terminal(&thread_id, &terminal_id, event);
                        }
                    }
                } else {
                    eprintln!(
                        "helmr-t3shim: terminal resync attach returned no snapshot thread={thread_id} terminal={terminal_id}"
                    );
                    for event in buffered {
                        guard.deliver_terminal(&thread_id, &terminal_id, event);
                    }
                }
            }
            Err(error) => {
                eprintln!(
                    "helmr-t3shim: terminal resync attach failed thread={thread_id} terminal={terminal_id}: {error}"
                );
                for event in buffered {
                    guard.deliver_terminal(&thread_id, &terminal_id, event);
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------
// HTTP + WebSocket transport

struct PrefixedStream {
    prefix: Cursor<Vec<u8>>,
    inner: TcpStream,
}

impl Read for PrefixedStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.prefix.read(buf)?;
        if n > 0 { Ok(n) } else { self.inner.read(buf) }
    }
}

impl Write for PrefixedStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn authenticate_host(host: &Host, token: &str) -> Result<(), String> {
    let reply = host.call(json!({"type": "authenticate", "token": token}))?;
    let ok = reply.get("type").and_then(Value::as_str) == Some("authenticated")
        && reply.get("ok").and_then(Value::as_bool) == Some(true);
    if ok {
        Ok(())
    } else {
        let reason = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("host did not authenticate the shim token");
        Err(format!("helmr-host rejected the host token: {reason}"))
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.is_empty() || left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode(value))
    })
}

fn host_is_loopback(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else { return false };
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        host
    } else if let Some((host, port)) = trimmed.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
            return false;
        }
        host
    } else {
        trimmed
    };
    if host_only.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host_only.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

fn origin_is_loopback(value: &str) -> bool {
    let Some((scheme, rest)) = value.trim().split_once("://") else { return false };
    if scheme.is_empty() {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    host_is_loopback(authority)
}

fn bearer_authorized(headers: &HashMap<String, String>, state: &Mutex<ShimState>) -> bool {
    let Some(value) = headers.get("authorization") else { return false };
    let presented =
        value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("bearer ")).unwrap_or("");
    if presented.is_empty() {
        return false;
    }
    let token = state.lock().unwrap_or_else(PoisonError::into_inner).token.clone();
    constant_time_eq(token.as_bytes(), presented.as_bytes())
}

fn is_supported_runtime_mode(mode: &str) -> bool {
    matches!(mode, "approval-required" | "auto-accept-edits" | "auto" | "full-access")
}

fn raster_mime(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/bmp" | "image/x-ms-bmp" => Some("image/bmp"),
        _ => None,
    }
}

fn magic_matches_mime(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        "image/bmp" => bytes.starts_with(b"BM"),
        _ => false,
    }
}

fn content_disposition(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') { ch } else { '_' }
        })
        .take(80)
        .collect();
    let trimmed = sanitized.trim().trim_matches('.');
    let safe = if trimmed.is_empty() { "attachment" } else { trimmed };
    format!("inline; filename=\"{safe}\"")
}

fn random_hex(bytes: usize) -> Result<String, String> {
    random_hex_from(bytes, fill_random)
}

fn random_hex_from(
    bytes: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<(), String>,
) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    fill(&mut buf)?;
    if buf.iter().all(|byte| *byte == 0) {
        return Err("random source returned all-zero bytes".into());
    }
    Ok(buf.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(windows)]
fn fill_random(bytes: &mut [u8]) -> Result<(), String> {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(format!("BCryptGenRandom failed with status {status:#x}"));
    }
    Ok(())
}

#[cfg(unix)]
fn fill_random(bytes: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|error| format!("cannot open /dev/urandom: {error}"))?;
    file.read_exact(bytes).map_err(|error| format!("cannot read /dev/urandom: {error}"))
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

const SECURITY_HEADERS: &str = "X-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'; sandbox\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\n";

fn respond_raw(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{SECURITY_HEADERS}{extra_headers}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn respond_json(stream: &mut TcpStream, status: &str, body: &Value) {
    respond_raw(stream, status, "application/json", "", body.to_string().as_bytes());
}

fn respond_text(stream: &mut TcpStream, status: &str, body: &str) {
    respond_raw(stream, status, "text/plain; charset=utf-8", "", body.as_bytes());
}

fn respond_unauthorized(stream: &mut TcpStream, body: &str) {
    respond_raw(
        stream,
        "401 Unauthorized",
        "text/plain; charset=utf-8",
        "WWW-Authenticate: Bearer\r\n",
        body.as_bytes(),
    );
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 63) as usize] as char } else { '=' });
    }
    out
}

fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    if clean.len() % 4 != 0 {
        return Err("invalid base64 length".into());
    }
    let value = |byte: u8| -> Result<u8, String> {
        match byte {
            b'A'..=b'Z' => Ok(byte - b'A'),
            b'a'..=b'z' => Ok(byte - b'a' + 26),
            b'0'..=b'9' => Ok(byte - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 character".into()),
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks_exact(4) {
        let a = value(chunk[0])? as u32;
        let b = value(chunk[1])? as u32;
        let c = if chunk[2] == b'=' { 0 } else { value(chunk[2])? as u32 };
        let d = if chunk[3] == b'=' { 0 } else { value(chunk[3])? as u32 };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 255) as u8);
        if chunk[2] != b'=' {
            out.push(((triple >> 8) & 255) as u8);
        }
        if chunk[3] != b'=' {
            out.push((triple & 255) as u8);
        }
    }
    Ok(out)
}

fn respond_bytes(
    stream: &mut TcpStream,
    status: &str,
    mime: &str,
    disposition: &str,
    bytes: &[u8],
) {
    let extra = format!("Content-Disposition: {disposition}\r\n");
    respond_raw(stream, status, mime, &extra, bytes);
}

const MAX_HTTP_REQUEST: usize = 12 * 1024 * 1024;

fn handle_http(
    mut stream: TcpStream,
    state: Arc<Mutex<ShimState>>,
    host: Arc<Host>,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(at) = find_subsequence(&buf, b"\r\n\r\n") {
            break at + 4;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_ascii_uppercase();
    let target = parts.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or(target);
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length: usize =
        headers.get("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
    let total = head_end + content_length;
    while buf.len() < total {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_HTTP_REQUEST {
            respond_text(&mut stream, "413 Payload Too Large", "request too large");
            return Ok(());
        }
    }

    if !headers.get("host").is_some_and(|host| host_is_loopback(host)) {
        respond_text(&mut stream, "400 Bad Request", "Host header must name a loopback address");
        return Ok(());
    }
    if let Some(origin) = headers.get("origin")
        && !origin_is_loopback(origin)
    {
        respond_text(&mut stream, "403 Forbidden", "Origin header must be a loopback origin");
        return Ok(());
    }
    let protected_route = path == "/api/pull-requests/diff"
        || (path.starts_with("/api/orchestration/threads/") && path.ends_with("/history"))
        || (path.starts_with("/helmr/attachments/")
            && (path.ends_with("/upload") || path.ends_with("/content")));
    if protected_route && !bearer_authorized(&headers, &state) {
        respond_unauthorized(&mut stream, "missing or invalid bearer token");
        return Ok(());
    }

    let query = target.split_once('?').map(|(_, query)| query).unwrap_or("");
    let upgrade =
        headers.get("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    if path == "/ws" && upgrade {
        let ticket = query_param(query, "wsTicket").unwrap_or_default();
        let ticket_ok = {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            match state.tickets.remove(&ticket) {
                Some(expires_at) => expires_at >= now_ms(),
                None => false,
            }
        };
        if !ticket_ok {
            respond_text(&mut stream, "401 Unauthorized", "missing or invalid websocket ticket");
            return Ok(());
        }
        let _ = stream.set_read_timeout(None);
        let prefixed = PrefixedStream { prefix: Cursor::new(buf), inner: stream };
        match tungstenite::accept(prefixed) {
            Ok(websocket) => {
                let client_id = {
                    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.register_client()
                };
                eprintln!("helmr-t3shim: websocket client {client_id} connected");
                let result = websocket_loop(websocket, client_id, Arc::clone(&state), host);
                {
                    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.clients.retain(|client| client.id != client_id);
                }
                eprintln!("helmr-t3shim: websocket client {client_id} closed");
                return result;
            }
            Err(error) => {
                eprintln!("helmr-t3shim: websocket handshake failed: {error}");
                return Ok(());
            }
        }
    }

    match (method.as_str(), path) {
        ("GET", "/.well-known/t3/environment") => {
            respond_json(
                &mut stream,
                "200 OK",
                &json!({
                    "environmentId": ENV_ID,
                    "label": "Helmr Host",
                    "orchestrationProtocolVersion": 2
                }),
            );
        }
        ("POST", "/oauth/token") => {
            let body_end = total.min(buf.len());
            let body = String::from_utf8_lossy(&buf[head_end..body_end]);
            let credential = body
                .split('&')
                .find_map(|pair| {
                    let (key, value) = pair.split_once('=')?;
                    (key == "subject_token").then(|| percent_decode(value))
                })
                .unwrap_or_default();
            let token = state.lock().unwrap_or_else(PoisonError::into_inner).token.clone();
            if constant_time_eq(token.as_bytes(), credential.as_bytes()) {
                respond_json(
                    &mut stream,
                    "200 OK",
                    &json!({ "access_token": token, "token_type": "Bearer", "expires_in": 3600 }),
                );
            } else {
                respond_json(
                    &mut stream,
                    "401 Unauthorized",
                    &json!({
                        "error": "invalid_grant",
                        "reason": "missing_credential",
                        "message": "The environment credential is invalid."
                    }),
                );
            }
        }
        ("POST", "/api/auth/websocket-ticket") => {
            let token = state.lock().unwrap_or_else(PoisonError::into_inner).token.clone();
            let authorized = headers
                .get("authorization")
                .and_then(|value| {
                    value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("bearer "))
                })
                .is_some_and(|presented| constant_time_eq(token.as_bytes(), presented.as_bytes()));
            if !authorized {
                respond_json(
                    &mut stream,
                    "401 Unauthorized",
                    &json!({
                        "reason": "missing_credential",
                        "message": "An access token is required."
                    }),
                );
                return Ok(());
            }
            let ticket = match random_hex(32) {
                Ok(ticket) => ticket,
                Err(error) => {
                    respond_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({"reason": "rng_unavailable", "message": error}),
                    );
                    return Ok(());
                }
            };
            {
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                let now = now_ms();
                state.tickets.retain(|_, expires| *expires > now);
                state.tickets.insert(ticket.clone(), now + 60_000);
            }
            respond_json(&mut stream, "200 OK", &json!({ "ticket": ticket }));
        }
        ("GET", "/.well-known/t3/desktop-readiness") => {
            respond_text(&mut stream, "200 OK", "helmr");
        }
        ("POST", path) if path.starts_with("/helmr/attachments/") && path.ends_with("/upload") => {
            let id = percent_decode(
                path.trim_start_matches("/helmr/attachments/").trim_end_matches("/upload"),
            );
            let pending = state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pending_attachments
                .get(&id)
                .cloned();
            let Some(pending) = pending else {
                respond_text(&mut stream, "404 Not Found", "unknown attachment upload");
                return Ok(());
            };
            let Some(expected_mime) =
                pending.get("mimeType").and_then(Value::as_str).and_then(raster_mime)
            else {
                respond_text(
                    &mut stream,
                    "415 Unsupported Media Type",
                    "only raster images are accepted",
                );
                return Ok(());
            };
            let body_end = total.min(buf.len());
            let body = &buf[head_end..body_end];
            if body.is_empty() {
                respond_text(&mut stream, "400 Bad Request", "empty attachment body");
                return Ok(());
            }
            if body.len() > 10 * 1024 * 1024 {
                respond_text(
                    &mut stream,
                    "413 Payload Too Large",
                    "attachment exceeds the 10 MiB limit",
                );
                return Ok(());
            }
            if !magic_matches_mime(expected_mime, body) {
                respond_text(
                    &mut stream,
                    "415 Unsupported Media Type",
                    "attachment bytes do not match the declared raster image type",
                );
                return Ok(());
            }
            eprintln!(
                "helmr-t3shim: attachment upload id={id} bytes={} mime={expected_mime}",
                body.len()
            );
            let request = json!({
                "type": "attachment_put",
                "attachmentId": id,
                "name": pending.get("name").cloned().unwrap_or(json!("image")),
                "mimeType": expected_mime,
                "dataBase64": base64_encode(body),
            });
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .pending_attachments
                        .remove(&id);
                    respond_text(&mut stream, "200 OK", "ok");
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("attachment upload was rejected");
                    eprintln!("helmr-t3shim: attachment upload rejected id={id} error={message}");
                    respond_text(&mut stream, "400 Bad Request", message);
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: attachment upload host error id={id}: {error}");
                    respond_text(&mut stream, "502 Bad Gateway", &error);
                }
            }
        }
        ("POST", "/api/pull-requests/diff") => {
            let body_end = total.min(buf.len());
            let body = &buf[head_end..body_end];
            let payload: Value = match serde_json::from_slice(body) {
                Ok(payload) => payload,
                Err(error) => {
                    respond_json(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "detail": format!("invalid PR diff request: {error}") }),
                    );
                    return Ok(());
                }
            };
            let request = diff_route_request(payload);
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let page = build_pr_diff_page(&reply);
                    eprintln!(
                        "helmr-t3shim: PR diff ok repo={} patch_bytes={} truncated={}",
                        reply["repository"].as_str().unwrap_or(""),
                        page["patch"].as_str().map_or(0, str::len),
                        page["truncated"]
                    );
                    respond_json(&mut stream, "200 OK", &page);
                }
                Ok(reply) => {
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("The pull request diff could not be read.");
                    let reason =
                        reply.get("reason").and_then(Value::as_str).unwrap_or("operation-failed");
                    eprintln!("helmr-t3shim: PR diff failed reason={reason} message={message}");
                    respond_json(
                        &mut stream,
                        "502 Bad Gateway",
                        &json!({ "detail": message, "message": message, "reason": reason }),
                    );
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: PR diff host error: {error}");
                    respond_json(
                        &mut stream,
                        "502 Bad Gateway",
                        &json!({ "detail": error, "message": error }),
                    );
                }
            }
        }
        ("GET", path) if path.starts_with("/helmr/attachments/") && path.ends_with("/content") => {
            let id = percent_decode(
                path.trim_start_matches("/helmr/attachments/").trim_end_matches("/content"),
            );
            match host.call(json!({ "type": "attachment_get", "attachmentId": id })) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let Some(mime) = reply["mimeType"].as_str().and_then(raster_mime) else {
                        respond_text(
                            &mut stream,
                            "415 Unsupported Media Type",
                            "unsupported attachment type",
                        );
                        return Ok(());
                    };
                    let name = reply.get("name").and_then(Value::as_str).unwrap_or("attachment");
                    match reply["dataBase64"].as_str().map(base64_decode) {
                        Some(Ok(bytes)) if magic_matches_mime(mime, &bytes) => respond_bytes(
                            &mut stream,
                            "200 OK",
                            mime,
                            &content_disposition(name),
                            &bytes,
                        ),
                        _ => {
                            respond_text(&mut stream, "500 Internal Server Error", "bad image data")
                        }
                    }
                }
                _ => respond_text(&mut stream, "404 Not Found", "attachment not found"),
            }
        }
        ("GET", path)
            if path.starts_with("/api/orchestration/threads/") && path.ends_with("/history") =>
        {
            let rest = &path["/api/orchestration/threads/".len()..];
            let thread_segment = rest.strip_suffix("/history").unwrap_or(rest);
            let thread_id = percent_decode(thread_segment);
            let query = target.split_once('?').map(|(_, query)| query).unwrap_or("");
            let cursor = query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                (key == "cursor").then(|| percent_decode(value))
            });
            let state = state.lock().unwrap_or_else(PoisonError::into_inner);
            let page = state.history_page(&thread_id, cursor.as_deref(), HISTORY_WINDOW);
            drop(state);
            eprintln!(
                "helmr-t3shim: history thread={thread_id} cursor={} items={} next={} more={}",
                cursor.as_deref().unwrap_or("-"),
                page["items"].as_array().map_or(0, Vec::len),
                page["nextCursor"].as_str().unwrap_or("-"),
                page["hasMoreHistory"].as_bool().unwrap_or(false)
            );
            respond_json(&mut stream, "200 OK", &page);
        }
        _ => {
            respond_text(&mut stream, "404 Not Found", "helmr-t3shim: not found");
        }
    }
    Ok(())
}

fn websocket_loop(
    mut websocket: tungstenite::WebSocket<PrefixedStream>,
    client_id: u64,
    state: Arc<Mutex<ShimState>>,
    host: Arc<Host>,
) -> std::io::Result<()> {
    let (tx, rx) = mpsc::channel::<Value>();
    {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = state.clients.iter_mut().find(|client| client.id == client_id) {
            client.tx = Some(tx);
        }
    }
    if let Some(inner) = match websocket.get_mut() {
        PrefixedStream { inner, .. } => Some(inner),
    } {
        let _ = inner.set_read_timeout(Some(Duration::from_millis(25)));
    }
    let mut outbound: Vec<Value> = Vec::new();
    let flush =
        |websocket: &mut tungstenite::WebSocket<PrefixedStream>, frames: &mut Vec<Value>| -> bool {
            while let Some(frame) = frames.pop() {
                if websocket.write(Message::text(frame.to_string())).is_err() {
                    return false;
                }
            }
            if websocket.flush().is_err() {
                return false;
            }
            true
        };
    loop {
        while let Ok(frame) = rx.try_recv() {
            outbound.push(frame);
        }
        outbound.reverse();
        if !flush(&mut websocket, &mut outbound) {
            break;
        }
        match websocket.read() {
            Ok(Message::Text(text)) => {
                let value: Value = match serde_json::from_str(text.as_str()) {
                    Ok(value) => value,
                    Err(error) => {
                        eprintln!("helmr-t3shim: invalid rpc json: {error}");
                        continue;
                    }
                };
                let mut frames = handle_rpc(&value, client_id, &state, &host);
                frames.reverse();
                outbound.extend(frames);
                if !flush(&mut websocket, &mut outbound) {
                    break;
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => {
                eprintln!("helmr-t3shim: websocket read ended: {error}");
                break;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// RPC dispatch

fn handle_rpc(
    message: &Value,
    client_id: u64,
    state: &Mutex<ShimState>,
    host: &Arc<Host>,
) -> Vec<Value> {
    match message.get("_tag").and_then(Value::as_str) {
        Some("Request") => {
            let id = message
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| message.get("id").and_then(Value::as_u64).map(|n| n.to_string()))
                .unwrap_or_else(|| "0".into());
            let method = message.get("tag").and_then(Value::as_str).unwrap_or("").to_string();
            let payload = message.get("payload").cloned().unwrap_or(Value::Null);
            handle_request(id, method, payload, client_id, state, host)
        }
        Some("Interrupt") => {
            let request_id =
                message.get("requestId").and_then(Value::as_str).map(str::to_owned).or_else(|| {
                    message.get("requestId").and_then(Value::as_u64).map(|n| n.to_string())
                });
            if let Some(request_id) = request_id {
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(client) = state.clients.iter_mut().find(|it| it.id == client_id) {
                    client.subs.retain(|sub| sub.request_id != request_id);
                }
            }
            Vec::new()
        }
        Some("Ping") => vec![json!({ "_tag": "Pong" })],
        _ => Vec::new(),
    }
}

fn exit_success(id: &str, value: Value) -> Value {
    json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": { "_tag": "Success", "value": value }
    })
}

fn exit_failure(id: &str, message: &str) -> Value {
    json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": { "_tag": "Failure", "cause": [{ "_tag": "Fail", "error": { "message": message } }] }
    })
}

fn exit_failure_fields(id: &str, error: &Value) -> Value {
    let mut error = error.clone();
    if let Value::Object(map) = &mut error {
        map.remove("type");
    }
    json!({
        "_tag": "Exit",
        "requestId": id,
        "exit": { "_tag": "Failure", "cause": [{ "_tag": "Fail", "error": error }] }
    })
}

fn forward_payload(kind: &str, payload: &Value) -> Value {
    let mut request = json!({ "type": kind });
    if let (Value::Object(request), Value::Object(payload)) = (&mut request, payload) {
        for (key, value) in payload {
            request.insert(key.clone(), value.clone());
        }
        request.insert("type".into(), json!(kind));
    }
    request
}

fn host_result(id: &str, result: Result<Value, String>) -> Vec<Value> {
    match result {
        Ok(reply) if reply.get("type").and_then(Value::as_str) == Some("workspace_error") => {
            vec![exit_failure_fields(id, &reply)]
        }
        Ok(reply) => vec![exit_success(id, reply)],
        Err(error) => vec![exit_failure_fields(
            id,
            &json!({
                "failure": "operation_failed",
                "operation": "workspace",
                "message": error,
            }),
        )],
    }
}

fn push_sub_event(state: &Mutex<ShimState>, matches: impl Fn(&SubKind) -> bool, event: Value) {
    let state = state.lock().unwrap_or_else(PoisonError::into_inner);
    for client in &state.clients {
        let Some(tx) = &client.tx else { continue };
        for sub in &client.subs {
            if matches(&sub.kind) {
                let _ = tx.send(chunk(&sub.request_id, vec![event.clone()]));
            }
        }
    }
}

fn refresh_vcs(state: &Mutex<ShimState>, host: &Arc<Host>, cwd: Option<&str>) -> Value {
    let mut request = json!({ "type": "git_status" });
    if let Some(cwd) = cwd.filter(|cwd| !cwd.trim().is_empty()) {
        request["cwd"] = json!(cwd);
    }
    match host.call(request) {
        Ok(reply) => {
            let local = reply["local"].clone();
            let remote = reply.get("remote").cloned().unwrap_or(Value::Null);
            push_sub_event(
                state,
                |kind| matches!(kind, SubKind::Vcs),
                json!({ "_tag": "localUpdated", "local": local.clone() }),
            );
            push_sub_event(
                state,
                |kind| matches!(kind, SubKind::Vcs),
                json!({ "_tag": "remoteUpdated", "remote": remote }),
            );
            local
        }
        Err(error) => {
            eprintln!("helmr-t3shim: vcs refresh failed: {error}");
            Value::Null
        }
    }
}

fn refresh_catalog(state: &Mutex<ShimState>, host: &Arc<Host>) {
    match host.call(json!({ "type": "provider_catalog" })) {
        Ok(reply) => {
            let providers =
                reply.get("providers").and_then(Value::as_array).cloned().unwrap_or_default();
            let error = reply.get("error").and_then(Value::as_str).map(str::to_string);
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.provider_catalog = providers;
            state.catalog_error = error;
            if let Some(provider) = reply
                .get("defaultProvider")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                state.default_provider = provider.to_string();
            }
            if let Some(model) =
                reply.get("defaultModel").and_then(Value::as_str).filter(|value| !value.is_empty())
            {
                state.default_model = model.to_string();
                state.model = model.to_string();
            }
            if let Some(mode) =
                reply.get("runtimeMode").and_then(Value::as_str).filter(|value| !value.is_empty())
            {
                state.default_runtime_mode = mode.to_string();
            }
            eprintln!(
                "helmr-t3shim: provider catalog providers={} models={} default={}/{} runtimeMode={} error={:?}",
                state.provider_catalog.len(),
                state
                    .provider_catalog
                    .iter()
                    .map(|provider| provider
                        .get("models")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len))
                    .sum::<usize>(),
                state.default_provider,
                state.default_model,
                state.default_runtime_mode,
                state.catalog_error,
            );
        }
        Err(error) => {
            eprintln!("helmr-t3shim: provider catalog failed: {error}");
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.provider_catalog.clear();
            state.catalog_error = Some(error);
        }
    }
}

/// Sends every queued frame (detail snapshots, Dori bot updates) to its subscribers.
fn flush_frames(state: &Mutex<ShimState>) {
    let frames = {
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.take_frames()
    };
    deliver(frames);
}

/// Resolves the optimistic sending bubble of a deduped Dori re-send without adding a visible
/// item: the host sends one message and one inbound row, so the chat keeps one bubble.
fn alias_deduped_user(
    thread: &mut ThreadState,
    duplicate_id: &str,
    origin: Option<&str>,
    text: &str,
) -> bool {
    if thread.messages.iter().any(|message| message.id == duplicate_id)
        || thread.aliases.iter().any(|message| message.id == duplicate_id)
    {
        return false;
    }
    let canonical = origin
        .and_then(|origin| thread.messages.iter().find(|message| message.id == origin))
        .or_else(|| {
            thread
                .messages
                .iter()
                .rev()
                .find(|message| message.role == "user" && message.text == text)
        })
        .cloned();
    let (text, run_id) = match canonical {
        Some(canonical) => (canonical.text, canonical.run_id),
        None => (text.to_string(), thread.runs.last().map(|run| run.id.clone())),
    };
    thread.aliases.push(HistMsg {
        id: duplicate_id.to_string(),
        role: "user".into(),
        text,
        run_id,
        at: now_ms(),
        attachments: Vec::new(),
    });
    if thread.aliases.len() > 50 {
        let overflow = thread.aliases.len() - 50;
        thread.aliases.drain(0..overflow);
    }
    true
}

/// Applies a fresh host `dori_status` reply: caches it and returns the rebuilt bot record only
/// when it differs from the last one pushed, so polling does not redraw unchanged ticks.
fn apply_dori_status(state: &Mutex<ShimState>, reply: Value) -> Option<Value> {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    let bot = build_dori_bot(&reply, &guard);
    guard.dori_status = Some(reply);
    if guard.last_dori_bot.as_ref() == Some(&bot) {
        return None;
    }
    guard.last_dori_bot = Some(bot.clone());
    Some(bot)
}

/// Re-reads the Dori bot record from the host and pushes it to `bots.subscribe` streams. Keeps
/// the sidebar row and details status section current after a send or a reply.
fn push_dori_bot(state: &Mutex<ShimState>, host: &Host) {
    let Ok(reply) = host.call(json!({ "type": "dori_status" })) else { return };
    if let Some(bot) = apply_dori_status(state, reply) {
        push_sub_event(state, |kind| matches!(kind, SubKind::BotsList), json!({ "bots": [bot] }));
    }
}

/// One live poll tick of the Dori status: only while a client follows the bots list, and only
/// pushes when the human status or lanes actually changed.
fn poll_dori_status(state: &Mutex<ShimState>, host: &Host) {
    let wanted = {
        let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.clients.iter().any(|client| {
            client.tx.is_some()
                && client.subs.iter().any(|sub| matches!(sub.kind, SubKind::BotsList))
        })
    };
    if !wanted {
        return;
    }
    let Ok(reply) = host.call(json!({ "type": "dori_status" })) else { return };
    if let Some(bot) = apply_dori_status(state, reply) {
        push_sub_event(state, |kind| matches!(kind, SubKind::BotsList), json!({ "bots": [bot] }));
    }
}

fn helmr_machines_summary(reply: &Value) -> Value {
    let machines = reply.get("machines").and_then(Value::as_array);
    let online = machines
        .map(|list| {
            list.iter()
                .filter(|machine| {
                    matches!(
                        machine.get("state").and_then(Value::as_str),
                        Some("online" | "connected")
                    )
                })
                .count()
        })
        .unwrap_or(0);
    json!({
        "total": machines.map_or(0, Vec::len),
        "online": online,
        "source": "hc machine ls --json",
        "checkedAt": now_ms(),
    })
}

fn publish_helmr_machines(state: &Mutex<ShimState>, summary: Value) {
    {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        state.helmr_machines = Some(summary.clone());
    }
    push_sub_event(
        state,
        |kind| matches!(kind, SubKind::Config),
        json!({ "type": "discoveryUpdated", "payload": { "helmrMachines": summary } }),
    );
}

fn hc_machine_card(machine: &Value) -> Value {
    let state = machine.get("state").and_then(Value::as_str).unwrap_or("unknown");
    let lower = state.to_ascii_lowercase();
    let (status, error) = if lower == "connected" || lower == "online" {
        ("online", machine.get("why").and_then(Value::as_str).map(str::to_string))
    } else if lower.contains("connect") || lower.contains("start") {
        ("connecting", machine.get("why").and_then(Value::as_str).map(str::to_string))
    } else {
        let why = machine
            .get("why")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string);
        ("offline", why)
    };
    let raw_id = machine.get("id").and_then(Value::as_str).unwrap_or("machine");
    let id = if raw_id == "local" || raw_id.is_empty() {
        format!("hc-{raw_id}")
    } else {
        raw_id.to_string()
    };
    let label = machine.get("name").and_then(Value::as_str).unwrap_or("Machine");
    let host = machine
        .get("host")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(label);
    json!({
        "id": id,
        "kind": "remote",
        "label": label,
        "hostname": host,
        "status": status,
        "error": error,
        "agentVersion": machine.get("version").cloned().unwrap_or(Value::Null),
        "t3Version": Value::Null,
        "kernel": Value::Null,
        "osName": Value::Null,
        "snapshot": Value::Null,
        "slow": Value::Null,
        "pressure": Value::Null,
        "latencyMs": Value::Null,
        "tailscale": Value::Null,
        "connectionState": state,
        "sinceMs": machine.get("sinceMs").cloned().unwrap_or(Value::Null),
    })
}

fn local_device_card(reply: &Value) -> Option<Value> {
    let local = reply.get("local").filter(|value| value.is_object())?;
    let snapshot = local.get("snapshot").filter(|value| value.is_object())?.clone();
    let label = local
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("This computer");
    let host = local
        .get("host")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(label);
    Some(json!({
        "id": "local",
        "kind": "local",
        "label": label,
        "hostname": host,
        "status": "online",
        "error": Value::Null,
        "agentVersion": Value::Null,
        "osName": local.get("osName").cloned().unwrap_or(Value::Null),
        "kernel": Value::Null,
        "t3Version": local.get("version").cloned().unwrap_or(Value::Null),
        "snapshot": snapshot,
        "slow": Value::Null,
        "pressure": Value::Null,
        "latencyMs": Value::Null,
        "tailscale": Value::Null,
        "connectionState": Value::Null,
        "sinceMs": Value::Null,
    }))
}

fn paired_device_card(device: &Value) -> Option<Value> {
    let id = device.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())?;
    let state = device.get("state").and_then(Value::as_str).unwrap_or("offline");
    let label = device
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("HelmR device");
    let status = match state {
        "connected" => "online",
        "connecting" | "reconnecting" => "connecting",
        _ => "offline",
    };
    let snapshot = if state == "connected" {
        device.get("telemetry").filter(|value| value.is_object()).cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Some(json!({
        "id": format!("lan-{id}"),
        "kind": "lan",
        "label": label,
        "hostname": label,
        "status": status,
        "error": Value::Null,
        "agentVersion": Value::Null,
        "t3Version": device.get("version").cloned().unwrap_or(Value::Null),
        "kernel": Value::Null,
        "osName": device.get("osName").cloned().unwrap_or(Value::Null),
        "snapshot": snapshot,
        "slow": Value::Null,
        "pressure": Value::Null,
        "latencyMs": device.get("latencyMs").cloned().unwrap_or(Value::Null),
        "tailscale": Value::Null,
        "connectionState": state,
        "sinceMs": Value::Null,
        "lastSeenMs": device.get("lastSeen").cloned().unwrap_or(Value::Null),
        "address": device.get("address").cloned().unwrap_or(Value::Null),
    }))
}

fn machines_cards_event_with_devices(reply: &Value, devices: &Value) -> Value {
    let mut cards: Vec<Value> = Vec::new();
    if let Some(local) = local_device_card(reply) {
        cards.push(local);
    }
    if let Some(paired) = devices.get("devices").and_then(Value::as_array) {
        cards.extend(paired.iter().filter_map(paired_device_card));
    }
    if let Some(machines) = reply.get("machines").and_then(Value::as_array) {
        cards.extend(machines.iter().map(hc_machine_card));
    }
    json!({
        "type": "cards",
        "cards": cards,
        "history": {},
        "remoteOnly": true,
    })
}

fn chunk(id: &str, values: Vec<Value>) -> Value {
    json!({ "_tag": "Chunk", "requestId": id, "values": values })
}

const DORI_BOT_ID: &str = "dori";
const DORI_THREAD_ID: &str = "bot-dori";

fn dori_role_state(assigned: bool, supervisor_up: bool) -> &'static str {
    match (assigned, supervisor_up) {
        (false, _) => "not_set",
        (true, true) => "active",
        (true, false) => "configured",
    }
}

/// The compact human status the T3 Dori surfaces render: role/supervisor state and counts only,
/// never transport refs, pids or unit lists.
fn build_dori_status(reply: &Value) -> Value {
    let dori = reply.get("dori").cloned().unwrap_or_else(|| json!({}));
    let supervisor = dori.get("supervisor").cloned().unwrap_or_else(|| json!({}));
    let supervisor_up = supervisor.get("up").and_then(Value::as_bool).unwrap_or(false);
    let supervisor_state = if supervisor_up {
        "up"
    } else if supervisor.get("pid").and_then(Value::as_u64).is_some() {
        "stale"
    } else {
        "down"
    };
    let assigned = |key: &str| {
        dori.get(key).and_then(Value::as_str).is_some_and(|value| !value.trim().is_empty())
    };
    let count = |value: &Value, keys: &[&str]| -> u64 {
        let mut current = value;
        for key in keys {
            match current.get(*key) {
                Some(next) => current = next,
                None => return 0,
            }
        }
        current.as_u64().unwrap_or(0)
    };
    let inbound_rows = reply.pointer("/inbound/inbound").and_then(Value::as_array);
    let newest_helmr = inbound_rows
        .into_iter()
        .flatten()
        .filter(|row| row.get("source").and_then(Value::as_str) == Some("helmr"))
        .filter(|row| {
            row.get("parentId")
                .and_then(Value::as_str)
                .is_none_or(|parent| parent.trim().is_empty())
        })
        .max_by_key(|row| row.get("receivedAt").and_then(Value::as_u64).unwrap_or(0));
    let (bridge, bridge_error) = match newest_helmr {
        Some(row)
            if !matches!(
                row.get("status").and_then(Value::as_str),
                Some("answered" | "ignored")
            ) =>
        {
            if row.get("doriPushStatus").and_then(Value::as_str) == Some("failed") {
                ("failed", row.get("doriPushError").and_then(Value::as_str).map(str::to_string))
            } else {
                ("waiting", None)
            }
        }
        _ => ("idle", None),
    };
    let backlog_items: Vec<Value> = dori
        .pointer("/backlog/items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(4)
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            Some(json!({
                "id": id,
                "title": item.get("title").and_then(Value::as_str).unwrap_or(id),
                "decision": item.get("decision").and_then(Value::as_str).unwrap_or(""),
            }))
        })
        .collect();
    let sessions: Vec<Value> = dori
        .pointer("/lanes/recent")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|lane| {
            let id = lane.get("key").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let title = lane
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .unwrap_or(id);
            let started = lane.get("createdAt").and_then(Value::as_u64).unwrap_or(0);
            let last =
                lane.get("lastActivityAt").and_then(Value::as_u64).filter(|at| *at > 0).map(iso);
            Some(json!({
                "id": id,
                "title": title,
                "status": lane.get("status").and_then(Value::as_str).unwrap_or(""),
                "startedAt": iso(started),
                "lastActivityAt": last,
            }))
        })
        .collect();
    json!({
        "available": dori.get("available").and_then(Value::as_bool).unwrap_or(false),
        "lead": dori_role_state(assigned("lead"), supervisor_up),
        "duty": dori_role_state(assigned("duty"), supervisor_up),
        "supervisor": supervisor_state,
        "lanesOpen": count(&dori, &["lanes", "open"]),
        "lanesTotal": count(&dori, &["lanes", "total"]),
        "backlogOpen": count(&dori, &["backlog", "open"]),
        "backlogDecide": count(&dori, &["backlog", "decide"]),
        "approvalsPending": count(&dori, &["approvals", "pending"]),
        "inboundFiles": dori.get("inboundFiles").and_then(Value::as_u64).unwrap_or(0),
        "bridge": bridge,
        "bridgeError": bridge_error,
        "backlogItems": backlog_items,
        "sessions": sessions,
        "unread": reply.get("unreadReplies").and_then(Value::as_u64).unwrap_or(0),
    })
}

/// Shapes raw host loop runs into the read-only Dori activity entries the details panel shows.
fn build_dori_activity(reply: &Value) -> Vec<Value> {
    let strings = |run: &Value, key: &str| -> Vec<String> {
        run.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    reply
        .get("runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|run| {
            let at = run.get("at").and_then(Value::as_u64)?;
            let count = |path: &str| run.pointer(path).and_then(Value::as_u64).unwrap_or(0);
            Some(json!({
                "id": format!("dori-loop-{at}"),
                "at": iso(at),
                "started": strings(run, "started"),
                "held": strings(run, "held"),
                "asked": strings(run, "asked"),
                "synced": strings(run, "synced"),
                "findings": strings(run, "findings"),
                "reclaimed": strings(run, "reclaimed"),
                "lanesOpen": count("/status/lanes"),
                "backlogOpen": count("/status/items/open"),
                "backlogDecide": count("/status/items/decide"),
                "running": count("/status/items/running"),
            }))
        })
        .collect()
}

/// Builds the real T3 bot record for the Dori adapter from host-reported Dori state.
fn build_dori_bot(reply: &Value, state: &ShimState) -> Value {
    let at = reply.get("updatedAt").and_then(Value::as_u64).unwrap_or_else(now_ms);
    let last_reply_at = reply.get("lastReplyAt").and_then(Value::as_u64).unwrap_or(at);
    let last_reply = reply.get("lastReply").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let dori_status = build_dori_status(reply);
    json!({
        "id": DORI_BOT_ID,
        "name": "Dori",
        "pet": "dog",
        "instructions": "Dori bridge adapter. Status is read from local Dori state.",
        "antiJobs": "",
        "threadId": reply.get("threadId").and_then(Value::as_str).unwrap_or(DORI_THREAD_ID),
        "projectId": state.default_project_id,
        "folder": state.project_root,
        "modelSelection": {
            "instanceId": state.default_provider,
            "model": state.default_model,
        },
        "routineModelSelection": Value::Null,
        "dailyRunCap": Value::Null,
        "paused": false,
        "muted": false,
        "rememberWholeConversation": true,
        "watchAll": "off",
        "voice": Value::Null,
        "morningBrief": Value::Null,
        "quietHours": Value::Null,
        "reasoningLimit": "medium",
        "createdAt": iso(at),
        "updatedAt": iso(at),
        "recentRuns": [],
        "sessions": [],
        "formerThreadId": Value::Null,
        "pendingOks": 0,
        "runsToday": Value::Null,
        "replyChoices": Value::Null,
        "lastReply": { "text": last_reply, "at": iso(last_reply_at) },
        "notice": Value::Null,
        "asking": Value::Null,
        "doriStatus": dori_status,
    })
}

/// Maps the host's message-thread snapshot onto this shim's T3 item ids so the bots UI can show
/// reply counts on parent bubbles and a panel for each thread without changing the core item model.
fn wire_dori_threads(host_threads: &[Value], thread: Option<&ThreadState>) -> Vec<Value> {
    let item_id_for =
        |host_id: &str| -> Option<String> { thread?.host_msg_items.get(host_id).cloned() };
    let message_id_for = |host_id: &str, item_id: &str| -> String {
        thread
            .and_then(|thread| thread.items.iter().find(|item| item.id == item_id))
            .and_then(|item| item.body.get("messageId").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| host_id.to_string())
    };
    host_threads
        .iter()
        .filter_map(|group| {
            let parent_id = group.get("parentId").and_then(Value::as_str)?;
            let parent_item_id = item_id_for(parent_id).unwrap_or_default();
            let parent_message_id = if parent_item_id.is_empty() {
                String::new()
            } else {
                message_id_for(parent_id, &parent_item_id)
            };
            let replies =
                group.get("replies").and_then(Value::as_array).cloned().unwrap_or_default();
            let wire_replies: Vec<Value> = replies
                .iter()
                .filter_map(|reply| {
                    let id = reply.get("id").and_then(Value::as_str)?;
                    let item_id = item_id_for(id).unwrap_or_default();
                    let message_id = if item_id.is_empty() {
                        id.to_string()
                    } else {
                        message_id_for(id, &item_id)
                    };
                    Some(json!({
                        "id": id,
                        "itemId": item_id,
                        "messageId": message_id,
                        "parentId": parent_id,
                        "role": reply.get("role").cloned().unwrap_or(json!("")),
                        "at": reply.get("at").cloned().unwrap_or(json!(0)),
                    }))
                })
                .collect();
            Some(json!({
                "parentId": parent_id,
                "parentItemId": parent_item_id,
                "parentMessageId": parent_message_id,
                "readAt": group.get("readAt").cloned().unwrap_or(json!(0)),
                "unread": group.get("unread").cloned().unwrap_or(json!(0)),
                "replyCount": group.get("replyCount").cloned().unwrap_or(json!(0)),
                "lastReplyAt": group.get("lastReplyAt").cloned().unwrap_or(json!(0)),
                "replies": wire_replies,
            }))
        })
        .collect()
}

/// Converts host numeric millisecond timestamps in an inbound row to T3's ISO wire format.
fn wire_inbound_row(mut row: Value) -> Value {
    if let Some(object) = row.as_object_mut() {
        for key in ["receivedAt", "seenAt", "repliedAt", "doriPushedAt"] {
            if let Some(ms) = object.get(key).and_then(Value::as_u64) {
                object.insert(key.into(), json!(iso(ms)));
            }
        }
    }
    row
}

fn wire_inbound_list(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .map(|rows| rows.iter().cloned().map(wire_inbound_row).collect())
        .unwrap_or_default()
}

fn inbound_result_frames(id: &str, reply: Result<Value, String>) -> Vec<Value> {
    match reply {
        Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
            if value.get("pending").and_then(Value::as_bool) == Some(true) {
                return vec![exit_success(id, json!({ "pending": true }))];
            }
            vec![exit_success(
                id,
                json!({
                    "item": wire_inbound_row(value.get("item").cloned().unwrap_or(Value::Null)),
                    "inbound": wire_inbound_list(value.get("inbound")),
                    "unread": value.get("unread").cloned().unwrap_or(json!(0)),
                }),
            )]
        }
        Ok(value) => {
            let message = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("inbound action failed")
                .to_string();
            vec![exit_failure_fields(
                id,
                &json!({
                    "failure": "operation_failed",
                    "operation": "inbound",
                    "message": message,
                    "item": wire_inbound_row(value.get("item").cloned().unwrap_or(Value::Null)),
                    "inbound": wire_inbound_list(value.get("inbound")),
                    "unread": value.get("unread").cloned().unwrap_or(json!(0)),
                }),
            )]
        }
        Err(error) => vec![exit_failure_fields(
            id,
            &json!({
                "failure": "operation_failed",
                "operation": "inbound",
                "message": error,
            }),
        )],
    }
}

fn github_failure_fields(reply: &Value, operation: &str) -> Value {
    let message = reply
        .get("message")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("The source control read failed.");
    let reason = reply.get("reason").and_then(Value::as_str).unwrap_or("operation-failed");
    json!({
        "failure": "operation_failed",
        "operation": operation,
        "message": message,
        "detail": message,
        "reason": reason,
        "requirement": message,
    })
}

fn gh_author(value: &Value) -> Value {
    let login = value
        .get("login")
        .or_else(|| value.get("user").and_then(|v| v.get("login")))
        .or_else(|| value.get("author").and_then(|v| v.get("login")))
        .and_then(Value::as_str)
        .unwrap_or("ghost");
    let name = value
        .get("name")
        .or_else(|| value.get("user").and_then(|v| v.get("name")))
        .or_else(|| value.get("author").and_then(|v| v.get("name")))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    json!({ "login": login, "name": name })
}

fn gh_actors(value: &Value) -> Vec<Value> {
    value.as_array().map(|items| items.iter().map(gh_author).collect()).unwrap_or_default()
}

fn gh_labels(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| {
                    let name = label.get("name").and_then(Value::as_str)?;
                    Some(json!({
                        "name": name,
                        "color": label.get("color").and_then(Value::as_str),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn pr_state(value: &str) -> &'static str {
    match value.to_ascii_uppercase().as_str() {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    }
}

fn pr_mergeability(value: &str) -> &'static str {
    match value.to_ascii_uppercase().as_str() {
        "MERGEABLE" => "mergeable",
        "CONFLICTING" => "conflicting",
        _ => "unknown",
    }
}

fn pr_review_decision(value: &str) -> Option<&'static str> {
    match value.to_ascii_uppercase().as_str() {
        "APPROVED" => Some("approved"),
        "CHANGES_REQUESTED" => Some("changes-requested"),
        "REVIEW_REQUIRED" => Some("review-required"),
        "" => None,
        _ => None,
    }
}

/// T3 checks from a real gh pr view/list statusCheckRollup array. GitLab manual/skipped
/// pipelines stay neutral/skipped (non-completing), while GitHub neutral/skipped checks count
/// as successful as they did before the GitLab port.
fn gh_checks(value: &Value, gitlab: bool) -> (Vec<Value>, Option<&'static str>) {
    let mut checks = Vec::new();
    let mut failed = false;
    let mut pending = false;
    let mut passed = false;
    if let Some(items) = value.as_array() {
        for item in items {
            let name = item
                .get("name")
                .or_else(|| item.get("context"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let raw_state = item
                .get("conclusion")
                .filter(|v| !v.is_null())
                .or_else(|| item.get("state"))
                .or_else(|| item.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            let status = match raw_state.as_str() {
                "SUCCESS" | "COMPLETED" => {
                    passed = true;
                    "success"
                }
                "NEUTRAL" if gitlab => "neutral",
                "SKIPPED" if gitlab => "skipped",
                "NEUTRAL" | "SKIPPED" => {
                    passed = true;
                    "success"
                }
                "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "STARTUP_FAILURE" => {
                    failed = true;
                    "failure"
                }
                "ACTION_REQUIRED" => {
                    failed = true;
                    "action-required"
                }
                "PENDING" | "QUEUED" | "IN_PROGRESS" | "WAITING" | "REQUESTED" | "EXPECTED" => {
                    pending = true;
                    "pending"
                }
                _ => {
                    pending = true;
                    "pending"
                }
            };
            let url = item
                .get("detailsUrl")
                .or_else(|| item.get("details_url"))
                .or_else(|| item.get("targetUrl"))
                .or_else(|| item.get("url"))
                .and_then(Value::as_str);
            let description =
                item.get("description").or_else(|| item.get("title")).and_then(Value::as_str);
            checks.push(json!({
                "name": name,
                "status": status,
                "description": description,
                "url": url,
            }));
        }
    }
    let overall = if checks.is_empty() {
        None
    } else if failed {
        Some("failing")
    } else if pending {
        Some("pending")
    } else if passed {
        Some("passing")
    } else {
        None
    };
    (checks, overall)
}

fn build_pr_entry(project: &Value, item: &Value) -> Value {
    let provider = project["provider"].as_str().unwrap_or("github");
    let (_, overall) = gh_checks(&item["statusCheckRollup"], provider == "gitlab");
    let review = item["reviewDecision"].as_str().unwrap_or("");
    let host = project["host"].as_str().unwrap_or("github.com");
    let states_unavailable = project["statesUnavailable"].as_bool().unwrap_or(false);
    json!({
        "provider": provider,
        "host": host,
        "projectId": project["projectId"],
        "repository": project["repository"],
        "number": item["number"],
        "title": item["title"],
        "url": item["url"],
        "author": gh_author(&item["author"]),
        "headBranch": item["headRefName"].as_str().unwrap_or(""),
        "baseBranch": item["baseRefName"].as_str().unwrap_or(""),
        "state": pr_state(item["state"].as_str().unwrap_or("OPEN")),
        "isDraft": item["isDraft"].as_bool().unwrap_or(false),
        "mergeability": pr_mergeability(item["mergeable"].as_str().unwrap_or("UNKNOWN")),
        "additions": item["additions"].as_i64().unwrap_or(0),
        "deletions": item["deletions"].as_i64().unwrap_or(0),
        "createdAt": item["createdAt"].as_str().unwrap_or(""),
        "updatedAt": item["updatedAt"].as_str().unwrap_or(""),
        "labels": gh_labels(&item["labels"]),
        "reviewDecision": pr_review_decision(review),
        "checksState": overall,
        "viewer": item["viewer"].as_str(),
        "viewerReviewRequested": item["viewerReviewRequested"]
            .as_bool()
            .or_else(|| (!states_unavailable).then_some(false)),
    })
}

fn push_forge_provider(
    providers: &mut Vec<(String, String, Vec<Value>)>,
    project: &Value,
    project_id: &str,
) {
    let kind = project["provider"].as_str().unwrap_or("github").to_string();
    let host = project["host"].as_str().unwrap_or("github.com").to_string();
    if host.is_empty() {
        return;
    }
    let id = json!(project_id);
    if providers.iter().any(|(_, _, ids)| ids.contains(&id)) {
        return;
    }
    match providers.iter_mut().find(|(k, h, _)| *k == kind && *h == host) {
        Some((_, _, ids)) => ids.push(id),
        None => providers.push((kind, host, vec![id])),
    }
}

fn build_pr_list(reply: &Value) -> Value {
    let mut entries = Vec::new();
    let mut grouped: Vec<(String, String, Vec<Value>)> = Vec::new();
    let mut viewers = serde_json::Map::new();
    let mut truncated = false;
    let mut errors = Vec::new();
    if let Some(results) = reply["results"].as_array() {
        for result in results {
            if let Some(id) = result["projectId"].as_str() {
                push_forge_provider(&mut grouped, result, id);
            }
            if let Some(viewer) = result["viewer"].as_str().filter(|viewer| !viewer.is_empty()) {
                let host = result["host"].as_str().unwrap_or("github.com");
                viewers.insert(host.to_string(), json!(viewer));
            }
            truncated |= result["truncated"].as_bool().unwrap_or(false);
            let states_unavailable = result["statesUnavailable"].as_bool().unwrap_or(false);
            if states_unavailable {
                errors.push(json!({
                    "projectId": result["projectId"],
                    "projectTitle": result["projectTitle"].as_str().unwrap_or("workspace"),
                    "provider": result["provider"],
                    "host": result["host"],
                    "reason": "review-state-unavailable",
                    "message": "Review state could not be read for this project; review decisions and requests may be incomplete.",
                }));
            }
            if let Some(items) = result["items"].as_array() {
                entries.extend(items.iter().map(|item| {
                    let mut entry = build_pr_entry(result, item);
                    if states_unavailable {
                        entry["reviewDecision"] = Value::Null;
                        entry["viewerReviewRequested"] = Value::Null;
                        entry["reviewStateUnavailable"] = json!(true);
                    }
                    entry
                }));
            }
        }
    }
    if let Some(list) = reply["errors"].as_array() {
        for error in list {
            if let Some(id) = error["projectId"].as_str() {
                push_forge_provider(&mut grouped, error, id);
            }
            errors.push(json!({
                "projectTitle": error["projectTitle"].as_str().unwrap_or("workspace"),
                "message": error["message"].as_str().unwrap_or("Source control could not be read for this project."),
                "reason": error["reason"].as_str(),
            }));
        }
    }
    let providers: Vec<Value> = grouped
        .into_iter()
        .map(|(kind, host, project_ids)| {
            let searches_on_host = matches!(kind.as_str(), "github" | "gitlab");
            json!({
                "host": host,
                "kind": kind,
                "searchesOnHost": searches_on_host,
                "actions": [],
                "projectIds": project_ids,
                "configured": true,
            })
        })
        .collect();
    json!({
        "viewers": viewers,
        "providers": providers,
        "entries": entries,
        "errors": errors,
        "truncated": truncated,
        "nextCursors": {},
    })
}

fn build_pr_detail(reply: &Value) -> Value {
    let data = &reply["data"];
    let provider = reply["provider"].as_str().unwrap_or("github");
    let (checks, _) = gh_checks(&data["statusCheckRollup"], provider == "gitlab");
    let review = data["reviewDecision"].as_str().unwrap_or("");
    let merged_by = data["mergedBy"].as_object().map(|_| gh_author(&data["mergedBy"]));
    json!({
        "provider": provider,
        "capabilities": {
            "diff": true,
            "comment": false,
            "actions": [],
            "mergeMethods": [],
            "deleteBranch": false,
            "updateMethods": [],
            "reactions": false,
            "review": {"inlineComment": false, "reply": false, "resolve": false, "verdicts": []},
            "reviewers": {"request": false, "listCandidates": false, "searchCandidates": false},
            "edit": {"changeRequest": false, "comment": false, "maintainerEdits": false},
            "stacks": false,
            "stackActions": false,
            "stackAutoMerge": false,
            "labels": false,
            "artifacts": false
        },
        "viewerPermissions": {
            "stackRebase": false,
            "actions": [],
            "comment": false,
            "resolve": false,
            "verdicts": [],
            "requestReviewers": false,
            "updateMethods": [],
            "labels": false,
            "editChangeRequest": false,
            "maintainerEdits": false,
            "approvalAdvisory": false
        },
        "projectId": reply["projectId"],
        "workspaceRoot": reply["workspaceRoot"],
        "repository": reply["repository"],
        "number": data["number"],
        "title": data["title"],
        "body": data["body"],
        "url": data["url"],
        "author": gh_author(&data["author"]),
        "state": pr_state(data["state"].as_str().unwrap_or("OPEN")),
        "isDraft": data["isDraft"].as_bool().unwrap_or(false),
        "mergeability": pr_mergeability(data["mergeable"].as_str().unwrap_or("UNKNOWN")),
        "additions": data["additions"].as_u64().unwrap_or(0),
        "deletions": data["deletions"].as_u64().unwrap_or(0),
        "changedFiles": data["changedFiles"].as_u64().unwrap_or(0),
        "headBranch": data["headRefName"].as_str().unwrap_or(""),
        "headRepositoryNameWithOwner": data["headRepository"]["nameWithOwner"],
        "headSha": data["headRefOid"],
        "baseBranch": data["baseRefName"].as_str().unwrap_or(""),
        "createdAt": data["createdAt"].as_str().unwrap_or(""),
        "updatedAt": data["updatedAt"].as_str().unwrap_or(""),
        "observedAt": iso(now_ms()),
        "mergedAt": data["mergedAt"],
        "mergedBy": merged_by,
        "closedAt": data["closedAt"],
        "reviewers": gh_actors(&data["reviewers"]),
        "labels": gh_labels(&data["labels"]),
        "checks": checks,
        "mergeCapabilities": {"merge": false, "squash": false, "rebase": false, "fast-forward": false},
        "viewer": Value::Null,
        "baseComparison": "up-to-date",
        "behindBy": 0,
        "autoMergeEnabled": false,
        "unresolvedThreadsBlockMerge": false,
        "workflowApprovalsRequired": Value::Null,
        "reviewDecision": pr_review_decision(review),
        "maintainerCanModify": data["maintainerCanModify"],
    })
}

fn build_pr_activity(reply: &Value) -> Value {
    let data = &reply["data"];
    let mut comments = Vec::new();
    if let Some(items) = data["comments"].as_array() {
        for item in items {
            comments.push(json!({
                "id": item["id"].as_str().or_else(|| item["url"].as_str()).unwrap_or("comment"),
                "kind": "issue-comment",
                "author": gh_author(&item["author"]),
                "body": item["body"].as_str().unwrap_or(""),
                "createdAt": item["createdAt"].as_str().unwrap_or(""),
                "url": item["url"],
                "reactions": gh_reactions(&item["reactions"]),
                "canEdit": false,
            }));
        }
    }
    let mut latest_reviews = Vec::new();
    if let Some(items) = data["reviews"].as_array() {
        for item in items {
            let state = item["state"].as_str().unwrap_or("COMMENTED");
            let body = item["body"].as_str().unwrap_or("");
            if !body.trim().is_empty() {
                comments.push(json!({
                    "id": item["id"].as_str().or_else(|| item["url"].as_str()).unwrap_or("review"),
                    "kind": "review",
                    "author": gh_author(&item["author"]),
                    "body": body,
                    "createdAt": item["submittedAt"].as_str().unwrap_or(""),
                    "url": item["url"],
                    "reviewState": state.to_ascii_lowercase().replace('_', "-"),
                    "reactions": gh_reactions(&item["reactions"]),
                    "canEdit": false,
                }));
            }
            if state.eq_ignore_ascii_case("APPROVED") {
                latest_reviews.push(gh_author(&item["author"]));
            }
        }
    }
    if let Some(items) = data["latestReviews"].as_array() {
        for item in items {
            if item["state"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("APPROVED")) {
                let actor = gh_author(&item["author"]);
                if !latest_reviews.iter().any(|known| known == &actor) {
                    latest_reviews.push(actor);
                }
            }
        }
    }
    let commits: Vec<Value> = data["commits"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    json!({
                        "oid": item["oid"],
                        "messageHeadline": item["messageHeadline"].as_str().unwrap_or(""),
                        "committedDate": item["committedDate"].as_str().unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "currentApprovers": latest_reviews,
        "author": gh_author(&data["author"]),
        "reviewers": gh_actors(&data["reviewers"]),
        "comments": comments,
        "commentCount": comments.len(),
        "commentsTruncated": data["commentsTruncated"].as_bool().unwrap_or(false),
        "reviewThreads": build_review_threads(data),
        "overviewThreads": [],
        "commits": commits,
        "reactions": [],
    })
}

fn build_pr_checks(reply: &Value) -> Value {
    let (checks, _) = gh_checks(
        &reply["data"]["statusCheckRollup"],
        reply["provider"].as_str() == Some("gitlab"),
    );
    json!({
        "observedAt": iso(now_ms()),
        "checks": checks,
        "workflowApprovalsRequired": Value::Null,
    })
}

fn issue_state_name(value: &str) -> &'static str {
    match value.to_ascii_lowercase().as_str() {
        "closed" => "closed",
        _ => "open",
    }
}

fn issue_category(value: &str) -> &'static str {
    match value.to_ascii_lowercase().as_str() {
        "closed" => "closed",
        _ => "open",
    }
}

fn issue_close_reason(value: Option<&str>) -> Option<String> {
    value
        .filter(|reason| !reason.is_empty())
        .map(|reason| reason.to_ascii_lowercase().replace('_', "-"))
}

fn gh_issue_labels(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| {
                    let name = label.get("name").and_then(Value::as_str)?;
                    Some(json!({
                        "name": name,
                        "color": label.get("color").and_then(Value::as_str),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn gh_reactions(value: &Value) -> Vec<Value> {
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    let total = object.get("total_count").and_then(Value::as_u64).unwrap_or(0);
    if total == 0 {
        return Vec::new();
    }
    [
        ("+1", "thumbs-up"),
        ("-1", "thumbs-down"),
        ("laugh", "laugh"),
        ("hooray", "hooray"),
        ("confused", "confused"),
        ("heart", "heart"),
        ("rocket", "rocket"),
        ("eyes", "eyes"),
    ]
    .into_iter()
    .filter_map(|(wire, content)| {
        let count = object.get(wire).and_then(Value::as_u64).unwrap_or(0);
        (count > 0).then(|| {
            json!({
                "content": content,
                "count": count,
                "actors": [],
                "viewerHasReacted": false,
            })
        })
    })
    .collect()
}

fn build_review_threads(data: &Value) -> Vec<Value> {
    let Some(items) = data["reviewComments"].as_array() else {
        return Vec::new();
    };
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    for item in items {
        let id = item["id"].as_u64().unwrap_or(0);
        let root = item["in_reply_to_id"].as_u64().unwrap_or(id);
        let thread_id = format!("review-{root}");
        match groups.iter_mut().find(|(known, _)| *known == thread_id) {
            Some((_, comments)) => comments.push(item),
            None => groups.push((thread_id, vec![item])),
        }
    }
    groups
        .into_iter()
        .map(|(id, items)| {
            let root = items[0];
            let line = root["line"].as_u64().or_else(|| root["original_line"].as_u64());
            let outdated = root["is_outdated"].as_bool().unwrap_or_else(|| {
                root["line"].is_null() && root["original_line"].as_u64().is_some()
            });
            let is_resolved = root["is_resolved"].as_bool().unwrap_or(false);
            let side = match root["side"].as_str().unwrap_or("RIGHT").to_ascii_lowercase().as_str()
            {
                "left" => "left",
                _ => "right",
            };
            let comments: Vec<Value> = items
                .iter()
                .map(|item| {
                    json!({
                        "id": format!("review-comment-{}", item["id"].as_u64().unwrap_or(0)),
                        "kind": "review-comment",
                        "author": gh_author(&item["user"]),
                        "body": item["body"].as_str().unwrap_or(""),
                        "createdAt": item["created_at"].as_str().unwrap_or(""),
                        "editedAt": item["updated_at"].as_str(),
                        "url": item["html_url"],
                        "path": item["path"],
                        "reactions": gh_reactions(&item["reactions"]),
                        "canEdit": false,
                    })
                })
                .collect();
            json!({
                "id": id,
                "path": root["path"].as_str().unwrap_or(""),
                "line": line,
                "side": side,
                "isResolved": is_resolved,
                "isOutdated": outdated,
                "comments": comments,
                "commentCount": comments.len(),
                "nextCommentsCursor": Value::Null,
                "canResolve": false,
            })
        })
        .collect()
}

fn gh_people(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .map(|people| {
            people
                .iter()
                .filter_map(|person| {
                    let login = person.get("login").and_then(Value::as_str)?;
                    Some(json!({
                        "login": login,
                        "name": person.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_issue_summary(project: &Value, item: &Value) -> Value {
    let number = item["number"].as_u64().unwrap_or(0);
    let repository = project["repository"].as_str().unwrap_or("");
    let state = item["state"].as_str().unwrap_or("OPEN");
    let tracker = project["provider"].as_str().unwrap_or("github");
    let host = project["host"].as_str().unwrap_or("github.com");
    json!({
        "tracker": tracker,
        "host": host,
        "scope": repository,
        "key": number.to_string(),
        "displayKey": format!("{repository}#{number}"),
        "title": item["title"].as_str().unwrap_or(""),
        "url": item["html_url"].as_str().or_else(|| item["url"].as_str()).unwrap_or(""),
        "author": gh_author(item.get("author").or_else(|| item.get("user")).unwrap_or(&Value::Null)),
        "state": {
            "category": issue_category(state),
            "name": issue_state_name(state),
            "closeReason": issue_close_reason(item["stateReason"].as_str().or_else(|| item["state_reason"].as_str())),
        },
        "createdAt": item["createdAt"].as_str().or_else(|| item["created_at"].as_str()).unwrap_or(""),
        "updatedAt": item["updatedAt"].as_str().or_else(|| item["updated_at"].as_str()).unwrap_or(""),
        "closedAt": item["closedAt"].as_str().or_else(|| item["closed_at"].as_str()),
        "assignees": gh_people(item.get("assignees").unwrap_or(&Value::Null)),
        "labels": gh_issue_labels(item.get("labels").unwrap_or(&Value::Null)),
        "commentCount": item["commentCount"].as_i64().or_else(|| item["comments"].as_i64()).or_else(|| item["comments"].as_array().map(|a| a.len() as i64)).unwrap_or(0),
    })
}

fn push_issue_tracker(trackers: &mut Vec<(String, String, Vec<String>)>, project: &Value) {
    if project["repository"].as_str().is_none_or(str::is_empty) {
        return;
    }
    let project_id = project["projectId"].as_str().unwrap_or("");
    let host = project["host"].as_str().unwrap_or("github.com");
    if project_id.is_empty() || host.is_empty() {
        return;
    }
    let tracker = project["provider"].as_str().unwrap_or("github");
    match trackers
        .iter_mut()
        .find(|(known_tracker, known_host, _)| known_tracker == tracker && known_host == host)
    {
        Some((_, _, ids)) => {
            if !ids.iter().any(|known| known == project_id) {
                ids.push(project_id.to_string());
            }
        }
        None => {
            trackers.push((tracker.to_string(), host.to_string(), vec![project_id.to_string()]))
        }
    }
}

fn build_issue_list(reply: &Value) -> Value {
    let mut entries = Vec::new();
    let mut scopes = Vec::new();
    let mut seen_scopes: Vec<(String, String, String)> = Vec::new();
    let mut trackers: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut next_cursors = serde_json::Map::new();
    let push_scope =
        |project: &Value, scopes: &mut Vec<Value>, seen: &mut Vec<(String, String, String)>| {
            let project_id = project["projectId"].as_str().unwrap_or("");
            let repository = project["repository"].as_str().unwrap_or("");
            if project_id.is_empty() || repository.is_empty() {
                return;
            }
            let tracker = project["provider"].as_str().unwrap_or("github").to_string();
            let host = project["host"].as_str().unwrap_or("github.com").to_string();
            let key = (project_id.to_string(), tracker.clone(), host.clone());
            if seen.contains(&key) {
                return;
            }
            seen.push(key);
            scopes.push(json!({
                "projectId": project_id,
                "tracker": tracker,
                "host": host,
                "scope": repository,
            }));
        };
    if let Some(results) = reply["results"].as_array() {
        for result in results {
            let project_id = result["projectId"].as_str().unwrap_or("");
            let repository = result["repository"].as_str().unwrap_or("");
            let host = result["host"].as_str().unwrap_or("github.com");
            push_scope(result, &mut scopes, &mut seen_scopes);
            push_issue_tracker(&mut trackers, result);
            if let Some(cursor) = result["nextCursor"].as_str().filter(|cursor| !cursor.is_empty())
            {
                next_cursors.insert(format!("{host} {repository}"), json!(cursor));
            }
            if let Some(items) = result["items"].as_array() {
                for item in items {
                    let mut entry = build_issue_summary(result, item);
                    entry["projectId"] = json!(project_id);
                    entry["projectTitle"] =
                        json!(result["projectTitle"].as_str().unwrap_or("workspace"));
                    entries.push(entry);
                }
            }
        }
    }
    let mut errors = Vec::new();
    if let Some(list) = reply["errors"].as_array() {
        for error in list {
            push_scope(error, &mut scopes, &mut seen_scopes);
            push_issue_tracker(&mut trackers, error);
            errors.push(json!({
                "projectId": error["projectId"],
                "projectTitle": error["projectTitle"].as_str().unwrap_or("workspace"),
                "message": error["message"].as_str().unwrap_or("Issues could not be read for this project."),
            }));
        }
    }
    let trackers: Vec<Value> = trackers
        .into_iter()
        .map(|(tracker, host, project_ids)| {
            // The host sends GitLab's server-side `search` parameter, so the UI must not drop
            // description-only matches with its own title/display-key filter.
            let searchable = matches!(tracker.as_str(), "gitlab");
            json!({
                "tracker": tracker,
                "host": host,
                "projectCount": project_ids.len(),
                "capabilities": {
                    "create": false,
                    "edit": false,
                    "comment": false,
                    "labels": false,
                    "assignees": false,
                    "reactions": false,
                    "templates": false,
                    "search": searchable,
                    "commentReplies": false,
                },
                "configured": true,
            })
        })
        .collect();
    json!({
        "trackers": trackers,
        "entries": entries,
        "errors": errors,
        "nextCursors": next_cursors,
        "scopes": if scopes.is_empty() { Value::Null } else { json!(scopes) },
    })
}

fn build_issue_comments(data: &Value) -> Vec<Value> {
    data["comments"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    json!({
                        "id": item["id"].as_str().unwrap_or("comment"),
                        "author": gh_author(&item["author"]),
                        "body": item["body"].as_str().unwrap_or(""),
                        "createdAt": item["createdAt"].as_str().unwrap_or(""),
                        "url": item["url"],
                        "reactions": gh_reactions(&item["reactions"]),
                        "internal": false,
                        "parentId": Value::Null,
                        "editedAt": Value::Null,
                        "viewerCanEdit": false,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_issue_detail(reply: &Value) -> Value {
    let data = &reply["data"];
    let mut detail = build_issue_summary(reply, data);
    let comments = build_issue_comments(data);
    detail["projectId"] = reply["projectId"].clone();
    detail["projectTitle"] = reply["projectTitle"].clone();
    detail["writable"] = json!(false);
    detail["capabilities"] = json!({
        "create": false,
        "edit": false,
        "comment": false,
        "labels": false,
        "assignees": false,
        "reactions": false,
        "templates": false,
        "search": false,
        "commentReplies": false,
    });
    detail["viewerPermissions"] = json!({
        "setState": false,
        "comment": false,
        "edit": false,
        "labels": false,
        "assignees": false,
    });
    detail["states"] = json!([
        {"category": "open", "name": "open"},
        {"category": "closed", "name": "closed", "closeReason": "completed"},
        {"category": "closed", "name": "closed", "closeReason": "not-planned"},
    ]);
    detail["body"] = json!(data["body"].as_str().unwrap_or(""));
    detail["reactions"] = Value::Null;
    let total_comments = detail["commentCount"].as_i64().unwrap_or(comments.len() as i64);
    detail["comments"] = json!(comments);
    detail["commentCount"] = json!(total_comments);
    detail["commentAudiences"] = json!(false);
    detail["commentsCursor"] = data
        .get("commentsNextCursor")
        .filter(|cursor| !cursor.is_null())
        .cloned()
        .unwrap_or(Value::Null);
    detail["commentsUnavailable"] = json!(false);
    detail["events"] = json!([]);
    detail["linkedPullRequests"] = json!([]);
    detail["attachments"] = json!([]);
    detail
}

fn build_issues_comments(reply: &Value) -> Value {
    let comments = build_issue_comments(&reply["data"]);
    let next_cursor = reply["data"]
        .get("commentsNextCursor")
        .filter(|cursor| !cursor.is_null())
        .cloned()
        .unwrap_or(Value::Null);
    json!({ "comments": comments, "nextCursor": next_cursor })
}

fn handle_request(
    id: String,
    method: String,
    payload: Value,
    client_id: u64,
    state: &Mutex<ShimState>,
    host: &Arc<Host>,
) -> Vec<Value> {
    match method.as_str() {
        "server.probe" => vec![exit_success(&id, json!({}))],
        "subscribeTerminalMetadata" => {
            {
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                state.add_sub(client_id, &id, SubKind::TerminalMetadata);
            }
            let terminals = match host.call(json!({ "type": "terminal_list" })) {
                Ok(reply) => {
                    reply.get("terminals").and_then(Value::as_array).cloned().unwrap_or_default()
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: terminal_list failed: {error}");
                    Vec::new()
                }
            };
            let manager = state.lock().unwrap_or_else(PoisonError::into_inner).manager_id.clone();
            vec![chunk(
                &id,
                vec![json!({
                    "type": "snapshot",
                    "managerId": manager,
                    "terminals": terminals,
                })],
            )]
        }
        "terminal.attach" => {
            let thread_id =
                payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
            let terminal_id =
                payload.get("terminalId").and_then(Value::as_str).unwrap_or("").to_string();
            let key = format!("{thread_id}\u{1f}{terminal_id}");
            {
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                state.add_sub(
                    client_id,
                    &id,
                    SubKind::Terminal {
                        thread_id: thread_id.clone(),
                        terminal_id: terminal_id.clone(),
                    },
                );
                state.pending_terminal.insert(key.clone(), Vec::new());
            }
            let request = forward_payload("terminal_attach", &payload);
            match host.call(request) {
                Ok(reply) => {
                    let event = reply.get("event").cloned().unwrap_or(Value::Null);
                    let buffered = {
                        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        state.pending_terminal.remove(&key).unwrap_or_default()
                    };
                    let resume = payload.get("resume").and_then(Value::as_bool).unwrap_or(false);
                    let after = payload.get("afterSequence").and_then(Value::as_u64);
                    let generation =
                        payload.get("sessionGeneration").and_then(Value::as_str).unwrap_or("");
                    let snapshot = event.get("snapshot");
                    let incremental = snapshot
                        .and_then(|value| value.get("incremental"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let history = snapshot
                        .and_then(|value| value.get("history"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let sequence =
                        snapshot.and_then(|value| value.get("sequence")).and_then(Value::as_u64);
                    eprintln!(
                        "helmr-t3shim: terminal attach thread={thread_id} terminal={terminal_id} resume={resume} after={after:?} generation={generation:?} incremental={incremental} snapshotSequence={sequence:?} historyChars={} historyHasBefore={}",
                        history.chars().count(),
                        history.contains("HELMR_M14_BEFORE"),
                    );
                    let mut frames = vec![chunk(&id, vec![event])];
                    for event in buffered {
                        frames.push(chunk(&id, vec![event]));
                    }
                    frames
                }
                Err(error) => {
                    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.pending_terminal.remove(&key);
                    if let Some(client) = state.clients.iter_mut().find(|it| it.id == client_id) {
                        client.subs.retain(|sub| {
                            !matches!(
                                &sub.kind,
                                SubKind::Terminal { thread_id: t, terminal_id: id }
                                    if t == &thread_id && id == &terminal_id
                            )
                        });
                    }
                    eprintln!(
                        "helmr-t3shim: terminal attach failed thread={thread_id} terminal={terminal_id}: {error}"
                    );
                    vec![exit_failure_fields(
                        &id,
                        &json!({
                            "failure": "operation_failed",
                            "operation": "terminal",
                            "message": error,
                        }),
                    )]
                }
            }
        }
        "terminal.write" | "terminal.resize" | "terminal.close" => {
            let host_kind = match method.as_str() {
                "terminal.write" => "terminal_write",
                "terminal.resize" => "terminal_resize",
                _ => "terminal_close",
            };
            let request = forward_payload(host_kind, &payload);
            match host.call(request) {
                Ok(_) => {
                    eprintln!("helmr-t3shim: {method} ok");
                    vec![exit_success(&id, json!({ "ok": true }))]
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: {method} failed: {error}");
                    vec![exit_failure_fields(
                        &id,
                        &json!({
                            "failure": "operation_failed",
                            "operation": "terminal",
                            "message": error,
                        }),
                    )]
                }
            }
        }
        "subscribeServerConfig" => {
            refresh_catalog(state, host);
            // Ensure the Dori bot's chat thread exists even for a host started with --no-seed-thread.
            let _ = host.call(json!({ "type": "dori_status" }));
            if let Ok(reply) = host.call(json!({ "type": "remote_status" })) {
                state.lock().unwrap_or_else(PoisonError::into_inner).helmr_machines =
                    Some(helmr_machines_summary(&reply));
            }
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.add_sub(client_id, &id, SubKind::Config);
            let event = state.config_snapshot();
            vec![chunk(&id, vec![event])]
        }
        "subscribeServerLifecycle" => {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.add_sub(client_id, &id, SubKind::Lifecycle);
            let root = state.project_root.clone();
            vec![chunk(
                &id,
                vec![json!({
                    "type": "welcome",
                    "payload": {
                        "bootstrapStatus": "ready",
                        "bootstrapProjectCreated": false,
                        "bootstrapThreadCreated": false,
                        "cwd": root
                    }
                })],
            )]
        }
        "orchestration.subscribeShell" | "subscribeShell" => {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.add_sub(client_id, &id, SubKind::Shell);
            state.seq += 1;
            let seq = state.seq;
            let event = state.shell_event(seq);
            vec![chunk(&id, vec![event])]
        }
        "orchestration.subscribeThread" | "subscribeThread" => {
            let thread_id =
                payload.get("threadId").and_then(Value::as_str).unwrap_or_default().to_string();
            let hydrated = state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .threads
                .get(&thread_id)
                .is_some_and(|thread| thread.hydrated);
            if !hydrated {
                match host.call(json!({ "type": "open_thread", "threadId": thread_id })) {
                    Ok(reply) => {
                        let detail = reply["thread"].clone();
                        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(thread) = state.threads.get_mut(&thread_id) {
                            thread.hydrate_from_detail(&detail);
                        }
                    }
                    Err(error) => eprintln!("helmr-t3shim: open_thread failed: {error}"),
                }
            }
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.add_sub(client_id, &id, SubKind::Thread(thread_id.clone()));
            if thread_id == DORI_THREAD_ID && !state.dori_threads.is_empty() {
                // Re-map host message ids now that the Dori thread has hydrated its items.
                let wire =
                    wire_dori_threads(&state.dori_threads, state.threads.get(DORI_THREAD_ID));
                state.push_to_sub(
                    |kind| matches!(kind, SubKind::BotsThreads),
                    json!({ "threads": wire }),
                );
            }
            state.detail_seq += 1;
            let seq = state.detail_seq;
            let event = match state.threads.get(&thread_id) {
                Some(thread) => state.detail_event(thread, seq),
                None => Value::Null,
            };
            vec![chunk(&id, vec![event])]
        }
        "subscribeMachines" => {
            let mut state_guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            state_guard.add_sub(client_id, &id, SubKind::Machines);
            drop(state_guard);
            let event = match host.call(json!({ "type": "remote_status" })) {
                Ok(reply) => {
                    let devices =
                        host.call(json!({ "type": "devices_list" })).unwrap_or(Value::Null);
                    eprintln!(
                        "helmr-t3shim: remote status source=hc machines={} paired={}",
                        reply["machines"].as_array().map_or(0, Vec::len),
                        devices["devices"].as_array().map_or(0, Vec::len)
                    );
                    publish_helmr_machines(state, helmr_machines_summary(&reply));
                    machines_cards_event_with_devices(&reply, &devices)
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: remote status error: {error}");
                    publish_helmr_machines(
                        state,
                        json!({ "total": 0, "online": 0, "error": error }),
                    );
                    json!({ "type": "error", "message": error })
                }
            };
            vec![chunk(&id, vec![event])]
        }
        "subscribeLinkedMachines" => {
            let mut state_guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            state_guard.add_sub(client_id, &id, SubKind::LinkedMachines);
            vec![chunk(&id, vec![json!({ "type": "links", "links": [] })])]
        }
        "machines.refreshStatus" | "machines.refresh" => {
            match host.call(json!({ "type": "remote_status" })) {
                Ok(reply) => {
                    let devices =
                        host.call(json!({ "type": "devices_list" })).unwrap_or(Value::Null);
                    eprintln!(
                        "helmr-t3shim: remote status refresh source=hc machines={} paired={}",
                        reply["machines"].as_array().map_or(0, Vec::len),
                        devices["devices"].as_array().map_or(0, Vec::len)
                    );
                    publish_helmr_machines(state, helmr_machines_summary(&reply));
                    push_sub_event(
                        state,
                        |kind| matches!(kind, SubKind::Machines),
                        machines_cards_event_with_devices(&reply, &devices),
                    );
                    vec![exit_success(&id, json!({}))]
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: remote status refresh error: {error}");
                    publish_helmr_machines(
                        state,
                        json!({ "total": 0, "online": 0, "error": error }),
                    );
                    push_sub_event(
                        state,
                        |kind| matches!(kind, SubKind::Machines),
                        json!({ "type": "error", "message": error }),
                    );
                    vec![exit_failure(&id, &error)]
                }
            }
        }
        "machines.pairStatus"
        | "machines.pairStart"
        | "machines.pairCancel"
        | "machines.pairDiscover"
        | "machines.pairConnect"
        | "machines.pairApprove"
        | "machines.pairReject"
        | "machines.pairedDevices"
        | "machines.deviceStatus"
        | "machines.deviceUnpair" => {
            let host_kind = match method.as_str() {
                "machines.pairStatus" => "pair_status",
                "machines.pairStart" => "pair_start",
                "machines.pairCancel" => "pair_cancel",
                "machines.pairDiscover" => "pair_discover",
                "machines.pairConnect" => "pair_connect",
                "machines.pairApprove" => "pair_approve",
                "machines.pairReject" => "pair_reject",
                "machines.pairedDevices" => "devices_list",
                "machines.deviceStatus" => "device_status",
                _ => "device_unpair",
            };
            match host.call(forward_payload(host_kind, &payload)) {
                Ok(reply) => vec![exit_success(&id, reply)],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "machines.remove" => {
            let id_value = payload.get("id").and_then(Value::as_str).unwrap_or("");
            if id_value.starts_with("lan-") {
                match host.call(json!({ "type": "device_unpair", "deviceId": id_value })) {
                    Ok(reply) => vec![exit_success(&id, reply)],
                    Err(error) => vec![exit_failure(&id, &error)],
                }
            } else {
                vec![exit_failure(&id, "HelmR remote status is read-only in this increment.")]
            }
        }
        "machines.add" | "machines.action" => {
            vec![exit_failure(&id, "HelmR remote status is read-only in this increment.")]
        }
        "subscribeVcsStatus" => {
            let mut state_guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            state_guard.add_sub(client_id, &id, SubKind::Vcs);
            drop(state_guard);
            let mut status_request = json!({ "type": "git_status" });
            if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                status_request["cwd"] = json!(cwd);
            }
            let (local, remote) = match host.call(status_request) {
                Ok(reply) => {
                    eprintln!(
                        "helmr-t3shim: vcs status isRepo={} ref={} changed={} remoteBytes={}",
                        reply["local"]["isRepo"],
                        reply["local"]["refName"],
                        reply["local"]["workingTree"]["files"].as_array().map_or(0, Vec::len),
                        reply.get("remote").map_or(0, |value| value.to_string().len())
                    );
                    (reply["local"].clone(), reply.get("remote").cloned().unwrap_or(Value::Null))
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: git_status failed: {error}");
                    (
                        json!({
                            "isRepo": false,
                            "hasWorkingTreeChanges": false,
                            "refName": Value::Null,
                            "workingTree": { "rootPath": "", "files": [], "filesOmitted": false }
                        }),
                        Value::Null,
                    )
                }
            };
            vec![chunk(&id, vec![json!({ "_tag": "snapshot", "local": local, "remote": remote })])]
        }
        "vcs.refreshStatus" => {
            let mut status_request = json!({ "type": "git_status" });
            if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                status_request["cwd"] = json!(cwd);
            }
            match host.call(status_request) {
                Ok(reply) => {
                    let local = reply["local"].clone();
                    let remote = reply.get("remote").cloned().unwrap_or(Value::Null);
                    push_sub_event(
                        state,
                        |kind| matches!(kind, SubKind::Vcs),
                        json!({ "_tag": "localUpdated", "local": local.clone() }),
                    );
                    push_sub_event(
                        state,
                        |kind| matches!(kind, SubKind::Vcs),
                        json!({ "_tag": "remoteUpdated", "remote": remote }),
                    );
                    vec![exit_success(&id, local)]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "vcs.listRefs" => {
            let request = forward_payload("git_list_refs", &payload);
            match host.call(request) {
                Ok(reply) => vec![exit_success(&id, reply)],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "review.getDiffPreview" => {
            let request = forward_payload("git_diff_preview", &payload);
            let result = host.call(request);
            let metadata = payload.get("metadataOnly").and_then(Value::as_bool).unwrap_or(false);
            let kind = payload.get("sourceKind").and_then(Value::as_str).unwrap_or("");
            match &result {
                Ok(reply)
                    if reply.get("type").and_then(Value::as_str) == Some("workspace_error") =>
                {
                    eprintln!(
                        "helmr-t3shim: diff preview kind={kind} metadataOnly={metadata} error={}",
                        reply["failure"]
                    );
                }
                Ok(reply) => {
                    let sources = reply["sources"].as_array();
                    let files = sources
                        .and_then(|list| list.first())
                        .and_then(|source| source["files"].as_array())
                        .map_or(0, Vec::len);
                    let diff_bytes = sources
                        .and_then(|list| list.first())
                        .and_then(|source| source["diff"].as_str())
                        .map_or(0, str::len);
                    eprintln!(
                        "helmr-t3shim: diff preview kind={kind} metadataOnly={metadata} sources={} files={files} diff_bytes={diff_bytes}",
                        sources.map_or(0, Vec::len)
                    );
                }
                Err(error) => eprintln!(
                    "helmr-t3shim: diff preview kind={kind} metadataOnly={metadata} host error: {error}"
                ),
            }
            host_result(&id, result)
        }
        "review.getDiffFileContents" => {
            let request = forward_payload("git_file_contents", &payload);
            let result = host.call(request);
            match &result {
                Ok(reply)
                    if reply.get("type").and_then(Value::as_str) == Some("workspace_error") =>
                {
                    eprintln!("helmr-t3shim: diff file contents error={}", reply["failure"]);
                }
                Ok(_) => eprintln!("helmr-t3shim: diff file contents ok"),
                Err(error) => eprintln!("helmr-t3shim: diff file contents host error: {error}"),
            }
            host_result(&id, result)
        }
        "review.getBranchCommits" => {
            let request = json!({
                "type": "git_branch_commits",
                "cwd": payload.get("cwd").cloned().unwrap_or(json!("")),
                "baseRef": payload.get("baseRef").cloned().unwrap_or(Value::Null),
            });
            let result = host.call(request);
            match &result {
                Ok(reply)
                    if reply.get("type").and_then(Value::as_str) == Some("workspace_error") =>
                {
                    eprintln!("helmr-t3shim: branch commits error={}", reply["failure"]);
                }
                Ok(reply) => eprintln!(
                    "helmr-t3shim: branch commits count={}",
                    reply["commits"].as_array().map_or(0, Vec::len)
                ),
                Err(error) => eprintln!("helmr-t3shim: branch commits host error: {error}"),
            }
            host_result(&id, result)
        }
        "attachments.createUploadUrl" => {
            let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
            let raw_mime = payload.get("mimeType").and_then(Value::as_str).unwrap_or("");
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("image");
            let size = payload.get("sizeBytes").and_then(Value::as_u64).unwrap_or(0);
            let Some(mime) = raster_mime(raw_mime).filter(|_| kind == "image") else {
                let reason = "HelmR/OmO supports raster image attachments (png, jpeg, gif, webp, bmp) only; file and vector attachments are disabled.";
                eprintln!(
                    "helmr-t3shim: attachment upload refused kind={kind} mime={raw_mime}: {reason}"
                );
                return vec![exit_failure(&id, reason)];
            };
            if size > 10 * 1024 * 1024 {
                return vec![exit_failure(&id, "image attachment exceeds the 10 MiB limit")];
            }
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            let attachment_id = loop {
                let token = match random_hex(16) {
                    Ok(token) => token,
                    Err(error) => {
                        drop(guard);
                        return vec![exit_failure(
                            &id,
                            &format!("could not generate attachment id: {error}"),
                        )];
                    }
                };
                let candidate = format!("att-{token}");
                if !guard.pending_attachments.contains_key(&candidate) {
                    break candidate;
                }
            };
            guard.pending_attachments.insert(
                attachment_id.clone(),
                json!({ "name": name, "mimeType": mime, "sizeBytes": size }),
            );
            vec![exit_success(
                &id,
                json!({
                    "attachmentId": attachment_id,
                    "relativeUrl": format!("/helmr/attachments/{attachment_id}/upload"),
                }),
            )]
        }
        "attachments.delete" => {
            let attachment_id =
                payload.get("attachmentId").and_then(Value::as_str).unwrap_or("").to_string();
            state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pending_attachments
                .remove(&attachment_id);
            let _ =
                host.call(json!({ "type": "attachment_delete", "attachmentId": attachment_id }));
            vec![exit_success(&id, Value::Null)]
        }
        "assets.createUrl" => {
            let resource = payload.get("resource").cloned().unwrap_or(Value::Null);
            if resource.get("_tag").and_then(Value::as_str) == Some("attachment") {
                let attachment_id =
                    resource.get("attachmentId").and_then(Value::as_str).unwrap_or("").to_string();
                match host.call(json!({
                    "type": "attachment_get",
                    "attachmentId": attachment_id,
                })) {
                    Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                        let url = format!("/helmr/attachments/{attachment_id}/content");
                        return vec![exit_success(&id, json!({ "url": url, "relativeUrl": url }))];
                    }
                    _ => {
                        return vec![exit_failure_fields(
                            &id,
                            &json!({
                                "failure": "not_found",
                                "operation": "asset",
                                "message": "image attachment was not found on this host",
                            }),
                        )];
                    }
                }
            }
            vec![exit_success(&id, Value::Null)]
        }
        "vcs.stage" | "vcs.unstage" | "vcs.init" => {
            let (host_type, operation) = match method.as_str() {
                "vcs.stage" => ("git_stage", "stage"),
                "vcs.unstage" => ("git_unstage", "unstage"),
                _ => ("git_init", "init"),
            };
            let request = json!({
                "type": host_type,
                "cwd": payload.get("cwd").cloned().unwrap_or(json!("")),
                "paths": payload.get("paths").cloned().unwrap_or(json!([])),
                "approvalId": payload.get("approvalId").cloned().unwrap_or(Value::Null),
            });
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    refresh_vcs(state, host, payload.get("cwd").and_then(Value::as_str));
                    eprintln!("helmr-t3shim: {operation} ok");
                    vec![exit_success(&id, reply)]
                }
                Ok(reply) => {
                    let reason = reply
                        .get("reason")
                        .and_then(Value::as_str)
                        .or_else(|| reply.get("failure").and_then(Value::as_str))
                        .unwrap_or("operation_failed");
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("The Git operation was refused.");
                    eprintln!("helmr-t3shim: {operation} failed reason={reason} message={message}");
                    vec![exit_failure_fields(
                        &id,
                        &json!({
                            "failure": reason,
                            "operation": operation,
                            "message": message,
                        }),
                    )]
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: {operation} failed: {error}");
                    vec![exit_failure(&id, &error)]
                }
            }
        }
        "pullRequests.list" => {
            let mut request = payload.clone();
            request["type"] = json!("github_pr_list");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    eprintln!(
                        "helmr-t3shim: pullRequests.list results={} errors={}",
                        reply["results"].as_array().map_or(0, Vec::len),
                        reply["errors"].as_array().map_or(0, Vec::len)
                    );
                    vec![exit_success(&id, build_pr_list(&reply))]
                }
                Ok(reply) => vec![exit_failure_fields(
                    &id,
                    &github_failure_fields(&reply, "pullRequests.list"),
                )],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "pullRequests.listStats" => {
            let request = json!({
                "type": "github_pr_list_stats",
                "refs": payload.get("refs").cloned().unwrap_or_else(|| json!([])),
            });
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    vec![exit_success(&id, json!({ "stats": reply["stats"].clone() }))]
                }
                Ok(reply) => vec![exit_failure_fields(
                    &id,
                    &github_failure_fields(&reply, "pullRequests.listStats"),
                )],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "pullRequests.detail" => {
            let mut request = payload.clone();
            request["type"] = json!("github_pr_view");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    eprintln!(
                        "helmr-t3shim: pullRequests.detail repo={} number={}",
                        reply["repository"].as_str().unwrap_or(""),
                        reply["data"]["number"].as_u64().unwrap_or(0)
                    );
                    vec![exit_success(&id, build_pr_detail(&reply))]
                }
                Ok(reply) => vec![exit_failure_fields(
                    &id,
                    &github_failure_fields(&reply, "pullRequests.detail"),
                )],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "pullRequests.activity" => {
            let mut request = payload.clone();
            request["type"] = json!("github_pr_view");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    vec![exit_success(&id, build_pr_activity(&reply))]
                }
                Ok(reply) => vec![exit_failure_fields(
                    &id,
                    &github_failure_fields(&reply, "pullRequests.activity"),
                )],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "pullRequests.checks" => {
            let mut request = payload.clone();
            request["type"] = json!("github_pr_view");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    vec![exit_success(&id, build_pr_checks(&reply))]
                }
                Ok(reply) => vec![exit_failure_fields(
                    &id,
                    &github_failure_fields(&reply, "pullRequests.checks"),
                )],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "pullRequests.stack" => vec![exit_success(&id, Value::Null)],
        "pullRequests.linkedThreads" => vec![exit_success(&id, json!({ "threads": [] }))],
        "pullRequests.artifacts" => {
            vec![exit_success(&id, json!({ "items": [], "hasNextPage": false, "html": null }))]
        }
        "pullRequests.filesViewed" => {
            vec![exit_success(&id, json!({ "files": [], "truncated": false }))]
        }
        "pullRequests.invalidate" => vec![exit_success(&id, Value::Null)],
        "bots.subscribe" => match host.call(json!({ "type": "dori_status" })) {
            Ok(reply) => {
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.add_sub(client_id, &id, SubKind::BotsList);
                guard.dori_status = Some(reply.clone());
                let bot = build_dori_bot(&reply, &guard);
                guard.last_dori_bot = Some(bot.clone());
                vec![chunk(&id, vec![json!({ "bots": [bot] })])]
            }
            Err(error) => {
                eprintln!("helmr-t3shim: bots.subscribe dori_status failed: {error}");
                vec![exit_failure(&id, &error)]
            }
        },
        "bots.subscribeLive" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::Bots,
            );
            vec![chunk(&id, vec![json!({ "bots": [], "sessions": [] })])]
        }
        "bots.subscribeReactions" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::Bots,
            );
            vec![chunk(&id, vec![json!([])])]
        }
        "botPets.subscribeJobs" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::Bots,
            );
            vec![chunk(&id, vec![json!({ "jobs": [] })])]
        }
        "scheduledTasks.subscribe" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::Bots,
            );
            vec![chunk(&id, vec![json!({ "timeZone": "UTC", "tasks": [] })])]
        }
        "botPets.list" => {
            vec![exit_success(&id, json!({ "custom": [], "overlays": [] }))]
        }
        "bots.subscribeHiddenRuns" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::Bots,
            );
            vec![chunk(&id, vec![json!({ "whole": [], "prompts": [] })])]
        }
        "bots.subscribeMessageReactions" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::Bots,
            );
            vec![chunk(&id, vec![json!({ "reactions": [] })])]
        }
        "bots.subscribeOkCards" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::Bots,
            );
            vec![chunk(&id, vec![json!({ "cards": [] })])]
        }
        "bots.subscribeThreads" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::BotsThreads,
            );
            match host.call(json!({ "type": "dori_threads" })) {
                Ok(reply) => {
                    let host_threads =
                        reply.get("threads").and_then(Value::as_array).cloned().unwrap_or_default();
                    let wire = {
                        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.dori_threads = host_threads;
                        wire_dori_threads(&guard.dori_threads, guard.threads.get(DORI_THREAD_ID))
                    };
                    vec![chunk(&id, vec![json!({ "threads": wire })])]
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: bots.subscribeThreads failed: {error}");
                    vec![chunk(&id, vec![json!({ "threads": [] })])]
                }
            }
        }
        "bots.threadReply" => {
            let mut request = json!({
                "type": "dori_thread_send",
                "parentId": payload.get("parentId").cloned().unwrap_or(Value::Null),
                "text": payload.get("text").cloned().unwrap_or(json!(" ")),
            });
            if let Some(message_id) = payload.get("messageId") {
                request["messageId"] = message_id.clone();
            }
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    vec![exit_success(
                        &id,
                        json!({
                            "duplicate": reply.get("duplicate").cloned().unwrap_or(json!(false)),
                            "inboundId": reply.get("inboundId").cloned().unwrap_or(Value::Null),
                            "messageId": reply.get("originMessageId").cloned().unwrap_or(Value::Null),
                            "status": reply.get("status").cloned().unwrap_or(Value::Null),
                        }),
                    )]
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused the thread reply")
                        .to_string();
                    vec![exit_failure(&id, &message)]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "bots.threadVisit" => {
            let visited_at = payload.get("visitedAt").and_then(wire_ms).unwrap_or_else(now_ms);
            match host.call(json!({
                "type": "dori_thread_visit",
                "parentId": payload.get("parentId").cloned().unwrap_or(Value::Null),
                "visitedAt": visited_at,
            })) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    vec![exit_success(
                        &id,
                        json!({ "readAt": reply.get("readAt").cloned().unwrap_or(Value::Null) }),
                    )]
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused the thread visit")
                        .to_string();
                    vec![exit_failure(&id, &message)]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "bots.subscribeInbound" => {
            state.lock().unwrap_or_else(PoisonError::into_inner).add_sub(
                client_id,
                &id,
                SubKind::BotsInbound,
            );
            match host.call(json!({ "type": "inbound_list" })) {
                Ok(reply) => vec![chunk(
                    &id,
                    vec![json!({
                        "inbound": wire_inbound_list(reply.get("inbound")),
                        "unread": reply.get("unread").cloned().unwrap_or(json!(0)),
                    })],
                )],
                Err(error) => {
                    eprintln!("helmr-t3shim: bots.subscribeInbound failed: {error}");
                    vec![exit_failure(&id, &error)]
                }
            }
        }
        "bots.inboundSeen" | "bots.inboundReply" | "bots.inboundIgnore" => {
            let mut request = payload.clone();
            request["type"] = json!(match method.as_str() {
                "bots.inboundSeen" => "inbound_seen",
                "bots.inboundReply" => "inbound_reply",
                _ => "inbound_ignore",
            });
            if let Some(item_id) = request.get("id").cloned() {
                request["itemId"] = item_id;
                if let Some(object) = request.as_object_mut() {
                    object.remove("id");
                }
            }
            inbound_result_frames(&id, host.call(request))
        }
        "bots.activityList" => {
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(50);
            match host.call(json!({ "type": "dori_activity", "limit": limit })) {
                Ok(reply) => {
                    vec![exit_success(&id, json!({ "entries": build_dori_activity(&reply) }))]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "bots.artifactsList" => {
            vec![exit_success(&id, json!({ "root": "", "entries": [], "truncated": false }))]
        }
        "bots.memoryList" => vec![exit_success(&id, json!({ "notes": [] }))],
        "bots.skillsList" => match host.call(json!({ "type": "dori_skills" })) {
            Ok(reply) => {
                let skills =
                    reply.get("skills").and_then(Value::as_array).cloned().unwrap_or_default();
                vec![exit_success(&id, json!({ "skills": skills }))]
            }
            Err(error) => vec![exit_failure(&id, &error)],
        },
        "botSecrets.list" => vec![exit_success(&id, json!({ "secrets": [] }))],
        "bots.setPaused"
        | "bots.update"
        | "bots.clearChat"
        | "bots.delete"
        | "bots.startMaker"
        | "bots.create"
        | "bots.watchThread"
        | "bots.stopWatching"
        | "bots.answerOk"
        | "bots.retryRun"
        | "bots.reactToMessage" => {
            vec![exit_failure(&id, "The Dori bot is a read-only adapter in HelmR.")]
        }
        "pullRequests.subscribeRefreshes" => {
            let mut state_guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            state_guard.add_sub(client_id, &id, SubKind::Other);
            vec![chunk(&id, vec![json!({ "revision": 0, "scope": {} })])]
        }
        "pullRequests.diffFileContents" => {
            let mut request = payload.clone();
            request["type"] = json!("github_pr_file_contents");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    eprintln!(
                        "helmr-t3shim: diffFileContents path={} bytes={}",
                        reply["path"].as_str().unwrap_or(""),
                        reply["sizeBytes"].as_u64().unwrap_or(0)
                    );
                    vec![exit_success(&id, reply)]
                }
                Ok(reply) => vec![exit_failure_fields(
                    &id,
                    &github_failure_fields(&reply, "pullRequests.diffFileContents"),
                )],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "pullRequests.threadComments" => {
            vec![exit_success(&id, json!({ "comments": [], "nextCursor": null }))]
        }
        "pullRequests.reviewGuide" | "pullRequests.generateReviewGuide" => {
            vec![exit_failure_fields(
                &id,
                &json!({
                    "failure": "operation_failed",
                    "operation": "pullRequests.reviewGuide",
                    "message": "Review guide generation is not available in read-only HelmR mode.",
                }),
            )]
        }
        "pullRequests.runAction"
        | "pullRequests.update"
        | "pullRequests.updateComment"
        | "pullRequests.setReaction"
        | "pullRequests.submitReview"
        | "pullRequests.comment"
        | "pullRequests.setThreadResolution"
        | "pullRequests.replyToThread"
        | "pullRequests.setLabels"
        | "pullRequests.requestReviewers"
        | "pullRequests.setFilesViewed" => vec![exit_failure_fields(
            &id,
            &json!({
                "failure": "operation_failed",
                "operation": "pullRequests",
                "message": "Mutating pull request actions are disabled in HelmR mode (read-only source control).",
            }),
        )],
        "issues.list" => {
            let mut request = payload.clone();
            request["type"] = json!("github_issue_list");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    eprintln!(
                        "helmr-t3shim: issues.list results={} errors={}",
                        reply["results"].as_array().map_or(0, Vec::len),
                        reply["errors"].as_array().map_or(0, Vec::len)
                    );
                    vec![exit_success(&id, build_issue_list(&reply))]
                }
                Ok(reply) => {
                    vec![exit_failure_fields(&id, &github_failure_fields(&reply, "issues.list"))]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "issues.detail" => {
            let mut request = payload.clone();
            request["type"] = json!("github_issue_detail");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    eprintln!(
                        "helmr-t3shim: issues.detail repo={} number={}",
                        reply["repository"].as_str().unwrap_or(""),
                        reply["data"]["number"].as_u64().unwrap_or(0)
                    );
                    vec![exit_success(&id, build_issue_detail(&reply))]
                }
                Ok(reply) => {
                    vec![exit_failure_fields(&id, &github_failure_fields(&reply, "issues.detail"))]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "issues.comments" => {
            let mut request = payload.clone();
            request["type"] = json!("github_issue_comments");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    vec![exit_success(&id, build_issues_comments(&reply))]
                }
                Ok(reply) => vec![exit_failure_fields(
                    &id,
                    &github_failure_fields(&reply, "issues.comments"),
                )],
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "issues.linkedThreads" => vec![exit_success(&id, json!({ "threads": [] }))],
        "issues.candidates" => vec![exit_success(
            &id,
            json!({ "labels": [], "assignees": [], "assigneeSearch": false, "truncated": false }),
        )],
        "issues.templates" => vec![exit_success(
            &id,
            json!({ "templates": [], "externalTemplates": [], "blankIssuesEnabled": false }),
        )],
        "issues.create"
        | "issues.update"
        | "issues.setState"
        | "issues.comment"
        | "issues.updateComment"
        | "issues.deleteComment"
        | "issues.react" => vec![exit_failure_fields(
            &id,
            &json!({
                "failure": "operation_failed",
                "operation": "issues",
                "message": "Creating, editing, closing or commenting on issues is disabled in HelmR mode (read-only source control).",
            }),
        )],
        "git_approval_grant" | "git.approvalGrant" => {
            let mut request = payload.clone();
            request["type"] = json!("git_approval_grant");
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    vec![exit_success(&id, reply)]
                }
                Ok(reply) => {
                    let reason =
                        reply.get("reason").and_then(Value::as_str).unwrap_or("operation_failed");
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("The approval request was refused.");
                    eprintln!(
                        "helmr-t3shim: approval grant failed reason={reason} message={message}"
                    );
                    vec![exit_failure_fields(
                        &id,
                        &json!({
                            "failure": reason,
                            "operation": "approval",
                            "message": message,
                        }),
                    )]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "git.runStackedAction" => {
            let action_id =
                payload.get("actionId").and_then(Value::as_str).unwrap_or("").to_string();
            let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
            let request = json!({
                "type": "git_run_action",
                "action": action,
                "cwd": payload.get("cwd").cloned().unwrap_or(json!("")),
                "commitMessage": payload.get("commitMessage").cloned().unwrap_or(Value::Null),
                "featureBranch": payload.get("featureBranch").cloned().unwrap_or(json!(false)),
                "expectedBranch": payload.get("expectedBranch").cloned().unwrap_or(Value::Null),
                "filePaths": payload.get("filePaths").cloned().unwrap_or(Value::Null),
                "approvalId": payload.get("approvalId").cloned().unwrap_or(Value::Null),
            });
            let reply = host.call(request);
            let events = match reply {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let sha =
                        reply.get("commitSha").and_then(Value::as_str).unwrap_or("").to_string();
                    let message =
                        reply.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                    let branch = reply.get("branch").and_then(Value::as_str).map(str::to_string);
                    let remote = reply.get("remote").and_then(Value::as_str).unwrap_or("");
                    let pushed = reply.get("pushed").and_then(Value::as_bool).unwrap_or(false);
                    let pushed_branch =
                        reply.get("pushedBranch").and_then(Value::as_str).unwrap_or(&message);
                    refresh_vcs(state, host, payload.get("cwd").and_then(Value::as_str));
                    let short: String = sha.chars().take(12).collect();
                    let branch_part = branch
                        .as_ref()
                        .map(|name| json!({ "status": "created", "name": name }))
                        .unwrap_or_else(|| json!({ "status": "skipped" }));
                    eprintln!(
                        "helmr-t3shim: git action {action} ok pushed={pushed} sha={short} remote={remote}"
                    );
                    let mut events = Vec::new();
                    if action == "commit" {
                        let mut started = json!({
                            "actionId": action_id,
                            "kind": "phase_started",
                            "phase": "commit",
                            "label": "Committing...",
                        });
                        if let Some(name) = &branch {
                            started["createdBranch"] = json!(name);
                        }
                        events.push(started);
                        events.push(json!({
                            "actionId": action_id,
                            "kind": "action_finished",
                            "result": {
                                "action": "commit",
                                "branch": branch_part,
                                "commit": { "status": "created", "commitSha": sha },
                                "push": { "status": "skipped" },
                                "pr": { "status": "skipped" },
                                "toast": {
                                    "title": format!("Committed {short}"),
                                    "description": message,
                                    "cta": { "kind": "none" }
                                }
                            }
                        }));
                    } else if action == "push" {
                        events.push(json!({
                            "actionId": action_id,
                            "kind": "phase_started",
                            "phase": "push",
                            "label": "Pushing...",
                        }));
                        events.push(json!({
                            "actionId": action_id,
                            "kind": "action_finished",
                            "result": {
                                "action": "push",
                                "branch": branch_part,
                                "commit": { "status": "skipped" },
                                "push": { "status": "pushed", "name": pushed_branch },
                                "pr": { "status": "skipped" },
                                "toast": {
                                    "title": "Pushed",
                                    "description": message,
                                    "cta": { "kind": "none" }
                                }
                            }
                        }));
                    } else {
                        let mut commit_started = json!({
                            "actionId": action_id,
                            "kind": "phase_started",
                            "phase": "commit",
                            "label": "Committing...",
                        });
                        if let Some(name) = &branch {
                            commit_started["createdBranch"] = json!(name);
                        }
                        events.push(commit_started);
                        events.push(json!({
                            "actionId": action_id,
                            "kind": "phase_started",
                            "phase": "push",
                            "label": "Pushing...",
                        }));
                        let description = if remote.is_empty() {
                            message.clone()
                        } else {
                            format!("{short} -> {remote}")
                        };
                        events.push(json!({
                            "actionId": action_id,
                            "kind": "action_finished",
                            "result": {
                                "action": action,
                                "branch": branch_part,
                                "commit": { "status": "created", "commitSha": sha },
                                "push": { "status": "pushed", "name": pushed_branch },
                                "pr": { "status": "skipped" },
                                "toast": {
                                    "title": "Committed and pushed",
                                    "description": description,
                                    "cta": { "kind": "none" }
                                }
                            }
                        }));
                    }
                    events
                }
                Ok(reply) => {
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("The Git action failed.")
                        .to_string();
                    let phase =
                        reply.get("phase").and_then(Value::as_str).unwrap_or("commit").to_string();
                    let created =
                        reply.get("createdBranch").and_then(Value::as_str).map(str::to_string);
                    eprintln!("helmr-t3shim: git action {action} failed phase={phase}: {message}");
                    let mut finished = json!({
                        "actionId": action_id,
                        "kind": "action_failed",
                        "phase": phase,
                        "message": message,
                    });
                    if let Some(branch) = created {
                        finished["createdBranch"] = json!(branch);
                    }
                    vec![
                        json!({
                            "actionId": action_id,
                            "kind": "phase_started",
                            "phase": phase,
                            "label": if phase == "push" { "Pushing..." } else { "Committing..." },
                        }),
                        finished,
                    ]
                }
                Err(error) => {
                    eprintln!("helmr-t3shim: git action {action} host error: {error}");
                    vec![
                        json!({
                            "actionId": action_id,
                            "kind": "phase_started",
                            "phase": "commit",
                            "label": "Committing...",
                        }),
                        json!({
                            "actionId": action_id,
                            "kind": "action_failed",
                            "phase": "commit",
                            "message": error,
                        }),
                    ]
                }
            };
            vec![chunk(&id, events), exit_success(&id, Value::Null)]
        }
        "projects.listEntries" => {
            let directory = payload.get("directoryPath").cloned().unwrap_or(json!(""));
            let request = json!({
                "type": "workspace_list_entries",
                "cwd": payload.get("cwd").cloned().unwrap_or(Value::Null),
                "directoryPath": directory.clone(),
            });
            let result = host.call(request);
            match &result {
                Ok(reply)
                    if reply.get("type").and_then(Value::as_str) == Some("workspace_error") =>
                {
                    eprintln!(
                        "helmr-t3shim: listEntries dir={directory} error={}",
                        reply["failure"]
                    );
                }
                Ok(reply) => eprintln!(
                    "helmr-t3shim: listEntries dir={directory} entries={}",
                    reply["entries"].as_array().map_or(0, Vec::len)
                ),
                Err(error) => {
                    eprintln!("helmr-t3shim: listEntries dir={directory} host error: {error}")
                }
            }
            host_result(&id, result)
        }
        "projects.readFile" => {
            let relative = payload.get("relativePath").cloned().unwrap_or(json!(""));
            let request = json!({
                "type": "workspace_read_file",
                "cwd": payload.get("cwd").cloned().unwrap_or(Value::Null),
                "relativePath": relative.clone(),
            });
            let result = host.call(request);
            match &result {
                Ok(reply)
                    if reply.get("type").and_then(Value::as_str) == Some("workspace_error") =>
                {
                    eprintln!("helmr-t3shim: readFile path={relative} error={}", reply["failure"]);
                }
                Ok(_) => eprintln!("helmr-t3shim: readFile path={relative} ok"),
                Err(error) => {
                    eprintln!("helmr-t3shim: readFile path={relative} host error: {error}")
                }
            }
            host_result(&id, result)
        }
        "projects.writeFile" => {
            let relative = payload.get("relativePath").cloned().unwrap_or(json!(""));
            let request = json!({
                "type": "workspace_write_file",
                "cwd": payload.get("cwd").cloned().unwrap_or(Value::Null),
                "relativePath": relative.clone(),
                "contents": payload.get("contents").cloned().unwrap_or(json!("")),
                "ifRevisions": payload.get("ifRevisions").cloned().unwrap_or(Value::Null),
            });
            let result = host.call(request);
            match &result {
                Ok(reply)
                    if reply.get("type").and_then(Value::as_str) == Some("workspace_error") =>
                {
                    eprintln!("helmr-t3shim: writeFile path={relative} error={}", reply["failure"]);
                }
                Ok(reply) => eprintln!(
                    "helmr-t3shim: writeFile path={relative} ok bytes={}",
                    reply["byteLength"]
                ),
                Err(error) => {
                    eprintln!("helmr-t3shim: writeFile path={relative} host error: {error}")
                }
            }
            host_result(&id, result)
        }
        "projects.searchEntries" => {
            let request = json!({
                "type": "workspace_search_entries",
                "cwd": payload.get("cwd").cloned().unwrap_or(Value::Null),
                "query": payload.get("query").cloned().unwrap_or(json!("")),
                "limit": payload.get("limit").cloned().unwrap_or(json!(50)),
            });
            host_result(&id, host.call(request))
        }
        "projects.searchContents" => {
            let request = json!({
                "type": "workspace_search_contents",
                "cwd": payload.get("cwd").cloned().unwrap_or(Value::Null),
                "query": payload.get("query").cloned().unwrap_or(json!("")),
                "limit": payload.get("limit").cloned().unwrap_or(json!(100)),
                "caseSensitive": payload.get("caseSensitive").cloned().unwrap_or(json!(false)),
                "wholeWord": payload.get("wholeWord").cloned().unwrap_or(json!(false)),
                "useRegex": payload.get("useRegex").cloned().unwrap_or(json!(false)),
            });
            host_result(&id, host.call(request))
        }
        "projects.mutate" => {
            let command = payload.get("type").and_then(Value::as_str).unwrap_or("");
            let host_kind = match command {
                "project.create" => Some("project_create"),
                "project.update" => Some("project_update"),
                "project.delete" => Some("project_delete"),
                _ => None,
            };
            let Some(host_kind) = host_kind else {
                let message = format!("Unsupported project command: {command}");
                return vec![exit_failure(&id, &message)];
            };
            let request = forward_payload(host_kind, &payload);
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let projects = reply
                        .get("projects")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                    if !projects.is_empty() {
                        state.projects = projects;
                    }
                    state.refresh_default_project_identity();
                    if command == "project.delete" {
                        let deleted_project = payload
                            .get("projectId")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if let Some(ids) = reply.get("removedThreadIds").and_then(Value::as_array) {
                            for thread_id in ids.iter().filter_map(Value::as_str) {
                                state.threads.remove(thread_id);
                                state.dirty_threads.insert(thread_id.to_string());
                            }
                        }
                        if let Some(default) = reply.get("defaultProjectId").and_then(Value::as_str)
                        {
                            state.default_project_id = default.to_string();
                            state.refresh_default_project_identity();
                        }
                        if let Some(overrides) = state.project_settings_overrides.as_object_mut() {
                            overrides.remove(&deleted_project);
                        }
                        eprintln!(
                            "helmr-t3shim: project delete state updated removedThreads={} worktreeCleanup={}",
                            reply
                                .get("removedThreadIds")
                                .and_then(Value::as_array)
                                .map(Vec::len)
                                .unwrap_or(0),
                            reply
                                .get("worktreeCleanup")
                                .map(Value::to_string)
                                .unwrap_or_else(|| "[]".into())
                        );
                    }
                    state.dirty_shell = true;
                    eprintln!(
                        "helmr-t3shim: {command} ok projectId={} projects={}",
                        reply.get("projectId").and_then(Value::as_str).unwrap_or(""),
                        state.projects.len()
                    );
                    vec![exit_success(&id, json!({}))]
                }
                Ok(reply) => {
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("The project command failed on helmr-host.");
                    eprintln!("helmr-t3shim: {command} failed: {message}");
                    vec![exit_failure_fields(
                        &id,
                        &json!({
                            "failure": "operation_failed",
                            "operation": "project",
                            "message": message,
                        }),
                    )]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "filesystem.browse" => {
            let partial = payload.get("partialPath").and_then(Value::as_str).unwrap_or("");
            let path = std::path::Path::new(partial);
            let mut entries: Vec<Value> = Vec::new();
            let mut missing = false;
            match std::fs::read_dir(path) {
                Ok(read) => {
                    for entry in read.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with('.') {
                            continue;
                        }
                        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                            || name.starts_with('.')
                        {
                            entries.push(json!({
                                "name": name,
                                "kind": if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) { "directory" } else { "file" }
                            }));
                        }
                    }
                }
                Err(_) => missing = true,
            }
            if missing {
                vec![exit_failure_fields(
                    &id,
                    &json!({
                        "failure": "path_missing",
                        "operation": "browse",
                        "pathMissing": true,
                        "message": format!("Folder not found: {partial}"),
                    }),
                )]
            } else {
                entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                vec![exit_success(&id, json!({ "entries": entries }))]
            }
        }
        "orchestration.dispatchCommand" => dispatch_command(&id, &payload, state, host),
        "orchestration.launchThread" => launch_thread(&id, &payload, state, host),
        "orchestration.getTurnItem" => {
            let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
            let item_id = payload.get("itemId").and_then(Value::as_str).unwrap_or("");
            let state = state.lock().unwrap_or_else(PoisonError::into_inner);
            let item = state.turn_item(thread_id, item_id);
            vec![exit_success(&id, json!({ "item": item }))]
        }
        "orchestration.getArchivedShellSnapshot" => {
            let state = state.lock().unwrap_or_else(PoisonError::into_inner);
            let threads: Vec<Value> = state
                .threads
                .values()
                .filter(|thread| thread.archived_ms.is_some())
                .map(|thread| state.thread_record(thread))
                .collect();
            vec![exit_success(&id, json!({ "threads": threads }))]
        }
        "server.getUsageSummary" => {
            let mut request = payload.clone();
            request["type"] = json!("usage_summary");
            match host.call(request) {
                Ok(mut reply) => {
                    if let Some(object) = reply.as_object_mut() {
                        object.remove("type");
                        object.remove("id");
                    }
                    vec![exit_success(&id, reply)]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        "server.refreshUsageRates" => vec![exit_success(&id, json!({}))],
        "server.refreshProviders" => {
            refresh_catalog(state, host);
            vec![exit_success(&id, json!({}))]
        }
        "server.updateSettings" => {
            let patch = payload.get("patch").cloned().unwrap_or(Value::Null);
            match host.call(json!({ "type": "update_settings", "patch": patch })) {
                Ok(reply) => {
                    {
                        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(provider) = reply.get("provider").and_then(Value::as_str) {
                            state.default_provider = provider.to_string();
                        }
                        if let Some(model) = reply.get("model").and_then(Value::as_str) {
                            state.default_model = model.to_string();
                            state.model = model.to_string();
                        }
                        if let Some(mode) = reply.get("runtimeMode").and_then(Value::as_str) {
                            state.default_runtime_mode = mode.to_string();
                        }
                        if let Some(mode) =
                            reply.get("defaultThreadEnvMode").and_then(Value::as_str)
                        {
                            state.default_thread_env_mode = mode.to_string();
                        }
                        if let Some(overrides) = reply.get("projectSettingsOverrides") {
                            state.project_settings_overrides = overrides.clone();
                        }
                    }
                    let settings = {
                        let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        state
                            .config_snapshot()
                            .pointer("/config/settings")
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                    };
                    eprintln!(
                        "helmr-t3shim: updateSettings applied provider={} model={} runtimeMode={} permissionPreset={}",
                        reply.get("provider").and_then(Value::as_str).unwrap_or(""),
                        reply.get("model").and_then(Value::as_str).unwrap_or(""),
                        reply.get("runtimeMode").and_then(Value::as_str).unwrap_or(""),
                        reply.get("permissionPreset").and_then(Value::as_str).unwrap_or(""),
                    );
                    vec![exit_success(&id, settings)]
                }
                Err(error) => vec![exit_failure(&id, &error)],
            }
        }
        other => {
            if other.starts_with("subscribe") || other.starts_with("orchestration.subscribe") {
                eprintln!("helmr-t3shim: unhandled stream {other}");
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                state.add_sub(client_id, &id, SubKind::Other);
                Vec::new()
            } else {
                eprintln!("helmr-t3shim: unhandled call {other}");
                vec![exit_success(&id, Value::Null)]
            }
        }
    }
}

fn sync_thread_from_reply(state: &Mutex<ShimState>, reply: &Value) {
    let Some(detail) = reply.get("thread") else { return };
    let id = detail.get("id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        return;
    }
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = state.threads.get_mut(id) {
        if let Some(title) = detail.get("title").and_then(Value::as_str) {
            existing.title = title.to_string();
        }
        if let Some(provider) = detail.get("provider").and_then(Value::as_str) {
            existing.provider = provider.to_string();
        }
        if let Some(model) = detail.get("model").and_then(Value::as_str) {
            existing.model = model.to_string();
        }
        if let Some(mode) = detail.get("runtimeMode").and_then(Value::as_str) {
            existing.runtime_mode = mode.to_string();
        }
        if let Some(project_id) = detail.get("projectId").and_then(Value::as_str) {
            existing.project_id = project_id.to_string();
        }
        existing.branch = detail.get("branch").and_then(Value::as_str).map(str::to_string);
        existing.worktree_path =
            detail.get("worktreePath").and_then(Value::as_str).map(str::to_string);
        existing.archived_ms = detail.get("archivedAt").and_then(Value::as_u64);
        existing.forked_from_thread_id =
            detail.get("forkedFromThreadId").and_then(Value::as_str).map(str::to_string);
        existing.forked_from_run_id =
            detail.get("forkedFromRunId").and_then(Value::as_str).map(str::to_string);
        existing.last_visited_ms = detail.get("lastVisitedAt").and_then(Value::as_u64);
        // A freshly created thread may already have been listed by threads_changed. Hydrate it
        // now from the create reply so an early subscribeThread does not overwrite event ids.
        existing.hydrate_from_detail(detail);
    } else {
        let now = now_ms();
        let mut thread = ThreadState::from_summary(detail, now);
        if thread.project_id.is_empty() {
            thread.project_id = state.default_project_id.clone();
        }
        let (default_provider, default_model, default_runtime) =
            state.project_defaults(Some(&thread.project_id));
        if thread.provider.is_empty() {
            thread.provider = default_provider;
        }
        if thread.model.is_empty() {
            thread.model = default_model;
        }
        if thread.runtime_mode.is_empty() {
            thread.runtime_mode = default_runtime;
        }
        thread.hydrate_from_detail(detail);
        state.threads.insert(id.to_string(), thread);
    }
    state.shell_updates.push(ShellUpdate::Thread(id.to_string()));
    state.dirty_threads.insert(id.to_string());
}

fn clear_pending_message(state: &Mutex<ShimState>, thread_id: &str) {
    if let Some(thread) =
        state.lock().unwrap_or_else(PoisonError::into_inner).threads.get_mut(thread_id)
    {
        thread.pending_user_message = None;
    }
}

fn launch_thread(
    id: &str,
    payload: &Value,
    state: &Mutex<ShimState>,
    host: &Arc<Host>,
) -> Vec<Value> {
    let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
    if thread_id.is_empty() {
        return vec![exit_failure(id, "launchThread needs a threadId")];
    }
    let project_id = payload.get("projectId").and_then(Value::as_str);
    let (known, default_provider, default_model, default_runtime) = {
        let state = state.lock().unwrap_or_else(PoisonError::into_inner);
        let (provider, model, runtime) = state.project_defaults(project_id);
        (state.threads.contains_key(&thread_id), provider, model, runtime)
    };
    let selection = payload.get("modelSelection");
    let provider = selection
        .and_then(|value| value.get("instanceId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&default_provider)
        .to_string();
    let model = selection
        .and_then(|value| value.get("model"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&default_model)
        .to_string();
    let runtime_mode = payload
        .get("runtimeMode")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&default_runtime)
        .to_string();
    if !known {
        let title = payload.get("title").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let mut request = json!({
            "type": "create_thread",
            "threadId": thread_id,
            "provider": provider,
            "model": model,
            "runtimeMode": runtime_mode,
        });
        if let Some(project_id) = payload.get("projectId").and_then(Value::as_str) {
            request["projectId"] = json!(project_id);
        }
        if let Some(strategy) = payload.get("workspaceStrategy") {
            request["workspaceStrategy"] = strategy.clone();
        }
        if !title.is_empty() {
            request["title"] = json!(title);
        }
        match host.call(request) {
            Ok(reply) => {
                if reply.get("thread").is_none() {
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host could not create the thread");
                    return vec![exit_failure(id, message)];
                }
                sync_thread_from_reply(state, &reply);
            }
            Err(error) => return vec![exit_failure(id, &error)],
        }
    } else if let Some(thread) =
        state.lock().unwrap_or_else(PoisonError::into_inner).threads.get_mut(&thread_id)
    {
        thread.provider = provider.clone();
        thread.model = model.clone();
        thread.runtime_mode = runtime_mode.clone();
    }
    let initial = payload.get("initialMessage");
    if let Some(text) = initial
        .and_then(|message| message.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let message_id = initial
            .and_then(|message| message.get("messageId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let initial_attachments = initial
            .and_then(|message| message.get("attachments"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if message_id.is_some() {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(thread) = state.threads.get_mut(&thread_id) {
                thread.pending_user_message = message_id;
            }
        }
        match host.call(json!({
            "type": "send",
            "threadId": thread_id,
            "text": text,
            "provider": provider,
            "model": model,
            "runtimeMode": runtime_mode,
            "attachments": initial_attachments,
        })) {
            Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {}
            Ok(reply) => {
                clear_pending_message(state, &thread_id);
                let message = reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("helmr-host refused the first message")
                    .to_string();
                return vec![exit_failure(id, &message)];
            }
            Err(error) => {
                clear_pending_message(state, &thread_id);
                return vec![exit_failure(id, &error)];
            }
        }
    }
    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
    vec![exit_success(id, json!({ "sequence": seq }))]
}

fn dispatch_command(
    id: &str,
    payload: &Value,
    state: &Mutex<ShimState>,
    host: &Arc<Host>,
) -> Vec<Value> {
    let thread_id = payload.get("threadId").and_then(Value::as_str).unwrap_or_default().to_string();
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "thread.create" => {
            let title = payload.get("title").and_then(Value::as_str).map(str::trim).unwrap_or("");
            let project_id = payload.get("projectId").and_then(Value::as_str);
            let (default_provider, default_model, default_runtime) = {
                let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                state.project_defaults(project_id)
            };
            let selection = payload.get("modelSelection");
            let provider = selection
                .and_then(|value| value.get("instanceId"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(&default_provider)
                .to_string();
            let model = selection
                .and_then(|value| value.get("model"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(&default_model)
                .to_string();
            let runtime_mode = payload
                .get("runtimeMode")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(&default_runtime)
                .to_string();
            let mut request = json!({
                "type": "create_thread",
                "provider": provider,
                "model": model,
                "runtimeMode": runtime_mode,
            });
            if let Some(project_id) = payload.get("projectId").and_then(Value::as_str) {
                request["projectId"] = json!(project_id);
            }
            if let Some(strategy) = payload.get("workspaceStrategy") {
                request["workspaceStrategy"] = strategy.clone();
            }
            if let Some(branch) = payload.get("branch").and_then(Value::as_str) {
                request["branch"] = json!(branch);
            }
            if let Some(path) = payload.get("worktreePath").and_then(Value::as_str) {
                request["worktreePath"] = json!(path);
            }
            if !thread_id.is_empty() {
                request["threadId"] = json!(thread_id);
            }
            if !title.is_empty() {
                request["title"] = json!(title);
            }
            match host.call(request) {
                Ok(reply) => {
                    sync_thread_from_reply(state, &reply);
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "message.dispatch" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            let message_id = payload.get("messageId").and_then(Value::as_str).map(str::to_owned);
            let attachments =
                payload.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default();
            for attachment in &attachments {
                let kind = attachment
                    .get("type")
                    .or_else(|| attachment.get("kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if kind != "image" {
                    return vec![exit_failure(
                        id,
                        "HelmR/OmO supports image attachments only; file attachments are disabled because the OmO RPC prompt schema has no generic file attachment field.",
                    )];
                }
            }
            if thread_id == DORI_THREAD_ID {
                if !attachments.is_empty() {
                    return vec![exit_failure(id, "The Dori bot chat accepts text only in HelmR.")];
                }
                let mut request = json!({ "type": "dori_chat_send", "text": text });
                if let Some(message_id) = message_id.as_deref() {
                    request["messageId"] = json!(message_id);
                }
                return match host.call(request) {
                    Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                        let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                        let duplicate =
                            reply.get("duplicate").and_then(Value::as_bool) == Some(true);
                        if duplicate && let Some(duplicate_id) = message_id.as_deref() {
                            let origin = reply.get("originMessageId").and_then(Value::as_str);
                            let changed = {
                                let mut guard =
                                    state.lock().unwrap_or_else(PoisonError::into_inner);
                                let changed = match guard.threads.get_mut(DORI_THREAD_ID) {
                                    Some(thread) => {
                                        alias_deduped_user(thread, duplicate_id, origin, &text)
                                    }
                                    None => false,
                                };
                                if changed {
                                    guard.dirty_threads.insert(DORI_THREAD_ID.to_string());
                                }
                                changed
                            };
                            if changed {
                                flush_frames(state);
                            }
                        }
                        // The inbound row changed (queued/delivered/failed) or the replay was
                        // answered, so refresh the Dori bot record for the sidebar and details.
                        push_dori_bot(state, host);
                        vec![exit_success(id, json!({ "sequence": seq }))]
                    }
                    Ok(reply) => {
                        let message = reply
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("helmr-host refused the Dori message")
                            .to_string();
                        vec![exit_failure(id, &message)]
                    }
                    Err(error) => vec![exit_failure(id, &error)],
                };
            }
            let dispatch_mode = payload
                .get("dispatchMode")
                .and_then(|mode| mode.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("start_immediately");
            let delivery_intent =
                payload.get("deliveryIntent").and_then(Value::as_str).unwrap_or("");
            let active = state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .threads
                .get(&thread_id)
                .is_some_and(|thread| thread.running);
            let mode = if delivery_intent == "restart" {
                "restart"
            } else if dispatch_mode == "queue_after_active" {
                "follow_up"
            } else if delivery_intent == "steer" || (active && delivery_intent == "auto") {
                "steer"
            } else {
                "prompt"
            };
            if mode == "prompt"
                && let Some(message_id) = message_id.clone()
            {
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(thread) = state.threads.get_mut(&thread_id) {
                    thread.pending_user_message = Some(message_id);
                }
            }
            let (
                thread_provider,
                thread_model,
                thread_runtime,
                default_provider,
                default_model,
                default_runtime,
            ) = {
                let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                let thread = state.threads.get(&thread_id);
                (
                    thread.map(|it| it.provider.clone()).unwrap_or_default(),
                    thread.map(|it| it.model.clone()).unwrap_or_default(),
                    thread.map(|it| it.runtime_mode.clone()).unwrap_or_default(),
                    state.default_provider.clone(),
                    state.default_model.clone(),
                    state.default_runtime_mode.clone(),
                )
            };
            let selection = payload.get("modelSelection");
            let provider = selection
                .and_then(|value| value.get("instanceId"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if thread_provider.is_empty() { default_provider } else { thread_provider }
                });
            let model = selection
                .and_then(|value| value.get("model"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(
                    || if thread_model.is_empty() { default_model } else { thread_model },
                );
            let runtime_mode =
                if thread_runtime.is_empty() { default_runtime } else { thread_runtime };
            let mut request = json!({
                "type": "send",
                "threadId": thread_id,
                "text": text,
                "mode": mode,
                "provider": provider,
                "model": model,
                "runtimeMode": runtime_mode,
                "attachments": attachments,
            });
            if let Some(message_id) = message_id {
                request["messageId"] = json!(message_id);
            }
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                    // The host broadcasts the user_message before answering; if it did not, keep
                    // the optimistic id for the next event instead of dropping it silently.
                    let seq = state.seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused the message")
                        .to_string();
                    if let Some(thread) = state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .threads
                        .get_mut(&thread_id)
                    {
                        thread.pending_user_message = None;
                    }
                    vec![exit_failure(id, &message)]
                }
                Err(error) => {
                    if let Some(thread) = state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .threads
                        .get_mut(&thread_id)
                    {
                        thread.pending_user_message = None;
                    }
                    vec![exit_failure(id, &error)]
                }
            }
        }
        "thread.stop" | "run.interrupt" => {
            let hold_queue = kind == "run.interrupt"
                && payload.get("holdQueue").and_then(Value::as_bool).unwrap_or(false);
            match host.call(json!({
                "type": "stop",
                "threadId": thread_id,
                "holdQueue": hold_queue,
            })) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused to stop")
                        .to_string();
                    vec![exit_failure(id, &message)]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "thread.model-selection.set" => {
            let selection = payload.get("modelSelection");
            let provider = selection
                .and_then(|value| value.get("instanceId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = selection
                .and_then(|value| value.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if provider.is_empty() || model.is_empty() {
                return vec![exit_failure(id, "model selection needs instanceId and model")];
            }
            if let Some(thread) =
                state.lock().unwrap_or_else(PoisonError::into_inner).threads.get_mut(&thread_id)
            {
                thread.provider = provider.clone();
                thread.model = model.clone();
            }
            match host.call(json!({
                "type": "update_thread_settings",
                "threadId": thread_id,
                "provider": provider,
                "model": model,
            })) {
                Ok(reply) => {
                    sync_thread_from_reply(state, &reply);
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "thread.visit" => {
            let visited_at = payload.get("visitedAt").and_then(wire_ms).unwrap_or_else(now_ms);
            {
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(thread) = guard.threads.get_mut(&thread_id) {
                    thread.note_visited(visited_at);
                    guard.shell_updates.push(ShellUpdate::Thread(thread_id.clone()));
                }
            }
            match host.call(json!({
                "type": "thread_visit",
                "threadId": thread_id,
                "visitedAt": visited_at,
            })) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    if thread_id == DORI_THREAD_ID {
                        // The Dori row's unread count comes from the host read marker.
                        push_dori_bot(state, host);
                    }
                    // The shell update for the new lastVisitedAt was queued above.
                    flush_frames(state);
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused the visit")
                        .to_string();
                    vec![exit_failure(id, &message)]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "thread.runtime-mode.set" => {
            let mode = payload.get("runtimeMode").and_then(Value::as_str).unwrap_or("").to_string();
            if mode.is_empty() {
                return vec![exit_failure(id, "runtimeMode is required")];
            }
            if !is_supported_runtime_mode(&mode) {
                return vec![exit_failure(id, "unsupported runtimeMode")];
            }
            if let Some(thread) =
                state.lock().unwrap_or_else(PoisonError::into_inner).threads.get_mut(&thread_id)
            {
                thread.runtime_mode = mode.clone();
            }
            match host.call(json!({
                "type": "update_thread_settings",
                "threadId": thread_id,
                "runtimeMode": mode,
            })) {
                Ok(reply) => {
                    sync_thread_from_reply(state, &reply);
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "thread.metadata.update" => {
            let Some(title) = payload.get("title").and_then(Value::as_str) else {
                let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                return vec![exit_success(id, json!({ "sequence": seq }))];
            };
            match host.call(json!({
                "type": "rename_thread",
                "threadId": thread_id,
                "title": title
            })) {
                Ok(reply) => {
                    sync_thread_from_reply(state, &reply);
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "thread.archive" | "thread.unarchive" | "thread.delete" => {
            let host_kind = match kind {
                "thread.archive" => "archive_thread",
                "thread.unarchive" => "unarchive_thread",
                _ => "delete_thread",
            };
            match host.call(json!({ "type": host_kind, "threadId": thread_id })) {
                Ok(reply) => {
                    if kind == "thread.delete" {
                        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(thread) = state.threads.get_mut(&thread_id) {
                            thread.archived_ms = Some(now_ms());
                        }
                    } else {
                        sync_thread_from_reply(state, &reply);
                    }
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "thread.fork" => {
            let source_id =
                payload.get("sourceThreadId").and_then(Value::as_str).unwrap_or("").to_string();
            let target_id = payload
                .get("targetThreadId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default();
            let title = payload.get("title").and_then(Value::as_str).map(str::trim).unwrap_or("");
            let source_point = payload.get("sourcePoint");
            let source_run = source_point
                .filter(|point| point.get("type").and_then(Value::as_str) == Some("run"))
                .and_then(|point| point.get("runId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let message_count = source_run.as_ref().and_then(|run_id| {
                let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                let source = state.threads.get(&source_id)?;
                let ordinal = source.runs.iter().find(|run| &run.id == run_id)?.ordinal;
                let mut count = 0usize;
                for message in &source.messages {
                    let message_ordinal = message
                        .run_id
                        .as_ref()
                        .and_then(|run_id| source.runs.iter().find(|run| &run.id == run_id))
                        .map(|run| run.ordinal)
                        .unwrap_or(i64::MAX);
                    if message_ordinal <= ordinal {
                        count += 1;
                    }
                }
                Some(count)
            });
            let mut request = json!({
                "type": "fork_thread",
                "sourceThreadId": source_id,
            });
            if !target_id.is_empty() {
                request["targetThreadId"] = json!(target_id);
            }
            if !title.is_empty() {
                request["title"] = json!(title);
            }
            if let Some(run_id) = source_run {
                request["sourceRunId"] = json!(run_id);
            }
            if let Some(count) = message_count {
                request["messageCount"] = json!(count);
            }
            match host.call(request) {
                Ok(reply) if reply.get("type").and_then(Value::as_str) == Some("thread") => {
                    sync_thread_from_reply(state, &reply);
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Ok(reply) => {
                    let message = reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused to fork")
                        .to_string();
                    vec![exit_failure(id, &message)]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "queued-run.edit"
        | "queued-run.cancel"
        | "queued-run.reorder"
        | "queued-message.promote-to-steer"
        | "queued-run.start"
        | "queue.resume" => {
            let run_key =
                if kind == "queued-message.promote-to-steer" { "queuedRunId" } else { "runId" };
            let run_id = payload.get(run_key).and_then(Value::as_str).unwrap_or("");
            let message_id = if kind == "queue.resume" {
                String::new()
            } else {
                let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(thread) = state.threads.get(&thread_id) else {
                    return vec![exit_failure(id, "unknown thread")];
                };
                let Some(message_id) = thread
                    .queued_runs
                    .iter()
                    .find(|(_, run)| run.as_str() == run_id)
                    .map(|(message, _)| message.clone())
                else {
                    return vec![exit_failure(
                        id,
                        "that queued run is not registered in the HelmR queue",
                    )];
                };
                message_id
            };
            let host_request = match kind {
                "queue.resume" => json!({
                    "type": "queue_resume",
                    "threadId": thread_id,
                }),
                "queued-run.edit" => {
                    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                    let selection = payload.get("modelSelection");
                    let mut request = json!({
                        "type": "queue_edit",
                        "threadId": thread_id,
                        "messageId": message_id,
                        "text": text,
                    });
                    if let Some(attachments) = payload.get("attachments") {
                        request["attachments"] = attachments.clone();
                    }
                    if let Some(provider) =
                        selection.and_then(|value| value.get("instanceId")).and_then(Value::as_str)
                    {
                        request["provider"] = json!(provider);
                    }
                    if let Some(model) =
                        selection.and_then(|value| value.get("model")).and_then(Value::as_str)
                    {
                        request["model"] = json!(model);
                    }
                    request
                }
                "queued-run.cancel" => json!({
                    "type": "queue_cancel",
                    "threadId": thread_id,
                    "messageId": message_id,
                }),
                "queued-run.reorder" => {
                    let before = payload
                        .get("beforeRunId")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty());
                    let before_message = if let Some(before_run) = before {
                        let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        state.threads.get(&thread_id).and_then(|thread| {
                            thread
                                .queued_runs
                                .iter()
                                .find(|(_, run)| run.as_str() == before_run)
                                .map(|(message, _)| message.clone())
                        })
                    } else {
                        None
                    };
                    if before.is_some() && before_message.is_none() {
                        return vec![exit_failure(id, "unknown queued run to move before")];
                    }
                    let mut request = json!({
                        "type": "queue_reorder",
                        "threadId": thread_id,
                        "messageId": message_id,
                    });
                    if let Some(before_message) = before_message {
                        request["beforeMessageId"] = json!(before_message);
                    }
                    request
                }
                "queued-message.promote-to-steer" | "queued-run.start" => json!({
                    "type": "queue_promote",
                    "threadId": thread_id,
                    "messageId": message_id,
                }),
                _ => unreachable!(),
            };
            match host.call(host_request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host refused the queue change")
                        .to_string();
                    vec![exit_failure(id, &message)]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        "runtime-request.respond" => {
            let request_id =
                payload.get("requestId").and_then(Value::as_str).unwrap_or_default().to_string();
            let decision = payload.get("decision").and_then(Value::as_str).unwrap_or("decline");
            let feedback = payload
                .get("feedback")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            let dialog = {
                let state = state.lock().unwrap_or_else(PoisonError::into_inner);
                state
                    .threads
                    .get(&thread_id)
                    .and_then(|thread| thread.dialogs.get(&request_id))
                    .cloned()
            };
            let Some(dialog) = dialog else {
                return vec![exit_failure(id, "no pending permission request with that id")];
            };
            let mut request =
                json!({ "type": "decide", "dialogId": request_id, "threadId": thread_id });
            let mut used_feedback = false;
            let mut review_version: Option<String> = None;
            let mut review_answers = Value::Null;
            if dialog.method == "confirm" {
                let confirmed = matches!(decision, "accept" | "acceptAlways" | "acceptForSession");
                request["confirmed"] = json!(confirmed);
            } else if dialog.method == "select" {
                let feedback_option = dialog
                    .options
                    .iter()
                    .find(|option| {
                        let lower = option.to_ascii_lowercase();
                        lower.contains("deny") && lower.contains("feedback")
                    })
                    .cloned();
                let option = match (&feedback, &feedback_option) {
                    (Some(_), Some(label)) if matches!(decision, "decline" | "cancel") => {
                        Some(label.clone())
                    }
                    _ => choose_option(&dialog.options, decision),
                };
                let Some(option) = option else {
                    return vec![exit_failure(id, "this permission dialog has no matching option")];
                };
                request["value"] = json!(option);
                if let Some(text) = &feedback {
                    if Some(&option) == feedback_option.as_ref() {
                        request["feedback"] = json!(text);
                        used_feedback = true;
                    }
                }
            } else if dialog.method == "question" {
                let answers = payload
                    .get("answers")
                    .cloned()
                    .or_else(|| feedback.clone().map(|text| json!({ "answer": text })))
                    .unwrap_or(Value::Null);
                let review = match check_review_answer(&dialog, &answers) {
                    Ok(version) => version,
                    Err(message) => return vec![exit_failure(id, &message)],
                };
                if review.is_some() {
                    let already = state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .threads
                        .get(&thread_id)
                        .is_some_and(|thread| thread.has_submitted_review(&request_id));
                    if already {
                        return vec![exit_failure(id, "this review card was already submitted")];
                    }
                }
                match omo_question_answers(&dialog, &answers) {
                    Ok(converted) => {
                        request["answers"] = converted;
                        if let Some(version) = review {
                            request["cardVersion"] = json!(version);
                            request["reviewAnswers"] = answers.clone();
                            review_version = Some(version);
                            review_answers = answers.clone();
                        }
                    }
                    Err(message) => return vec![exit_failure(id, &message)],
                }
            } else if matches!(dialog.method.as_str(), "select_question" | "input" | "editor") {
                let answers = payload.get("answers").cloned();
                let value = answers
                    .as_ref()
                    .and_then(|answers| answers.as_object())
                    .and_then(|map| map.values().next())
                    .and_then(|value| match value {
                        Value::String(text) => Some(text.clone()),
                        Value::Array(items) => {
                            items.first().and_then(Value::as_str).map(str::to_string)
                        }
                        _ => None,
                    })
                    .or_else(|| feedback.clone())
                    .unwrap_or_default();
                if value.trim().is_empty() {
                    return vec![exit_failure(id, "an answer is required")];
                }
                request["value"] = json!(value);
            } else {
                return vec![exit_failure(id, "unsupported dialog method")];
            }
            if let Some(thread) =
                state.lock().unwrap_or_else(PoisonError::into_inner).threads.get_mut(&thread_id)
                && let Some(entry) = thread.requests.iter_mut().find(|entry| entry.id == request_id)
            {
                entry.decision = Some(decision.to_string());
                if used_feedback {
                    entry.feedback = feedback.clone();
                }
            }
            match host.call(request) {
                Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(version) = review_version.as_deref() {
                        let at = now_ms();
                        let changed = guard.threads.get_mut(&thread_id).and_then(|thread| {
                            thread.record_review_submission(
                                &request_id,
                                &review_answers,
                                version,
                                at,
                            )
                        });
                        let payload = changed.as_deref().and_then(|item_id| {
                            let thread = guard.threads.get(&thread_id)?;
                            let item = thread.items.iter().find(|item| item.id == item_id)?;
                            Some(guard.item_json(thread, item))
                        });
                        if let Some(payload) = payload {
                            guard.detail_changes.push(DetailChange {
                                thread_id: thread_id.clone(),
                                kind: "turn-item.updated".into(),
                                payload,
                                at_ms: at,
                            });
                        }
                    }
                    let seq = guard.seq;
                    drop(guard);
                    if review_version.is_some() {
                        flush_frames(state);
                    }
                    vec![exit_success(id, json!({ "sequence": seq }))]
                }
                Ok(reply) => {
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("helmr-host could not answer the request")
                        .to_string();
                    vec![exit_failure(id, &message)]
                }
                Err(error) => vec![exit_failure(id, &error)],
            }
        }
        _ => {
            eprintln!("helmr-t3shim: unhandled command type {kind}");
            let seq = state.lock().unwrap_or_else(PoisonError::into_inner).seq;
            vec![exit_success(id, json!({ "sequence": seq }))]
        }
    }
}

/// One shot of a review choice, as the T3 review card reads it.
fn review_shot_json(shot: &Value) -> Option<Value> {
    let id = shot.get("id").and_then(Value::as_str).unwrap_or("").trim();
    if id.is_empty() {
        return None;
    }
    let pick = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|key| shot.get(*key).and_then(Value::as_str).map(str::to_owned))
            .filter(|text| !text.trim().is_empty())
    };
    let mut out = json!({
        "id": id,
        "group": pick(&["group"]).unwrap_or_else(|| "shots".into()),
        "label": pick(&["label", "name"]).unwrap_or_else(|| id.to_string()),
    });
    if let Some(caption) = pick(&["caption"]) {
        out["caption"] = json!(caption);
    }
    if let Some(attachment) = pick(&["attachmentId", "attachment_id"]) {
        out["attachmentId"] = json!(attachment);
    }
    if let Some(url) = pick(&["url"]) {
        out["url"] = json!(url);
    }
    if let Some(alt) = pick(&["alt"]) {
        out["alt"] = json!(alt);
    }
    Some(out)
}

/// Normalizes OmO-shaped questions into the camelCase Question model the T3 UI reads. Used both
/// for live dialogs and when a restarted shim rebuilds review items from persisted history.
fn normalize_t3_questions(raw: &[Value], fallback_title: &str) -> Vec<Value> {
    let mut questions = Vec::new();
    for (index, question) in raw.iter().enumerate() {
        let qid = question
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("q{}", index + 1));
        let header =
            question.get("header").and_then(Value::as_str).unwrap_or("Question").to_string();
        let text = question
            .get("question")
            .and_then(Value::as_str)
            .or_else(|| question.get("message").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let source_options =
            question.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
        let t3_options: Vec<Value> = source_options
            .iter()
            .map(|option| {
                if let Some(label) = option.as_str() {
                    json!({ "label": label, "description": "", "value": label.trim() })
                } else {
                    let label = option.get("label").and_then(Value::as_str).unwrap_or("Option");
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
                        let shots: Vec<Value> =
                            shots.iter().filter_map(review_shot_json).collect();
                        if !shots.is_empty() {
                            t3["shots"] = json!(shots);
                        }
                    }
                    t3
                }
            })
            .collect();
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
            "id": qid,
            "header": header,
            "question": text,
            "options": t3_options,
            "multiSelect": multi,
            "allowCustomAnswer": allow_custom
        });
        if let Some(version) = question
            .get("version")
            .and_then(Value::as_str)
            .filter(|version| !version.trim().is_empty())
        {
            built["version"] = json!(version);
        }
        if let Some(required) = question.get("required").and_then(Value::as_bool) {
            built["required"] = json!(required);
        }
        questions.push(built);
    }
    if questions.is_empty() {
        questions.push(json!({
            "id": "answer",
            "header": "Question",
            "question": fallback_title,
            "options": [],
            "allowCustomAnswer": true
        }));
    }
    questions
}

/// The version a review question's dialog carries, or none when it is a plain question.
fn review_card_version(dialog: &DialogInfo) -> Option<String> {
    if dialog.method != "question" {
        return None;
    }
    dialog
        .questions
        .iter()
        .find_map(|question| question.get("version").and_then(Value::as_str).map(str::to_owned))
}

/// One selectable option of a review question, by its answer value.
struct ReviewOption {
    value: String,
    reference: bool,
}

fn review_options(question: &Value) -> Vec<ReviewOption> {
    let Some(options) = question.get("options").and_then(Value::as_array) else {
        return Vec::new();
    };
    options
        .iter()
        .filter_map(|option| {
            if let Some(label) = option.as_str() {
                let value = label.trim();
                if value.is_empty() {
                    return None;
                }
                return Some(ReviewOption { value: value.to_string(), reference: false });
            }
            let label = option.get("label").and_then(Value::as_str).unwrap_or("");
            let value = option
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| label.trim().to_string());
            if value.is_empty() {
                return None;
            }
            let reference = option.get("reference").and_then(Value::as_bool) == Some(true);
            Some(ReviewOption { value, reference })
        })
        .collect()
}

/// Checks one review answer against the question it answers: version, offered non-reference
/// picks, none/comment/notes consistency, and that something was actually said.
fn validate_review_answer(question: &Value, given: &Value) -> Result<(), String> {
    let qid = question.get("id").and_then(Value::as_str).unwrap_or("question");
    let Some(card) = question.get("version").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(map) = given.as_object() else {
        return Err(format!("stale review card: an answer object is required for question {qid}"));
    };
    let written = map.get("version").and_then(Value::as_str).unwrap_or("");
    if written != card {
        return Err(format!(
            "stale review card: this card is at version {card}, but the answer was written for {}",
            if written.is_empty() { "an older version" } else { written }
        ));
    }
    let picked: Vec<String> = match map.get("picked") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("malformed picked for question {qid}: expected strings"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(format!("malformed picked for question {qid}: expected a list of values"));
        }
        None => return Err(format!("an explicit answer is required for question {qid}")),
    };
    let multi = question.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
    if !multi && picked.len() > 1 {
        return Err(format!("question {qid} accepts a single choice"));
    }
    let offered = review_options(question);
    for pick in &picked {
        if offered.iter().any(|option| option.reference && &option.value == pick) {
            return Err(format!("reference option cannot be picked: {pick}"));
        }
        if !offered.iter().any(|option| !option.reference && &option.value == pick) {
            return Err(format!("option not offered for question {qid}: {pick}"));
        }
    }
    let none = match map.get("none") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(format!("malformed none for question {qid}")),
    };
    if none && !picked.is_empty() {
        return Err(format!("question {qid} cannot combine none with picked options"));
    }
    let comment = match map.get("comment") {
        None | Some(Value::Null) => "",
        Some(Value::String(text)) => text.trim(),
        Some(_) => return Err(format!("malformed comment for question {qid}")),
    };
    let mut has_notes = false;
    match map.get("notes") {
        None | Some(Value::Null) => {}
        Some(Value::Object(notes)) => {
            for (key, note) in notes {
                let Some(text) = note.as_str() else {
                    return Err(format!("malformed notes for question {qid}: expected strings"));
                };
                if text.trim().is_empty() {
                    continue;
                }
                has_notes = true;
                if none || !picked.iter().any(|pick| pick == key) {
                    return Err(format!("note for an unpicked option: {key}"));
                }
            }
        }
        Some(_) => return Err(format!("malformed notes for question {qid}: expected an object")),
    }
    let allow_text = question
        .get("allowCustomAnswer")
        .or_else(|| question.get("allow_custom_answer"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !allow_text && (!comment.is_empty() || has_notes) {
        return Err(format!("comments are not allowed for question {qid}"));
    }
    if picked.is_empty() && !none && comment.is_empty() {
        return Err(format!("an explicit answer is required for question {qid}"));
    }
    Ok(())
}

/// Refuses an answer written for another version than the card the dialog holds now, and any
/// answer that is missing, malformed, unpickable, or otherwise not a real answer.
fn check_review_answer(dialog: &DialogInfo, answers: &Value) -> Result<Option<String>, String> {
    let Some(version) = review_card_version(dialog) else { return Ok(None) };
    let Some(map) = answers.as_object() else {
        return Err("stale review card: an answer for this version is required".into());
    };
    for key in map.keys() {
        let known = dialog
            .questions
            .iter()
            .any(|question| question.get("id").and_then(Value::as_str) == Some(key.as_str()));
        if !known {
            return Err(format!("unknown question id: {key}"));
        }
    }
    for question in &dialog.questions {
        let Some(card) = question.get("version").and_then(Value::as_str) else { continue };
        let Some(qid) = question.get("id").and_then(Value::as_str) else { continue };
        let Some(given) = map.get(qid) else {
            let optional = question.get("required").and_then(Value::as_bool) == Some(false);
            if optional {
                continue;
            }
            return Err(format!(
                "stale review card: an answer for this version is required for question {qid} (card version {card})"
            ));
        };
        validate_review_answer(question, given)?;
    }
    Ok(Some(version))
}

fn omo_question_answers(dialog: &DialogInfo, answers: &Value) -> Result<Value, String> {
    let Some(map) = answers.as_object() else {
        return Err("an answer is required".into());
    };
    if review_card_version(dialog).is_some() {
        for key in map.keys() {
            let known = dialog
                .questions
                .iter()
                .any(|question| question.get("id").and_then(Value::as_str) == Some(key.as_str()));
            if !known {
                return Err(format!("unknown question id: {key}"));
            }
        }
    }
    let mut converted = serde_json::Map::new();
    for (question_id, value) in map {
        let question = dialog.questions.iter().find(|question| {
            question.get("id").and_then(Value::as_str) == Some(question_id.as_str())
        });
        let option_values: Vec<String> = question
            .and_then(|question| question.get("options"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|option| {
                        if let Some(label) = option.as_str() {
                            let value = label.trim();
                            return (!value.is_empty()).then(|| value.to_string());
                        }
                        let label = option
                            .get("label")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        let value = option.get("value").and_then(Value::as_str).unwrap_or(label);
                        (!value.is_empty()).then(|| value.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (selected, text, review): (Vec<String>, Option<String>, Option<&Value>) = match value {
            Value::Array(items) => {
                let mut selected = Vec::new();
                let mut text = None;
                for item in items {
                    if let Some(value) = item.as_str() {
                        if option_values.iter().any(|option| option == value) {
                            selected.push(value.to_string());
                        } else {
                            text = Some(value.to_string());
                        }
                    }
                }
                (selected, text, None)
            }
            Value::String(value) => {
                if option_values.iter().any(|option| option == value) {
                    (vec![value.clone()], None, None)
                } else {
                    (Vec::new(), Some(value.clone()), None)
                }
            }
            // A review card's answer: { version, picked, none, comment, notes }.
            Value::Object(map) if map.contains_key("picked") => {
                if let Some(question) = question {
                    validate_review_answer(question, value)?;
                }
                let selected = map
                    .get("picked")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items.iter().filter_map(Value::as_str).map(str::to_string).collect()
                    })
                    .unwrap_or_default();
                let text = map.get("comment").and_then(Value::as_str).map(str::to_string);
                (selected, text, Some(value))
            }
            _ => (Vec::new(), None, None),
        };
        let mut answer = json!({ "selected": selected });
        if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
            answer["text"] = json!(text);
        }
        if let Some(review) = review {
            let notes: serde_json::Map<String, Value> = review
                .get("notes")
                .and_then(Value::as_object)
                .map(|notes| {
                    notes
                        .iter()
                        .filter(|(key, _)| selected.iter().any(|pick| pick == *key))
                        .filter_map(|(key, value)| {
                            let text = value.as_str()?.trim();
                            (!text.is_empty()).then(|| (key.clone(), json!(text)))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !notes.is_empty() {
                answer["notes"] = Value::Object(notes);
            }
            if review.get("none").and_then(Value::as_bool) == Some(true) {
                answer["none"] = json!(true);
            }
        }
        converted.insert(question_id.clone(), answer);
    }
    Ok(Value::Object(converted))
}

fn choose_option(options: &[String], decision: &str) -> Option<String> {
    let lower = |s: &String| s.to_ascii_lowercase();
    match decision {
        "accept" => options
            .iter()
            .find(|s| lower(s).contains("once"))
            .or_else(|| {
                options.iter().find(|s| lower(s).contains("allow") && !lower(s).contains("always"))
            })
            .or_else(|| options.first())
            .cloned(),
        "acceptAlways" | "acceptForSession" => options
            .iter()
            .find(|s| lower(s).contains("always"))
            .or_else(|| options.get(1))
            .or_else(|| options.first())
            .cloned(),
        _ => options
            .iter()
            .find(|s| lower(s).contains("deny") && !lower(s).contains("feedback"))
            .or_else(|| options.iter().find(|s| lower(s).contains("deny")))
            .or_else(|| {
                options.iter().find(|s| lower(s).contains("cancel") || lower(s).contains("no"))
            })
            .or_else(|| options.last())
            .cloned(),
    }
}

// ---------------------------------------------------------------------------------------------
// State and wire projections

#[derive(Clone)]
struct ClientEntry {
    id: u64,
    tx: Option<mpsc::Sender<Value>>,
    subs: Vec<Sub>,
}

#[derive(Clone)]
struct Sub {
    request_id: String,
    kind: SubKind,
}

#[derive(Clone)]
enum SubKind {
    Shell,
    Config,
    Lifecycle,
    Bots,
    BotsList,
    BotsInbound,
    BotsThreads,
    Thread(String),
    Machines,
    LinkedMachines,
    Vcs,
    TerminalMetadata,
    Terminal { thread_id: String, terminal_id: String },
    Other,
}

#[derive(Clone)]
struct HistMsg {
    id: String,
    role: String,
    text: String,
    run_id: Option<String>,
    at: u64,
    attachments: Vec<Value>,
}

#[derive(Clone)]
struct ItemInfo {
    id: String,
    kind: String,
    status: String,
    run_id: Option<String>,
    ordinal: i64,
    start_ms: u64,
    end_ms: Option<u64>,
    update_ms: u64,
    body: Value,
    streaming: bool,
}

#[derive(Clone)]
struct RunInfo {
    id: String,
    ordinal: i64,
    status: String,
    request_ms: u64,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    user_message_id: Option<String>,
    queue_position: Option<i64>,
    queue_held: bool,
}

#[derive(Clone)]
struct ReqInfo {
    id: String,
    kind: String,
    status: String,
    created_ms: u64,
    resolved_ms: Option<u64>,
    decision: Option<String>,
    feedback: Option<String>,
    supports_feedback: bool,
    node_id: String,
}

#[derive(Clone)]
struct DialogInfo {
    method: String,
    options: Vec<String>,
    questions: Vec<Value>,
}

struct ThreadState {
    id: String,
    title: String,
    created_ms: u64,
    updated_ms: u64,
    running: bool,
    hydrated: bool,
    pending_user_message: Option<String>,
    messages: Vec<HistMsg>,
    /// Message ids of UI re-sends the host deduped onto an existing message: they resolve the
    /// optimistic sending bubble without adding another visible item.
    aliases: Vec<HistMsg>,
    items: Vec<ItemInfo>,
    runs: Vec<RunInfo>,
    requests: Vec<ReqInfo>,
    dialogs: HashMap<String, DialogInfo>,
    /// Answers accepted for a review card, by dialog id. Once here, a card is immutable history.
    submitted_reviews: HashMap<String, Value>,
    pending_request: Option<String>,
    active_run: Option<String>,
    active_assistant: Option<String>,
    run_count: u64,
    id_seq: u64,
    next_ordinal: i64,
    last_error: Option<String>,
    last_error_class: Option<String>,
    last_approval_prompt: Option<String>,
    archived_ms: Option<u64>,
    forked_from_thread_id: Option<String>,
    forked_from_run_id: Option<String>,
    queued_runs: HashMap<String, String>,
    provider: String,
    model: String,
    runtime_mode: String,
    project_id: String,
    branch: Option<String>,
    worktree_path: Option<String>,
    /// When the user last read this thread (host-persisted), for `lastVisitedAt`.
    last_visited_ms: Option<u64>,
    /// Host message id -> this thread's item id, so host message threads map onto T3 items.
    host_msg_items: HashMap<String, String>,
}

impl ThreadState {
    fn from_summary(summary: &Value, now: u64) -> Self {
        let id = summary.get("id").and_then(Value::as_str).unwrap_or("thr-0").to_string();
        let title =
            summary.get("title").and_then(Value::as_str).unwrap_or("New thread").to_string();
        let updated_ms = summary.get("updatedAt").and_then(Value::as_u64).unwrap_or(now);
        let running = summary.get("status").and_then(Value::as_str) == Some("running");
        let archived_ms = summary.get("archivedAt").and_then(Value::as_u64);
        let forked_from_thread_id =
            summary.get("forkedFromThreadId").and_then(Value::as_str).map(str::to_string);
        let forked_from_run_id =
            summary.get("forkedFromRunId").and_then(Value::as_str).map(str::to_string);
        let provider = summary.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
        let model = summary.get("model").and_then(Value::as_str).unwrap_or("").to_string();
        let runtime_mode =
            summary.get("runtimeMode").and_then(Value::as_str).unwrap_or("").to_string();
        let project_id = summary.get("projectId").and_then(Value::as_str).unwrap_or("").to_string();
        let branch = summary.get("branch").and_then(Value::as_str).map(str::to_string);
        let worktree_path = summary.get("worktreePath").and_then(Value::as_str).map(str::to_string);
        let last_visited_ms = summary.get("lastVisitedAt").and_then(Value::as_u64);
        Self {
            id,
            title,
            created_ms: now,
            updated_ms,
            running,
            hydrated: false,
            pending_user_message: None,
            messages: Vec::new(),
            aliases: Vec::new(),
            items: Vec::new(),
            runs: Vec::new(),
            requests: Vec::new(),
            dialogs: HashMap::new(),
            submitted_reviews: HashMap::new(),
            pending_request: None,
            active_run: None,
            active_assistant: None,
            run_count: 0,
            id_seq: 0,
            next_ordinal: 0,
            last_error: None,
            last_error_class: None,
            last_approval_prompt: None,
            archived_ms,
            forked_from_thread_id,
            forked_from_run_id,
            queued_runs: HashMap::new(),
            provider,
            model,
            runtime_mode,
            project_id,
            branch,
            worktree_path,
            last_visited_ms,
            host_msg_items: HashMap::new(),
        }
    }

    /// Moves the read marker forward, never backward.
    fn note_visited(&mut self, at: u64) {
        self.last_visited_ms = Some(self.last_visited_ms.map_or(at, |old| old.max(at)));
    }

    /// Hydrates from a host thread detail: its messages, then the accepted review history that
    /// survives a full host+shim restart.
    fn hydrate_from_detail(&mut self, detail: &Value) {
        let messages =
            detail.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        self.hydrate_from(&messages);
        self.hydrate_reviews(detail);
    }

    /// Rebuilds submitted review items and the once-only markers from the host's persisted
    /// review history. Safe to call again on reconnect: entries already present are left alone.
    fn hydrate_reviews(&mut self, detail: &Value) {
        let Some(reviews) = detail.get("reviewHistory").and_then(Value::as_object) else { return };
        let entries: Vec<(String, Value)> =
            reviews.iter().map(|(id, entry)| (id.clone(), entry.clone())).collect();
        let mut changed = false;
        for (dialog_id, entry) in entries {
            let Some(version) = entry.get("version").and_then(Value::as_str) else { continue };
            let answers = entry.get("answers").cloned().unwrap_or(Value::Null);
            let at = entry.get("submittedAt").and_then(Value::as_u64).unwrap_or_else(now_ms);
            let raw = entry.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
            let questions = normalize_t3_questions(&raw, "Question");
            if !self.submitted_reviews.contains_key(&dialog_id) {
                self.submitted_reviews.insert(
                    dialog_id.clone(),
                    json!({ "version": version, "answers": answers, "submittedAt": iso(at) }),
                );
                changed = true;
            }
            let item_id = format!("item-question-{dialog_id}");
            if let Some(item) = self.items.iter_mut().find(|item| item.id == item_id) {
                let was_pending =
                    item.status != "completed" || item.body.get("questionAnswer").is_none();
                item.status = "completed".into();
                item.end_ms = Some(at);
                item.update_ms = at;
                item.body["requestId"] = json!(dialog_id);
                item.body["questions"] = json!(questions);
                item.body["questionAnswer"] = json!({ "answers": answers });
                item.body["reviewVersion"] = json!(version);
                item.body["reviewSubmittedAt"] = json!(iso(at));
                if was_pending {
                    changed = true;
                }
                self.dialogs.remove(&dialog_id);
                if let Some(request) =
                    self.requests.iter_mut().find(|request| request.id == dialog_id)
                {
                    request.status = "resolved".into();
                    request.resolved_ms = Some(at);
                    request.decision = Some("accept".into());
                } else {
                    self.requests.push(ReqInfo {
                        id: dialog_id.clone(),
                        kind: "user_input".into(),
                        status: "resolved".into(),
                        created_ms: at,
                        resolved_ms: Some(at),
                        decision: Some("accept".into()),
                        feedback: None,
                        supports_feedback: false,
                        node_id: format!("node-{dialog_id}"),
                    });
                }
                if self.pending_request.as_deref() == Some(dialog_id.as_str()) {
                    self.pending_request = None;
                }
                continue;
            }
            let item = ItemInfo {
                id: item_id,
                kind: "user_input_request".into(),
                status: "completed".into(),
                run_id: None,
                ordinal: 0,
                start_ms: at,
                end_ms: Some(at),
                update_ms: at,
                body: json!({
                    "requestId": dialog_id,
                    "questions": questions,
                    "questionAnswer": { "answers": answers },
                    "reviewVersion": version,
                    "reviewSubmittedAt": iso(at),
                }),
                streaming: false,
            };
            let position = self
                .items
                .iter()
                .position(|existing| existing.start_ms > at)
                .unwrap_or(self.items.len());
            self.items.insert(position, item);
            if !self.requests.iter().any(|request| request.id == dialog_id) {
                self.requests.push(ReqInfo {
                    id: dialog_id.clone(),
                    kind: "user_input".into(),
                    status: "resolved".into(),
                    created_ms: at,
                    resolved_ms: Some(at),
                    decision: Some("accept".into()),
                    feedback: None,
                    supports_feedback: false,
                    node_id: format!("node-{dialog_id}"),
                });
            }
            changed = true;
        }
        if changed {
            for (index, item) in self.items.iter_mut().enumerate() {
                item.ordinal = index as i64;
            }
            self.next_ordinal = self.items.len() as i64;
        }
    }

    fn hydrate_from(&mut self, messages: &[Value]) {
        if self.hydrated {
            return;
        }
        self.hydrated = true;
        self.messages.clear();
        self.items.clear();
        self.runs.clear();
        self.host_msg_items.clear();
        self.next_ordinal = 0;
        self.run_count = 0;
        self.id_seq = 0;
        let base = now_ms();
        let mut current_run: Option<String> = None;
        for (index, message) in messages.iter().enumerate() {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            let text = message.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            if text.is_empty() && role != "assistant" {
                continue;
            }
            let at = message
                .get("at")
                .and_then(Value::as_u64)
                .filter(|at| *at > 0)
                .unwrap_or(base + index as u64);
            if role == "user" {
                let intent =
                    message.get("inputIntent").and_then(Value::as_str).unwrap_or("turn_start");
                self.id_seq += 1;
                let msg_id = format!("m-{}-{}", self.id, self.id_seq);
                let run_id = if intent == "steer" && current_run.is_some() {
                    current_run.clone().unwrap_or_default()
                } else {
                    self.run_count += 1;
                    let run_id = format!("r-{}-{}", self.id, self.run_count);
                    self.runs.push(RunInfo {
                        id: run_id.clone(),
                        ordinal: self.run_count as i64,
                        status: "completed".into(),
                        request_ms: at,
                        start_ms: Some(at),
                        end_ms: Some(at),
                        user_message_id: Some(msg_id.clone()),
                        queue_position: None,
                        queue_held: false,
                    });
                    current_run = Some(run_id.clone());
                    run_id
                };
                let run_opt = if run_id.is_empty() { None } else { Some(run_id) };
                self.messages.push(HistMsg {
                    id: msg_id.clone(),
                    role: "user".into(),
                    text: text.clone(),
                    run_id: run_opt.clone(),
                    at,
                    attachments: Vec::new(),
                });
                let ordinal = self.next_ordinal;
                self.next_ordinal += 1;
                let item_id = format!("i-{}-{}", self.id, ordinal);
                if let Some(host_id) =
                    message.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
                {
                    self.host_msg_items.insert(host_id.to_string(), item_id.clone());
                }
                self.items.push(ItemInfo {
                    id: item_id,
                    kind: "user_message".into(),
                    status: "completed".into(),
                    run_id: run_opt,
                    ordinal,
                    start_ms: at,
                    end_ms: Some(at),
                    update_ms: at,
                    body: json!({
                        "messageId": msg_id,
                        "parentId": message.get("parentId").cloned().unwrap_or(Value::Null),
                        "createdBy": "user",
                        "creationSource": "web",
                        "inputIntent": intent,
                        "text": text
                    }),
                    streaming: false,
                });
            } else if role == "assistant" {
                let run_id =
                    current_run.clone().or_else(|| self.runs.last().map(|run| run.id.clone()));
                // The hydrated turn ends when its reply was written, not when the user wrote.
                if let Some(run) = run_id
                    .as_ref()
                    .and_then(|run_id| self.runs.iter_mut().find(|run| &run.id == run_id))
                {
                    run.end_ms = Some(run.end_ms.map_or(at, |end| end.max(at)));
                }
                let ordinal = self.next_ordinal;
                self.next_ordinal += 1;
                let item_id = format!("i-{}-{}", self.id, ordinal);
                if let Some(host_id) =
                    message.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
                {
                    self.host_msg_items.insert(host_id.to_string(), item_id.clone());
                }
                self.messages.push(HistMsg {
                    id: item_id.clone(),
                    role: "assistant".into(),
                    text: text.clone(),
                    run_id: run_id.clone(),
                    at,
                    attachments: Vec::new(),
                });
                self.items.push(ItemInfo {
                    id: item_id.clone(),
                    kind: "assistant_message".into(),
                    status: "completed".into(),
                    run_id,
                    ordinal,
                    start_ms: at,
                    end_ms: Some(at),
                    update_ms: at,
                    body: json!({
                        "messageId": item_id,
                        "parentId": message.get("parentId").cloned().unwrap_or(Value::Null),
                        "text": text,
                        "phase": "final_answer",
                        "streaming": false
                    }),
                    streaming: false,
                });
            }
        }
        if self.running {
            if let Some(run) = self.runs.last_mut() {
                run.status = "running".into();
                run.end_ms = None;
                self.active_run = Some(run.id.clone());
            }
        }
    }

    fn ensure_active_run(&mut self, at: u64, user_message_id: Option<String>) -> String {
        if let Some(id) = &self.active_run {
            if let Some(run) = self.runs.iter_mut().find(|run| &run.id == id) {
                if run.user_message_id.is_none() {
                    run.user_message_id = user_message_id;
                }
                run.status = "running".into();
                return id.clone();
            }
        }
        self.run_count += 1;
        let id = format!("r-{}-{}", self.id, self.run_count);
        self.runs.push(RunInfo {
            id: id.clone(),
            ordinal: self.run_count as i64,
            status: "running".into(),
            request_ms: at,
            start_ms: Some(at),
            end_ms: None,
            user_message_id,
            queue_position: None,
            queue_held: false,
        });
        self.active_run = Some(id.clone());
        self.running = true;
        id
    }

    fn push_item(&mut self, mut item: ItemInfo) -> String {
        item.ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        let id = item.id.clone();
        self.items.push(item);
        id
    }

    fn ensure_assistant_item(&mut self, at: u64) -> String {
        if let Some(id) = &self.active_assistant {
            return id.clone();
        }
        let run_id = self.ensure_active_run(at, None);
        let id = format!("i-{}-{}", self.id, self.next_ordinal);
        let item_id = id.clone();
        self.push_item(ItemInfo {
            id,
            kind: "assistant_message".into(),
            status: "running".into(),
            run_id: Some(run_id.clone()),
            ordinal: 0,
            start_ms: at,
            end_ms: None,
            update_ms: at,
            body: json!({
                "messageId": item_id,
                "text": "",
                "phase": "final_answer",
                "streaming": true
            }),
            streaming: true,
        });
        self.messages.push(HistMsg {
            id: item_id.clone(),
            role: "assistant".into(),
            text: String::new(),
            run_id: Some(run_id),
            at,
            attachments: Vec::new(),
        });
        self.active_assistant = Some(item_id.clone());
        item_id
    }

    fn on_user_message(
        &mut self,
        text: &str,
        input_intent: &str,
        message_id: Option<String>,
        parent_id: Option<String>,
    ) {
        let at = now_ms();
        let msg_id = message_id.or_else(|| self.pending_user_message.take()).unwrap_or_else(|| {
            self.id_seq += 1;
            format!("m-{}-{}", self.id, self.id_seq)
        });
        if let Some(existing_item) = self.items.iter().find(|item| {
            item.kind == "user_message"
                && item.body.get("messageId").and_then(Value::as_str) == Some(msg_id.as_str())
        }) {
            let existing_item = existing_item.id.clone();
            if let Some(run_id) = self.queued_runs.remove(&msg_id) {
                if let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id)
                    && run.status == "queued"
                {
                    run.status = "cancelled".into();
                    run.end_ms = Some(at);
                    run.queue_position = None;
                }
            }
            let active = self.ensure_active_run(at, Some(msg_id.clone()));
            if let Some(item) = self.items.iter_mut().find(|item| item.id == existing_item) {
                item.body["inputIntent"] = json!(input_intent);
                item.body["text"] = json!(text);
                item.body["parentId"] = json!(parent_id);
                item.run_id = Some(active.clone());
                item.update_ms = at;
            }
            if let Some(message) = self.messages.iter_mut().find(|message| message.id == msg_id) {
                message.text = text.to_string();
                message.run_id = Some(active);
                message.at = at;
            }
            self.host_msg_items.insert(msg_id.clone(), existing_item);
            self.updated_ms = at;
            self.running = true;
            return;
        }
        let run_id = self.ensure_active_run(at, Some(msg_id.clone()));
        self.messages.push(HistMsg {
            id: msg_id.clone(),
            role: "user".into(),
            text: text.to_string(),
            run_id: Some(run_id.clone()),
            at,
            attachments: Vec::new(),
        });
        let item_id = format!("i-{}-{}", self.id, self.next_ordinal);
        self.host_msg_items.insert(msg_id.clone(), item_id.clone());
        self.push_item(ItemInfo {
            id: item_id,
            kind: "user_message".into(),
            status: "completed".into(),
            run_id: Some(run_id),
            ordinal: 0,
            start_ms: at,
            end_ms: Some(at),
            update_ms: at,
            body: json!({
                "messageId": msg_id,
                "parentId": parent_id,
                "createdBy": "user",
                "creationSource": "web",
                "inputIntent": input_intent,
                "text": text
            }),
            streaming: false,
        });
        self.updated_ms = at;
        self.running = true;
    }

    fn on_queued_message(
        &mut self,
        text: &str,
        message_id: Option<String>,
        attachments: Vec<Value>,
    ) -> (String, String, String) {
        let at = now_ms();
        let msg_id = message_id.unwrap_or_else(|| {
            self.id_seq += 1;
            format!("m-{}-{}", self.id, self.id_seq)
        });
        self.run_count += 1;
        let run_id = format!("r-{}-{}", self.id, self.run_count);
        self.runs.push(RunInfo {
            id: run_id.clone(),
            ordinal: self.run_count as i64,
            status: "queued".into(),
            request_ms: at,
            start_ms: None,
            end_ms: None,
            user_message_id: Some(msg_id.clone()),
            queue_position: Some(self.run_count as i64),
            queue_held: false,
        });
        self.messages.push(HistMsg {
            id: msg_id.clone(),
            role: "user".into(),
            text: text.to_string(),
            run_id: Some(run_id.clone()),
            at,
            attachments: attachments.clone(),
        });
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        let item_id = format!("i-{}-{}", self.id, ordinal);
        self.items.push(ItemInfo {
            id: item_id.clone(),
            kind: "user_message".into(),
            status: "completed".into(),
            run_id: Some(run_id.clone()),
            ordinal,
            start_ms: at,
            end_ms: Some(at),
            update_ms: at,
            body: json!({
                "messageId": msg_id,
                "createdBy": "user",
                "creationSource": "web",
                "inputIntent": "queued_turn",
                "text": text,
                "attachments": attachments,
            }),
            streaming: false,
        });
        self.queued_runs.insert(msg_id.clone(), run_id.clone());
        self.updated_ms = at;
        (run_id, msg_id, item_id)
    }

    fn on_queued_turn_started(
        &mut self,
        message_id: Option<String>,
    ) -> (Option<String>, Option<String>, Vec<String>, Option<String>) {
        let at = now_ms();
        let mut finished_run = None;
        if let Some(run_id) = self.active_run.clone()
            && let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id)
            && run.status == "running"
        {
            run.status = "completed".into();
            run.end_ms = Some(at);
            finished_run = Some(run_id);
        }
        let mut finalized_items = Vec::new();
        if let Some(item_id) = self.active_assistant.take() {
            if let Some(item) = self.items.iter_mut().find(|item| item.id == item_id) {
                item.streaming = false;
                item.status = "completed".into();
                item.end_ms = Some(at);
                item.update_ms = at;
                item.body["streaming"] = json!(false);
            }
            finalized_items.push(item_id);
        }
        let queued_id =
            message_id.as_ref().and_then(|id| self.queued_runs.remove(id)).or_else(|| {
                let matching = self.runs.iter().rev().find(|run| {
                    message_id
                        .as_ref()
                        .is_none_or(|id| run.user_message_id.as_deref() == Some(id.as_str()))
                        && (run.status == "queued" || run.queue_position.is_some())
                });
                matching
                    .or_else(|| self.runs.iter().rev().find(|run| run.status == "queued"))
                    .map(|run| run.id.clone())
            });
        let user_item = message_id
            .as_ref()
            .and_then(|id| {
                self.items.iter().find(|item| {
                    item.body.get("messageId").and_then(Value::as_str) == Some(id.as_str())
                })
            })
            .map(|item| item.id.clone());
        if let Some(run_id) = queued_id.clone()
            && let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id)
        {
            run.status = "running".into();
            run.start_ms = Some(at);
            run.end_ms = None;
            run.queue_position = None;
            run.queue_held = false;
        }
        self.active_run = queued_id.clone();
        self.running = true;
        self.updated_ms = at;
        (finished_run, queued_id, finalized_items, user_item)
    }

    fn on_queued_message_failed(
        &mut self,
        message_id: Option<String>,
        _error: &str,
    ) -> (Option<String>, Option<String>) {
        let at = now_ms();
        let run_id = message_id.as_ref().and_then(|id| self.queued_runs.remove(id));
        if let Some(run_id) = run_id.as_ref()
            && let Some(run) = self.runs.iter_mut().find(|run| &run.id == run_id)
        {
            run.status = "cancelled".into();
            run.end_ms = Some(at);
        }
        let item_id = message_id.as_ref().and_then(|id| {
            self.items
                .iter()
                .rev()
                .find(|item| {
                    item.body.get("messageId").and_then(Value::as_str) == Some(id.as_str())
                })
                .map(|item| item.id.clone())
        });
        self.updated_ms = at;
        (run_id, item_id)
    }

    fn on_queue_changed(&mut self, queued: &[Value]) -> (Vec<String>, Vec<String>, Vec<String>) {
        let at = now_ms();
        let mut kept: BTreeSet<String> = BTreeSet::new();
        let mut changed_runs = Vec::new();
        let mut changed_messages = Vec::new();
        let mut changed_items = Vec::new();
        let known: HashMap<String, String> = self.queued_runs.clone();
        for (index, entry) in queued.iter().enumerate() {
            let message_id =
                entry.get("messageId").and_then(Value::as_str).unwrap_or("").to_string();
            if message_id.is_empty() {
                continue;
            }
            let text = entry.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            let held = entry.get("queueHeld").and_then(Value::as_bool).unwrap_or(false);
            let attachments: Vec<Value> =
                entry.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default();
            kept.insert(message_id.clone());
            let Some(run_id) = known.get(&message_id).cloned() else {
                let (run_id, created_message, item_id) =
                    self.on_queued_message(&text, Some(message_id.clone()), attachments);
                if let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id) {
                    run.queue_position = Some((index + 1) as i64);
                    run.queue_held = held;
                }
                changed_runs.push(run_id);
                changed_messages.push(created_message);
                changed_items.push(item_id);
                continue;
            };
            let position = Some((index + 1) as i64);
            if let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id) {
                if run.status != "queued" {
                    run.status = "queued".into();
                    run.end_ms = None;
                    run.start_ms = None;
                }
                run.queue_position = position;
                run.queue_held = held;
                changed_runs.push(run_id);
            }
            if let Some(message) = self.messages.iter_mut().find(|message| message.id == message_id)
                && (message.text != text || message.attachments != attachments)
            {
                message.text = text.clone();
                message.attachments = attachments.clone();
                message.at = at;
                changed_messages.push(message_id.clone());
            }
            for item in &mut self.items {
                if item.kind == "user_message"
                    && item.body.get("messageId").and_then(Value::as_str)
                        == Some(message_id.as_str())
                    && (item.body.get("text").and_then(Value::as_str) != Some(text.as_str())
                        || item.body.get("attachments") != Some(&json!(attachments)))
                {
                    item.body["text"] = json!(text.clone());
                    item.body["attachments"] = json!(attachments);
                    item.update_ms = at;
                    changed_items.push(item.id.clone());
                }
            }
        }
        let missing: Vec<String> =
            self.queued_runs.keys().filter(|id| !kept.contains(*id)).cloned().collect();
        for message_id in missing {
            if let Some(run_id) = self.queued_runs.remove(&message_id)
                && let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id)
                && run.status == "queued"
            {
                run.status = "cancelled".into();
                run.end_ms = Some(at);
                run.queue_position = None;
                run.queue_held = false;
                changed_runs.push(run_id);
            }
        }
        self.updated_ms = at;
        (changed_runs, changed_messages, changed_items)
    }

    /// Appends one streamed chunk. Returns the item id, whether the assistant item was just
    /// created (so the UI still needs the first snapshot), and the UTF-16 offset before this chunk.
    fn on_text_delta(&mut self, delta: &str) -> (String, bool, usize) {
        let at = now_ms();
        let created = self.active_assistant.is_none();
        let item_id = self.ensure_assistant_item(at);
        let mut next_text = String::new();
        let mut run_id = None;
        let mut offset_before = 0;
        if let Some(item) = self.items.iter_mut().find(|item| item.id == item_id) {
            let before = item.body.get("text").and_then(Value::as_str).unwrap_or("");
            offset_before = utf16_len(before);
            next_text = format!("{before}{delta}");
            item.body["text"] = json!(next_text);
            item.update_ms = at;
            item.status = "running".into();
            run_id = item.run_id.clone();
        }
        if let Some(message) = self.messages.iter_mut().find(|message| message.id == item_id) {
            message.text = next_text;
            message.at = at;
        } else {
            self.messages.push(HistMsg {
                id: item_id.clone(),
                role: "assistant".into(),
                text: next_text,
                run_id,
                at,
                attachments: Vec::new(),
            });
        }
        self.updated_ms = at;
        (item_id, created, offset_before)
    }

    fn on_assistant_final(
        &mut self,
        text: &str,
        host_message_id: Option<&str>,
        parent_id: Option<&str>,
    ) {
        let at = now_ms();
        let item_id = match self.active_assistant.take() {
            Some(id) => id,
            None => self.ensure_assistant_item(at),
        };
        self.active_assistant = None;
        if let Some(host_id) = host_message_id.filter(|id| !id.is_empty()) {
            self.host_msg_items.insert(host_id.to_string(), item_id.clone());
        }
        if let Some(item) = self.items.iter_mut().find(|item| item.id == item_id) {
            item.body["text"] = json!(text);
            if let Some(parent) = parent_id.filter(|parent| !parent.is_empty()) {
                item.body["parentId"] = json!(parent);
            }
            item.body["streaming"] = json!(false);
            item.streaming = false;
            item.status = "completed".into();
            item.end_ms = Some(at);
            item.update_ms = at;
        }
        if let Some(message) = self.messages.iter_mut().find(|message| message.id == item_id) {
            message.text = text.to_string();
            message.at = at;
        } else {
            self.messages.push(HistMsg {
                id: item_id,
                role: "assistant".into(),
                text: text.to_string(),
                run_id: self.active_run.clone(),
                at,
                attachments: Vec::new(),
            });
        }
        self.updated_ms = at;
    }

    fn on_tool_start(&mut self, name: &str, call: &str) -> String {
        let at = now_ms();
        let run_id = self.ensure_active_run(at, None);
        self.active_assistant = None;
        let input = if name == "bash" {
            self.last_approval_prompt.clone().unwrap_or_else(|| "bash".into())
        } else if call.is_empty() {
            name.to_string()
        } else {
            format!("{name} {call}")
        };
        let id = format!("i-{}-{}", self.id, self.next_ordinal);
        self.push_item(ItemInfo {
            id: id.clone(),
            kind: "command_execution".into(),
            status: "running".into(),
            run_id: Some(run_id),
            ordinal: 0,
            start_ms: at,
            end_ms: None,
            update_ms: at,
            body: json!({ "input": input, "description": name, "output": Value::Null }),
            streaming: false,
        });
        self.updated_ms = at;
        id
    }

    fn on_tool_end(&mut self, _name: &str, failed: bool) -> Option<String> {
        let at = now_ms();
        let mut changed = None;
        if let Some(item) = self
            .items
            .iter_mut()
            .rev()
            .find(|item| item.kind == "command_execution" && item.status == "running")
        {
            item.status = if failed { "failed" } else { "completed" }.into();
            item.end_ms = Some(at);
            item.update_ms = at;
            item.body["exitCode"] = json!(if failed { 1 } else { 0 });
            item.body["output"] = json!(if failed { "command failed" } else { "completed" });
            changed = Some(item.id.clone());
        }
        self.updated_ms = at;
        changed
    }

    fn on_dialog(&mut self, event: &Value) -> (Option<String>, Option<String>) {
        let at = now_ms();
        let id = event.get("dialogId").and_then(Value::as_str).unwrap_or("").to_string();
        if id.is_empty() {
            return (None, None);
        }
        // A review card that was already submitted stays read-only history even if the host
        // replays the dialog after a reconnect.
        if self.submitted_reviews.contains_key(&id) {
            return (None, None);
        }
        let method = event.get("method").and_then(Value::as_str).unwrap_or("select").to_string();
        let options: Vec<String> = event
            .get("options")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let title = event.get("title").and_then(Value::as_str).unwrap_or("Question").to_string();
        let permission = event.get("permissionRequest").filter(|value| !value.is_null());
        if method == "select" && permission.is_none() {
            let question_options: Vec<Value> =
                options.iter().map(|label| json!({ "label": label, "description": "" })).collect();
            let questions = vec![json!({
                "id": "answer",
                "header": "Question",
                "question": title,
                "options": question_options,
                "allowCustomAnswer": true
            })];
            let item_id = self.on_user_input_dialog(&id, "select_question", options, questions, at);
            return (Some(item_id), Some(id));
        }
        if method == "question" {
            let raw = event.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
            let questions = normalize_t3_questions(&raw, &title);
            let item_id = self.on_user_input_dialog(&id, "question", Vec::new(), questions, at);
            return (Some(item_id), Some(id));
        }
        if method == "input" || method == "editor" {
            let header = if method == "editor" { "Editor" } else { "Input" };
            let message = event
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty());
            let question_text = message.unwrap_or(title.as_str()).to_string();
            let mut question = json!({
                "id": "answer",
                "header": header,
                "question": question_text,
                "options": [],
                "allowCustomAnswer": true
            });
            if method == "editor"
                && let Some(prefill) = event.get("prefill").and_then(Value::as_str)
            {
                question["initialAnswer"] = json!(prefill);
            }
            let item_id = self.on_user_input_dialog(&id, &method, Vec::new(), vec![question], at);
            return (Some(item_id), Some(id));
        }
        let target_kind = permission
            .and_then(|value| value.get("target"))
            .and_then(|value| value.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let request_kind = if target_kind == "command" { "command" } else { "permission" };
        let prompt = permission
            .and_then(|value| value.get("target"))
            .and_then(|value| value.get("values"))
            .and_then(Value::as_array)
            .and_then(|values| values.first())
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                permission
                    .and_then(|value| value.get("preview"))
                    .and_then(|value| value.get("text"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| title.clone());
        let reason = if prompt == title { None } else { Some(title.clone()) };
        let supports_feedback = method == "select"
            && options.iter().any(|option| {
                let lower = option.to_ascii_lowercase();
                lower.contains("deny") && lower.contains("feedback")
            });
        self.dialogs.insert(id.clone(), DialogInfo { method, options, questions: Vec::new() });
        let item_id = format!("item-approval-{id}");
        self.push_item(ItemInfo {
            id: item_id.clone(),
            kind: "approval_request".into(),
            status: "pending".into(),
            run_id: self.active_run.clone(),
            ordinal: 0,
            start_ms: at,
            end_ms: None,
            update_ms: at,
            body: json!({
                "requestId": id,
                "requestKind": request_kind,
                "prompt": prompt,
                "reason": reason
            }),
            streaming: false,
        });
        self.requests.push(ReqInfo {
            id: id.clone(),
            kind: request_kind.to_string(),
            status: "pending".into(),
            created_ms: at,
            resolved_ms: None,
            decision: None,
            feedback: None,
            supports_feedback,
            node_id: format!("node-{id}"),
        });
        self.pending_request = Some(id.clone());
        self.last_approval_prompt = Some(prompt);
        self.updated_ms = at;
        (Some(item_id), Some(id))
    }

    fn on_user_input_dialog(
        &mut self,
        id: &str,
        method: &str,
        options: Vec<String>,
        questions: Vec<Value>,
        at: u64,
    ) -> String {
        self.dialogs.insert(
            id.to_string(),
            DialogInfo { method: method.to_string(), options, questions: questions.clone() },
        );
        let item_id = format!("item-question-{id}");
        // A reissued card (same dialog id at a new version) updates its existing item instead of
        // appending a duplicate timeline item.
        if let Some(item) = self.items.iter_mut().find(|item| item.id == item_id) {
            item.kind = "user_input_request".into();
            item.status = "pending".into();
            item.end_ms = None;
            item.update_ms = at;
            item.body = json!({ "requestId": id, "questions": questions });
        } else {
            self.push_item(ItemInfo {
                id: item_id.clone(),
                kind: "user_input_request".into(),
                status: "pending".into(),
                run_id: self.active_run.clone(),
                ordinal: 0,
                start_ms: at,
                end_ms: None,
                update_ms: at,
                body: json!({ "requestId": id, "questions": questions }),
                streaming: false,
            });
        }
        if let Some(request) = self.requests.iter_mut().find(|request| request.id == id) {
            request.kind = "user_input".into();
            request.status = "pending".into();
            request.resolved_ms = None;
            request.decision = None;
            request.feedback = None;
        } else {
            self.requests.push(ReqInfo {
                id: id.to_string(),
                kind: "user_input".into(),
                status: "pending".into(),
                created_ms: at,
                resolved_ms: None,
                decision: None,
                feedback: None,
                supports_feedback: false,
                node_id: format!("node-{id}"),
            });
        }
        self.pending_request = Some(id.to_string());
        self.updated_ms = at;
        item_id
    }

    fn has_submitted_review(&self, dialog_id: &str) -> bool {
        self.submitted_reviews.contains_key(dialog_id)
    }

    /// Keeps an accepted review answer: one per dialog, kept on the item for the read-only
    /// history. Returns the item that changed.
    fn record_review_submission(
        &mut self,
        dialog_id: &str,
        answers: &Value,
        version: &str,
        at: u64,
    ) -> Option<String> {
        if self.submitted_reviews.contains_key(dialog_id) {
            return None;
        }
        self.submitted_reviews.insert(
            dialog_id.to_string(),
            json!({ "version": version, "answers": answers, "submittedAt": iso(at) }),
        );
        let item = self.items.iter_mut().rev().find(|item| {
            item.kind == "user_input_request"
                && item.body.get("requestId").and_then(Value::as_str) == Some(dialog_id)
        })?;
        item.body["questionAnswer"] = json!({ "answers": answers });
        item.body["reviewVersion"] = json!(version);
        item.body["reviewSubmittedAt"] = json!(iso(at));
        item.update_ms = at;
        Some(item.id.clone())
    }

    fn on_dialog_closed(&mut self, dialog_id: &str) -> (Option<String>, Option<String>) {
        let at = now_ms();
        let mut request_id = None;
        if let Some(request) =
            self.requests.iter_mut().rev().find(|request| request.id == dialog_id)
        {
            request.status = "resolved".into();
            request.resolved_ms = Some(at);
            request_id = Some(request.id.clone());
        }
        let mut item_id = None;
        if let Some(item) = self.items.iter_mut().rev().find(|item| {
            matches!(item.kind.as_str(), "approval_request" | "user_input_request")
                && item.body.get("requestId").and_then(Value::as_str) == Some(dialog_id)
        }) {
            item.status = "completed".into();
            item.end_ms = Some(at);
            item.update_ms = at;
            item_id = Some(item.id.clone());
        }
        if self.pending_request.as_deref() == Some(dialog_id) {
            self.pending_request = None;
        }
        self.dialogs.remove(dialog_id);
        self.updated_ms = at;
        (request_id, item_id)
    }

    fn on_notice(&mut self, text: &str, level: &str) {
        if text.trim().is_empty() {
            return;
        }
        let at = now_ms();
        let id = format!("i-{}-{}", self.id, self.next_ordinal);
        self.push_item(ItemInfo {
            id,
            kind: "system_notice".into(),
            status: "completed".into(),
            run_id: self.active_run.clone(),
            ordinal: 0,
            start_ms: at,
            end_ms: Some(at),
            update_ms: at,
            body: json!({ "message": text, "level": level }),
            streaming: false,
        });
        self.updated_ms = at;
    }

    fn on_run_finished(&mut self, reason: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
        let at = now_ms();
        let status = match reason {
            "completed" => "completed",
            "stopped" => "interrupted",
            _ => "failed",
        };
        let mut changed_runs = Vec::new();
        if let Some(run_id) = self.active_run.take() {
            if let Some(run) = self.runs.iter_mut().find(|run| run.id == run_id) {
                run.status = status.into();
                run.end_ms = Some(at);
            }
            changed_runs.push(run_id);
        }
        for run in &mut self.runs {
            if run.status == "queued" {
                run.status = "cancelled".into();
                run.end_ms = Some(at);
                changed_runs.push(run.id.clone());
            }
        }
        self.queued_runs.clear();
        let mut changed_items = Vec::new();
        for item in &mut self.items {
            if item.streaming {
                item.streaming = false;
                if let Some(body) = item.body.as_object_mut() {
                    body.insert("streaming".into(), json!(false));
                }
                if item.status == "running" {
                    item.status = "completed".into();
                    item.end_ms = Some(at);
                    item.update_ms = at;
                }
                changed_items.push(item.id.clone());
            }
            if item.kind == "command_execution" && item.status == "running" {
                item.status = if reason == "error" { "failed" } else { "cancelled" }.into();
                item.end_ms = Some(at);
                item.update_ms = at;
                item.body["exitCode"] = json!(if reason == "error" { 1 } else { 130 });
                changed_items.push(item.id.clone());
            }
        }
        let mut changed_requests = Vec::new();
        for request in &mut self.requests {
            if request.status == "pending" {
                request.status = "cancelled".into();
                request.resolved_ms = Some(at);
                changed_requests.push(request.id.clone());
            }
            if let Some(item) = self.items.iter_mut().rev().find(|item| {
                item.kind == "approval_request"
                    && item.body.get("requestId").and_then(Value::as_str)
                        == Some(request.id.as_str())
            }) && item.status == "pending"
            {
                item.status = "cancelled".into();
                item.end_ms = Some(at);
                item.update_ms = at;
                if !changed_items.contains(&item.id) {
                    changed_items.push(item.id.clone());
                }
            }
        }
        self.pending_request = None;
        self.dialogs.clear();
        self.active_assistant = None;
        self.running = false;
        self.updated_ms = at;
        if reason != "error" {
            self.last_error = None;
            self.last_error_class = None;
        }
        (changed_runs, changed_items, changed_requests)
    }
}

struct DeltaUpdate {
    thread_id: String,
    item_id: String,
    offset: usize,
    chunk: String,
    at_ms: u64,
}

enum DetailPlan {
    Item(String),
    Run(String),
    Message(String),
    Request(String),
    Delta { item_id: String, offset: usize, chunk: String, at_ms: u64 },
}

enum ShellUpdate {
    Thread(String),
    Removed(String),
}

struct DetailChange {
    thread_id: String,
    kind: String,
    payload: Value,
    at_ms: u64,
}

struct ShimState {
    project_name: String,
    project_root: String,
    projects: Vec<Value>,
    default_project_id: String,
    default_thread_env_mode: String,
    project_settings_overrides: Value,
    model: String,
    default_provider: String,
    default_model: String,
    default_runtime_mode: String,
    provider_catalog: Vec<Value>,
    catalog_error: Option<String>,
    /// Real paired-machine summary from helmr-host (config.helmrMachines for the sidebar badge).
    helmr_machines: Option<Value>,
    /// The latest host `dori_status` reply, refreshed after sends, inbound changes and the live
    /// poll so the T3 Dori bot record (sidebar row and details status section) stays current.
    dori_status: Option<Value>,
    /// The last Dori bot record pushed to the UI, so polling only pushes real changes.
    last_dori_bot: Option<Value>,
    /// The latest host Dori message-thread snapshot (host message ids); mapped to T3 item ids
    /// when sent to `bots.subscribeThreads` streams.
    dori_threads: Vec<Value>,
    /// An updated Dori bot record waiting to be sent to `bots.subscribe` streams.
    pending_bots: Option<Value>,
    manager_id: String,
    /// Events for a terminal whose attach snapshot has not been delivered yet.
    pending_terminal: HashMap<String, Vec<Value>>,
    terminal_resyncs: HashSet<(String, String)>,
    engine: String,
    token: String,
    tickets: HashMap<String, u64>,
    threads: BTreeMap<String, ThreadState>,
    clients: Vec<ClientEntry>,
    next_client: u64,
    seq: u64,
    detail_seq: u64,
    dirty_shell: bool,
    dirty_threads: BTreeSet<String>,
    shell_updates: Vec<ShellUpdate>,
    detail_changes: Vec<DetailChange>,
    deltas: Vec<DeltaUpdate>,
    pending_attachments: HashMap<String, Value>,
    created_ms: u64,
}

impl ShimState {
    fn new(hello: &Value, token: &str) -> Self {
        let now = now_ms();
        let projects = hello
            .get("projects")
            .and_then(Value::as_array)
            .cloned()
            .filter(|projects| !projects.is_empty())
            .unwrap_or_else(|| {
                vec![json!({
                    "id": PROJECT_ID,
                    "title": hello.get("project").and_then(|p| p.get("name")).and_then(Value::as_str).unwrap_or("workspace"),
                    "workspaceRoot": hello.get("project").and_then(|p| p.get("root")).and_then(Value::as_str).unwrap_or("."),
                })]
            });
        let default_project_id = hello
            .get("project")
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                projects
                    .first()
                    .and_then(|project| project.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or(PROJECT_ID)
                    .to_string()
            });
        let default_project = projects
            .iter()
            .find(|project| {
                project.get("id").and_then(Value::as_str) == Some(default_project_id.as_str())
            })
            .or_else(|| projects.first());
        let mut state = Self {
            project_name: default_project
                .and_then(|p| p.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("workspace")
                .to_string(),
            project_root: default_project
                .and_then(|p| p.get("workspaceRoot"))
                .and_then(Value::as_str)
                .unwrap_or(".")
                .to_string(),
            projects,
            default_project_id,
            default_thread_env_mode: hello
                .get("defaultThreadEnvMode")
                .and_then(Value::as_str)
                .unwrap_or("local")
                .to_string(),
            project_settings_overrides: hello
                .get("projectSettingsOverrides")
                .cloned()
                .unwrap_or_else(|| json!({})),
            model: hello.get("model").and_then(Value::as_str).unwrap_or("default").to_string(),
            default_provider: hello
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("opencode-go")
                .to_string(),
            default_model: hello
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string(),
            default_runtime_mode: hello
                .get("runtimeMode")
                .and_then(Value::as_str)
                .filter(|mode| is_supported_runtime_mode(mode))
                .unwrap_or("approval-required")
                .to_string(),
            provider_catalog: Vec::new(),
            catalog_error: None,
            helmr_machines: None,
            dori_status: None,
            last_dori_bot: None,
            dori_threads: Vec::new(),
            pending_bots: None,
            manager_id: format!(
                "helmr-host-{}",
                hello.get("pid").and_then(Value::as_u64).unwrap_or(0)
            ),
            pending_terminal: HashMap::new(),
            terminal_resyncs: HashSet::new(),
            engine: hello.get("engine").and_then(Value::as_str).unwrap_or("omo").to_string(),
            token: token.to_string(),
            tickets: HashMap::new(),
            threads: BTreeMap::new(),
            clients: Vec::new(),
            next_client: 1,
            seq: 1,
            detail_seq: 1,
            dirty_shell: false,
            dirty_threads: BTreeSet::new(),
            shell_updates: Vec::new(),
            detail_changes: Vec::new(),
            deltas: Vec::new(),
            pending_attachments: HashMap::new(),
            created_ms: now,
        };
        if let Some(threads) = hello.get("threads").and_then(Value::as_array) {
            for summary in threads {
                let mut thread = ThreadState::from_summary(summary, now);
                if thread.provider.is_empty() {
                    thread.provider = state.default_provider.clone();
                }
                if thread.model.is_empty() {
                    thread.model = state.default_model.clone();
                }
                if thread.runtime_mode.is_empty() {
                    thread.runtime_mode = state.default_runtime_mode.clone();
                }
                if thread.project_id.is_empty() {
                    thread.project_id = state.default_project_id.clone();
                }
                if let Some(queued) = summary.get("queued").and_then(Value::as_array) {
                    thread.on_queue_changed(queued);
                }
                state.threads.insert(thread.id.clone(), thread);
            }
        }
        state
    }

    fn apply_hello(&mut self, hello: &Value) {
        let now = now_ms();
        if let Some(projects) =
            hello.get("projects").and_then(Value::as_array).filter(|projects| !projects.is_empty())
        {
            self.projects = projects.clone();
        } else if let Some(project) = hello.get("project") {
            let id = project
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .unwrap_or(&self.default_project_id)
                .to_string();
            let title = project
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&self.project_name)
                .to_string();
            let root = project
                .get("root")
                .and_then(Value::as_str)
                .unwrap_or(&self.project_root)
                .to_string();
            self.projects = vec![json!({ "id": id, "title": title, "workspaceRoot": root })];
        }
        if let Some(project_id) = hello
            .get("project")
            .and_then(|project| project.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.default_project_id = project_id.to_string();
        } else if let Some(id) = self
            .projects
            .first()
            .and_then(|project| project.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            self.default_project_id = id;
        }
        if let Some(project) = hello.get("project") {
            if let Some(name) = project.get("name").and_then(Value::as_str) {
                self.project_name = name.to_string();
            }
            if let Some(root) = project.get("root").and_then(Value::as_str) {
                self.project_root = root.to_string();
            }
        }
        if let Some(mode) = hello.get("defaultThreadEnvMode").and_then(Value::as_str) {
            self.default_thread_env_mode = mode.to_string();
        }
        if let Some(overrides) = hello.get("projectSettingsOverrides") {
            self.project_settings_overrides = overrides.clone();
        }
        if let Some(model) = hello.get("model").and_then(Value::as_str) {
            self.model = model.to_string();
            self.default_model = model.to_string();
        }
        if let Some(provider) = hello.get("provider").and_then(Value::as_str) {
            self.default_provider = provider.to_string();
        }
        if let Some(mode) = hello
            .get("runtimeMode")
            .and_then(Value::as_str)
            .filter(|mode| is_supported_runtime_mode(mode))
        {
            self.default_runtime_mode = mode.to_string();
        }
        if let Some(engine) = hello.get("engine").and_then(Value::as_str) {
            self.engine = engine.to_string();
        }
        if let Some(pid) = hello.get("pid").and_then(Value::as_u64) {
            self.manager_id = format!("helmr-host-{pid}");
        }
        if let Some(threads) = hello.get("threads").and_then(Value::as_array) {
            for summary in threads {
                let mut thread = ThreadState::from_summary(summary, now);
                if thread.provider.is_empty() {
                    thread.provider = self.default_provider.clone();
                }
                if thread.model.is_empty() {
                    thread.model = self.default_model.clone();
                }
                if thread.runtime_mode.is_empty() {
                    thread.runtime_mode = self.default_runtime_mode.clone();
                }
                if thread.project_id.is_empty() {
                    thread.project_id = self.default_project_id.clone();
                }
                if let Some(queued) = summary.get("queued").and_then(Value::as_array) {
                    thread.on_queue_changed(queued);
                }
                self.threads.insert(thread.id.clone(), thread);
            }
        }
    }

    fn register_client(&mut self) -> u64 {
        let id = self.next_client;
        self.next_client += 1;
        self.clients.push(ClientEntry { id, tx: None, subs: Vec::new() });
        id
    }

    fn add_sub(&mut self, client_id: u64, request_id: &str, kind: SubKind) {
        if let Some(client) = self.clients.iter_mut().find(|client| client.id == client_id) {
            client.subs.push(Sub { request_id: request_id.to_string(), kind });
        }
    }

    fn on_host_push(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("terminal_event") => {
                let thread_id =
                    value.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
                let terminal_id =
                    value.get("terminalId").and_then(Value::as_str).unwrap_or("").to_string();
                let event = value.get("event").cloned().unwrap_or(Value::Null);
                let key = format!("{thread_id}\u{1f}{terminal_id}");
                if let Some(buffer) = self.pending_terminal.get_mut(&key) {
                    buffer.push(event);
                    return;
                }
                self.deliver_terminal(&thread_id, &terminal_id, event);
            }
            Some("terminal_meta") => {
                let action = value.get("action").and_then(Value::as_str).unwrap_or("upsert");
                let terminal_id =
                    value.get("terminalId").and_then(Value::as_str).unwrap_or("").to_string();
                let thread_id =
                    value.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
                let event = if action == "remove" {
                    json!({
                        "type": "remove",
                        "terminalId": terminal_id,
                        "threadId": thread_id,
                    })
                } else {
                    json!({
                        "type": "upsert",
                        "terminal": value.get("terminal").cloned().unwrap_or(Value::Null),
                    })
                };
                self.push_to_sub(|kind| matches!(kind, SubKind::TerminalMetadata), event);
            }
            Some("dori_threads_changed") => {
                let incoming =
                    value.get("threads").and_then(Value::as_array).cloned().unwrap_or_default();
                for group in &incoming {
                    let Some(parent_id) = group.get("parentId").and_then(Value::as_str) else {
                        continue;
                    };
                    match self.dori_threads.iter_mut().find(|known| {
                        known.get("parentId").and_then(Value::as_str) == Some(parent_id)
                    }) {
                        Some(known) => *known = group.clone(),
                        None => self.dori_threads.push(group.clone()),
                    }
                }
                let wire = wire_dori_threads(&incoming, self.threads.get(DORI_THREAD_ID));
                self.push_to_sub(
                    |kind| matches!(kind, SubKind::BotsThreads),
                    json!({ "threads": wire }),
                );
            }
            Some("inbound_changed") => {
                let event = json!({
                    "inbound": wire_inbound_list(value.get("inbound")),
                    "unread": value.get("unread").cloned().unwrap_or(json!(0)),
                });
                self.push_to_sub(|kind| matches!(kind, SubKind::BotsInbound), event);
                if let Some(status) = self.dori_status.as_mut() {
                    status["inbound"] = json!({
                        "inbound": value.get("inbound").cloned().unwrap_or_else(|| json!([])),
                        "unread": value.get("unread").cloned().unwrap_or(json!(0)),
                    });
                    // The host sends the fresh reply and unread count with the event so the sidebar
                    // row updates live instead of rebuilding from the connect-time cache.
                    for key in ["lastReply", "lastReplyAt", "unreadReplies"] {
                        if let Some(fresh) = value.get(key) {
                            status[key] = fresh.clone();
                        }
                    }
                }
                if let Some(status) = self.dori_status.clone() {
                    let bot = build_dori_bot(&status, self);
                    self.last_dori_bot = Some(bot.clone());
                    self.pending_bots = Some(bot);
                }
            }
            Some("projects_updated") => {
                if let Some(projects) = value.get("projects").and_then(Value::as_array) {
                    let incoming: Vec<Value> = projects.clone();
                    for project in incoming {
                        let id = project.get("id").and_then(Value::as_str).unwrap_or("");
                        if id.is_empty() {
                            continue;
                        }
                        match self
                            .projects
                            .iter_mut()
                            .find(|known| known.get("id").and_then(Value::as_str) == Some(id))
                        {
                            Some(existing) => *existing = project,
                            None => self.projects.push(project),
                        }
                    }
                    self.refresh_default_project_identity();
                    self.dirty_shell = true;
                }
            }
            Some("threads_changed") => {
                let now = now_ms();
                if let Some(summaries) = value.get("threads").and_then(Value::as_array) {
                    let mut present = BTreeSet::new();
                    for summary in summaries {
                        let id =
                            summary.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                        if id.is_empty() {
                            continue;
                        }
                        present.insert(id.clone());
                        let thread = self
                            .threads
                            .entry(id.clone())
                            .or_insert_with(|| ThreadState::from_summary(summary, now));
                        if thread.id.is_empty() {
                            thread.id = id.clone();
                        }
                        if let Some(title) = summary.get("title").and_then(Value::as_str) {
                            thread.title = title.to_string();
                        }
                        if let Some(updated) = summary.get("updatedAt").and_then(Value::as_u64) {
                            thread.updated_ms = thread.updated_ms.max(updated);
                        }
                        thread.running =
                            summary.get("status").and_then(Value::as_str) == Some("running");
                        thread.archived_ms = summary.get("archivedAt").and_then(Value::as_u64);
                        thread.last_visited_ms =
                            summary.get("lastVisitedAt").and_then(Value::as_u64);
                        thread.forked_from_thread_id = summary
                            .get("forkedFromThreadId")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        thread.forked_from_run_id = summary
                            .get("forkedFromRunId")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        self.shell_updates.push(ShellUpdate::Thread(id));
                    }
                    let removed: Vec<String> =
                        self.threads.keys().filter(|id| !present.contains(*id)).cloned().collect();
                    for id in removed {
                        self.threads.remove(&id);
                        self.dirty_threads.remove(&id);
                        self.shell_updates.push(ShellUpdate::Removed(id));
                    }
                }
            }
            Some("event") => {
                let thread_id =
                    value.get("threadId").and_then(Value::as_str).unwrap_or("").to_string();
                let event = value.get("event").cloned().unwrap_or(Value::Null);
                if thread_id.is_empty() {
                    return;
                }
                let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
                let mut shell_dirty = false;
                let mut thread_dirty = true;
                let mut plans: Vec<DetailPlan> = Vec::new();
                {
                    let Some(thread) = self.threads.get_mut(&thread_id) else { return };
                    match kind {
                        "user_message" => {
                            let text = event.get("text").and_then(Value::as_str).unwrap_or("");
                            let intent = event
                                .get("inputIntent")
                                .and_then(Value::as_str)
                                .unwrap_or("turn_start");
                            let message_id =
                                event.get("messageId").and_then(Value::as_str).map(str::to_string);
                            let parent_id =
                                event.get("parentId").and_then(Value::as_str).map(str::to_string);
                            thread.on_user_message(text, intent, message_id, parent_id);
                            shell_dirty = true;
                        }
                        "run_started" => {
                            let at = now_ms();
                            thread.running = true;
                            let run_id = thread.ensure_active_run(at, None);
                            thread.updated_ms = at;
                            plans.push(DetailPlan::Run(run_id));
                            shell_dirty = true;
                            thread_dirty = false;
                        }
                        "text_delta" => {
                            let chunk = event.get("delta").and_then(Value::as_str).unwrap_or("");
                            let (item_id, created, offset) = thread.on_text_delta(chunk);
                            if created {
                                // The first chunk arrives with a fresh assistant item in a snapshot.
                                thread_dirty = true;
                            } else {
                                thread_dirty = false;
                                plans.push(DetailPlan::Delta {
                                    item_id,
                                    offset,
                                    chunk: chunk.to_string(),
                                    at_ms: now_ms(),
                                });
                            }
                        }
                        "assistant_final" => {
                            let message_id =
                                event.get("messageId").and_then(Value::as_str).map(str::to_string);
                            let parent_id =
                                event.get("parentId").and_then(Value::as_str).map(str::to_string);
                            thread.on_assistant_final(
                                event.get("text").and_then(Value::as_str).unwrap_or(""),
                                message_id.as_deref(),
                                parent_id.as_deref(),
                            );
                        }
                        "tool_start" => {
                            let item_id = thread.on_tool_start(
                                event.get("name").and_then(Value::as_str).unwrap_or("tool"),
                                event.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
                            );
                            plans.push(DetailPlan::Item(item_id));
                            thread_dirty = false;
                        }
                        "tool_end" => {
                            if let Some(item_id) = thread.on_tool_end(
                                event.get("name").and_then(Value::as_str).unwrap_or("tool"),
                                event.get("isError").and_then(Value::as_bool).unwrap_or(false),
                            ) {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            thread_dirty = false;
                        }
                        "dialog" => {
                            let (item_id, request_id) = thread.on_dialog(&event);
                            if let Some(request_id) = request_id {
                                plans.push(DetailPlan::Request(request_id));
                            }
                            if let Some(item_id) = item_id {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            shell_dirty = true;
                        }
                        "dialog_closed" => {
                            let (request_id, item_id) = thread.on_dialog_closed(
                                event.get("dialogId").and_then(Value::as_str).unwrap_or(""),
                            );
                            if let Some(request_id) = request_id {
                                plans.push(DetailPlan::Request(request_id));
                            }
                            if let Some(item_id) = item_id {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            shell_dirty = true;
                        }
                        "notice" => {
                            thread.on_notice(
                                event.get("text").and_then(Value::as_str).unwrap_or(""),
                                event.get("level").and_then(Value::as_str).unwrap_or("info"),
                            );
                        }
                        "run_error" => {
                            thread.last_error = Some(
                                event
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("OmO turn failed")
                                    .to_string(),
                            );
                            thread.last_error_class = Some("provider_error".into());
                            shell_dirty = true;
                        }
                        "run_finished" => {
                            let (runs, items, requests) = thread.on_run_finished(
                                event.get("reason").and_then(Value::as_str).unwrap_or("completed"),
                            );
                            for run_id in runs {
                                plans.push(DetailPlan::Run(run_id));
                            }
                            for item_id in items {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            for request_id in requests {
                                plans.push(DetailPlan::Request(request_id));
                            }
                            shell_dirty = true;
                            thread_dirty = false;
                        }
                        "queued_message" => {
                            let text = event.get("text").and_then(Value::as_str).unwrap_or("");
                            let message_id =
                                event.get("messageId").and_then(Value::as_str).map(str::to_string);
                            let attachments = event
                                .get("attachments")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let (run_id, msg_id, item_id) =
                                thread.on_queued_message(text, message_id, attachments);
                            plans.push(DetailPlan::Run(run_id));
                            plans.push(DetailPlan::Message(msg_id));
                            plans.push(DetailPlan::Item(item_id));
                            shell_dirty = true;
                            thread_dirty = false;
                        }
                        "queued_turn_started" => {
                            let message_id =
                                event.get("messageId").and_then(Value::as_str).map(str::to_string);
                            let (finished, queued, finalized, user_item) =
                                thread.on_queued_turn_started(message_id);
                            if let Some(run_id) = finished {
                                plans.push(DetailPlan::Run(run_id));
                            }
                            if let Some(run_id) = queued {
                                plans.push(DetailPlan::Run(run_id));
                            }
                            for item_id in finalized {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            if let Some(item_id) = user_item {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            shell_dirty = true;
                            thread_dirty = false;
                        }
                        "queued_message_failed" => {
                            let message_id =
                                event.get("messageId").and_then(Value::as_str).map(str::to_string);
                            let error = event.get("error").and_then(Value::as_str).unwrap_or("");
                            let (run_id, item_id) =
                                thread.on_queued_message_failed(message_id, error);
                            if let Some(run_id) = run_id {
                                plans.push(DetailPlan::Run(run_id));
                            }
                            if let Some(item_id) = item_id {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            shell_dirty = true;
                            thread_dirty = false;
                        }
                        "queue_changed" => {
                            let queued = event
                                .get("queued")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let (runs, messages, items) = thread.on_queue_changed(&queued);
                            for run_id in runs {
                                plans.push(DetailPlan::Run(run_id));
                            }
                            for message_id in messages {
                                plans.push(DetailPlan::Message(message_id));
                            }
                            for item_id in items {
                                plans.push(DetailPlan::Item(item_id));
                            }
                            thread_dirty = false;
                        }
                        _ => {}
                    }
                }
                let at = now_ms();
                for plan in plans {
                    match plan {
                        DetailPlan::Delta { item_id, offset, chunk, at_ms } => {
                            self.deltas.push(DeltaUpdate {
                                thread_id: thread_id.clone(),
                                item_id,
                                offset,
                                chunk,
                                at_ms,
                            });
                        }
                        DetailPlan::Item(item_id) => {
                            let Some(thread) = self.threads.get(&thread_id) else { continue };
                            let Some(item) = thread.items.iter().find(|item| item.id == item_id)
                            else {
                                continue;
                            };
                            let payload = self.item_json(thread, item);
                            self.detail_changes.push(DetailChange {
                                thread_id: thread_id.clone(),
                                kind: "turn-item.updated".into(),
                                payload,
                                at_ms: at,
                            });
                        }
                        DetailPlan::Run(run_id) => {
                            let Some(thread) = self.threads.get(&thread_id) else { continue };
                            let Some(run) = thread.runs.iter().find(|run| run.id == run_id) else {
                                continue;
                            };
                            let payload = self.run_json(thread, run);
                            self.detail_changes.push(DetailChange {
                                thread_id: thread_id.clone(),
                                kind: "run.updated".into(),
                                payload,
                                at_ms: at,
                            });
                        }
                        DetailPlan::Message(msg_id) => {
                            let Some(thread) = self.threads.get(&thread_id) else { continue };
                            let Some(message) =
                                thread.messages.iter().find(|message| message.id == msg_id)
                            else {
                                continue;
                            };
                            let payload = self.message_json(thread, message);
                            self.detail_changes.push(DetailChange {
                                thread_id: thread_id.clone(),
                                kind: "message.updated".into(),
                                payload,
                                at_ms: at,
                            });
                        }
                        DetailPlan::Request(request_id) => {
                            let Some(thread) = self.threads.get(&thread_id) else { continue };
                            let Some(request) =
                                thread.requests.iter().find(|request| request.id == request_id)
                            else {
                                continue;
                            };
                            let payload = self.request_json(request);
                            self.detail_changes.push(DetailChange {
                                thread_id: thread_id.clone(),
                                kind: "runtime-request.updated".into(),
                                payload,
                                at_ms: at,
                            });
                        }
                    }
                }
                if thread_dirty {
                    self.dirty_threads.insert(thread_id.clone());
                }
                if shell_dirty {
                    self.shell_updates.push(ShellUpdate::Thread(thread_id));
                }
            }
            _ => {}
        }
    }

    fn take_frames(&mut self) -> Vec<(mpsc::Sender<Value>, Value)> {
        let mut frames = Vec::new();
        let shell_updates = std::mem::take(&mut self.shell_updates);
        for update in shell_updates {
            self.seq += 1;
            let seq = self.seq;
            let event = match update {
                ShellUpdate::Thread(thread_id) => {
                    let Some(thread) = self.threads.get(&thread_id) else { continue };
                    json!({
                        "kind": "thread.updated",
                        "location": "active",
                        "sequence": seq,
                        "thread": self.thread_record(thread)
                    })
                }
                ShellUpdate::Removed(thread_id) => json!({
                    "kind": "thread.removed",
                    "sequence": seq,
                    "threadId": thread_id
                }),
            };
            for client in &self.clients {
                let Some(tx) = &client.tx else { continue };
                for sub in &client.subs {
                    if matches!(sub.kind, SubKind::Shell) {
                        frames.push((tx.clone(), chunk(&sub.request_id, vec![event.clone()])));
                    }
                }
            }
        }
        let changes = std::mem::take(&mut self.detail_changes);
        for change in changes {
            self.detail_seq += 1;
            let seq = self.detail_seq;
            let at = iso(change.at_ms);
            let event = json!({
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": format!("e-{seq}"),
                    "threadId": change.thread_id.clone(),
                    "type": change.kind,
                    "occurredAt": at,
                    "payload": change.payload
                }
            });
            for client in &self.clients {
                let Some(tx) = &client.tx else { continue };
                for sub in &client.subs {
                    if let SubKind::Thread(id) = &sub.kind
                        && id == &change.thread_id
                    {
                        frames.push((tx.clone(), chunk(&sub.request_id, vec![event.clone()])));
                    }
                }
            }
        }
        if self.dirty_shell {
            self.dirty_shell = false;
            self.seq += 1;
            let seq = self.seq;
            let event = self.shell_event(seq);
            for client in &self.clients {
                let Some(tx) = &client.tx else { continue };
                for sub in &client.subs {
                    if matches!(sub.kind, SubKind::Shell) {
                        frames.push((tx.clone(), chunk(&sub.request_id, vec![event.clone()])));
                    }
                }
            }
        }
        let dirty = std::mem::take(&mut self.dirty_threads);
        for thread_id in dirty {
            self.detail_seq += 1;
            let seq = self.detail_seq;
            let Some(thread) = self.threads.get(&thread_id) else { continue };
            let event = self.detail_event(thread, seq);
            for client in &self.clients {
                let Some(tx) = &client.tx else { continue };
                for sub in &client.subs {
                    if let SubKind::Thread(id) = &sub.kind
                        && id == &thread_id
                    {
                        frames.push((tx.clone(), chunk(&sub.request_id, vec![event.clone()])));
                    }
                }
            }
        }
        // Streamed text after the first chunk is a small text-delta event, not a full snapshot.
        let deltas = std::mem::take(&mut self.deltas);
        for update in deltas {
            self.detail_seq += 1;
            let seq = self.detail_seq;
            let at = iso(update.at_ms);
            let event = json!({
                "kind": "text-delta",
                "sequence": seq,
                "target": "turn-item",
                "id": update.item_id,
                "mirrorItemId": Value::Null,
                "offset": update.offset,
                "chunk": update.chunk,
                "occurredAt": at,
                "updatedAt": at,
                "done": false
            });
            for client in &self.clients {
                let Some(tx) = &client.tx else { continue };
                for sub in &client.subs {
                    if let SubKind::Thread(id) = &sub.kind
                        && id == &update.thread_id
                    {
                        frames.push((tx.clone(), chunk(&sub.request_id, vec![event.clone()])));
                    }
                }
            }
        }
        if let Some(bot) = self.pending_bots.take() {
            let event = json!({ "bots": [bot] });
            for client in &self.clients {
                let Some(tx) = &client.tx else { continue };
                for sub in &client.subs {
                    if matches!(sub.kind, SubKind::BotsList) {
                        frames.push((tx.clone(), chunk(&sub.request_id, vec![event.clone()])));
                    }
                }
            }
        }
        frames
    }

    fn push_to_sub(&self, matches: impl Fn(&SubKind) -> bool, event: Value) {
        for client in &self.clients {
            let Some(tx) = &client.tx else { continue };
            for sub in &client.subs {
                if matches(&sub.kind) {
                    let _ = tx.send(chunk(&sub.request_id, vec![event.clone()]));
                }
            }
        }
    }

    fn deliver_terminal(&self, thread_id: &str, terminal_id: &str, event: Value) {
        for client in &self.clients {
            let Some(tx) = &client.tx else { continue };
            for sub in &client.subs {
                if let SubKind::Terminal { thread_id: t, terminal_id: id } = &sub.kind
                    && t == thread_id
                    && id == terminal_id
                {
                    let _ = tx.send(chunk(&sub.request_id, vec![event.clone()]));
                }
            }
        }
    }

    fn project_json(&self, project: &Value) -> Value {
        let field = |key: &str| project.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let created = project.get("createdAt").and_then(Value::as_u64).unwrap_or(self.created_ms);
        let updated = project.get("updatedAt").and_then(Value::as_u64).unwrap_or(now_ms());
        json!({
            "id": field("id"),
            "title": field("title"),
            "workspaceRoot": field("workspaceRoot"),
            "repositoryIdentity": project.get("repositoryIdentity").cloned().unwrap_or(Value::Null),
            "defaultModelSelection": Value::Null,
            "defaultThreadEnvMode": project.get("defaultThreadEnvMode").cloned().unwrap_or(Value::Null),
            "createdAt": iso(created),
            "updatedAt": iso(updated),
            "archivedAt": project.get("archivedAt").and_then(Value::as_u64).map(iso),
        })
    }

    fn default_project(&self) -> Value {
        self.projects
            .iter()
            .find(|project| {
                project.get("id").and_then(Value::as_str) == Some(self.default_project_id.as_str())
            })
            .or_else(|| self.projects.first())
            .cloned()
            .unwrap_or_else(|| {
                json!({
                    "id": self.default_project_id,
                    "title": self.project_name,
                    "workspaceRoot": self.project_root,
                })
            })
    }

    /// Provider, model and runtime defaults for a new thread in this project, falling back to the
    /// environment-wide defaults when the project has no override.
    fn project_defaults(&self, project_id: Option<&str>) -> (String, String, String) {
        let project =
            project_id.filter(|id| !id.is_empty()).unwrap_or(self.default_project_id.as_str());
        let overrides = self.project_settings_overrides.get(project);
        let selection = overrides.and_then(|value| value.get("defaultModelSelection"));
        let provider = selection
            .and_then(|value| value.get("instanceId"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.default_provider.clone());
        let model = selection
            .and_then(|value| value.get("model"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.default_model.clone());
        let runtime = overrides
            .and_then(|value| value.get("defaultRuntimeMode"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.default_runtime_mode.clone());
        (provider, model, runtime)
    }

    fn refresh_default_project_identity(&mut self) {
        let default = self.default_project();
        if let Some(title) = default.get("title").and_then(Value::as_str) {
            self.project_name = title.to_string();
        }
        if let Some(root) = default.get("workspaceRoot").and_then(Value::as_str) {
            self.project_root = root.to_string();
        }
    }

    fn thread_record(&self, thread: &ThreadState) -> Value {
        let last_run = thread.runs.last();
        let active =
            thread.active_run.as_ref().and_then(|id| thread.runs.iter().find(|run| &run.id == id));
        let status = if thread.running {
            "running"
        } else {
            last_run.map(|run| run.status.as_str()).unwrap_or("idle")
        };
        let pending = thread
            .pending_request
            .as_ref()
            .and_then(|id| thread.requests.iter().find(|request| &request.id == id));
        let last_message =
            thread.messages.iter().rev().find(|message| !message.text.trim().is_empty());
        json!({
            "id": thread.id,
            "projectId": if thread.project_id.is_empty() { self.default_project_id.clone() } else { thread.project_id.clone() },
            "title": thread.title,
            "createdBy": "user",
            "creationSource": "web",
            "providerInstanceId": thread.provider,
            "modelSelection": { "instanceId": thread.provider, "model": thread.model },
            "runtimeMode": thread.runtime_mode,
            "interactionMode": "default",
            "branch": thread.branch,
            "worktreePath": thread.worktree_path,
            "lineage": if let Some(parent) = &thread.forked_from_thread_id {
                json!({
                    "parentThreadId": parent,
                    "relationshipToParent": "fork",
                    "rootThreadId": parent
                })
            } else {
                json!({ "rootThreadId": thread.id })
            },
            "forkedFrom": thread.forked_from_thread_id.as_ref().map(|parent| json!({
                "type": "run",
                "threadId": parent,
                "runId": thread.forked_from_run_id
            })),
            "activeProviderThreadId": Value::Null,
            "latestRunId": last_run.map(|run| run.id.clone()),
            "latestRunRequestedAt": last_run.map(|run| iso(run.request_ms)),
            "latestRunStartedAt": last_run.and_then(|run| run.start_ms.map(iso)),
            "latestRunCompletedAt": last_run.and_then(|run| run.end_ms.map(iso)),
            "lastVisitedAt": thread.last_visited_ms.map(iso),
            "activeRunId": if thread.running { active.map(|run| run.id.clone()) } else { None },
            "activityRunStartedAt": if thread.running { active.and_then(|run| run.start_ms.map(iso)) } else { None },
            "activityRunStatus": if thread.running { Some("running") } else { None },
            "status": status,
            "lastError": thread.last_error,
            "lastErrorClass": thread.last_error_class,
            "pendingRuntimeRequest": pending.map(|request| json!({
                "id": request.id,
                "kind": request.kind,
                "createdAt": iso(request.created_ms)
            })),
            "latestVisibleMessage": last_message.map(|message| json!({
                "id": message.id,
                "role": message.role,
                "text": message.text,
                "updatedAt": iso(message.at)
            })),
            "latestUserMessageAt": thread.messages.iter().rev().find(|m| m.role == "user").map(|m| iso(m.at)),
            "itemCount": thread.items.len() as u64,
            "visibleItemCount": thread.items.len() as u64,
            "archivedAt": thread.archived_ms.map(iso),
            "createdAt": iso(thread.created_ms),
            "updatedAt": iso(thread.updated_ms)
        })
    }

    fn shell_event(&self, seq: u64) -> Value {
        let threads: Vec<Value> =
            self.threads.values().map(|thread| self.thread_record(thread)).collect();
        json!({
            "kind": "snapshot",
            "sequence": seq,
            "snapshot": {
                "snapshotSequence": seq,
                "eventLogId": "helmr-event-log",
                "projects": self
                    .projects
                    .iter()
                    .map(|project| self.project_json(project))
                    .collect::<Vec<_>>(),
                "threads": threads
            }
        })
    }

    fn item_json(&self, thread: &ThreadState, item: &ItemInfo) -> Value {
        let mut base = json!({
            "id": item.id,
            "threadId": thread.id,
            "runId": item.run_id,
            "ordinal": item.ordinal,
            "type": item.kind,
            "status": item.status,
            "startedAt": iso(item.start_ms),
            "completedAt": item.end_ms.map(iso),
            "updatedAt": iso(item.update_ms)
        });
        if let (Value::Object(base), Value::Object(body)) = (&mut base, &item.body) {
            for (key, value) in body {
                base.insert(key.clone(), value.clone());
            }
        }
        base
    }

    fn message_json(&self, thread: &ThreadState, message: &HistMsg) -> Value {
        let by = if message.role == "user" { "user" } else { "agent" };
        let source = if message.role == "user" { "web" } else { "provider" };
        json!({
            "id": message.id,
            "threadId": thread.id,
            "runId": message.run_id,
            "role": message.role,
            "text": message.text,
            "streaming": false,
            "createdBy": by,
            "creationSource": source,
            "attachments": message.attachments,
            "createdAt": iso(message.at),
            "updatedAt": iso(message.at)
        })
    }

    fn run_json(&self, thread: &ThreadState, run: &RunInfo) -> Value {
        json!({
            "id": run.id,
            "threadId": thread.id,
            "ordinal": run.ordinal,
            "providerInstanceId": thread.provider,
            "modelSelection": { "instanceId": thread.provider, "model": thread.model },
            "userMessageId": run.user_message_id,
            "status": run.status,
            "requestedAt": iso(run.request_ms),
            "startedAt": run.start_ms.map(iso),
            "completedAt": run.end_ms.map(iso),
            "queuePosition": run.queue_position,
            "queueHeld": if run.queue_held { Some(true) } else { None },
            "activeAttemptId": if run.status == "running" { Some(format!("attempt-{}", run.id)) } else { None }
        })
    }

    fn request_json(&self, request: &ReqInfo) -> Value {
        json!({
            "id": request.id,
            "nodeId": request.node_id,
            "kind": request.kind,
            "status": request.status,
            "responseCapability": { "type": "live", "supportsFeedback": request.supports_feedback },
            "createdAt": iso(request.created_ms),
            "resolvedAt": request.resolved_ms.map(iso),
            "decision": request.decision,
            "feedback": request.feedback
        })
    }

    fn turn_item(&self, thread_id: &str, item_id: &str) -> Option<Value> {
        let thread = self.threads.get(thread_id)?;
        let item = thread.items.iter().find(|item| item.id == item_id)?;
        Some(self.item_json(thread, item))
    }

    fn messages_for_items(&self, thread: &ThreadState, items: &[&ItemInfo]) -> Vec<Value> {
        let mut ids: BTreeSet<String> = BTreeSet::new();
        for item in items {
            ids.insert(item.id.clone());
            if let Some(message_id) = item.body.get("messageId").and_then(Value::as_str) {
                ids.insert(message_id.to_string());
            }
        }
        thread
            .messages
            .iter()
            .filter(|message| ids.contains(&message.id))
            .chain(thread.aliases.iter())
            .map(|message| self.message_json(thread, message))
            .collect()
    }

    fn history_page(&self, thread_id: &str, cursor: Option<&str>, limit: usize) -> Value {
        let Some(thread) = self.threads.get(thread_id) else {
            return json!({
                "items": [],
                "messages": [],
                "subagents": [],
                "nextCursor": Value::Null,
                "hasMoreHistory": false
            });
        };
        let all: Vec<&ItemInfo> = thread.items.iter().collect();
        let end = match cursor {
            Some(cursor) => all.iter().position(|item| item.id == cursor).unwrap_or(0),
            None => all.len(),
        };
        let start = end.saturating_sub(limit);
        let window = &all[start..end];
        let rows: Vec<Value> = window
            .iter()
            .map(|item| {
                json!({
                    "item": self.item_json(thread, item),
                    "visibility": "local",
                    "sourceThreadId": thread.id
                })
            })
            .collect();
        let next_cursor = if start > 0 { window.first().map(|item| item.id.clone()) } else { None };
        json!({
            "items": rows,
            "messages": self.messages_for_items(thread, window),
            "subagents": [],
            "nextCursor": next_cursor,
            "hasMoreHistory": start > 0
        })
    }

    fn detail_event(&self, thread: &ThreadState, seq: u64) -> Value {
        let all: Vec<&ItemInfo> = thread.items.iter().collect();
        let start = all.len().saturating_sub(HISTORY_WINDOW);
        let window = &all[start..];
        let items: Vec<Value> = window.iter().map(|item| self.item_json(thread, item)).collect();
        let rows: Vec<Value> = items
            .iter()
            .map(|item| {
                json!({
                    "item": item,
                    "visibility": "local",
                    "sourceThreadId": thread.id
                })
            })
            .collect();
        let has_more = start > 0;
        let history_cursor =
            if has_more { window.first().map(|item| item.id.clone()) } else { None };
        let latest_ordinal =
            thread.items.last().map(|item| item.ordinal).unwrap_or(thread.next_ordinal - 1);
        json!({
            "kind": "snapshot",
            "snapshotSequence": seq,
            "hasMoreHistory": has_more,
            "historyCursor": history_cursor,
            "latestLocalTurnOrdinal": latest_ordinal,
            "projection": {
                "thread": self.thread_record(thread),
                "updatedAt": iso(thread.updated_ms),
                "visibleTurnItems": rows,
                "turnItems": items,
                "messages": self.messages_for_items(thread, window),
                "runs": thread.runs.iter().map(|r| self.run_json(thread, r)).collect::<Vec<_>>(),
                "attempts": [],
                "nodes": [],
                "subagents": [],
                "providerSessions": [self.provider_session_json(thread)],
                "providerThreads": [],
                "providerTurns": self.provider_turn_jsons(thread),
                "runtimeRequests": thread.requests.iter().map(|r| self.request_json(r)).collect::<Vec<_>>(),
                "plans": [],
                "checkpointScopes": [],
                "checkpoints": [],
                "contextTransfers": []
            }
        })
    }

    fn provider_session_json(&self, thread: &ThreadState) -> Value {
        json!({
            "id": format!("omo-{}", thread.id),
            "driver": "omo",
            "providerInstanceId": if thread.provider.is_empty() { "omo" } else { thread.provider.as_str() },
            "status": if thread.running { "running" } else { "idle" },
            "capabilities": {
                "turns": {
                    "supportsActiveSteering": true,
                    "supportsInterrupt": true
                }
            }
        })
    }

    fn provider_turn_jsons(&self, thread: &ThreadState) -> Vec<Value> {
        thread
            .runs
            .iter()
            .filter(|run| run.status == "running")
            .map(|run| {
                json!({
                    "nodeId": format!("node-{}", run.id),
                    "id": format!("turn-{}", run.id),
                    "providerThreadId": format!("pt-{}", thread.id),
                    "runAttemptId": format!("attempt-{}", run.id),
                    "ordinal": 0,
                    "status": "running",
                    "startedAt": run.start_ms.map(iso),
                    "completedAt": Value::Null
                })
            })
            .collect()
    }

    fn config_snapshot(&self) -> Value {
        let mut provider_instances = serde_json::Map::new();
        let mut providers: Vec<Value> = Vec::new();
        for provider in &self.provider_catalog {
            let Some(id) = provider.get("id").and_then(Value::as_str) else { continue };
            let name = provider.get("name").and_then(Value::as_str).unwrap_or(id);
            provider_instances.insert(
                id.to_string(),
                json!({ "driver": "omo", "displayName": name, "enabled": true }),
            );
            let models: Vec<Value> = provider
                .get("models")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|model| {
                            let slug = model.get("id").and_then(Value::as_str)?;
                            let name = model.get("name").and_then(Value::as_str).unwrap_or(slug);
                            Some(json!({
                                "slug": slug,
                                "name": name,
                                "isDefault": id == self.default_provider && slug == self.default_model,
                            }))
                        })
                        .collect()
                })
                .unwrap_or_default();
            providers.push(json!({
                "instanceId": id,
                "driver": "omo",
                "displayName": name,
                "badgeLabel": if self.engine == "fixture" { Some("fixture") } else { None },
                "enabled": true,
                "installed": true,
                "status": "ready",
                "auth": { "status": "authenticated" },
                "checkedAt": iso(now_ms()),
                "models": models,
                "slashCommands": [],
                "skills": [],
            }));
        }
        if providers.is_empty() && self.engine == "fixture" {
            provider_instances.insert(
                OMO.to_string(),
                json!({ "driver": "omo", "displayName": "OmO", "enabled": true }),
            );
            providers.push(json!({
                "instanceId": OMO,
                "driver": "omo",
                "displayName": "OmO",
                "badgeLabel": "fixture",
                "enabled": true,
                "installed": true,
                "status": "ready",
                "auth": { "status": "authenticated" },
                "checkedAt": iso(now_ms()),
                "models": [{ "slug": self.default_model, "name": self.default_model, "isDefault": true }],
                "slashCommands": [],
                "skills": [],
            }));
        }
        json!({
            "type": "snapshot",
            "config": {
                "environment": {
                    "id": ENV_ID,
                    "label": "Helmr Host",
                    "serverVersion": "helmr-0.1.0",
                    "platform": { "os": "windows", "arch": "x86_64", "machine": "helmr-host" },
                    "capabilities": {
                        "issues": true,
                        "pullRequestChecks": true
                    }
                },
                "cwd": self.project_root,
                "helmrMachines": self.helmr_machines,
                "helmrCatalogError": self.catalog_error,
                "newProjectsRoot": Value::Null,
                "scratchWorkspaceRoot": Value::Null,
                "availableEditors": [],
                "featureFlags": {},
                "issues": [],
                "settings": {
                    "providerInstances": provider_instances,
                    "defaultModelSelection": {
                        "instanceId": self.default_provider,
                        "model": self.default_model
                    },
                    "defaultRuntimeMode": self.default_runtime_mode,
                    "defaultThreadEnvMode": self.default_thread_env_mode,
                    "botsEnabled": true,
                    "machineHosts": [],
                    "projectSettingsOverrides": self.project_settings_overrides,
                    "fallbackModelSelection": Value::Null
                },
                "providers": providers,
                "keybindings": default_keybindings()
            }
        })
    }
}

/// The real T3 default keybinding table, generated from `crates/prefs/src/keys/defaults.rs`
/// (which mirrors T3's `DEFAULT_KEYBINDINGS`) into the server's wire rule shape.
fn default_keybindings() -> Value {
    static RULES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    RULES
        .get_or_init(|| {
            serde_json::from_str(include_str!("default_keybindings.json"))
                .unwrap_or_else(|_| json!([]))
        })
        .clone()
}

// ---------------------------------------------------------------------------------------------
// Time helpers

fn utf16_len(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.encode_utf16().count() }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// Reads a wire timestamp: either unix milliseconds or an ISO `YYYY-MM-DDTHH:MM:SS(.fff)?Z` text.
fn wire_ms(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => parse_iso_ms(text),
        _ => None,
    }
}

/// Parses an ISO UTC timestamp to unix milliseconds.
fn parse_iso_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> { text.get(range)?.parse().ok() };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut rest = &text[19..];
    let mut millis = 0i64;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits: String = fraction.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            millis = format!("{digits:0<3}").get(..3)?.parse().ok()?;
            rest = &fraction[digits.len()..];
        }
    }
    rest = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z'))?;
    if !rest.is_empty() {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let total = days.checked_mul(86_400_000)?
        + hour.checked_mul(3_600_000)?
        + minute.checked_mul(60_000)?
        + second.checked_mul(1_000)?
        + millis;
    u64::try_from(total).ok()
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

fn iso(ms: u64) -> String {
    let ms = ms as i64;
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:03}Z", rem % 1000)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day = days.rem_euclid(146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    (year, month, of_year - (153 * shifted + 2) / 5 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_keybindings_publish_the_full_real_t3_table() {
        let rules = default_keybindings();
        let rules = rules.as_array().expect("rules");
        assert_eq!(rules.len(), 103);
        let has = |command: &str, key: &str| {
            rules.iter().any(|rule| rule["command"] == command && rule["shortcut"]["key"] == key)
        };
        assert!(rules.iter().any(|rule| rule["command"] == "commandPalette.toggle"
            && rule["shortcut"]["key"] == "k"
            && rule.get("whenAst").is_some()));
        assert!(has("commandPalette.toggle", "k"));
        assert!(has("projectSearch.toggle", "f"));
        assert!(has("chat.new", "n"));
        assert!(has("chat.find", "f"));
        assert!(has("sidebar.toggle", "b"));
        assert!(has("rightPanel.toggle", "b"));
        assert!(has("composer.attach", "u"));
        assert!(rules.iter().any(
            |rule| rule["command"] == "workspace.focusNext" && rule["shortcut"]["key"] == "f6"
        ));
    }

    #[test]
    fn project_defaults_apply_only_to_the_selected_project() {
        let hello = json!({
            "project": {"id":"p1","name":"One","root":"."},
            "projects": [{"id":"p1","title":"One","workspaceRoot":"."},{"id":"p2","title":"Two","workspaceRoot":"."}],
            "provider": "global-provider",
            "model": "global-model",
            "runtimeMode": "full-access",
            "projectSettingsOverrides": {
                "p1": {
                    "defaultModelSelection": {"instanceId":"p-one","model":"model-one"},
                    "defaultRuntimeMode": "auto"
                },
                "p2": {
                    "defaultModelSelection": {"instanceId":"p-two","model":"model-two"},
                    "defaultRuntimeMode": "approval-required"
                }
            },
            "threads": []
        });
        let state = ShimState::new(&hello, "token");
        assert_eq!(
            state.project_defaults(Some("p1")),
            ("p-one".into(), "model-one".into(), "auto".into())
        );
        assert_eq!(
            state.project_defaults(Some("p2")),
            ("p-two".into(), "model-two".into(), "approval-required".into())
        );
        assert_eq!(
            state.project_defaults(None),
            ("p-one".into(), "model-one".into(), "auto".into())
        );
        assert_eq!(
            state.project_defaults(Some("unknown")),
            ("global-provider".into(), "global-model".into(), "full-access".into())
        );
    }

    #[test]
    fn queue_held_and_attachments_reach_runs_messages_and_runs_json() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-q","title":"Queue","status":"idle","updatedAt":1}),
            1,
        );
        let attachment = json!({"type":"image","id":"att-1","name":"shot.png","mimeType":"image/png","sizeBytes":12});
        let (run_id, message_id, _) =
            thread.on_queued_message("look", Some("m-q".into()), vec![attachment.clone()]);
        let (_, messages, _) = thread.on_queue_changed(&[json!({
            "messageId":"m-q","text":"look again","attachments":[attachment],
            "queueHeld":true
        })]);
        assert!(messages.contains(&"m-q".to_string()));
        let mut state = state_with_thread(thread);
        let thread = state.threads.get("t-q").unwrap();
        let run = thread.runs.iter().find(|run| run.id == run_id).unwrap();
        assert!(run.queue_held);
        assert_eq!(state.run_json(thread, run)["queueHeld"], true);
        let message = thread.messages.iter().find(|message| message.id == message_id).unwrap();
        assert_eq!(state.message_json(thread, message)["attachments"][0]["id"], "att-1");
        assert_eq!(message.text, "look again");
        let (_, messages, _) = state.threads.get_mut("t-q").unwrap().on_queue_changed(&[json!({
            "messageId":"m-q","text":"look again","attachments":[attachment],"queueHeld":false
        })]);
        assert!(
            !messages.contains(&"m-q".to_string()),
            "a held-flag-only change needs no message delta"
        );
        let thread = state.threads.get("t-q").unwrap();
        let run = thread.runs.iter().find(|run| run.id == run_id).unwrap();
        assert!(!run.queue_held);
        assert_eq!(state.run_json(thread, run)["queueHeld"], Value::Null);
    }

    #[test]
    fn pr_activity_maps_real_review_threads_and_read_only_reactions() {
        let reply = json!({
            "projectId": "p1",
            "repository": "acme/shop",
            "data": {
                "author": {"login": "ada"},
                "comments": [{"id": "c1", "author": {"login": "bob"}, "body": "Looks good", "createdAt": "2026-01-02T00:00:00Z", "url": "https://github.com/acme/shop/pull/7#issuecomment-1", "reactions": {"total_count": 2, "+1": 1, "heart": 1}}],
                "reviews": [],
                "latestReviews": [],
                "commits": [],
                "reviewComments": [
                    {"id": 100, "user": {"login": "ada"}, "body": "Inline root", "path": "src/lib.rs", "line": 12, "original_line": 12, "side": "RIGHT", "created_at": "2026-01-02T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z", "html_url": "https://github.com/acme/shop/pull/7#discussion_r100", "in_reply_to_id": null},
                    {"id": 101, "user": {"login": "bob"}, "body": "Reply", "path": "src/lib.rs", "line": 12, "original_line": 12, "side": "RIGHT", "created_at": "2026-01-02T01:00:00Z", "updated_at": "2026-01-02T01:00:00Z", "html_url": "https://github.com/acme/shop/pull/7#discussion_r101", "in_reply_to_id": 100, "reactions": {"total_count": 1, "rocket": 1}}
                ]
            }
        });
        let activity = build_pr_activity(&reply);
        assert_eq!(activity["comments"][0]["reactions"][0]["content"], "thumbs-up");
        assert_eq!(activity["comments"][0]["reactions"][1]["content"], "heart");
        let thread = &activity["reviewThreads"][0];
        assert_eq!(thread["id"], "review-100");
        assert_eq!(thread["path"], "src/lib.rs");
        assert_eq!(thread["line"], 12);
        assert_eq!(thread["side"], "right");
        assert_eq!(thread["isResolved"], false);
        assert_eq!(thread["canResolve"], false);
        assert_eq!(thread["comments"].as_array().unwrap().len(), 2);
        assert_eq!(thread["comments"][0]["kind"], "review-comment");
        assert_eq!(thread["comments"][0]["canEdit"], false);
        assert_eq!(thread["comments"][1]["reactions"][0]["content"], "rocket");
    }

    #[test]
    fn pagination_cursors_and_diff_failure_mapping_are_honest() {
        let issues = build_issue_list(&json!({
            "results": [{"projectId":"p1","projectTitle":"Shop","repository":"acme/shop","items":[],"nextCursor":"2"}],
            "errors": []
        }));
        assert_eq!(issues["nextCursors"]["github.com acme/shop"], "2");
        let prs = build_pr_list(&json!({
            "results": [{"projectId":"p1","projectTitle":"Shop","repository":"acme/shop","items":[],"truncated":true}],
            "errors": []
        }));
        assert_eq!(prs["truncated"], true);
        assert_eq!(prs["nextCursors"], json!({}));
    }

    #[test]
    fn options_map_t3_decisions_to_omo_labels() {
        let labels = vec![
            "Allow once".to_string(),
            "Allow always".to_string(),
            "Deny".to_string(),
            "Deny with feedback".to_string(),
        ];
        assert_eq!(choose_option(&labels, "accept").as_deref(), Some("Allow once"));
        assert_eq!(choose_option(&labels, "acceptAlways").as_deref(), Some("Allow always"));
        assert_eq!(choose_option(&labels, "decline").as_deref(), Some("Deny"));
        assert_eq!(choose_option(&labels, "cancel").as_deref(), Some("Deny"));
    }

    #[test]
    fn text_delta_reports_first_snapshot_then_offsets() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"New thread","status":"idle","updatedAt":1}),
            1,
        );
        thread.on_user_message("hi", "turn_start", None, None);
        let (first_item, created, offset) = thread.on_text_delta("PO");
        assert!(created);
        assert_eq!(offset, 0);
        let (second_item, created_again, offset) = thread.on_text_delta("NG");
        assert_eq!(first_item, second_item);
        assert!(!created_again);
        assert_eq!(offset, 2);
        let item = thread.items.iter().find(|item| item.id == first_item).unwrap();
        assert_eq!(item.body["text"], "PONG");
        assert_eq!(item.body["streaming"], true);
    }

    fn state_with_thread(thread: ThreadState) -> ShimState {
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model",
            "engine": "omo",
            "threads": []
        });
        let mut state = ShimState::new(&hello, "token");
        state.threads.insert(thread.id.clone(), thread);
        state
    }

    #[test]
    fn get_turn_item_reads_hydrated_host_messages() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"idle","updatedAt":1}),
            1,
        );
        thread.hydrate_from(&[
            json!({"role":"user","text":"hi","inputIntent":"turn_start"}),
            json!({"role":"assistant","text":"hello","inputIntent":null}),
        ]);
        let item_id = thread.items[1].id.clone();
        let state = state_with_thread(thread);
        let item = state.turn_item("t-1", &item_id).expect("turn item");
        assert_eq!(item["type"], "assistant_message");
        assert_eq!(item["text"], "hello");
        assert!(state.turn_item("t-1", "missing").is_none());
    }

    #[test]
    fn history_page_serves_items_before_the_cursor() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"idle","updatedAt":1}),
            1,
        );
        let mut messages = Vec::new();
        for turn in 0..8 {
            messages
                .push(json!({"role":"user","text":format!("u{turn}"),"inputIntent":"turn_start"}));
            messages.push(json!({"role":"assistant","text":format!("a{turn}"),"inputIntent":null}));
        }
        thread.hydrate_from(&messages);
        let state = state_with_thread(thread);
        let thread = state.threads.get("t-1").unwrap();
        let snapshot = state.detail_event(thread, 1);
        assert_eq!(snapshot["hasMoreHistory"], true);
        let cursor = snapshot["historyCursor"].as_str().unwrap().to_string();
        let page = state.history_page("t-1", Some(&cursor), HISTORY_WINDOW);
        assert_eq!(page["hasMoreHistory"], false);
        assert_eq!(page["items"].as_array().unwrap().len(), 8);
        assert!(page["nextCursor"].is_null());
        assert_eq!(page["items"][0]["item"]["text"], "u0");
        assert_eq!(page["messages"].as_array().unwrap().len(), 8);
    }

    #[test]
    fn tool_and_run_events_queue_deltas_instead_of_thread_snapshots() {
        let thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"idle","updatedAt":1}),
            1,
        );
        let mut state = state_with_thread(thread);
        state.on_host_push(&json!({
            "type":"event","threadId":"t-1","event":{"type":"run_started"}
        }));
        assert!(state.dirty_threads.is_empty());
        assert_eq!(state.detail_changes.len(), 1);
        assert_eq!(state.detail_changes[0].kind, "run.updated");
        assert_eq!(state.shell_updates.len(), 1);
        state.detail_changes.clear();
        state.shell_updates.clear();
        state.on_host_push(&json!({
            "type":"event","threadId":"t-1",
            "event":{"type":"tool_start","name":"bash","toolCallId":"call-1"}
        }));
        assert!(state.dirty_threads.is_empty());
        assert_eq!(state.detail_changes.len(), 1);
        assert_eq!(state.detail_changes[0].kind, "turn-item.updated");
        state.detail_changes.clear();
        state.on_host_push(&json!({
            "type":"event","threadId":"t-1","event":{"type":"tool_end","name":"bash","isError":false}
        }));
        assert!(state.dirty_threads.is_empty());
        assert_eq!(state.detail_changes.len(), 1);
        assert_eq!(state.detail_changes[0].kind, "turn-item.updated");
        state.detail_changes.clear();
        state.on_host_push(&json!({
            "type":"event","threadId":"t-1","event":{"type":"text_delta","delta":"PO"}
        }));
        assert!(state.dirty_threads.contains("t-1"));
        state.dirty_threads.clear();
        state.on_host_push(&json!({
            "type":"event","threadId":"t-1","event":{"type":"text_delta","delta":"NG"}
        }));
        assert!(state.dirty_threads.is_empty());
        assert_eq!(state.deltas.len(), 1);
        assert_eq!(state.deltas[0].chunk, "NG");
    }

    #[test]
    fn iso_round_trips_a_known_timestamp() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(86_400_000), "1970-01-02T00:00:00.000Z");
    }
    #[test]
    fn non_permission_select_maps_to_question_card() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (item_id, request_id) = thread.on_dialog(&json!({
            "dialogId": "d1",
            "method": "select",
            "title": "Which color do you prefer?",
            "options": ["Red", "Blue", "Other (type an answer)"],
            "permissionRequest": null
        }));
        assert_eq!(request_id.as_deref(), Some("d1"));
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.kind, "user_input_request");
        assert_eq!(item.body["requestId"], "d1");
        assert_eq!(item.body["questions"][0]["id"], "answer");
        assert_eq!(item.body["questions"][0]["options"][1]["label"], "Blue");
        assert_eq!(thread.requests[0].kind, "user_input");
        assert_eq!(thread.dialogs["d1"].method, "select_question");
    }

    #[test]
    fn permission_select_still_maps_to_approval_card() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (item_id, _) = thread.on_dialog(&json!({
            "dialogId": "p1",
            "method": "select",
            "title": "Permission required",
            "options": ["Allow once", "Allow always", "Deny", "Deny with feedback"],
            "permissionRequest": { "target": { "kind": "command", "values": ["echo hi"] } }
        }));
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.kind, "approval_request");
        assert_eq!(item.body["requestKind"], "command");
        assert_eq!(item.body["prompt"], "echo hi");
        assert_eq!(thread.requests[0].kind, "command");
        assert_eq!(thread.dialogs["p1"].method, "select");
    }

    #[test]
    fn question_and_input_dialogs_map_to_t3_questions() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (item_id, _) = thread.on_dialog(&json!({
            "dialogId": "q1",
            "method": "question",
            "questions": [{
                "id": "color",
                "header": "Color",
                "question": "Which color?",
                "options": [{ "label": "Red", "description": "Warm" }],
                "multiSelect": true
            }]
        }));
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.kind, "user_input_request");
        assert_eq!(item.body["questions"][0]["id"], "color");
        assert_eq!(item.body["questions"][0]["header"], "Color");
        assert_eq!(item.body["questions"][0]["options"][0]["description"], "Warm");
        assert_eq!(item.body["questions"][0]["multiSelect"], true);
        assert_eq!(thread.dialogs["q1"].method, "question");

        let (item_id, _) = thread.on_dialog(&json!({
            "dialogId": "i1",
            "method": "input",
            "title": "Which color do you prefer?",
            "message": "Type the color"
        }));
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.kind, "user_input_request");
        assert_eq!(item.body["questions"][0]["id"], "answer");
        assert_eq!(item.body["questions"][0]["header"], "Input");
        assert_eq!(item.body["questions"][0]["question"], "Type the color");
        assert_eq!(thread.dialogs["i1"].method, "input");
    }

    #[test]
    fn queue_changed_reorders_updates_and_cancels_queued_runs() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (r1, _, _) = thread.on_queued_message("ONE", Some("m1".into()), Vec::new());
        let (r2, _, _) = thread.on_queued_message("TWO", Some("m2".into()), Vec::new());
        let (runs, messages, items) = thread.on_queue_changed(&[
            json!({"messageId":"m2","text":"TWO edited"}),
            json!({"messageId":"m1","text":"ONE"}),
        ]);
        assert!(runs.contains(&r1) && runs.contains(&r2));
        assert!(messages.contains(&"m2".to_string()));
        assert!(items.iter().any(|id| {
            thread.items.iter().any(|item| item.id == *id && item.body["text"] == "TWO edited")
        }));
        let run1 = thread.runs.iter().find(|run| run.id == r1).unwrap();
        let run2 = thread.runs.iter().find(|run| run.id == r2).unwrap();
        assert_eq!(run2.queue_position, Some(1));
        assert_eq!(run1.queue_position, Some(2));
        let (_, _, _) = thread.on_queue_changed(&[json!({"messageId":"m1","text":"ONE"})]);
        let run2 = thread.runs.iter().find(|run| run.id == r2).unwrap();
        assert_eq!(run2.status, "cancelled");
        assert!(!thread.queued_runs.contains_key("m2"));
    }

    #[test]
    fn running_provider_session_advertises_active_steering() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1,"provider":"opencode-go","model":"m"}),
            1,
        );
        let run_id = thread.ensure_active_run(2, None);
        let state = state_with_thread(thread);
        let active = state.threads.get("t-1").unwrap();
        let session = state.provider_session_json(active);
        assert_eq!(session["capabilities"]["turns"]["supportsActiveSteering"], true);
        let turns = state.provider_turn_jsons(active);
        assert_eq!(turns[0]["status"], "running");
        assert_eq!(turns[0]["runAttemptId"], format!("attempt-{run_id}"));
        let run = active.runs.iter().find(|run| run.id == run_id).unwrap();
        let run_json = state.run_json(active, run);
        assert_eq!(run_json["activeAttemptId"], format!("attempt-{run_id}"));
    }
    #[test]
    fn editor_and_confirm_dialog_mappings() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (item_id, request_id) = thread.on_dialog(&json!({
            "dialogId": "ed",
            "method": "editor",
            "title": "Commit message",
            "message": "Write the message",
            "prefill": "draft text"
        }));
        assert_eq!(request_id.as_deref(), Some("ed"));
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.kind, "user_input_request");
        assert_eq!(item.body["questions"][0]["header"], "Editor");
        assert_eq!(item.body["questions"][0]["question"], "Write the message");
        assert_eq!(item.body["questions"][0]["initialAnswer"], "draft text");
        assert_eq!(thread.dialogs["ed"].method, "editor");

        let (item_id, request_id) = thread.on_dialog(&json!({
            "dialogId": "cf",
            "method": "confirm",
            "title": "Proceed with the action?",
            "message": "This needs confirmation"
        }));
        assert_eq!(request_id.as_deref(), Some("cf"));
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.kind, "approval_request");
        assert_eq!(thread.dialogs["cf"].method, "confirm");
        assert_eq!(thread.requests.last().unwrap().kind, "permission");
    }

    #[test]
    fn omo_question_answers_translate_t3_answers() {
        let dialog = DialogInfo {
            method: "question".into(),
            options: Vec::new(),
            questions: vec![json!({
                "id": "color",
                "options": [
                    {"label": "Red", "description": ""},
                    {"label": "Blue", "description": ""}
                ]
            })],
        };
        let picked = omo_question_answers(&dialog, &json!({"color": "Blue"})).unwrap();
        assert_eq!(picked["color"], json!({"selected": ["Blue"]}));
        let typed = omo_question_answers(&dialog, &json!({"color": "Green"})).unwrap();
        assert_eq!(typed["color"], json!({"selected": [], "text": "Green"}));
        let multi = omo_question_answers(&dialog, &json!({"color": ["Red", "Blue"]})).unwrap();
        assert_eq!(multi["color"], json!({"selected": ["Red", "Blue"]}));
        assert!(omo_question_answers(&dialog, &json!("not-a-map")).is_err());
    }

    #[test]
    fn github_pr_mapping_reads_list_detail_activity_and_honest_read_only_caps() {
        let list_reply = json!({
            "results": [{
                "projectId": "p1",
                "projectTitle": "Repo",
                "workspaceRoot": "C:/repo",
                "repository": "acme/shop",
                "items": [{
                    "number": 7,
                    "title": "Fix checkout",
                    "url": "https://github.com/acme/shop/pull/7",
                    "state": "OPEN",
                    "isDraft": false,
                    "additions": 3,
                    "deletions": 1,
                    "author": {"login": "ada", "name": "Ada"},
                    "headRefName": "fix",
                    "baseRefName": "main",
                    "createdAt": "2026-01-01T00:00:00Z",
                    "updatedAt": "2026-01-02T00:00:00Z",
                    "labels": [{"name": "bug", "color": "d73a4a"}],
                    "reviewDecision": "APPROVED",
                    "mergeable": "MERGEABLE",
                    "statusCheckRollup": [{"name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS"}]
                }]
            }],
            "errors": []
        });
        let list = build_pr_list(&list_reply);
        assert_eq!(list["entries"][0]["provider"], "github");
        assert_eq!(list["entries"][0]["projectId"], "p1");
        assert_eq!(list["entries"][0]["state"], "open");
        assert_eq!(list["entries"][0]["reviewDecision"], "approved");
        assert_eq!(list["entries"][0]["checksState"], "passing");
        assert_eq!(list["providers"][0]["projectIds"][0], "p1");

        let view_reply = json!({
            "projectId": "p1",
            "projectTitle": "Repo",
            "workspaceRoot": "C:/repo",
            "repository": "acme/shop",
            "data": {
                "number": 7,
                "title": "Fix checkout",
                "body": "Body",
                "url": "https://github.com/acme/shop/pull/7",
                "author": {"login": "ada"},
                "state": "OPEN",
                "isDraft": false,
                "mergeable": "MERGEABLE",
                "additions": 3,
                "deletions": 1,
                "changedFiles": 1,
                "headRefName": "fix",
                "headRefOid": "abc",
                "headRepository": {"nameWithOwner": "acme/shop"},
                "baseRefName": "main",
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-02T00:00:00Z",
                "statusCheckRollup": [{"name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS"}],
                "comments": [{"id": "c1", "author": {"login": "bob"}, "body": "Looks good", "createdAt": "2026-01-02T00:00:00Z"}],
                "reviews": [{"author": {"login": "carol"}, "state": "APPROVED", "body": "LGTM", "submittedAt": "2026-01-03T00:00:00Z"}],
                "commits": [{"oid": "abc", "messageHeadline": "Fix it", "committedDate": "2026-01-01T00:00:00Z"}]
            }
        });
        let detail = build_pr_detail(&view_reply);
        assert_eq!(detail["capabilities"]["diff"], true);
        assert_eq!(detail["capabilities"]["comment"], false);
        assert_eq!(detail["capabilities"]["actions"], json!([]));
        assert_eq!(detail["viewerPermissions"]["comment"], false);
        assert_eq!(detail["checks"][0]["status"], "success");
        assert_eq!(detail["changedFiles"], 1);
        let activity = build_pr_activity(&view_reply);
        assert_eq!(activity["comments"].as_array().unwrap().len(), 2);
        assert_eq!(activity["commits"][0]["messageHeadline"], "Fix it");
        assert_eq!(build_pr_checks(&view_reply)["checks"][0]["name"], "ci");
        let page = build_pr_diff_page(&json!({"patch": "diff --git a/a b/a", "truncated": false}));
        assert_eq!(page["patch"], "diff --git a/a b/a");
    }

    #[test]
    fn dori_bot_record_carries_human_status_without_transport_ids_or_pids() {
        let hello = json!({
            "project": {"name": "workspace", "root": "."},
            "model": "m",
            "engine": "omo",
            "threads": []
        });
        let state = ShimState::new(&hello, "t");
        let reply = json!({
            "type": "dori_status",
            "threadId": "bot-dori",
            "updatedAt": 1_798_365_743_962u64,
            "lastReply": "Dori stand-in: got it",
            "dori": {
                "available": true,
                "runtime": "herdr",
                "lead": "herdr:w9:p9",
                "duty": "herdr:w9:p8",
                "supervisor": {"pid": 31864, "up": true, "units": ["duty", "loop"], "heartbeat": "x"},
                "lanes": {"open": 1, "total": 167},
                "backlog": {"open": 2, "decide": 2, "items": [
                    {"id": "helmr-design-review", "title": "Design", "decision": "hold"},
                    {"id": "helmr-glab", "title": "GitLab", "decision": ""}
                ]},
                "approvals": {"pending": 0, "items": []},
                "inboundFiles": 3469
            },
            "inbound": {"unread": 1, "inbound": [
                {"id": "inb-1", "source": "helmr", "status": "seen", "doriPushStatus": "queued", "receivedAt": 10u64}
            ]}
        });
        let bot = build_dori_bot(&reply, &state);
        let text = bot.to_string();
        for hidden in ["herdr:w9:p9", "herdr:w9:p8", "31864", "units", "inb-1", "lanes open"] {
            assert!(!text.contains(hidden), "bot record leaked {hidden}: {text}");
        }
        assert_eq!(bot["lastReply"]["text"], "Dori stand-in: got it");
        let status = &bot["doriStatus"];
        assert_eq!(status["available"], true);
        assert_eq!(status["lead"], "active");
        assert_eq!(status["duty"], "active");
        assert_eq!(status["supervisor"], "up");
        assert_eq!(status["lanesOpen"], 1);
        assert_eq!(status["lanesTotal"], 167);
        assert_eq!(status["backlogOpen"], 2);
        assert_eq!(status["backlogDecide"], 2);
        assert_eq!(status["approvalsPending"], 0);
        assert_eq!(status["inboundFiles"], 3469);
        assert_eq!(status["bridge"], "waiting");
        assert_eq!(status["backlogItems"].as_array().map(Vec::len), Some(2));

        let mut failed = reply.clone();
        failed["dori"]["supervisor"]["up"] = json!(false);
        failed["dori"]["lead"] = Value::Null;
        failed["inbound"]["inbound"][0]["doriPushStatus"] = json!("failed");
        failed["inbound"]["inbound"][0]["doriPushError"] = json!("dori send failed");
        let bot = build_dori_bot(&failed, &state);
        assert_eq!(bot["doriStatus"]["lead"], "not_set");
        assert_eq!(bot["doriStatus"]["duty"], "configured");
        assert_eq!(bot["doriStatus"]["supervisor"], "stale");
        assert_eq!(bot["doriStatus"]["bridge"], "failed");
        assert_eq!(bot["doriStatus"]["bridgeError"], "dori send failed");

        let mut answered = reply.clone();
        answered["inbound"]["inbound"][0]["status"] = json!("answered");
        let bot = build_dori_bot(&answered, &state);
        assert_eq!(bot["doriStatus"]["bridge"], "idle");
    }

    #[test]
    fn details_bridge_ignores_thread_reply_pushes() {
        let hello = json!({
            "project": {"name": "workspace", "root": "."},
            "model": "m",
            "engine": "omo",
            "threads": []
        });
        let state = ShimState::new(&hello, "t");
        let mut reply = json!({
            "type": "dori_status",
            "threadId": "bot-dori",
            "updatedAt": 500u64,
            "lastReply": "root answer",
            "lastReplyAt": 400u64,
            "unreadReplies": 0u64,
            "dori": {"available": true},
            "inbound": {"unread": 0, "inbound": [
                {"id":"inb-root","source":"helmr","status":"answered","doriPushStatus":"failed","receivedAt":100u64},
                {"id":"inb-thread","source":"helmr","parentId":"msg-root","status":"seen","doriPushStatus":"failed","doriPushError":"thread offline","receivedAt":200u64}
            ]}
        });
        let bot = build_dori_bot(&reply, &state);
        assert_eq!(
            bot["doriStatus"]["bridge"], "idle",
            "a thread reply push must not change the main DM bridge state"
        );
        assert!(bot["doriStatus"]["bridgeError"].is_null());

        reply["inbound"]["inbound"][0] = json!({
            "id":"inb-root","source":"helmr","status":"seen","doriPushStatus":"failed",
            "doriPushError":"root offline","receivedAt":100u64
        });
        reply["inbound"]["inbound"][1] = json!({
            "id":"inb-thread","source":"helmr","parentId":"msg-root","status":"seen",
            "doriPushStatus":"queued","receivedAt":200u64
        });
        let bot = build_dori_bot(&reply, &state);
        assert_eq!(bot["doriStatus"]["bridge"], "failed");
        assert_eq!(bot["doriStatus"]["bridgeError"], "root offline");
    }

    #[test]
    fn dori_status_sessions_come_from_real_lanes() {
        let reply = json!({
            "type": "dori_status",
            "threadId": "bot-dori",
            "updatedAt": 500u64,
            "dori": {
                "available": true,
                "lanes": {
                    "open": 1,
                    "total": 3,
                    "items": [{"key":"live","title":"Live lane","status":"working"}],
                    "recent": [
                        {"key":"live","title":"Live lane","status":"working","createdAt":1000u64,"lastActivityAt":4000u64,"open":true},
                        {"key":"done-one","title":"Done lane","status":"done","createdAt":500u64,"lastActivityAt":3000u64,"open":false}
                    ]
                }
            },
            "inbound": {"unread": 0, "inbound": []}
        });
        let status = build_dori_status(&reply);
        let sessions = status["sessions"].as_array().expect("sessions are carried for details");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0]["id"], "live");
        assert_eq!(sessions[0]["title"], "Live lane");
        assert_eq!(sessions[0]["status"], "working");
        assert_eq!(sessions[0]["startedAt"], iso(1000));
        assert_eq!(sessions[0]["lastActivityAt"], iso(4000));
        assert_eq!(sessions[1]["id"], "done-one");
        assert_eq!(sessions[1]["startedAt"], iso(500));
        assert_eq!(status["lanesOpen"], 1);
        assert_eq!(status["lanesTotal"], 3);
    }

    #[test]
    fn dori_activity_maps_real_loop_runs_without_fake_fields() {
        let reply = json!({
            "type": "dori_activity",
            "runs": [
                {"at": 2000u64, "started": ["lane-a"], "held": [], "asked": [], "synced": [],
                 "findings": [], "reclaimed": [],
                 "status": {"lanes": 1, "items": {"open": 3, "decide": 2, "running": 1}}},
                {"at": 1000u64, "started": [], "held": ["h1"], "asked": ["choose"], "synced": [],
                 "findings": ["pane gone"], "reclaimed": [],
                 "status": {"lanes": 0, "items": {"open": 2, "decide": 2, "running": 0}}}
            ]
        });
        let entries = build_dori_activity(&reply);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["id"], "dori-loop-2000");
        assert_eq!(entries[0]["at"], iso(2000));
        assert_eq!(entries[0]["started"][0], "lane-a");
        assert_eq!(entries[0]["lanesOpen"], 1);
        assert_eq!(entries[0]["backlogOpen"], 3);
        assert_eq!(entries[0]["backlogDecide"], 2);
        assert_eq!(entries[0]["running"], 1);
        assert_eq!(entries[1]["id"], "dori-loop-1000");
        assert_eq!(entries[1]["held"][0], "h1");
        assert_eq!(entries[1]["asked"][0], "choose");
        assert_eq!(entries[1]["findings"][0], "pane gone");
        assert!(build_dori_activity(&json!({"runs": []})).is_empty());
    }

    #[test]
    fn dori_status_poll_pushes_only_real_changes() {
        let hello = json!({
            "project": {"name": "workspace", "root": "."},
            "model": "m",
            "engine": "omo",
            "threads": []
        });
        let state = Mutex::new(ShimState::new(&hello, "t"));
        let mut reply = json!({
            "type": "dori_status",
            "threadId": "bot-dori",
            "updatedAt": 500u64,
            "dori": {
                "available": true,
                "lanes": {"open": 1, "total": 1, "items": [], "recent": [
                    {"key":"lane-a","title":"Lane A","status":"working","createdAt":1000u64,"lastActivityAt":2000u64,"open":true}
                ]}
            },
            "inbound": {"unread": 0, "inbound": []}
        });
        let first = apply_dori_status(&state, reply.clone()).expect("first status pushes the bot");
        assert_eq!(first["doriStatus"]["sessions"][0]["id"], "lane-a");
        assert_eq!(first["doriStatus"]["sessions"][0]["status"], "working");
        assert!(apply_dori_status(&state, reply.clone()).is_none(), "same status does not redraw");
        reply["dori"]["lanes"]["recent"][0]["status"] = json!("done");
        let changed = apply_dori_status(&state, reply).expect("a real lane change pushes");
        assert_eq!(changed["doriStatus"]["sessions"][0]["status"], "done");
    }

    #[test]
    fn dori_details_lists_read_activity_and_skills_from_host() {
        let (host, client) = fake_host(|request| match request["type"].as_str() {
            Some("dori_activity") => json!({
                "type": "dori_activity",
                "runs": [{"at": 3000u64, "started": ["lane-a"], "status": {"lanes": 1, "items": {"open": 2, "decide": 1, "running": 0}}}]
            }),
            Some("dori_skills") => json!({
                "type": "dori_skills",
                "skills": [{"name":"dori-mode","description":"Always on","path":"/skills/dori-mode/SKILL.md","uses":0}]
            }),
            _ => json!({"ok": true}),
        });
        let hello = json!({
            "project": {"name": "workspace", "root": "."},
            "model": "m",
            "engine": "omo",
            "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "t")));
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(BufReader::new(client.try_clone().unwrap()), reader_host, reader_state);
        });
        let activity = handle_request(
            "req-activity".into(),
            "bots.activityList".into(),
            json!({"botId": "dori", "limit": 50}),
            1,
            &state,
            &host,
        );
        assert_eq!(activity[0]["exit"]["_tag"], "Success", "{activity:?}");
        let entries = &activity[0]["exit"]["value"]["entries"];
        assert_eq!(entries[0]["id"], "dori-loop-3000");
        assert_eq!(entries[0]["started"][0], "lane-a");
        let skills = handle_request(
            "req-skills".into(),
            "bots.skillsList".into(),
            json!({"botId": "dori"}),
            1,
            &state,
            &host,
        );
        assert_eq!(skills[0]["exit"]["_tag"], "Success", "{skills:?}");
        let skills = &skills[0]["exit"]["value"]["skills"];
        assert_eq!(skills[0]["name"], "dori-mode");
        assert_eq!(skills[0]["description"], "Always on");
    }

    #[test]
    fn machine_cards_include_local_telemetry_and_honest_remote_blanks() {
        let reply = json!({
            "local": {
                "id": "local",
                "name": "test-pc",
                "host": "test-pc",
                "osName": "Windows",
                "version": "0.1.0",
                "snapshot": {
                    "sampledAt": 1,
                    "uptimeSeconds": 2,
                    "cpu": {"count": 8, "utilization": 0.25},
                    "memory": {"totalBytes": 100, "availableBytes": 40},
                    "disks": [{"mount": "C:\\", "freeBytes": 50, "totalBytes": 100, "isT3Storage": true}]
                }
            },
            "machines": [{
                "id": "m1", "name": "box", "host": "box", "state": "unreachable",
                "version": "0.1.23", "sinceMs": 1, "why": "offline"
            }]
        });
        let devices = json!({
            "devices": [{
                "id": "dev-peer", "name": "Peer PC", "state": "connected",
                "version": "0.1.0", "osName": "Windows", "lastSeen": 123,
                "address": "192.168.1.20:51234", "latencyMs": 7,
                "telemetry": {
                    "sampledAt": 1, "uptimeSeconds": 2,
                    "cpu": {"count": 8, "utilization": 0.2},
                    "memory": {"totalBytes": 100, "availableBytes": 60},
                    "disks": [{"mount": "C:\\", "freeBytes": 40, "totalBytes": 100, "isT3Storage": true}]
                }
            }, {
                "id": "dev-off", "name": "Away PC", "state": "offline",
                "version": "0.1.0", "osName": "Windows", "lastSeen": 111,
                "address": "192.168.1.21:51234",
                "telemetry": {"cpu": {"count": 8}}
            }]
        });
        let event = machines_cards_event_with_devices(&reply, &devices);
        assert_eq!(event["type"], "cards");
        assert_eq!(event["remoteOnly"], true);
        let cards = event["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 4);
        assert_eq!(cards[0]["id"], "local");
        assert_eq!(cards[0]["kind"], "local");
        assert_eq!(cards[0]["snapshot"]["memory"]["availableBytes"], 40);
        assert_eq!(cards[0]["t3Version"], "0.1.0");
        assert_eq!(cards[1]["id"], "lan-dev-peer");
        assert_eq!(cards[1]["kind"], "lan");
        assert_eq!(cards[1]["status"], "online");
        assert_eq!(cards[1]["connectionState"], "connected");
        assert_eq!(cards[1]["snapshot"]["memory"]["availableBytes"], 60);
        assert_eq!(cards[1]["lastSeenMs"], 123);
        assert_eq!(cards[1]["address"], "192.168.1.20:51234");
        assert_eq!(cards[1]["latencyMs"], 7);
        assert_eq!(cards[2]["kind"], "lan");
        assert_eq!(cards[2]["status"], "offline");
        assert_eq!(cards[2]["connectionState"], "offline");
        assert_eq!(cards[2]["snapshot"], Value::Null);
        assert_eq!(cards[3]["snapshot"], Value::Null);
        assert_eq!(cards[3]["agentVersion"], "0.1.23");
        assert_eq!(cards[3]["status"], "offline");
    }

    #[test]
    fn github_issue_mapping_reads_real_shape_and_marks_read_only() {
        let list_reply = json!({
            "results": [{
                "projectId": "p1",
                "projectTitle": "Repo",
                "repository": "acme/shop",
                "items": [{
                    "number": 5,
                    "title": "Broken button",
                    "html_url": "https://github.com/acme/shop/issues/5",
                    "url": "https://api.github.com/repos/acme/shop/issues/5",
                    "state": "open",
                    "user": {"login": "ada", "name": "Ada"},
                    "labels": [{"name": "bug", "color": "d73a4a"}],
                    "assignees": [],
                    "comments": 2,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-02T00:00:00Z",
                    "body": "Body"
                }]
            }],
            "errors": []
        });
        let list = build_issue_list(&list_reply);
        assert_eq!(list["entries"][0]["url"], "https://github.com/acme/shop/issues/5");
        assert_eq!(list["entries"][0]["commentCount"], 2);
        assert_eq!(list["entries"][0]["state"]["category"], "open");
        assert_eq!(list["trackers"][0]["capabilities"]["create"], false);
        assert_eq!(list["trackers"][0]["capabilities"]["comment"], false);
        assert_eq!(list["trackers"][0]["capabilities"]["search"], false);
        let detail_reply = json!({
            "projectId": "p1",
            "projectTitle": "Repo",
            "repository": "acme/shop",
            "data": {
                "number": 5,
                "title": "Broken button",
                "body": "Body text",
                "url": "https://github.com/acme/shop/issues/5",
                "state": "OPEN",
                "stateReason": null,
                "author": {"login": "ada"},
                "assignees": [],
                "labels": [],
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-02T00:00:00Z",
                "closedAt": null,
                "comments": [{"id": "c1", "author": {"login": "bob"}, "body": "Confirmed", "createdAt": "2026-01-02T00:00:00Z"}]
            }
        });
        let detail = build_issue_detail(&detail_reply);
        assert_eq!(detail["body"], "Body text");
        assert_eq!(detail["writable"], false);
        assert_eq!(detail["viewerPermissions"]["comment"], false);
        assert_eq!(detail["viewerPermissions"]["setState"], false);
        assert_eq!(detail["comments"][0]["body"], "Confirmed");
        assert_eq!(build_issues_comments(&detail_reply)["comments"][0]["author"]["login"], "bob");
    }

    #[test]
    fn hydrated_history_keeps_host_message_times_and_reply_end_times() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"bot-dori","title":"Dori","status":"idle","updatedAt": 5_000u64, "lastVisitedAt": 4_000u64}),
            9_000,
        );
        thread.hydrate_from(&[
            json!({"role":"assistant","text":"Dori status\nLead active","inputIntent":null,"at": 1_000u64}),
            json!({"role":"user","text":"hello","inputIntent":"turn_start","at": 2_000u64}),
            json!({"role":"assistant","text":"hi back","inputIntent":null,"at": 3_000u64}),
        ]);
        let user = thread.messages.iter().find(|m| m.role == "user").unwrap();
        assert_eq!(user.at, 2_000, "hydrated user message keeps the host time");
        let reply = thread.messages.iter().find(|m| m.text == "hi back").unwrap();
        assert_eq!(reply.at, 3_000, "hydrated reply keeps the host time");
        let run = thread.runs.last().expect("a run for the exchange");
        assert_eq!(run.start_ms, Some(2_000));
        assert_eq!(run.end_ms, Some(3_000), "the run ends at the reply time");
        let state = state_with_thread(thread);
        let record = state.thread_record(state.threads.get("bot-dori").unwrap());
        assert_eq!(record["lastVisitedAt"], iso(4_000));
        assert_eq!(record["latestRunCompletedAt"], iso(3_000));
    }

    #[test]
    fn hydrated_thread_replies_map_host_message_ids_to_t3_items_and_keep_thread_metadata() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"bot-dori","title":"Dori","status":"idle","updatedAt": 5_000u64}),
            9_000,
        );
        thread.hydrate_from(&[
            json!({"id":"root-1","role":"user","text":"Root","inputIntent":"turn_start","at": 1_000u64}),
            json!({"id":"reply-1","parentId":"root-1","role":"user","text":"Thread q","inputIntent":"turn_start","at": 2_000u64}),
            json!({"id":"reply-2","parentId":"root-1","role":"assistant","text":"Thread a","at": 3_000u64}),
        ]);
        let host_threads = vec![json!({
            "parentId": "root-1", "role": "user", "at": 1_000u64, "readAt": 0u64,
            "unread": 2u64, "replyCount": 2u64, "lastReplyAt": 3_000u64,
            "replies": [
                {"id":"reply-1","parentId":"root-1","role":"user","text":"Thread q","at":2_000u64},
                {"id":"reply-2","parentId":"root-1","role":"assistant","text":"Thread a","at":3_000u64}
            ]
        })];
        let wire = wire_dori_threads(&host_threads, Some(&thread));
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["parentId"], "root-1");
        assert_eq!(wire[0]["parentItemId"], "i-bot-dori-0");
        assert_eq!(wire[0]["replyCount"], 2);
        assert_eq!(wire[0]["unread"], 2, "host thread unread is passed through");
        assert_eq!(wire[0]["lastReplyAt"], 3_000);
        assert_eq!(wire[0]["replies"][0]["itemId"], "i-bot-dori-1");
        assert_eq!(wire[0]["replies"][0]["parentId"], "root-1");
        assert_eq!(wire[0]["replies"][1]["itemId"], "i-bot-dori-2");
        assert_eq!(wire[0]["replies"][1]["role"], "assistant");
        assert_eq!(wire[0]["replies"][1]["at"], 3_000);
        assert!(wire[0]["replies"][1].get("text").is_none(), "wire replies omit message text");
        let user_item = thread.items.iter().find(|item| item.id == "i-bot-dori-1").unwrap();
        let assistant_item = thread.items.iter().find(|item| item.id == "i-bot-dori-2").unwrap();
        let parent_item = thread.items.iter().find(|item| item.id == "i-bot-dori-0").unwrap();
        assert_eq!(user_item.body["parentId"], "root-1", "hydrated reply item carries its parent");
        assert_eq!(
            assistant_item.body["parentId"], "root-1",
            "hydrated Dori reply item carries its parent"
        );
        assert_eq!(parent_item.body["parentId"], Value::Null, "root item has no parent");
    }

    #[test]
    fn live_thread_events_map_host_ids_before_the_snapshot_arrives() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"bot-dori","title":"Dori","status":"idle","updatedAt": 5_000u64}),
            9_000,
        );
        thread.hydrate_from(&[json!({"id":"root-1","role":"user","text":"Root","inputIntent":"turn_start","at": 1_000u64})]);
        thread.on_user_message(
            "Thread q",
            "turn_start",
            Some("reply-1".into()),
            Some("root-1".into()),
        );
        thread.on_assistant_final("Thread a", Some("reply-2"), Some("root-1"));
        let host_threads = vec![json!({
            "parentId": "root-1", "role": "user", "at": 1_000u64, "readAt": 0u64,
            "unread": 1u64, "replyCount": 2u64, "lastReplyAt": 3_000u64,
            "replies": [
                {"id":"reply-1","parentId":"root-1","role":"user","text":"Thread q","at":2_000u64},
                {"id":"reply-2","parentId":"root-1","role":"assistant","text":"Thread a","at":3_000u64}
            ]
        })];
        let wire = wire_dori_threads(&host_threads, Some(&thread));
        let reply_items = wire[0]["replies"].as_array().unwrap();
        let user_item = reply_items[0]["itemId"].as_str().unwrap();
        let assistant_item = reply_items[1]["itemId"].as_str().unwrap();
        assert!(
            user_item.starts_with("i-bot-dori-"),
            "live user reply maps to its T3 item: {user_item}"
        );
        assert!(
            assistant_item.starts_with("i-bot-dori-"),
            "live Dori reply maps to its T3 item: {assistant_item}"
        );
        assert!(thread.items.iter().any(|item| item.id == user_item
            && item.body["text"] == "Thread q"
            && item.body["parentId"] == "root-1"));
        assert!(thread.items.iter().any(|item| item.id == assistant_item
            && item.body["text"] == "Thread a"
            && item.body["parentId"] == "root-1"));
        assert_eq!(wire[0]["parentItemId"], "i-bot-dori-0");
    }

    #[test]
    fn dori_threads_changed_updates_the_cached_snapshot() {
        let hello = json!({"project":{"name":"workspace","root":"."},"model":"m","engine":"omo","threads":[]});
        let mut state = ShimState::new(&hello, "t");
        let mut thread = ThreadState::from_summary(
            &json!({"id":"bot-dori","title":"Dori","status":"idle","updatedAt": 1}),
            1,
        );
        thread.hydrate_from(&[
            json!({"id":"root-1","role":"user","text":"Root one","inputIntent":"turn_start","at": 10u64}),
            json!({"id":"root-2","role":"user","text":"Root two","inputIntent":"turn_start","at": 20u64}),
            json!({"id":"reply-2","parentId":"root-2","role":"assistant","text":"Answer","at": 30u64}),
        ]);
        state.threads.insert("bot-dori".into(), thread);
        state.on_host_push(&json!({
            "type": "dori_threads_changed",
            "threads": [{"parentId":"root-1","replyCount":0u64,"unread":0u64,"lastReplyAt":0u64,"readAt":0u64,"replies":[]}]
        }));
        assert_eq!(state.dori_threads.len(), 1);
        // A later per-parent delta only updates that parent and keeps the other cached groups.
        state.on_host_push(&json!({
            "type": "dori_threads_changed",
            "threads": [{
                "parentId":"root-2","replyCount":1u64,"unread":1u64,"lastReplyAt":30u64,"readAt":0u64,
                "replies":[{"id":"reply-2","parentId":"root-2","role":"assistant","at":30u64}]
            }]
        }));
        assert_eq!(state.dori_threads.len(), 2, "delta merges without dropping cached parents");
        let root_one = state.dori_threads.iter().find(|g| g["parentId"] == "root-1").unwrap();
        let root_two = state.dori_threads.iter().find(|g| g["parentId"] == "root-2").unwrap();
        assert_eq!(root_one["replyCount"], 0);
        assert_eq!(root_two["replyCount"], 1);
        assert_eq!(root_two["unread"], 1);
        let wire = wire_dori_threads(&state.dori_threads, state.threads.get("bot-dori"));
        let wire_two = wire.iter().find(|g| g["parentId"] == "root-2").unwrap();
        assert_eq!(wire_two["parentItemId"], "i-bot-dori-1");
        assert_eq!(wire_two["replies"][0]["itemId"], "i-bot-dori-2");
        assert!(wire_two["replies"][0].get("text").is_none());
    }

    #[test]
    fn inbound_changed_refreshes_last_reply_and_dori_unread_without_restart() {
        let hello = json!({
            "project": {"name":"workspace","root":"."},
            "model": "m",
            "engine": "omo",
            "threads": []
        });
        let mut state = ShimState::new(&hello, "t");
        state.dori_status = Some(json!({
            "type": "dori_status",
            "threadId": "bot-dori",
            "updatedAt": 100u64,
            "lastReply": "old reply",
            "lastReplyAt": 100u64,
            "unreadReplies": 0u64,
            "dori": {"available": true},
            "inbound": {"unread": 0, "inbound": [
                {"id":"inb-1","source":"helmr","status":"seen","receivedAt":50u64}
            ]}
        }));
        state.on_host_push(&json!({
            "type": "inbound_changed",
            "unread": 0,
            "unreadReplies": 1u64,
            "lastReply": "fresh reply",
            "lastReplyAt": 200u64,
            "inbound": [{
                "id":"inb-1","source":"helmr","status":"answered",
                "reply":"fresh reply","receivedAt":50u64,"repliedAt":200u64
            }]
        }));
        let bot = state.pending_bots.take().expect("live inbound change re-pushes the Dori bot");
        assert_eq!(bot["lastReply"]["text"], "fresh reply");
        assert_eq!(bot["lastReply"]["at"], iso(200));
        assert_eq!(bot["doriStatus"]["unread"], 1);
        assert_eq!(bot["doriStatus"]["bridge"], "idle");
    }

    #[test]
    fn wire_timestamps_parse_iso_and_numbers() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso_ms("1970-01-01T00:00:01.500Z"), Some(1_500));
        assert_eq!(wire_ms(&json!(1_790_000_000_000u64)), Some(1_790_000_000_000));
        assert_eq!(wire_ms(&json!(iso(1_790_000_000_123))), Some(1_790_000_000_123));
        assert_eq!(parse_iso_ms("not a date"), None);
        assert_eq!(wire_ms(&Value::Null), None);
    }

    #[test]
    fn thread_visit_moves_the_read_marker_forward_only() {
        let thread = ThreadState::from_summary(
            &json!({"id":"bot-dori","title":"Dori","status":"idle","updatedAt": 1, "lastVisitedAt": 2_000u64}),
            1,
        );
        let state = state_with_thread(thread);
        let record = state.thread_record(state.threads.get("bot-dori").unwrap());
        assert_eq!(record["lastVisitedAt"], iso(2_000));
        let mut moved = ThreadState::from_summary(
            &json!({"id":"bot-dori","title":"Dori","status":"idle","updatedAt": 1}),
            1,
        );
        moved.note_visited(3_000);
        assert_eq!(moved.last_visited_ms, Some(3_000));
        moved.note_visited(2_500);
        assert_eq!(moved.last_visited_ms, Some(3_000), "the read marker never moves backward");
    }

    #[test]
    fn dori_bot_record_uses_reply_time_and_host_unread() {
        let hello = json!({
            "project": {"name":"workspace","root":"."},
            "model": "m",
            "engine": "omo",
            "threads": []
        });
        let state = ShimState::new(&hello, "t");
        let reply = json!({
            "type": "dori_status",
            "threadId": "bot-dori",
            "updatedAt": 500u64,
            "lastReply": "hello there",
            "lastReplyAt": 400u64,
            "unreadReplies": 2u64,
            "dori": {"available": true},
            "inbound": {"unread": 0, "inbound": []}
        });
        let bot = build_dori_bot(&reply, &state);
        assert_eq!(bot["lastReply"]["text"], "hello there");
        assert_eq!(bot["lastReply"]["at"], iso(400));
        assert_eq!(bot["doriStatus"]["unread"], 2);
    }

    #[test]
    fn review_card_dialog_maps_version_shots_and_flags() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (item_id, request_id) = thread.on_dialog(&json!({
            "dialogId": "review-1",
            "method": "question",
            "questions": [{
                "id": "design",
                "header": "Design review",
                "question": "Pick a design",
                "version": "v2",
                "multiSelect": true,
                "options": [
                    { "label": "A. Auto account", "description": "One suggested account", "value": "A",
                      "recommended": true,
                      "shots": [
                        { "id": "a-dark", "group": "Dark", "label": "Desktop dark",
                          "caption": "1440x900", "attachmentId": "att-a-dark" },
                        { "id": "a-light", "group": "Light", "label": "Desktop light",
                          "attachment_id": "att-a-light" }
                      ] },
                    { "label": "D. Reference", "description": "For context", "value": "D",
                      "reference": true }
                ]
            }]
        }));
        assert_eq!(request_id.as_deref(), Some("review-1"));
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.kind, "user_input_request");
        let question = &item.body["questions"][0];
        assert_eq!(question["version"], "v2");
        assert_eq!(question["multiSelect"], true);
        assert_eq!(question["options"][0]["value"], "A");
        assert_eq!(question["options"][0]["recommended"], true);
        assert_eq!(question["options"][0]["shots"][0]["id"], "a-dark");
        assert_eq!(question["options"][0]["shots"][0]["group"], "Dark");
        assert_eq!(question["options"][0]["shots"][0]["caption"], "1440x900");
        assert_eq!(question["options"][0]["shots"][0]["attachmentId"], "att-a-dark");
        assert_eq!(question["options"][0]["shots"][1]["attachmentId"], "att-a-light");
        assert_eq!(question["options"][1]["reference"], true);
        assert_eq!(thread.dialogs["review-1"].questions[0]["version"], "v2");
    }

    #[test]
    fn a_review_answer_is_checked_against_the_cards_version() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        thread.on_dialog(&json!({
            "dialogId": "review-1", "method": "question",
            "questions": [{ "id": "design", "header": "Design", "question": "Pick",
                "version": "v2", "multiSelect": true,
                "options": [
                    { "label": "A", "value": "A" },
                    { "label": "D. Reference", "value": "D", "reference": true }
                ] }]
        }));
        let dialog = &thread.dialogs["review-1"];
        assert_eq!(review_card_version(dialog).as_deref(), Some("v2"));
        let answer = |version: &str| {
            json!({ "design": {
                "version": version, "picked": ["A"], "none": false,
                "comment": "Calmer", "notes": { "A": "Keep spacing" }
            } })
        };
        let stale = check_review_answer(dialog, &answer("v1")).unwrap_err();
        assert!(stale.contains("stale review card"), "stale: {stale}");
        assert!(stale.contains("v1") && stale.contains("v2"), "names both versions: {stale}");
        let missing = check_review_answer(dialog, &json!({ "design": "A" })).unwrap_err();
        assert!(missing.contains("stale review card"));
        assert_eq!(check_review_answer(dialog, &answer("v2")).unwrap().as_deref(), Some("v2"));

        // Missing answers and unknown ids cannot pass the version check by omission.
        for (label, bad, expected) in [
            ("empty map", json!({}), "required for question design"),
            ("other-only", json!({ "other": [] }), "unknown question id: other"),
            (
                "empty answer object",
                json!({ "design": { "version": "v2", "picked": [], "none": false } }),
                "explicit answer is required",
            ),
            (
                "reference pick",
                json!({ "design": { "version": "v2", "picked": ["D"], "none": false } }),
                "reference option cannot be picked",
            ),
            (
                "unoffered pick",
                json!({ "design": { "version": "v2", "picked": ["Z"], "none": false } }),
                "option not offered",
            ),
            (
                "malformed picked",
                json!({ "design": { "version": "v2", "picked": "A", "none": false } }),
                "malformed picked",
            ),
            (
                "none with pick",
                json!({ "design": { "version": "v2", "picked": ["A"], "none": true } }),
                "cannot combine none",
            ),
            (
                "note for unpicked option",
                json!({ "design": {
                    "version": "v2", "picked": ["A"], "none": false,
                    "notes": { "B": "not picked" }
                } }),
                "note for an unpicked option",
            ),
            (
                "note after none",
                json!({ "design": {
                    "version": "v2", "picked": [], "none": true,
                    "notes": { "A": "gone" }
                } }),
                "note for an unpicked option",
            ),
        ] {
            let error = check_review_answer(dialog, &bad)
                .err()
                .unwrap_or_else(|| panic!("{label} must be refused"));
            assert!(error.contains(expected), "{label}: {error}");
        }

        let converted = omo_question_answers(dialog, &answer("v2")).unwrap();
        assert_eq!(
            converted["design"],
            json!({ "selected": ["A"], "text": "Calmer", "notes": { "A": "Keep spacing" } })
        );
        let none = omo_question_answers(
            dialog,
            &json!({ "design": { "version": "v2", "picked": [], "none": true, "notes": {} } }),
        )
        .unwrap();
        assert_eq!(none["design"], json!({ "selected": [], "none": true }));

        // A plain question dialog carries no version and keeps taking plain answers.
        let mut plain = ThreadState::from_summary(
            &json!({"id":"t-2","title":"T","status":"running","updatedAt":1}),
            1,
        );
        plain.on_dialog(&json!({
            "dialogId": "plain-1", "method": "question",
            "questions": [{ "id": "color", "header": "Color", "question": "Which?", "options": ["Red"] }]
        }));
        let dialog = &plain.dialogs["plain-1"];
        assert_eq!(check_review_answer(dialog, &json!({ "color": "Red" })).unwrap(), None);
    }

    #[test]
    fn a_submitted_review_is_recorded_once_and_survives_the_dialog_closing() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (item_id, _) = thread.on_dialog(&json!({
            "dialogId": "review-1", "method": "question",
            "questions": [{ "id": "design", "header": "Design", "question": "Pick",
                "version": "v2", "multiSelect": true,
                "options": [{ "label": "A", "value": "A" }] }]
        }));
        let answers =
            json!({ "design": { "version": "v2", "picked": ["A"], "none": false, "notes": {} } });
        let recorded = thread.record_review_submission("review-1", &answers, "v2", 1_000);
        assert_eq!(recorded.as_deref(), item_id.as_deref());
        assert!(thread.has_submitted_review("review-1"));
        assert!(!thread.has_submitted_review("review-other"));
        assert_eq!(
            thread.record_review_submission(
                "review-1",
                &json!({ "design": { "picked": ["B"] } }),
                "v2",
                2_000
            ),
            None,
            "once only"
        );
        assert_eq!(thread.submitted_reviews.len(), 1);

        let (request_id, closed_item) = thread.on_dialog_closed("review-1");
        assert_eq!(request_id.as_deref(), Some("review-1"));
        assert_eq!(closed_item.as_deref(), item_id.as_deref());
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.status, "completed");
        assert_eq!(
            item.body["questionAnswer"],
            json!({ "answers": answers }),
            "the answer stays read-only"
        );
        assert_eq!(item.body["reviewVersion"], "v2");
        assert_eq!(thread.submitted_reviews["review-1"]["version"], "v2");
        assert_eq!(thread.submitted_reviews["review-1"]["answers"], answers);
    }

    #[test]
    fn a_cancelled_review_closes_read_only_without_an_answer() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-1","title":"T","status":"running","updatedAt":1}),
            1,
        );
        let (item_id, _) = thread.on_dialog(&json!({
            "dialogId": "review-cancel", "method": "question",
            "questions": [{ "id": "design", "header": "Design", "question": "Pick",
                "version": "v2", "multiSelect": true,
                "options": [{ "label": "A", "value": "A" }] }]
        }));
        let (request_id, closed_item) = thread.on_dialog_closed("review-cancel");
        assert_eq!(request_id.as_deref(), Some("review-cancel"));
        assert_eq!(closed_item.as_deref(), item_id.as_deref());
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.status, "completed");
        assert!(item.body.get("questionAnswer").is_none(), "no answer was recorded");
        assert!(thread.submitted_reviews.is_empty());
        assert!(!thread.dialogs.contains_key("review-cancel"));
    }

    #[test]
    fn review_custom_answer_and_label_value_rules_are_consistent() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-rules","title":"T","status":"idle","updatedAt":1}),
            1,
        );
        thread.on_dialog(&json!({
            "dialogId": "review-rules", "method": "question",
            "questions": [{
                "id": "design", "header": "Design", "question": "Pick",
                "version": "v2", "multi_select": true, "allow_custom_answer": false,
                "options": [
                    { "label": " A " },
                    " B ",
                    { "label": "C", "value": " c " }
                ]
            }]
        }));
        let dialog = &thread.dialogs["review-rules"];
        let question = &dialog.questions[0];
        assert_eq!(question["allowCustomAnswer"], false);
        assert_eq!(question["options"][0]["value"], "A", "label-only value is trimmed");
        assert_eq!(question["options"][1]["value"], "B", "string option value is trimmed");
        assert_eq!(question["options"][2]["value"], " c ", "explicit value stays exact");
        let answer = |picked: Value| {
            json!({ "design": {
                "version": "v2", "picked": picked, "none": false
            } })
        };
        assert!(check_review_answer(dialog, &answer(json!(["A"]))).is_ok());
        assert!(check_review_answer(dialog, &answer(json!(["B"]))).is_ok());
        assert!(check_review_answer(dialog, &answer(json!([" c "]))).is_ok());
        assert!(
            check_review_answer(dialog, &answer(json!([" A "]))).is_err(),
            "a raw padded label-only pick is not canonical"
        );
        let comment = json!({ "design": {
            "version": "v2", "picked": ["A"], "none": false, "comment": "no"
        } });
        let error = check_review_answer(dialog, &comment).unwrap_err();
        assert!(error.contains("comments are not allowed"), "{error}");
        let notes = json!({ "design": {
            "version": "v2", "picked": ["A"], "none": false, "notes": { "A": "no" }
        } });
        let error = check_review_answer(dialog, &notes).unwrap_err();
        assert!(error.contains("comments are not allowed"), "{error}");
        let converted = omo_question_answers(dialog, &answer(json!(["A"]))).unwrap();
        assert_eq!(converted["design"]["selected"], json!(["A"]));
    }

    #[test]
    fn a_review_submit_through_the_shim_survives_reconnect_and_refuses_a_resubmit() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a fake host port");
        let addr = listener.local_addr().expect("address");
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = Arc::clone(&captured);
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the shim connects");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                seen.lock().unwrap().push(request.clone());
                let reply = json!({
                    "type": "extension_ui_response",
                    "ok": true,
                    "id": request["id"].clone(),
                });
                if stream.write_all(format!("{reply}\n").as_bytes()).is_err()
                    || stream.flush().is_err()
                {
                    break;
                }
            }
        });
        let client = TcpStream::connect(addr).expect("connect to the fake host");
        let host = Arc::new(Host::new(&client).expect("a host client"));
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        // Raw OmO-shaped questions: snake_case flags, a string option, and attachment_id shots.
        let raw = |version: &str| {
            json!({
                "id": "design", "header": "Design review", "question": "Pick a design",
                "version": version, "multi_select": true, "allow_custom_answer": true,
                "options": [
                    { "label": "A. Auto", "value": "A", "recommended": true,
                      "shots": [{ "id": "a-shot", "group": "Desktop", "label": "A desktop",
                                  "attachment_id": "att-a" }] },
                    "B. One picker",
                    { "label": "D. Reference", "value": "D", "reference": true }
                ]
            })
        };
        let state = Arc::new(Mutex::new({
            let mut state = ShimState::new(&hello, "token");
            let mut thread = ThreadState::from_summary(
                &json!({"id":"t-1","title":"T","status":"idle","updatedAt":1}),
                1,
            );
            thread.on_dialog(&json!({
                "dialogId": "review-1", "method": "question",
                "title": "Design review", "questions": [raw("v2")]
            }));
            state.threads.insert(thread.id.clone(), thread);
            state
        }));
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });

        // The same dialog id reissued at v3 updates the shim dialog, item, and request in place.
        {
            let mut guard = state.lock().unwrap();
            let thread = guard.threads.get_mut("t-1").unwrap();
            thread.on_dialog(&json!({
                "dialogId": "review-1", "method": "question",
                "title": "Design review", "questions": [raw("v3")]
            }));
            assert_eq!(thread.dialogs["review-1"].questions[0]["version"], "v3");
            let items: Vec<_> =
                thread.items.iter().filter(|item| item.kind == "user_input_request").collect();
            assert_eq!(
                items.len(),
                1,
                "a reissued card updates its item instead of duplicating it"
            );
            let question = &items[0].body["questions"][0];
            assert_eq!(question["version"], "v3");
            assert_eq!(question["multiSelect"], true);
            assert_eq!(question["allowCustomAnswer"], true);
            assert_eq!(question["options"][1]["label"], "B. One picker");
            assert_eq!(question["options"][0]["shots"][0]["attachmentId"], "att-a");
            assert!(question["options"][0]["shots"][0].get("attachment_id").is_none());
            assert_eq!(
                thread.requests.iter().filter(|request| request.id == "review-1").count(),
                1
            );
        }

        // An answer written for v2 is stale now; it is refused and never reaches the host.
        let stale_payload = json!({
            "type": "runtime-request.respond", "threadId": "t-1", "requestId": "review-1",
            "decision": "accept",
            "answers": { "design": { "version": "v2", "picked": ["A"], "none": false } }
        });
        let stale = handle_request(
            "req-0".into(),
            "orchestration.dispatchCommand".into(),
            stale_payload,
            1,
            &state,
            &host,
        );
        assert_eq!(stale[0]["exit"]["_tag"], "Failure", "frames: {stale:?}");
        let stale_message = stale[0]["exit"]["cause"][0]["error"]["message"].as_str().unwrap();
        assert!(
            stale_message.contains("stale review card") && stale_message.contains("v3"),
            "{stale_message}"
        );
        assert_eq!(
            captured.lock().unwrap().iter().filter(|request| request["type"] == "decide").count(),
            0,
            "no stale answer reached the host"
        );

        let answers = json!({ "design": {
            "version": "v3", "picked": ["B. One picker"], "none": false,
            "comment": "Calmer", "notes": { "B. One picker": "Keep spacing" }
        } });
        let payload = json!({
            "type": "runtime-request.respond", "threadId": "t-1", "requestId": "review-1",
            "decision": "accept", "answers": answers
        });
        let frames = handle_request(
            "req-1".into(),
            "orchestration.dispatchCommand".into(),
            payload.clone(),
            1,
            &state,
            &host,
        );
        assert_eq!(frames[0]["exit"]["_tag"], "Success", "frames: {frames:?}");

        // The host got the converted answer, the raw review answer, and the card version.
        let sent = captured
            .lock()
            .unwrap()
            .iter()
            .find(|request| request["type"] == "decide")
            .cloned()
            .expect("a decide call");
        assert_eq!(sent["cardVersion"], "v3");
        assert_eq!(sent["reviewAnswers"], answers);
        assert_eq!(sent["answers"]["design"]["selected"], json!(["B. One picker"]));

        // The shim recorded it once as read-only history.
        {
            let guard = state.lock().unwrap();
            let thread = &guard.threads["t-1"];
            assert!(thread.has_submitted_review("review-1"));
            let item = thread
                .items
                .iter()
                .find(|item| item.id == "item-question-review-1")
                .expect("the review item");
            assert_eq!(item.body["questionAnswer"]["answers"], answers);
            assert_eq!(item.body["reviewVersion"], "v3");
        }

        // A reconnect that resubmits the same card is refused by the once-only marker.
        let again = handle_request(
            "req-2".into(),
            "orchestration.dispatchCommand".into(),
            payload.clone(),
            1,
            &state,
            &host,
        );
        assert_eq!(again[0]["exit"]["_tag"], "Failure");
        assert_eq!(
            again[0]["exit"]["cause"][0]["error"]["message"],
            "this review card was already submitted"
        );

        // Full shim restart: a cold ShimState hydrates the item and the once-only marker from the
        // host's persisted thread detail, without any in-process state.
        let detail = json!({
            "id": "t-1", "title": "T", "status": "idle", "updatedAt": 10,
            "messages": [],
            "reviewHistory": {
                "review-1": {
                    "version": "v3", "answers": answers,
                    "submittedAt": 1_700_000_000_000u64, "threadId": "t-1",
                    "questions": [raw("v3")]
                }
            }
        });
        let mut restarted = ThreadState::from_summary(&detail, 1);
        restarted.hydrate_from_detail(&detail);
        assert!(restarted.has_submitted_review("review-1"));
        let restored = restarted
            .items
            .iter()
            .find(|item| item.id == "item-question-review-1")
            .expect("the read-only review item is rebuilt after restart");
        assert_eq!(
            restarted.items.iter().filter(|item| item.kind == "user_input_request").count(),
            1
        );
        assert_eq!(restored.status, "completed");
        assert_eq!(restored.body["questionAnswer"]["answers"], answers);
        assert_eq!(restored.body["reviewVersion"], "v3");
        let hydrated_question = &restored.body["questions"][0];
        assert_eq!(hydrated_question["id"], "design");
        assert_eq!(hydrated_question["multiSelect"], true);
        assert_eq!(hydrated_question["options"][1]["label"], "B. One picker");
        assert_eq!(hydrated_question["options"][0]["shots"][0]["attachmentId"], "att-a");
        assert!(
            hydrated_question["options"][0]["shots"][0].get("attachment_id").is_none(),
            "raw OmO question shapes are normalized during hydration"
        );

        // A replayed dialog for an already-submitted review stays read-only; it is not reopened.
        let (item_id, request_id) = restarted.on_dialog(&json!({
            "dialogId": "review-1", "method": "question",
            "title": "Design review", "questions": [raw("v3")]
        }));
        assert!(item_id.is_none() && request_id.is_none());
        assert!(!restarted.dialogs.contains_key("review-1"));
        assert_eq!(
            restarted.items.iter().filter(|item| item.kind == "user_input_request").count(),
            1,
            "the read-only review item is not replaced by a pending card"
        );

        // And the restarted shim refuses a submit for that dialog rather than forwarding it.
        let state2 = Arc::new(Mutex::new({
            let mut state = ShimState::new(&hello, "token");
            state.threads.insert("t-1".into(), restarted);
            state
        }));
        let after_restart = handle_request(
            "req-3".into(),
            "orchestration.dispatchCommand".into(),
            payload,
            1,
            &state2,
            &host,
        );
        assert_eq!(after_restart[0]["exit"]["_tag"], "Failure");
        assert_eq!(
            captured.lock().unwrap().iter().filter(|request| request["type"] == "decide").count(),
            1,
            "no second decide reached the host"
        );
    }

    #[test]
    fn hydrating_review_history_completes_an_existing_pending_item() {
        let mut thread = ThreadState::from_summary(
            &json!({"id":"t-hydrate","title":"T","status":"idle","updatedAt":1}),
            1,
        );
        let (item_id, _) = thread.on_dialog(&json!({
            "dialogId": "review-late", "method": "question",
            "title": "Design review",
            "questions": [{
                "id": "design", "header": "Design review", "question": "Pick a design",
                "version": "v2", "multiSelect": true,
                "options": [{ "label": "A", "value": "A" }]
            }]
        }));
        assert_eq!(thread.items.len(), 1);
        assert!(thread.dialogs.contains_key("review-late"));
        assert_eq!(thread.pending_request.as_deref(), Some("review-late"));
        // The thread was already hydrated, so the pending item is present when history arrives.
        thread.hydrated = true;
        let answers = json!({ "design": {
            "version": "v2", "picked": ["A"], "none": false, "notes": {}
        } });
        let detail = json!({
            "id": "t-hydrate", "messages": [],
            "reviewHistory": {
                "review-late": {
                    "version": "v2", "answers": answers,
                    "submittedAt": 1_700_000_000_000u64,
                    "questions": [{
                        "id": "design", "header": "Design review", "question": "Pick a design",
                        "version": "v2", "multi_select": true,
                        "options": ["A"]
                    }]
                }
            }
        });
        thread.hydrate_reviews(&detail);
        assert!(thread.has_submitted_review("review-late"));
        assert_eq!(thread.items.len(), 1, "the existing pending item is updated, not duplicated");
        let item =
            thread.items.iter().find(|item| Some(item.id.as_str()) == item_id.as_deref()).unwrap();
        assert_eq!(item.status, "completed");
        assert_eq!(item.body["questionAnswer"]["answers"], answers);
        assert_eq!(item.body["reviewVersion"], "v2");
        assert_eq!(item.body["questions"][0]["options"][0]["label"], "A");
        assert!(!thread.dialogs.contains_key("review-late"), "the pending dialog is cleared");
        let request = thread.requests.iter().find(|request| request.id == "review-late").unwrap();
        assert_eq!(request.status, "resolved");
        assert_eq!(thread.pending_request, None);
    }

    #[test]
    fn gitlab_pr_payloads_keep_provider_host_and_read_only_capabilities() {
        let list_reply = json!({
            "provider": "gitlab",
            "results": [{
                "projectId": "p1", "projectTitle": "API", "repository": "acme/platform/api",
                "host": "gitlab.example.com", "provider": "gitlab", "truncated": false,
                "items": [{
                    "number": 7, "title": "Add button",
                    "url": "https://gitlab.example.com/acme/platform/api/-/merge_requests/7",
                    "author": {"login": "ada", "name": "Ada"},
                    "headRefName": "feat/button", "baseRefName": "main", "state": "OPEN",
                    "isDraft": true, "mergeable": "MERGEABLE", "additions": 0, "deletions": 0,
                    "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-02T00:00:00Z",
                    "labels": [{"name": "ui", "color": "ff0000"}], "reviewDecision": null,
                    "statusCheckRollup": [{"name": "Pipeline #42", "state": "SUCCESS", "detailsUrl": "https://gitlab.example.com/acme/platform/api/-/pipelines/42"}]
                }]
            }],
            "errors": []
        });
        let list = build_pr_list(&list_reply);
        let entry = &list["entries"][0];
        assert_eq!(entry["provider"], "gitlab");
        assert_eq!(entry["host"], "gitlab.example.com");
        assert_eq!(entry["checksState"], "passing");
        assert_eq!(entry["isDraft"], true);
        let provider = &list["providers"][0];
        assert_eq!(provider["kind"], "gitlab");
        assert_eq!(provider["host"], "gitlab.example.com");
        assert_eq!(provider["searchesOnHost"], true);
        assert_eq!(provider["projectIds"], json!(["p1"]));

        let pr_data = json!({
                "number": 7, "title": "Add button", "body": "Body",
                "url": "https://gitlab.example.com/acme/platform/api/-/merge_requests/7",
                "author": {"login": "ada"}, "state": "OPEN", "isDraft": false,
                "mergeable": "CONFLICTING", "additions": 3, "deletions": 1, "changedFiles": 2,
                "headRefName": "feat/button", "baseRefName": "main", "headRefOid": "abc",
                "headRepository": {"nameWithOwner": "acme/platform/api"},
                "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-02T00:00:00Z",
                "mergedAt": null, "mergedBy": null, "closedAt": null, "labels": [],
                "statusCheckRollup": [{"name": "Pipeline #42", "state": "FAILURE"}],
                "reviewDecision": "APPROVED", "maintainerCanModify": false,
                "comments": [{"id": "note-1", "author": {"login": "bob"}, "body": "Nice", "createdAt": "2026-01-02T00:00:00Z", "url": "u"}],
                "reviews": [{"id": "approval-carol", "state": "APPROVED", "body": "", "author": {"login": "carol"}, "submittedAt": "2026-01-02T00:00:00Z"}],
                "latestReviews": [],
                "commits": [{"oid": "abc", "messageHeadline": "Fix", "committedDate": "2026-01-01T00:00:00Z"}],
                "reviewComments": [{"id": 12, "in_reply_to_id": null, "path": "src/lib.rs", "line": 5, "original_line": 5, "side": "RIGHT", "user": {"login": "bob"}, "body": "inline", "created_at": "2026-01-02T00:01:00Z", "html_url": "u"}]
        });
        let detail_reply = json!({
            "ok": true, "provider": "gitlab", "projectId": "p1", "repository": "acme/platform/api",
            "workspaceRoot": "C:/repo", "host": "gitlab.example.com", "data": pr_data
        });
        let detail = build_pr_detail(&detail_reply);
        assert_eq!(detail["provider"], "gitlab");
        assert_eq!(detail["capabilities"]["diff"], true);
        assert_eq!(detail["capabilities"]["comment"], false);
        assert_eq!(detail["capabilities"]["actions"], json!([]));
        assert_eq!(detail["viewerPermissions"]["verdicts"], json!([]));
        assert_eq!(detail["reviewDecision"], "approved");
        assert_eq!(detail["mergeability"], "conflicting");
        assert_eq!(detail["checks"][0]["status"], "failure");
        assert_eq!(detail["changedFiles"], 2);

        let activity = build_pr_activity(&detail_reply);
        assert_eq!(activity["comments"][0]["body"], "Nice");
        assert_eq!(activity["currentApprovers"][0]["login"], "carol");
        assert_eq!(activity["reviewThreads"][0]["path"], "src/lib.rs");
        assert_eq!(activity["reviewThreads"][0]["comments"][0]["body"], "inline");
        assert_eq!(activity["commits"][0]["oid"], "abc");

        let checks = build_pr_checks(&detail_reply);
        assert_eq!(checks["checks"][0]["name"], "Pipeline #42");
        assert_eq!(checks["checks"][0]["status"], "failure");
    }

    #[test]
    fn mixed_forge_list_reports_one_provider_per_host_and_dedupes_projects() {
        let reply = json!({
            "provider": "mixed",
            "results": [
                {"projectId": "p1", "projectTitle": "GH", "repository": "acme/atlas", "host": "github.com", "provider": "github", "items": [], "truncated": false},
                {"projectId": "p2", "projectTitle": "GL", "repository": "acme/atlas", "host": "gitlab.example.com", "provider": "gitlab", "items": [], "truncated": false}
            ],
            "errors": [
                {"projectId": "p1", "projectTitle": "GH", "host": "github.com", "provider": "github", "reason": "cli-unauthenticated", "message": "not signed in"},
                {"projectId": "p3", "projectTitle": "GL2", "host": "gitlab.example.com", "provider": "gitlab", "reason": "denied", "message": "denied"},
                {"projectId": "p3", "projectTitle": "GL2", "host": "gitlab.example.com", "provider": "gitlab", "reason": "offline", "message": "offline"}
            ]
        });
        let list = build_pr_list(&reply);
        let providers = list["providers"].as_array().unwrap();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0]["kind"], "github");
        assert_eq!(providers[0]["projectIds"], json!(["p1"]));
        assert_eq!(providers[1]["kind"], "gitlab");
        assert_eq!(providers[1]["host"], "gitlab.example.com");
        assert_eq!(providers[1]["projectIds"], json!(["p2", "p3"]));
        assert_eq!(list["errors"][0]["reason"], "cli-unauthenticated");
        assert_eq!(list["errors"][1]["reason"], "denied");
        assert_eq!(list["errors"][2]["reason"], "offline");
    }

    #[test]
    fn gitlab_issue_payloads_keep_tracker_host_scope_and_cursors() {
        let list_reply = json!({
            "provider": "gitlab",
            "results": [{
                "projectId": "p1", "projectTitle": "API", "repository": "acme/platform/api",
                "host": "gitlab.example.com", "provider": "gitlab",
                "items": [{
                    "number": 5, "title": "Broken",
                    "html_url": "https://gitlab.example.com/acme/platform/api/-/issues/5",
                    "state": "opened", "author": {"login": "ada", "name": "Ada"},
                    "labels": [{"name": "bug", "color": "d73a4a"}],
                    "assignees": [{"login": "bob", "name": "Bob"}],
                    "comments": 2, "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-02T00:00:00Z"
                }],
                "nextCursor": "2"
            }],
            "errors": []
        });
        let list = build_issue_list(&list_reply);
        let entry = &list["entries"][0];
        assert_eq!(entry["tracker"], "gitlab");
        assert_eq!(entry["host"], "gitlab.example.com");
        assert_eq!(entry["scope"], "acme/platform/api");
        assert_eq!(entry["commentCount"], 2);
        assert_eq!(entry["displayKey"], "acme/platform/api#5");
        assert_eq!(list["nextCursors"]["gitlab.example.com acme/platform/api"], "2");
        assert_eq!(list["scopes"][0]["tracker"], "gitlab");
        assert_eq!(list["scopes"][0]["host"], "gitlab.example.com");
        assert_eq!(list["trackers"][0]["tracker"], "gitlab");
        assert_eq!(list["trackers"][0]["host"], "gitlab.example.com");
        assert_eq!(list["trackers"][0]["capabilities"]["create"], false);

        let issue_data = json!({
                "number": 5, "title": "Broken", "body": "It breaks",
                "url": "https://gitlab.example.com/acme/platform/api/-/issues/5",
                "state": "opened", "stateReason": null, "author": {"login": "ada"},
                "assignees": [], "labels": [], "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-02T00:00:00Z", "closedAt": null,
                "comments": [{"id": "note-21", "author": {"login": "bob"}, "body": "Confirmed", "createdAt": "2026-01-02T00:00:00Z", "url": "u"}]
        });
        let detail_reply = json!({
            "ok": true, "provider": "gitlab", "projectId": "p1", "projectTitle": "API",
            "repository": "acme/platform/api", "host": "gitlab.example.com", "data": issue_data
        });
        let detail = build_issue_detail(&detail_reply);
        assert_eq!(detail["tracker"], "gitlab");
        assert_eq!(detail["host"], "gitlab.example.com");
        assert_eq!(detail["body"], "It breaks");
        assert_eq!(detail["writable"], false);
        assert_eq!(detail["capabilities"]["edit"], false);
        assert_eq!(detail["comments"][0]["body"], "Confirmed");
        assert_eq!(build_issues_comments(&detail_reply)["comments"][0]["author"]["login"], "bob");
    }

    #[test]
    fn issue_trackers_include_failed_providers_deduplicated_with_results() {
        let error_only_github = build_issue_list(&json!({
            "results": [],
            "errors": [{
                "projectId": "p1", "projectTitle": "GH", "repository": "acme/shop",
                "provider": "github", "host": "github.com", "reason": "cli-unauthenticated",
                "message": "not signed in"
            }]
        }));
        let trackers = error_only_github["trackers"].as_array().unwrap();
        assert_eq!(trackers.len(), 1);
        assert_eq!(trackers[0]["tracker"], "github");
        assert_eq!(trackers[0]["host"], "github.com");
        assert_eq!(trackers[0]["projectCount"], 1);
        assert_eq!(error_only_github["errors"][0]["message"], "not signed in");
        assert_eq!(error_only_github["scopes"][0]["tracker"], "github");

        let error_only_gitlab = build_issue_list(&json!({
            "results": [],
            "errors": [{
                "projectId": "p2", "projectTitle": "GL", "repository": "acme/platform/api",
                "provider": "gitlab", "host": "gitlab.example.com", "reason": "denied",
                "message": "denied"
            }]
        }));
        let trackers = error_only_gitlab["trackers"].as_array().unwrap();
        assert_eq!(trackers.len(), 1);
        assert_eq!(trackers[0]["tracker"], "gitlab");
        assert_eq!(trackers[0]["host"], "gitlab.example.com");
        assert_eq!(trackers[0]["projectCount"], 1);
        assert_eq!(error_only_gitlab["scopes"][0]["host"], "gitlab.example.com");
        assert_eq!(error_only_gitlab["entries"], json!([]));

        let mixed = build_issue_list(&json!({
            "results": [{
                "projectId": "p1", "projectTitle": "GH", "repository": "acme/shop",
                "provider": "github", "host": "github.com", "items": [], "nextCursor": null
            }],
            "errors": [
                { "projectId": "p1", "projectTitle": "GH", "repository": "acme/shop", "provider": "github", "host": "github.com", "reason": "offline", "message": "offline" },
                { "projectId": "p2", "projectTitle": "GL", "repository": "acme/platform/api", "provider": "gitlab", "host": "gitlab.example.com", "reason": "cli-missing", "message": "missing" }
            ]
        }));
        let trackers = mixed["trackers"].as_array().unwrap();
        assert_eq!(trackers.len(), 2);
        assert_eq!(trackers[0]["tracker"], "github");
        assert_eq!(trackers[0]["projectCount"], 1, "duplicate projectId must not be counted twice");
        assert_eq!(trackers[1]["tracker"], "gitlab");
        assert_eq!(trackers[1]["host"], "gitlab.example.com");
        assert_eq!(trackers[1]["projectCount"], 1);
        assert_eq!(mixed["errors"].as_array().unwrap().len(), 2);
        assert_eq!(mixed["entries"], json!([]));
    }

    #[test]
    fn gitlab_pagination_cursors_and_manual_pipeline_wire_through() {
        let diff = build_pr_diff_page(&json!({
            "patch": "diff --git a/a.txt b/a.txt\n",
            "truncated": true,
            "nextCursor": "12"
        }));
        assert_eq!(diff["nextCursor"], "12");
        assert_eq!(diff["truncated"], true);

        let detail_reply = json!({
            "ok": true, "provider": "gitlab", "projectId": "p1", "projectTitle": "API",
            "repository": "acme/api", "host": "gitlab.example.com",
            "data": {
                "number": 5, "title": "Broken", "body": "It breaks", "url": "u",
                "state": "opened", "author": {"login": "ada"}, "assignees": [], "labels": [],
                "comments": [{"id": "note-21", "author": {"login": "bob"}, "body": "Confirmed", "createdAt": "2026-01-02T00:00:00Z", "url": "u"}],
                "commentsNextCursor": "2", "commentsTruncated": true
            }
        });
        let detail = build_issue_detail(&detail_reply);
        assert_eq!(detail["commentsCursor"], "2");
        let page = build_issues_comments(&detail_reply);
        assert_eq!(page["nextCursor"], "2");
        assert_eq!(page["comments"][0]["body"], "Confirmed");

        let activity_reply = json!({
            "data": {
                "comments": [{"id": "note-1", "author": {"login": "bob"}, "body": "Nice", "createdAt": "2026-01-02T00:00:00Z"}],
                "commentsTruncated": true,
                "reviews": [], "latestReviews": [], "commits": [], "reviewComments": []
            }
        });
        let activity = build_pr_activity(&activity_reply);
        assert_eq!(activity["commentsTruncated"], true);

        let list = build_pr_list(&json!({
            "provider": "gitlab",
            "results": [{
                "projectId": "p1", "projectTitle": "API", "repository": "acme/api",
                "host": "gitlab.example.com", "provider": "gitlab", "truncated": false,
                "items": [{
                    "number": 4, "title": "Manual pipeline", "url": "u", "author": {"login": "ada"},
                    "state": "OPEN", "labels": [], "statusCheckRollup": [{"name": "Pipeline #5", "state": "NEUTRAL"}]
                }]
            }],
            "errors": []
        }));
        assert_eq!(
            list["entries"][0]["checksState"],
            Value::Null,
            "manual pipeline must not surface as passing"
        );
        let manual_detail = build_pr_detail(&json!({
            "provider": "gitlab", "projectId": "p1", "repository": "acme/api", "host": "gitlab.example.com",
            "data": {
                "number": 4, "title": "Manual pipeline", "body": "", "url": "u",
                "author": {"login": "ada"}, "state": "OPEN", "labels": [],
                "statusCheckRollup": [{"name": "Pipeline #5", "state": "NEUTRAL"}]
            }
        }));
        assert_eq!(manual_detail["checks"][0]["status"], "neutral");
        assert_eq!(list["providers"][0]["searchesOnHost"], true);
    }

    #[test]
    fn viewer_review_request_and_thread_metadata_reach_the_ui_contract() {
        let list = build_pr_list(&json!({
            "provider": "gitlab",
            "results": [{
                "projectId": "p1", "projectTitle": "API", "repository": "acme/api",
                "host": "gitlab.example.com", "provider": "gitlab", "viewer": "ada", "truncated": false,
                "items": [
                    {"number": 5, "title": "Pending", "url": "u5", "author": {"login": "erin"},
                     "state": "OPEN", "labels": [], "viewer": "ada", "viewerReviewRequested": true},
                    {"number": 6, "title": "Someone else's request", "url": "u6", "author": {"login": "ada"},
                     "state": "OPEN", "labels": [], "viewer": "ada", "viewerReviewRequested": false}
                ]
            }],
            "errors": []
        }));
        assert_eq!(list["viewers"]["gitlab.example.com"], "ada");
        let entries = list["entries"].as_array().unwrap();
        assert_eq!(entries[0]["viewer"], "ada");
        assert_eq!(entries[0]["viewerReviewRequested"], true);
        assert_eq!(entries[1]["viewer"], "ada");
        assert_eq!(entries[1]["viewerReviewRequested"], false);

        let activity = build_pr_activity(&json!({
            "data": {
                "comments": [], "reviews": [], "latestReviews": [], "commits": [],
                "reviewComments": [
                    {"id": 11, "in_reply_to_id": null, "path": "src/a.rs", "line": 7, "original_line": 7, "side": "LEFT",
                     "is_resolved": true, "is_outdated": false, "user": {"login": "bob"}, "body": "left", "created_at": "t1"},
                    {"id": 21, "in_reply_to_id": null, "path": "src/b.rs", "line": 9, "original_line": 9, "side": "RIGHT",
                     "is_resolved": false, "is_outdated": true, "user": {"login": "bob"}, "body": "old", "created_at": "t2"},
                    {"id": 31, "in_reply_to_id": null, "path": "asset.bin", "line": null, "original_line": null, "side": "RIGHT",
                     "is_resolved": false, "is_outdated": false, "user": {"login": "bob"}, "body": "file", "created_at": "t3"},
                    {"id": 41, "in_reply_to_id": null, "path": "old.rs", "line": null, "original_line": 5, "side": "RIGHT",
                     "user": {"login": "bob"}, "body": "github outdated fallback", "created_at": "t4"}
                ]
            }
        }));
        let threads = activity["reviewThreads"].as_array().unwrap();
        let left = threads.iter().find(|thread| thread["id"] == "review-11").unwrap();
        assert_eq!(left["side"], "left");
        assert_eq!(left["line"], 7);
        assert_eq!(left["isResolved"], true);
        assert_eq!(left["isOutdated"], false);
        let outdated = threads.iter().find(|thread| thread["id"] == "review-21").unwrap();
        assert_eq!(outdated["isOutdated"], true);
        let file = threads.iter().find(|thread| thread["id"] == "review-31").unwrap();
        assert_eq!(file["line"], Value::Null);
        assert_eq!(file["isOutdated"], false);
        let legacy = threads.iter().find(|thread| thread["id"] == "review-41").unwrap();
        assert_eq!(legacy["isOutdated"], true, "GitHub line-null threads still fall back");

        let detail = build_issue_detail(&json!({
            "ok": true, "provider": "gitlab", "projectId": "p1", "projectTitle": "API",
            "repository": "acme/api", "host": "gitlab.example.com",
            "data": {
                "number": 5, "title": "Busy", "body": "b", "url": "u", "state": "opened",
                "author": {"login": "ada"}, "assignees": [], "labels": [],
                "commentCount": 130, "commentsNextCursor": "2",
                "comments": [{"id": "note-1", "author": {"login": "bob"}, "body": "c1", "createdAt": "t"}]
            }
        }));
        assert_eq!(detail["commentCount"], 130, "total comment count survives paging");
        assert_eq!(detail["comments"].as_array().map(Vec::len), Some(1));
        assert_eq!(detail["commentsCursor"], "2");
    }

    #[test]
    fn projects_updated_push_refreshes_identity_and_gitlab_issue_search_is_advertised() {
        let hello = json!({
            "project": { "id": "p1", "name": "GL", "root": "/work/gl" },
            "projects": [{
                "id": "p1", "title": "GL", "workspaceRoot": "/work/gl",
                "repositoryIdentity": null
            }],
            "model": "m", "engine": "omo", "threads": []
        });
        let mut state = ShimState::new(&hello, "token");
        assert!(state.projects[0]["repositoryIdentity"].is_null());
        state.on_host_push(&json!({
            "type": "projects_updated",
            "projects": [{
                "id": "p1", "title": "GL", "workspaceRoot": "/work/gl",
                "repositoryIdentity": {
                    "canonicalKey": "git.cold.test/acme/tool",
                    "webUrl": "https://git.cold.test/acme/tool",
                    "provider": "gitlab",
                    "displayName": "acme/tool",
                    "owner": "acme",
                    "name": "tool"
                }
            }]
        }));
        assert_eq!(state.projects[0]["repositoryIdentity"]["provider"], "gitlab");
        assert!(state.dirty_shell, "a fresh shell snapshot must be pushed after the refresh");
        let snapshot = state.shell_event(1);
        assert_eq!(
            snapshot["snapshot"]["projects"][0]["repositoryIdentity"]["canonicalKey"],
            "git.cold.test/acme/tool"
        );

        let list = build_issue_list(&json!({
            "results": [{
                "projectId": "p1", "projectTitle": "API", "repository": "acme/api",
                "provider": "gitlab", "host": "gitlab.example.com",
                "items": [{
                    "number": 9, "title": "Unrelated title",
                    "html_url": "https://gitlab.example.com/acme/api/-/issues/9",
                    "state": "opened", "author": {"login": "ada"},
                    "labels": [], "assignees": [], "comments": 0
                }],
                "nextCursor": null
            }],
            "errors": []
        }));
        assert_eq!(
            list["trackers"][0]["capabilities"]["search"], true,
            "GitLab server-side search must stop the UI dropping description-only matches"
        );
        assert_eq!(list["entries"][0]["title"], "Unrelated title");

        let detail = build_pr_detail(&json!({
            "ok": true, "provider": "gitlab", "projectId": "p1", "repository": "acme/api",
            "host": "gitlab.example.com",
            "data": {
                "number": 3, "title": "Partial", "body": "", "url": "u",
                "author": {"login": "ada"}, "state": "OPEN", "labels": [],
                "reviewDecision": "REVIEW_REQUIRED", "statusCheckRollup": []
            }
        }));
        assert_eq!(detail["reviewDecision"], "review-required");
    }

    #[test]
    fn gitlab_detail_and_activity_keep_requested_reviewers() {
        let reply = json!({
            "ok": true, "provider": "gitlab", "projectId": "p1",
            "repository": "acme/api", "host": "gitlab.example.com",
            "data": {
                "number": 3, "title": "Partial", "body": "", "url": "u",
                "author": {"login": "ada", "name": "Ada"},
                "state": "OPEN", "labels": [], "reviewDecision": "REVIEW_REQUIRED",
                "statusCheckRollup": [],
                "reviewers": [
                    {"login": "carol", "name": "Carol"},
                    {"login": "dave", "name": null}
                ],
                "comments": [], "reviews": [], "commits": []
            }
        });
        let detail = build_pr_detail(&reply);
        let reviewers = detail["reviewers"].as_array().expect("detail reviewers");
        assert_eq!(reviewers.len(), 2);
        assert_eq!(reviewers[0]["login"], "carol");
        assert_eq!(reviewers[0]["name"], "Carol");
        assert_eq!(reviewers[1]["login"], "dave");
        let activity = build_pr_activity(&reply);
        assert_eq!(activity["reviewers"], detail["reviewers"]);
    }

    #[test]
    fn diff_pages_carry_withheld_paths_and_advertise_only_when_host_serves() {
        let gitlab_page = build_pr_diff_page(&json!({
            "provider": "gitlab",
            "patch": "diff --git a/old.rs b/new.rs\n",
            "truncated": true,
            "withheldFilesReadable": true,
            "withheldPaths": ["new.rs", "big.bin"]
        }));
        assert_eq!(gitlab_page["withheldFilesReadable"], true);
        assert_eq!(gitlab_page["truncated"], true);
        assert_eq!(gitlab_page["withheldPaths"], json!(["new.rs", "big.bin"]));
        assert_eq!(gitlab_page["omittedFileStats"], json!([]));

        let commit_page = build_pr_diff_page(&json!({
            "provider": "gitlab",
            "patch": "diff --git a/a b/a\n",
            "truncated": false,
            "withheldFilesReadable": false,
            "withheldPaths": ["a"]
        }));
        assert_eq!(
            commit_page["withheldFilesReadable"], false,
            "commit pages cannot expand withheld files"
        );
        assert_eq!(commit_page["withheldPaths"], json!(["a"]));

        let unconfirmed = build_pr_diff_page(&json!({
            "provider": "gitlab",
            "patch": "diff --git a/a b/a\n",
            "truncated": false
        }));
        assert_eq!(
            unconfirmed["withheldFilesReadable"], false,
            "a host that does not confirm readability must not be advertised"
        );
        assert_eq!(unconfirmed["withheldPaths"], json!([]));

        let github = build_pr_diff_page(&json!({
            "patch": "diff --git a/big.bin b/big.bin\n",
            "truncated": false
        }));
        assert_eq!(github["withheldFilesReadable"], false);
        assert_eq!(github["withheldPaths"], json!([]));
    }

    #[test]
    fn withheld_path_requests_keep_the_path_and_page_returns_the_raw_section() {
        let routed = diff_route_request(json!({
            "projectId": "p1", "host": "gitlab.example.com", "repository": "acme/api",
            "number": 3, "path": "new_name.rs", "commit": "abc1234"
        }));
        assert_eq!(routed["type"], "github_pr_diff");
        assert_eq!(routed["path"], "new_name.rs");
        assert_eq!(routed["commit"], "abc1234");

        let expanded = build_pr_diff_page(&json!({
            "provider": "gitlab",
            "patch": "diff --git a/old_name.rs b/new_name.rs\nrename from old_name.rs\nrename to new_name.rs\n--- a/old_name.rs\n+++ b/new_name.rs\n@@ -1 +1 @@\n-old\n+new\n",
            "truncated": false,
            "nextCursor": null,
            "withheldFilesReadable": true,
            "withheldPaths": []
        }));
        assert_eq!(expanded["withheldFilesReadable"], true);
        assert_eq!(expanded["withheldPaths"], json!([]));
        assert_eq!(expanded["nextCursor"], Value::Null);
        let patch = expanded["patch"].as_str().unwrap();
        assert!(patch.contains("rename from old_name.rs\nrename to new_name.rs\n"), "{patch}");
        assert!(!patch.contains("new file mode"), "{patch}");
    }

    #[test]
    fn issue_list_error_needs_repository_to_advertise_tracker_and_scope() {
        let with_repo = build_issue_list(&json!({
            "results": [],
            "errors": [{
                "projectId": "p1", "projectTitle": "GL", "provider": "gitlab",
                "host": "code.acme.dev", "repository": "acme/tool",
                "reason": "offline", "message": "offline"
            }]
        }));
        assert_eq!(with_repo["trackers"][0]["tracker"], "gitlab");
        assert_eq!(with_repo["trackers"][0]["host"], "code.acme.dev");
        assert_eq!(with_repo["trackers"][0]["projectCount"], 1);
        assert_eq!(with_repo["scopes"][0]["scope"], "acme/tool");
        assert_eq!(with_repo["scopes"][0]["tracker"], "gitlab");

        let without_repo = build_issue_list(&json!({
            "results": [],
            "errors": [{
                "projectId": "p1", "projectTitle": "GL", "provider": "gitlab",
                "host": "code.acme.dev",
                "reason": "offline", "message": "offline"
            }]
        }));
        assert_eq!(without_repo["trackers"], json!([]));
        assert_eq!(without_repo["scopes"], Value::Null);
    }

    #[test]
    fn github_neutral_and_skipped_checks_still_count_as_passing() {
        let list = build_pr_list(&json!({
            "provider": "github",
            "results": [{
                "projectId": "p1", "projectTitle": "GH", "repository": "acme/atlas",
                "host": "github.com", "provider": "github", "truncated": false,
                "items": [{
                    "number": 3, "title": "Path filtered", "url": "u",
                    "author": {"login": "ada"}, "state": "OPEN", "labels": [],
                    "statusCheckRollup": [
                        {"name": "build", "conclusion": "NEUTRAL"},
                        {"name": "lint", "conclusion": "SKIPPED"}
                    ]
                }]
            }],
            "errors": []
        }));
        assert_eq!(list["entries"][0]["checksState"], "passing");

        let detail_reply = json!({
            "ok": true, "provider": "github", "projectId": "p1",
            "repository": "acme/atlas", "host": "github.com",
            "data": {
                "number": 3, "title": "Path filtered", "body": "", "url": "u",
                "author": {"login": "ada"}, "state": "OPEN", "labels": [],
                "statusCheckRollup": [
                    {"name": "build", "conclusion": "NEUTRAL"},
                    {"name": "lint", "conclusion": "SKIPPED"}
                ]
            }
        });
        let detail = build_pr_detail(&detail_reply);
        assert_eq!(detail["checks"][0]["status"], "success");
        assert_eq!(detail["checks"][1]["status"], "success");
        let checks = build_pr_checks(&detail_reply);
        assert_eq!(checks["checks"][0]["status"], "success");
    }

    #[test]
    fn gitlab_neutral_and_skipped_checks_do_not_count_as_passing() {
        let list = build_pr_list(&json!({
            "provider": "gitlab",
            "results": [{
                "projectId": "p1", "projectTitle": "GL", "repository": "acme/api",
                "host": "gitlab.example.com", "provider": "gitlab", "truncated": false,
                "items": [{
                    "number": 4, "title": "Manual/skipped", "url": "u",
                    "author": {"login": "ada"}, "state": "OPEN", "labels": [],
                    "statusCheckRollup": [
                        {"name": "manual", "state": "NEUTRAL"},
                        {"name": "skipped", "state": "SKIPPED"}
                    ]
                }]
            }],
            "errors": []
        }));
        assert_eq!(list["entries"][0]["checksState"], Value::Null);
    }

    #[test]
    fn gitlab_states_unavailable_marks_entries_and_warns() {
        let list = build_pr_list(&json!({
            "provider": "gitlab",
            "results": [{
                "projectId": "p1", "projectTitle": "API", "repository": "acme/api",
                "host": "gitlab.example.com", "provider": "gitlab", "viewer": "ada",
                "truncated": false, "statesUnavailable": true,
                "items": [{
                    "number": 5, "title": "Unknown review state", "url": "u5",
                    "author": {"login": "erin"}, "state": "OPEN", "labels": [],
                    "viewer": "ada", "viewerReviewRequested": null, "reviewDecision": null
                }]
            }],
            "errors": []
        }));
        let entry = &list["entries"][0];
        assert_eq!(entry["reviewStateUnavailable"], true);
        assert_eq!(entry["reviewDecision"], Value::Null);
        assert_eq!(
            entry["viewerReviewRequested"],
            Value::Null,
            "unknown review state must not be presented as a definitive false"
        );
        let errors = list["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["reason"], "review-state-unavailable");
        assert_eq!(errors[0]["projectId"], "p1");

        // An available list without an explicit reviewer flag keeps the existing false default.
        let normal = build_pr_list(&json!({
            "provider": "gitlab",
            "results": [{
                "projectId": "p1", "projectTitle": "API", "repository": "acme/api",
                "host": "gitlab.example.com", "provider": "gitlab", "truncated": false,
                "items": [{
                    "number": 6, "title": "Known default", "url": "u6",
                    "author": {"login": "erin"}, "state": "OPEN", "labels": []
                }]
            }],
            "errors": []
        }));
        assert_eq!(normal["entries"][0]["viewerReviewRequested"], false);
    }

    #[test]
    fn list_stats_route_forwards_refs_and_returns_host_stats() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a fake host port");
        let addr = listener.local_addr().expect("address");
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = Arc::clone(&captured);
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the shim connects");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
            seen.lock().unwrap().push(request.clone());
            let reply = json!({
                "type": "forge_result",
                "ok": true,
                "id": request["id"].clone(),
                "stats": [{
                    "projectId": "p1", "host": "gitlab.example.com",
                    "repository": "acme/api", "number": 5,
                    "additions": 12, "deletions": 4
                }]
            });
            let _ = stream.write_all(format!("{reply}\n").as_bytes());
            let _ = stream.flush();
        });
        let client = TcpStream::connect(addr).expect("connect to the fake host");
        let host = Arc::new(Host::new(&client).expect("a host client"));
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        std::thread::spawn({
            let host = Arc::clone(&host);
            let state = Arc::clone(&state);
            let reader = client.try_clone().expect("clone");
            move || host_reader(BufReader::new(reader), host, state)
        });
        let frames = handle_request(
            "req-stats".into(),
            "pullRequests.listStats".into(),
            json!({"refs": [{
                "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 5
            }]}),
            1,
            &state,
            &host,
        );
        assert_eq!(frames[0]["exit"]["_tag"], "Success", "frames: {frames:?}");
        let stats = frames[0]["exit"]["value"]["stats"].as_array().expect("stats array");
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0]["number"], 5);
        assert_eq!(stats[0]["additions"], 12);
        assert_eq!(stats[0]["deletions"], 4);
        let sent = captured.lock().unwrap();
        assert_eq!(sent[0]["type"], "github_pr_list_stats");
        assert_eq!(sent[0]["refs"][0]["projectId"], "p1");
        assert_eq!(sent[0]["refs"][0]["number"], 5);
    }

    fn fake_host(responder: impl Fn(&Value) -> Value + Send + 'static) -> (Arc<Host>, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fake host port");
        let addr = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept shim connection");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let mut reply = responder(&request);
                reply["id"] = request["id"].clone();
                if stream.write_all(format!("{reply}\n").as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });
        let client = TcpStream::connect(addr).expect("connect fake host");
        let host = Arc::new(Host::new(&client).expect("host client"));
        (host, client)
    }

    #[test]
    fn permission_denied_replies_surface_as_failures_for_stage_unstage_init() {
        let (host, client) = fake_host(|request| {
            json!({
                "type": "git_permission_denied",
                "ok": false,
                "denied": true,
                "phase": "permission",
                "reason": "approval_required",
                "message": format!("Write action for {} requires explicit one-time human approval", request["type"])
            })
        });
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });

        let direct = host.call(json!({"type": "git_stage"}));
        assert!(direct.is_err(), "denial must be an error: {direct:?}");
        assert!(direct.unwrap_err().contains("approval_required"), "reason must be surfaced");

        for (method, operation) in
            [("vcs.stage", "stage"), ("vcs.unstage", "unstage"), ("vcs.init", "init")]
        {
            let frames = handle_request(
                format!("req-{operation}"),
                method.into(),
                json!({"cwd": ".", "paths": ["README.md"]}),
                1,
                &state,
                &host,
            );
            assert_eq!(frames[0]["exit"]["_tag"], "Failure", "{method}: {frames:?}");
            let error = frames[0]["exit"]["cause"][0]["error"].to_string();
            assert!(
                error.contains("approval_required") && error.contains("human approval"),
                "{method} failure must surface reason/message: {error}"
            );
        }
    }

    #[test]
    fn unauthenticated_websocket_cannot_reach_host_and_valid_ticket_upgrades() {
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = Arc::clone(&captured);
        let host_listener = TcpListener::bind("127.0.0.1:0").expect("fake host port");
        let host_addr = host_listener.local_addr().expect("host address");
        std::thread::spawn(move || {
            let (mut stream, _) = host_listener.accept().expect("host accepts shim");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                seen.lock().unwrap().push(request.clone());
                let reply = json!({"type": "pong", "id": request["id"].clone()});
                if stream.write_all(format!("{reply}\n").as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });
        let host_client = TcpStream::connect(host_addr).expect("connect fake host");
        let host = Arc::new(Host::new(&host_client).expect("host client"));
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "shim-token")));
        std::thread::spawn({
            let host = Arc::clone(&host);
            let state = Arc::clone(&state);
            let reader = host_client.try_clone().expect("clone");
            move || host_reader(BufReader::new(reader), host, state)
        });

        let listener = TcpListener::bind("127.0.0.1:0").expect("shim test port");
        let shim_addr = listener.local_addr().expect("shim address");
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&state);
                let host = Arc::clone(&host);
                std::thread::spawn(move || {
                    let _ = handle_http(stream, state, host);
                });
            }
        });

        fn exchange(addr: std::net::SocketAddr, raw: &str) -> String {
            let mut stream = TcpStream::connect(addr).expect("connect shim");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(raw.as_bytes()).unwrap();
            stream.flush().unwrap();
            let mut out = Vec::new();
            let _ = stream.read_to_end(&mut out);
            String::from_utf8_lossy(&out).into_owned()
        }

        let ws_request = |ticket: &str| {
            format!(
                "GET /ws?wsTicket={ticket} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
        };
        let no_ticket = exchange(shim_addr, &ws_request(""));
        assert!(no_ticket.starts_with("HTTP/1.1 401"), "{no_ticket}");
        let bad_ticket = exchange(shim_addr, &ws_request("not-a-ticket"));
        assert!(bad_ticket.starts_with("HTTP/1.1 401"), "{bad_ticket}");
        assert!(captured.lock().unwrap().is_empty(), "unauthenticated WS must not reach host");

        let token_form = "grant_type=token-exchange&subject_token=wrong";
        let bad_login = exchange(
            shim_addr,
            &format!(
                "POST /oauth/token HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
                token_form.len(),
                token_form
            ),
        );
        assert!(bad_login.starts_with("HTTP/1.1 401"), "{bad_login}");
        let good_form = "grant_type=token-exchange&subject_token=shim-token";
        let good_login = exchange(
            shim_addr,
            &format!(
                "POST /oauth/token HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
                good_form.len(),
                good_form
            ),
        );
        assert!(good_login.starts_with("HTTP/1.1 200"), "{good_login}");
        assert!(good_login.contains("access_token"), "{good_login}");

        let no_auth_ticket = exchange(
            shim_addr,
            "POST /api/auth/websocket-ticket HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(no_auth_ticket.starts_with("HTTP/1.1 401"), "{no_auth_ticket}");
        let ticket_reply = exchange(
            shim_addr,
            "POST /api/auth/websocket-ticket HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer shim-token\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(ticket_reply.starts_with("HTTP/1.1 200"), "{ticket_reply}");
        let body = ticket_reply.split("\r\n\r\n").nth(1).unwrap_or("");
        let ticket_value: Value = serde_json::from_str(body).expect("ticket json");
        let ticket = ticket_value["ticket"].as_str().expect("ticket string");
        let upgraded = exchange(shim_addr, &ws_request(ticket));
        assert!(upgraded.starts_with("HTTP/1.1 101"), "{upgraded}");
        let reused = exchange(shim_addr, &ws_request(ticket));
        assert!(reused.starts_with("HTTP/1.1 401"), "one-time ticket must be consumed: {reused}");
        assert!(captured.lock().unwrap().is_empty(), "auth handshake must not call host");
    }

    #[test]
    fn shim_requires_adapter_token_and_verifies_host_auth_reply() {
        assert!(args_request_help(&["--help".into()]));
        assert!(args_request_help(&["-h".into()]));
        assert!(!args_request_help(&["--host-addr".into()]));
        assert!(
            parse_args_from(vec!["--host-addr".into(), "127.0.0.1:1".into()], None, None).is_err()
        );
        let parsed = parse_args_from(
            vec!["--host-addr".into(), "127.0.0.1:1".into()],
            Some("adapter".into()),
            Some("host".into()),
        )
        .unwrap();
        assert_eq!(parsed.host_token, "host");
        assert_eq!(parsed.token, "adapter");
        assert!(resolve_host_token_env(None).is_err());
        assert!(resolve_host_token_env(Some("  ".into())).is_err());
        assert_eq!(resolve_host_token_env(Some(" host-tok ".into())).unwrap(), "host-tok");
        assert!(resolve_adapter_token(None, None).is_err());
        assert!(resolve_adapter_token(Some("  ".into()), Some(String::new())).is_err());
        assert_eq!(resolve_adapter_token(None, Some(" envtok ".into())).unwrap(), "envtok");
        assert_eq!(
            resolve_adapter_token(Some("flagtok".into()), Some("envtok".into())).unwrap(),
            "flagtok"
        );
        assert!(random_hex(32).unwrap().len() == 64);
        assert!(random_hex_from(32, |_| Err("rng failed".into())).is_err());
        assert!(
            random_hex_from(32, |bytes| {
                bytes.fill(0);
                Ok(())
            })
            .is_err()
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let hello = json!({
                "type": "hello",
                "project": { "name": "w", "root": "." },
                "model": "m", "engine": "omo", "threads": []
            });
            let _ = stream.write_all(format!("{hello}\n").as_bytes());
            let _ = stream.flush();
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
            let reply = json!({
                "type": "authenticated",
                "ok": false,
                "error": "invalid token",
                "id": request.get("id").cloned().unwrap_or(Value::Null)
            });
            let _ = stream.write_all(format!("{reply}\n").as_bytes());
            let _ = stream.flush();
        });
        let opts = Opts {
            addr: "127.0.0.1:0".into(),
            host_addr: addr.to_string(),
            token: "adapter-token".into(),
            host_token: "wrong-host-token".into(),
            exit_on_stdin_eof: false,
        };
        let error = run(opts).unwrap_err();
        assert!(error.contains("rejected the host token"), "{error}");
    }

    #[test]
    fn shim_authentication_tolerates_interleaved_event_before_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let hello = json!({
                "type": "hello",
                "project": { "name": "w", "root": "." },
                "model": "m", "engine": "omo", "threads": []
            });
            let _ = stream.write_all(format!("{hello}\n").as_bytes());
            let _ = stream.flush();
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
            let event = json!({
                "type": "projects_updated",
                "projects": [{"id": "p-new", "title": "New", "workspaceRoot": "."}]
            });
            let _ = stream.write_all(format!("{event}\n").as_bytes());
            let reply = json!({
                "type": "authenticated",
                "ok": true,
                "role": "human",
                "actor": "local-owner",
                "id": request.get("id").cloned().unwrap_or(Value::Null)
            });
            let _ = stream.write_all(format!("{reply}\n").as_bytes());
            let _ = stream.flush();
        });
        let client = TcpStream::connect(addr).unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut hello_line = String::new();
        reader.read_line(&mut hello_line).unwrap();
        let hello: Value = serde_json::from_str(hello_line.trim()).unwrap();
        let host = Arc::new(Host::new(&client).unwrap());
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "adapter-token")));
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || host_reader(reader, reader_host, reader_state));
        authenticate_host(&host, "good-token").expect("interleaved event must not break auth");
        let projects = state.lock().unwrap().projects.clone();
        assert!(
            projects.iter().any(|p| p.get("id").and_then(Value::as_str) == Some("p-new")),
            "event before auth reply must be dispatched: {projects:?}"
        );
    }

    #[test]
    fn shim_forwards_approval_ids_and_grant_route() {
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_reply = Arc::clone(&seen);
        let (host, client) = fake_host(move |request| {
            seen_reply.lock().unwrap().push(request.clone());
            match request.get("type").and_then(Value::as_str).unwrap_or("") {
                "git_stage" | "git_unstage" | "git_init" => {
                    json!({"ok": true, "paths": ["README.md"]})
                }
                "git_run_action" => json!({
                    "ok": true,
                    "commitSha": "abc123",
                    "branch": null,
                    "message": "committed",
                    "pushed": false
                }),
                "git_approval_grant" => json!({
                    "ok": true,
                    "type": "git_approval_grant",
                    "approvalId": "git-appr-9",
                    "actor": "dori-bot",
                    "action": "repo.commit"
                }),
                _ => json!({"ok": true}),
            }
        });
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });

        for (method, host_type) in
            [("vcs.stage", "git_stage"), ("vcs.unstage", "git_unstage"), ("vcs.init", "git_init")]
        {
            let frames = handle_request(
                format!("req-{host_type}"),
                method.into(),
                json!({"cwd": ".", "paths": ["README.md"], "approvalId": "appr-vcs"}),
                1,
                &state,
                &host,
            );
            assert_eq!(frames[0]["exit"]["_tag"], "Success", "{method}: {frames:?}");
            let sent = seen
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|req| req["type"] == host_type)
                .cloned()
                .unwrap();
            assert_eq!(sent["approvalId"], "appr-vcs");
        }

        let frames = handle_request(
            "req-commit".into(),
            "git.runStackedAction".into(),
            json!({
                "actionId": "a1",
                "action": "commit",
                "cwd": ".",
                "commitMessage": "m",
                "approvalId": "appr-commit"
            }),
            1,
            &state,
            &host,
        );
        let exit = frames.iter().find(|frame| frame["_tag"] == "Exit").cloned().unwrap();
        assert_eq!(exit["exit"]["_tag"], "Success", "{frames:?}");
        let sent = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|req| req["type"] == "git_run_action")
            .cloned()
            .unwrap();
        assert_eq!(sent["approvalId"], "appr-commit");

        let frames = handle_request(
            "req-grant".into(),
            "git.approvalGrant".into(),
            json!({"grantee": "dori-bot", "cwd": ".", "action": "commit"}),
            1,
            &state,
            &host,
        );
        assert_eq!(frames[0]["exit"]["_tag"], "Success", "{frames:?}");
        assert_eq!(frames[0]["exit"]["value"]["approvalId"], "git-appr-9");
        let sent = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|req| req["type"] == "git_approval_grant")
            .cloned()
            .unwrap();
        assert_eq!(sent["grantee"], "dori-bot");
    }

    #[test]
    fn inbound_pending_reply_does_not_replace_inbound_snapshot() {
        let frames = inbound_result_frames(
            "req-pending",
            Ok(json!({
                "ok": true,
                "pending": true,
                "item": {"id": "in-1", "status": "new"},
                "inbound": [{"id": "in-1", "status": "new"}],
                "unread": 1
            })),
        );
        assert_eq!(frames.len(), 1);
        let value = &frames[0]["exit"]["value"];
        assert_eq!(value["pending"], true);
        assert!(value.get("inbound").is_none(), "{frames:?}");
        assert!(value.get("item").is_none(), "{frames:?}");
    }

    #[test]
    fn host_client_keeps_large_response_and_connection_open() {
        let (host, client) = fake_host(|request| {
            if request.get("type").and_then(Value::as_str) == Some("inbound_list_large") {
                json!({
                    "type": "inbound_list",
                    "inbound": [{"id": "in-1", "text": "x".repeat(2 * 1024 * 1024 + 1024)}]
                })
            } else {
                json!({"type": "pong"})
            }
        });
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });
        let large = host.call(json!({"type": "inbound_list_large"})).unwrap();
        assert!(
            large["inbound"][0]["text"].as_str().unwrap().len() > 2 * 1024 * 1024,
            "shim reads the oversized response intact"
        );
        let pong = host.call(json!({"type": "ping"})).unwrap();
        assert_eq!(pong["type"], "pong", "same shim connection stays open: {pong}");
    }

    #[test]
    fn terminal_resync_signal_refetches_and_delivers_snapshot() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fake host port");
        let addr = listener.local_addr().expect("address");
        let (attach_tx, attach_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("shim connects");
            let resync = json!({
                "type": "terminal_event",
                "threadId": "t1",
                "terminalId": "term1",
                "event": { "type": "resync", "reason": "output_backlog_overflow" },
            });
            let _ = stream.write_all(format!("{resync}\n").as_bytes());
            let _ = stream.flush();
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let mut reply = if request["type"] == "terminal_attach" {
                    let _ = attach_tx.send(request.clone());
                    json!({
                        "type": "terminal_attach",
                        "event": {
                            "type": "snapshot",
                            "snapshot": {"history": "RESYNCED", "sequence": 7, "cols": 80, "rows": 24},
                        },
                    })
                } else {
                    json!({"type": "pong"})
                };
                reply["id"] = request["id"].clone();
                if stream.write_all(format!("{reply}\n").as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });
        let client = TcpStream::connect(addr).expect("connect fake host");
        let host = Arc::new(Host::new(&client).expect("host client"));
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        let (client_tx, client_rx) = mpsc::channel();
        {
            let mut guard = state.lock().unwrap();
            guard.clients.push(ClientEntry {
                id: 9001,
                tx: Some(client_tx),
                subs: vec![Sub {
                    request_id: "req-term".into(),
                    kind: SubKind::Terminal { thread_id: "t1".into(), terminal_id: "term1".into() },
                }],
            });
        }
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });
        let frame = client_rx.recv_timeout(Duration::from_secs(3)).expect("snapshot chunk");
        assert_eq!(frame["requestId"], "req-term");
        assert_eq!(frame["values"][0]["type"], "snapshot", "{frame}");
        assert_eq!(frame["values"][0]["snapshot"]["history"], "RESYNCED", "{frame}");
        let attach = attach_rx.recv_timeout(Duration::from_secs(3)).expect("resync attach call");
        assert_eq!(attach["threadId"], "t1");
        assert_eq!(attach["terminalId"], "term1");
        assert_eq!(attach["resume"], false);
        assert_eq!(attach["restartIfNotRunning"], false);
    }

    #[test]
    fn terminal_resync_buffers_live_output_until_snapshot_delivered() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fake host port");
        let addr = listener.local_addr().expect("address");
        let (attach_tx, attach_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("shim connects");
            let resync = json!({
                "type": "terminal_event",
                "threadId": "t1",
                "terminalId": "term1",
                "event": { "type": "resync", "reason": "output_backlog_overflow" },
            });
            let _ = stream.write_all(format!("{resync}\n").as_bytes());
            let _ = stream.flush();
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let mut reply = if request["type"] == "terminal_attach" {
                    let _ = attach_tx.send(request.clone());
                    let covered = json!({
                        "type": "terminal_event",
                        "threadId": "t1",
                        "terminalId": "term1",
                        "event": { "type": "output", "data": "COVERED", "sequence": 7 },
                    });
                    let live = json!({
                        "type": "terminal_event",
                        "threadId": "t1",
                        "terminalId": "term1",
                        "event": { "type": "output", "data": "LIVE", "sequence": 8 },
                    });
                    let _ = stream.write_all(format!("{covered}\n{live}\n").as_bytes());
                    let _ = stream.flush();
                    json!({
                        "type": "terminal_attach",
                        "event": {
                            "type": "snapshot",
                            "snapshot": {"history": "RESYNCED", "sequence": 7, "cols": 80, "rows": 24},
                        },
                    })
                } else {
                    json!({"type": "pong"})
                };
                reply["id"] = request["id"].clone();
                if stream.write_all(format!("{reply}\n").as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });
        let client = TcpStream::connect(addr).expect("connect fake host");
        let host = Arc::new(Host::new(&client).expect("host client"));
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        let (client_tx, client_rx) = mpsc::channel();
        {
            let mut guard = state.lock().unwrap();
            guard.clients.push(ClientEntry {
                id: 9002,
                tx: Some(client_tx),
                subs: vec![Sub {
                    request_id: "req-term".into(),
                    kind: SubKind::Terminal { thread_id: "t1".into(), terminal_id: "term1".into() },
                }],
            });
        }
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });
        let snapshot = client_rx.recv_timeout(Duration::from_secs(3)).expect("snapshot first");
        assert_eq!(snapshot["requestId"], "req-term");
        assert_eq!(snapshot["values"][0]["type"], "snapshot", "{snapshot}");
        assert_eq!(snapshot["values"][0]["snapshot"]["sequence"], 7, "{snapshot}");
        let live =
            client_rx.recv_timeout(Duration::from_secs(3)).expect("live output after snapshot");
        assert_eq!(live["values"][0]["type"], "output", "{live}");
        assert_eq!(live["values"][0]["sequence"], 8, "{live}");
        assert_eq!(live["values"][0]["data"], "LIVE", "{live}");
        assert!(
            client_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "outputs covered by snapshot sequence are not replayed"
        );
        let attach = attach_rx.recv_timeout(Duration::from_secs(3)).expect("resync attach call");
        assert_eq!(attach["threadId"], "t1");
        assert_eq!(attach["terminalId"], "term1");
    }

    #[test]
    fn host_reader_survives_broadcast_burst_before_response_on_same_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fake host port");
        let addr = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("shim connects");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                for _ in 0..1200 {
                    if stream.write_all(b"{\"type\":\"ignored_burst\"}\n").is_err() {
                        return;
                    }
                }
                let reply = json!({"type": "pong", "id": request["id"].clone()});
                if stream.write_all(format!("{reply}\n").as_bytes()).is_err()
                    || stream.flush().is_err()
                {
                    break;
                }
            }
        });
        let client = TcpStream::connect(addr).expect("connect fake host");
        let host = Arc::new(Host::new(&client).expect("host client"));
        let hello = json!({
            "project": { "name": "workspace", "root": "." },
            "model": "test-model", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        let reader_host = Arc::clone(&host);
        let reader_state = Arc::clone(&state);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });
        for _ in 0..2 {
            let pong = host.call(json!({"type": "ping"})).unwrap();
            assert_eq!(
                pong["type"], "pong",
                "shim stays connected across broadcast bursts: {pong}"
            );
        }
    }

    #[test]
    fn minimal_hello_state_hydrates_after_auth() {
        let minimal = json!({"type": "hello", "host": "helmr-host", "authRequired": true});
        let mut state = ShimState::new(&minimal, "tok");
        assert_eq!(state.default_runtime_mode, "approval-required");
        assert!(state.threads.is_empty());
        state.apply_hello(&json!({
            "type": "hello",
            "project": {"id": "p1", "name": "Proj", "root": "/w"},
            "projects": [{"id": "p1", "title": "Proj", "workspaceRoot": "/w"}],
            "provider": "prov",
            "model": "mod",
            "runtimeMode": "auto",
            "engine": "omo",
            "pid": 7,
            "threads": [{"id": "thr-1", "title": "T", "status": "idle", "updatedAt": 1, "runtimeMode": "full-access"}]
        }));
        assert_eq!(state.default_project_id, "p1");
        assert_eq!(state.project_name, "Proj");
        assert_eq!(state.project_root, "/w");
        assert_eq!(state.model, "mod");
        assert_eq!(state.default_provider, "prov");
        assert_eq!(state.default_runtime_mode, "auto");
        assert!(state.threads.contains_key("thr-1"));
        assert_eq!(state.threads["thr-1"].runtime_mode, "full-access");
        assert_eq!(state.engine, "omo");
        assert_eq!(state.manager_id, "helmr-host-7");
    }

    #[test]
    fn thread_runtime_mode_set_rejects_unknown_modes() {
        let (host, client) = fake_host(|_| json!({"ok": true}));
        let hello = json!({
            "project": {"name": "workspace", "root": "."},
            "model": "m", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "token")));
        let reader_state = Arc::clone(&state);
        let reader_host = Arc::clone(&host);
        std::thread::spawn(move || {
            host_reader(
                BufReader::new(client.try_clone().expect("clone")),
                reader_host,
                reader_state,
            )
        });
        let frames = dispatch_command(
            "set-bad",
            &json!({"type": "thread.runtime-mode.set", "threadId": "t-1", "runtimeMode": "root-shell"}),
            &state,
            &host,
        );
        assert_eq!(frames[0]["exit"]["_tag"], "Failure", "{frames:?}");
        assert!(
            frames[0]["exit"]["cause"][0]["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("unsupported runtimeMode"),
            "{frames:?}"
        );
        assert!(state.lock().unwrap().threads.get("t-1").is_none());
    }

    #[test]
    fn http_data_routes_require_loopback_headers_bearer_auth_and_raster_magic() {
        type Stored = HashMap<String, (String, String, Vec<u8>)>;
        let stored: Arc<Mutex<Stored>> = Arc::new(Mutex::new(HashMap::new()));
        let stored_host = Arc::clone(&stored);
        let (host, host_client) = fake_host(move |request| {
            match request.get("type").and_then(Value::as_str).unwrap_or("") {
                "attachment_put" => {
                    let id = request["attachmentId"].as_str().unwrap_or("").to_string();
                    let name = request["name"].as_str().unwrap_or("image").to_string();
                    let mime = request["mimeType"].as_str().unwrap_or("").to_string();
                    let bytes = base64_decode(request["dataBase64"].as_str().unwrap_or(""))
                        .unwrap_or_default();
                    stored_host.lock().unwrap().insert(id, (name, mime, bytes));
                    json!({"ok": true})
                }
                "attachment_get" => {
                    let id = request["attachmentId"].as_str().unwrap_or("");
                    match stored_host.lock().unwrap().get(id) {
                        Some((name, mime, bytes)) => json!({
                            "ok": true,
                            "attachmentId": id,
                            "name": name,
                            "mimeType": mime,
                            "dataBase64": base64_encode(bytes),
                        }),
                        None => json!({"ok": false, "error": "not found"}),
                    }
                }
                "github_pr_diff" => json!({
                    "ok": true,
                    "patch": "diff --git a/x b/x\n",
                    "truncated": false,
                    "nextCursor": null,
                    "withheldFilesReadable": false,
                    "withheldPaths": [],
                }),
                _ => json!({"ok": true}),
            }
        });
        let hello = json!({
            "project": {"name": "workspace", "root": "."},
            "model": "m", "engine": "omo", "threads": []
        });
        let state = Arc::new(Mutex::new(ShimState::new(&hello, "shim-token")));
        {
            let reader_state = Arc::clone(&state);
            let reader_host = Arc::clone(&host);
            std::thread::spawn(move || {
                host_reader(
                    BufReader::new(host_client.try_clone().expect("clone")),
                    reader_host,
                    reader_state,
                )
            });
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("shim test port");
        let shim_addr = listener.local_addr().expect("shim address");
        let server_state = Arc::clone(&state);
        let server_host = Arc::clone(&host);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&server_state);
                let host = Arc::clone(&server_host);
                std::thread::spawn(move || {
                    let _ = handle_http(stream, state, host);
                });
            }
        });

        fn exchange_bytes(addr: std::net::SocketAddr, raw: &str) -> Vec<u8> {
            let mut stream = TcpStream::connect(addr).expect("connect shim");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(raw.as_bytes()).unwrap();
            stream.flush().unwrap();
            let mut out = Vec::new();
            let _ = stream.read_to_end(&mut out);
            out
        }
        fn exchange(addr: std::net::SocketAddr, raw: &str) -> String {
            String::from_utf8_lossy(&exchange_bytes(addr, raw)).into_owned()
        }
        let port = shim_addr.port();
        let loopback_host = format!("127.0.0.1:{port}");
        let loopback_origin = format!("http://localhost:{port}");
        let request = |method: &str, path: &str, extra: &str| {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {loopback_host}\r\n{extra}Content-Length: 0\r\n\r\n"
            )
        };

        let bad_host = exchange(
            shim_addr,
            "GET /.well-known/t3/environment HTTP/1.1\r\nHost: evil.example\r\n\r\n",
        );
        assert!(bad_host.starts_with("HTTP/1.1 400"), "{bad_host}");
        let missing_host = exchange(shim_addr, "GET /.well-known/t3/environment HTTP/1.1\r\n\r\n");
        assert!(missing_host.starts_with("HTTP/1.1 400"), "{missing_host}");
        let bad_origin = exchange(
            shim_addr,
            &format!(
                "GET /.well-known/t3/environment HTTP/1.1\r\nHost: localhost\r\nOrigin: http://evil.example\r\n\r\n"
            ),
        );
        assert!(bad_origin.starts_with("HTTP/1.1 403"), "{bad_origin}");
        let good_env = exchange(
            shim_addr,
            &format!(
                "GET /.well-known/t3/environment HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {loopback_origin}\r\n\r\n"
            ),
        );
        assert!(good_env.starts_with("HTTP/1.1 200"), "{good_env}");
        assert!(good_env.contains("X-Content-Type-Options: nosniff"), "{good_env}");
        assert!(good_env.contains("Content-Security-Policy:"), "{good_env}");
        let bad_ws_host = exchange(
            shim_addr,
            "GET /ws?wsTicket=x HTTP/1.1\r\nHost: evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        );
        assert!(bad_ws_host.starts_with("HTTP/1.1 400"), "{bad_ws_host}");

        let history_path = "/api/orchestration/threads/t-1/history";
        let history_unauth = exchange(shim_addr, &request("GET", history_path, ""));
        assert!(history_unauth.starts_with("HTTP/1.1 401"), "{history_unauth}");
        assert!(history_unauth.contains("WWW-Authenticate: Bearer"), "{history_unauth}");
        let history_wrong =
            exchange(shim_addr, &request("GET", history_path, "Authorization: Bearer wrong\r\n"));
        assert!(history_wrong.starts_with("HTTP/1.1 401"), "{history_wrong}");
        let history_ok = exchange(
            shim_addr,
            &request("GET", history_path, "Authorization: Bearer shim-token\r\n"),
        );
        assert!(history_ok.starts_with("HTTP/1.1 200"), "{history_ok}");
        assert!(history_ok.contains("X-Content-Type-Options: nosniff"), "{history_ok}");
        assert!(history_ok.contains("Content-Security-Policy:"), "{history_ok}");
        assert!(history_ok.contains("\"items\""), "{history_ok}");

        let diff_body = "{}";
        let diff_request = |auth: &str| {
            format!(
                "POST /api/pull-requests/diff HTTP/1.1\r\nHost: {loopback_host}\r\n{auth}Content-Length: {}\r\n\r\n{diff_body}",
                diff_body.len()
            )
        };
        let diff_unauth = exchange(shim_addr, &diff_request(""));
        assert!(diff_unauth.starts_with("HTTP/1.1 401"), "{diff_unauth}");
        let diff_wrong = exchange(shim_addr, &diff_request("Authorization: Bearer wrong\r\n"));
        assert!(diff_wrong.starts_with("HTTP/1.1 401"), "{diff_wrong}");
        let diff_ok = exchange(shim_addr, &diff_request("Authorization: Bearer shim-token\r\n"));
        assert!(diff_ok.starts_with("HTTP/1.1 200"), "{diff_ok}");
        assert!(diff_ok.contains("diff --git a/x b/x"), "{diff_ok}");
        assert!(diff_ok.contains("X-Content-Type-Options: nosniff"), "{diff_ok}");

        let create = |name: &str, mime: &str| {
            handle_request(
                format!("create-{name}"),
                "attachments.createUploadUrl".into(),
                json!({"type": "image", "mimeType": mime, "name": name, "sizeBytes": 8}),
                1,
                &state,
                &host,
            )
        };
        let frames = create("shot\".png", "image/png");
        assert_eq!(frames[0]["exit"]["_tag"], "Success", "{frames:?}");
        let attachment_id =
            frames[0]["exit"]["value"]["attachmentId"].as_str().expect("attachment id").to_string();
        assert!(attachment_id.starts_with("att-"), "{attachment_id}");
        let suffix = &attachment_id[4..];
        assert_eq!(suffix.len(), 32, "{attachment_id}");
        assert!(suffix.chars().all(|ch| ch.is_ascii_hexdigit()), "{attachment_id}");
        let second = create("two.png", "image/png");
        let second_id = second[0]["exit"]["value"]["attachmentId"].as_str().unwrap();
        assert_ne!(
            attachment_id, second_id,
            "attachment ids must not be timestamp/counter guesses"
        );
        let svg = create("x.svg", "image/svg+xml");
        assert_eq!(svg[0]["exit"]["_tag"], "Failure", "{svg:?}");
        let file = handle_request(
            "create-file".into(),
            "attachments.createUploadUrl".into(),
            json!({"type": "file", "mimeType": "image/png", "name": "x.bin", "sizeBytes": 8}),
            1,
            &state,
            &host,
        );
        assert_eq!(file[0]["exit"]["_tag"], "Failure", "{file:?}");

        let png: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let upload_path = format!("/helmr/attachments/{attachment_id}/upload");
        let upload_request = |auth: &str, body: &[u8]| {
            let mut raw = format!(
                "POST {upload_path} HTTP/1.1\r\nHost: {loopback_host}\r\n{auth}Content-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes();
            raw.extend_from_slice(body);
            raw
        };
        fn exchange_raw(addr: std::net::SocketAddr, raw: &[u8]) -> String {
            let mut stream = TcpStream::connect(addr).expect("connect shim");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(raw).unwrap();
            stream.flush().unwrap();
            let mut out = Vec::new();
            let _ = stream.read_to_end(&mut out);
            String::from_utf8_lossy(&out).into_owned()
        }
        let upload_unauth = exchange_raw(shim_addr, &upload_request("", &png));
        assert!(upload_unauth.starts_with("HTTP/1.1 401"), "{upload_unauth}");
        let upload_wrong =
            exchange_raw(shim_addr, &upload_request("Authorization: Bearer wrong\r\n", &png));
        assert!(upload_wrong.starts_with("HTTP/1.1 401"), "{upload_wrong}");
        let upload_bad_magic = exchange_raw(
            shim_addr,
            &upload_request("Authorization: Bearer shim-token\r\n", b"<svg></svg>"),
        );
        assert!(upload_bad_magic.starts_with("HTTP/1.1 415"), "{upload_bad_magic}");
        assert!(
            stored.lock().unwrap().get(&attachment_id).is_none(),
            "bad magic must never reach the host"
        );
        let upload_ok =
            exchange_raw(shim_addr, &upload_request("Authorization: Bearer shim-token\r\n", &png));
        assert!(upload_ok.starts_with("HTTP/1.1 200"), "{upload_ok}");
        let stored_bytes = stored
            .lock()
            .unwrap()
            .get(&attachment_id)
            .map(|(_, mime, bytes)| (mime.clone(), bytes.clone()))
            .expect("upload reached host");
        assert_eq!(stored_bytes.0, "image/png");
        assert_eq!(stored_bytes.1, png.to_vec());

        let content_path = format!("/helmr/attachments/{attachment_id}/content");
        let content_unauth = exchange(shim_addr, &request("GET", &content_path, ""));
        assert!(content_unauth.starts_with("HTTP/1.1 401"), "{content_unauth}");
        let content_wrong =
            exchange(shim_addr, &request("GET", &content_path, "Authorization: Bearer wrong\r\n"));
        assert!(content_wrong.starts_with("HTTP/1.1 401"), "{content_wrong}");
        let content_bytes = exchange_bytes(
            shim_addr,
            &request("GET", &content_path, "Authorization: Bearer shim-token\r\n"),
        );
        let split = content_bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("response header separator");
        let content_head = String::from_utf8_lossy(&content_bytes[..split]);
        assert!(content_head.starts_with("HTTP/1.1 200"), "{content_head}");
        assert!(content_head.contains("Content-Type: image/png"), "{content_head}");
        assert!(content_head.contains("X-Content-Type-Options: nosniff"), "{content_head}");
        assert!(content_head.contains("Content-Security-Policy:"), "{content_head}");
        assert!(
            content_head.contains("Content-Disposition: inline; filename=\"shot_.png\""),
            "{content_head}"
        );
        assert_eq!(&content_bytes[split + 4..], &png);
    }
}
