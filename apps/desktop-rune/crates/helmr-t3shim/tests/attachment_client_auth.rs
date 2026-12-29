use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rune::{AppSpec, Env};
use serde_json::{Value, json};
use t3_core::intent::Connected;
use t3_core::{App, Environment, EnvironmentId, ThreadRef, session::Session};

const HOME: &str = "local";
const ADAPTER_TOKEN: &str = "shim-adapter-token";

fn thread() -> ThreadRef {
    ThreadRef { environment: HOME.into(), thread: "shim-thread".into() }
}

struct ShimGuard(Child);

impl Drop for ShimGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct HostState {
    stored: Option<(String, String, Vec<u8>)>,
    attachment_puts: usize,
    attachment_gets: usize,
}

fn b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (a << 16) | (b << 8) | c;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 63) as usize] as char } else { '=' });
    }
    out
}

fn b64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        } as u32;
        acc = (acc << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn start_fake_host() -> (String, Arc<Mutex<HostState>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fake host bind");
    let addr = listener.local_addr().unwrap().to_string();
    let state = Arc::new(Mutex::new(HostState::default()));
    let host_state = Arc::clone(&state);
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("shim connects to fake host");
        let reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut writer: TcpStream = stream;
        let _ = writer
            .write_all(b"{\"type\":\"hello\",\"host\":\"helmr-host\",\"authRequired\":true}\n");
        let _ = writer.flush();
        for line in reader.lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(request) = serde_json::from_str::<Value>(&line) else { continue };
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let kind = request.get("type").and_then(Value::as_str).unwrap_or("");
            let mut reply = match kind {
                "authenticate" => {
                    json!({"type":"authenticated","ok":true,"role":"human","actor":"local-owner"})
                }
                "hello" => json!({
                    "type":"hello","engine":"omo","engineLabel":"OmO",
                    "project":{"id":"p","name":"workspace","root":"."},
                    "projects":[{"id":"p","title":"workspace","workspaceRoot":"."}],
                    "provider":"p","model":"m","runtimeMode":"approval-required",
                    "defaultThreadEnvMode":"local","projectSettingsOverrides":{},"threads":[]
                }),
                "attachment_put" => {
                    let name = request["name"].as_str().unwrap_or("image").to_string();
                    let mime = request["mimeType"].as_str().unwrap_or("image/png").to_string();
                    let bytes = b64_decode(request["dataBase64"].as_str().unwrap_or(""));
                    let mut held = host_state.lock().unwrap();
                    held.attachment_puts += 1;
                    held.stored = Some((name, mime, bytes));
                    json!({"type":"attachment_result","ok":true,"attachmentId":request["attachmentId"].clone()})
                }
                "attachment_get" => {
                    let mut held = host_state.lock().unwrap();
                    held.attachment_gets += 1;
                    match &held.stored {
                        Some((name, mime, bytes)) => json!({
                            "ok":true,
                            "attachmentId":request["attachmentId"].clone(),
                            "name":name,
                            "mimeType":mime,
                            "sizeBytes":bytes.len(),
                            "dataBase64":b64_encode(bytes)
                        }),
                        None => json!({"ok":false,"error":"not found"}),
                    }
                }
                _ => json!({"ok":true}),
            };
            if !id.is_null() {
                reply["id"] = id;
            }
            let mut out = reply.to_string();
            out.push('\n');
            if writer.write_all(out.as_bytes()).and_then(|_| writer.flush()).is_err() {
                break;
            }
        }
    });
    (addr, state)
}

fn start_shim(host_addr: &str) -> (ShimGuard, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_helmr-t3shim"));
    command
        .args(["--host-addr", host_addr, "--addr", "127.0.0.1:0", "--token", ADAPTER_TOKEN])
        .env("HELMR_HOST_TOKEN", "shim-host-token")
        .env("HELMR_T3_TOKEN", ADAPTER_TOKEN)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().expect("spawn helmr-t3shim");
    let stdout = child.stdout.take().expect("shim stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some((_, url)) = line.split_once("listening on ") {
                let _ = tx.send(url.trim().to_string());
                break;
            }
        }
    });
    let url = rx.recv_timeout(Duration::from_secs(20)).expect("shim reported its listen url");
    (ShimGuard(child), url)
}

fn pump(runtime: &mut rune::Runtime<App>, what: &str, ready: impl Fn(&App) -> bool) {
    let started = Instant::now();
    while !ready(&runtime.state) {
        assert!(started.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        runtime.frame(0.004);
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
fn real_attachment_client_uploads_and_fetches_content_through_shim_auth() {
    let (host_addr, host_state) = start_fake_host();
    let (_shim, shim_url) = start_shim(&host_addr);
    let folder = std::env::temp_dir().join(format!("helmr-shim-client-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    let prefs = folder.join("prefs");
    fs::create_dir_all(&prefs).unwrap();

    let session = Session::sign_in(&shim_url, ADAPTER_TOKEN).expect("shim sign-in");
    let client = session.connect(|_| {}).expect("shim websocket");
    let picture = folder.join("picture.png");
    let pixels = vec![180u8; 16 * 16 * 4];
    fs::write(&picture, rune::image::encode_png_rgba8(16, 16, &pixels).unwrap()).unwrap();

    let app = rune::App::new(AppSpec::new(
        "shim attachment client",
        (640.0, 200.0),
        App::default,
        |app, cx| t3_attachments::strip(app, cx, &thread()),
    ));
    let handle = app.handle();
    let mut runtime = app.headless_runtime((640.0, 200.0), Env::default());
    runtime.state.handle = Some(handle.clone());
    t3_ui::register(&mut runtime.state);
    t3_prefs::register_in(&mut runtime.state, &prefs);
    t3_store::register(&mut runtime.state);
    t3_attachments::register(&mut runtime.state);
    let home = EnvironmentId::from(HOME);
    runtime.state.environments.insert(
        home.clone(),
        Environment {
            label: "Shim".into(),
            http_base: shim_url.clone(),
            access_token: session.access_token.clone(),
            client,
        },
    );
    let home_for_emit = home.clone();
    handle.update(move |app, tx| app.emit(tx, Connected(home_for_emit)));
    pump(&mut runtime, "connected", |app| app.environments.contains_key(HOME));

    let picture_for_attach = picture.clone();
    handle.update(move |app, tx| {
        t3_attachments::attach_files(app, tx, &thread(), vec![picture_for_attach.clone()]);
    });
    pump(&mut runtime, "upload", |app| {
        t3_attachments::count(app, &thread()) == 1
            && t3_attachments::block_reason(app, &thread()).is_none()
    });

    let (result_tx, rx) = mpsc::channel();
    handle.update(move |app, tx| {
        let _ = result_tx.send(t3_attachments::take(app, tx, &thread()));
    });
    runtime.frame(0.004);
    let taken =
        rx.recv_timeout(Duration::from_secs(5)).expect("take result").expect("upload finished");
    assert_eq!(taken.len(), 1);
    {
        let held = host_state.lock().unwrap();
        assert_eq!(held.attachment_puts, 1, "real client upload must reach the host");
        let (_, mime, bytes) = held.stored.as_ref().expect("host stored the uploaded image");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, &fs::read(&picture).unwrap());
    }

    let app2 = rune::App::new(AppSpec::new(
        "shim attachment content client",
        (640.0, 200.0),
        App::default,
        |app, cx| t3_attachments::strip(app, cx, &thread()),
    ));
    let handle2 = app2.handle();
    let mut runtime2 = app2.headless_runtime((640.0, 200.0), Env::default());
    runtime2.state.handle = Some(handle2.clone());
    t3_ui::register(&mut runtime2.state);
    t3_prefs::register_in(&mut runtime2.state, &prefs);
    t3_store::register(&mut runtime2.state);
    t3_attachments::register(&mut runtime2.state);
    let home2 = EnvironmentId::from(HOME);
    runtime2.state.environments.insert(
        home2.clone(),
        Environment {
            label: "Shim".into(),
            http_base: shim_url.clone(),
            access_token: session.access_token.clone(),
            client: session.connect(|_| {}).expect("shim websocket for content"),
        },
    );
    let home2_for_emit = home2.clone();
    handle2.update(move |app, tx| app.emit(tx, Connected(home2_for_emit)));
    pump(&mut runtime2, "content client connected", |app| app.environments.contains_key(HOME));

    let files_back = taken.clone();
    handle2.update(move |app, tx| t3_attachments::put_back(app, tx, &thread(), files_back));
    pump(&mut runtime2, "content fetch", |_| host_state.lock().unwrap().attachment_gets >= 2);
    let gets = host_state.lock().unwrap().attachment_gets;
    assert!(gets >= 2, "real client content fetch must authenticate through the shim: gets={gets}");

    drop(runtime2);
    drop(runtime);
    let _ = fs::remove_dir_all(&folder);
}
