//! The card in its states: `SCENE=secret cargo run -p t3-requests --example requests-scene -- --snap a.png`.
//! Scenes are `asking`, `secret` and `link`, plus `hooks`, `file`, `preview`, `key`, `child` and
//! `review`, which run against a stand-in server in this process. It prints what it is sent, and
//! refuses it when `FAIL` is set. `LATE` holds the request back for 1.5 s. Those need
//! `--realtime`. `SCENE=review` is the versioned design-review card with synthetic shots; `STALE=1`
//! makes the first submit fail as stale and sends the card again at `v3`. `T3_MODE=light` draws
//! it on the light theme.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

use rune::{Cx, El, TextEdit, Tx, col, el};
use serde_json::{Value, json};
use t3_core::intent::Connected;
use t3_core::{App, Environment, ThreadRef};
use t3_store::Item;
use tungstenite::{Message, WebSocket};

struct Scene {
    thread: ThreadRef,
    items: Vec<Arc<Item>>,
    message: TextEdit,
}

fn main() {
    let size = if std::env::var("SCENE").is_ok_and(|scene| scene == "review") {
        (780.0, 1800.0)
    } else {
        (760.0, 1000.0)
    };
    t3_core::demo::run("Requests", size, setup, view);
}

fn setup(app: &mut App) {
    t3_prefs::register(app);
    t3_ui::register(app);
    t3_store::register(app);
    t3_timeline_user::register(app);
    t3_requests::register(app);
    if std::env::var("T3_MODE").is_ok_and(|mode| mode == "light") {
        use t3_settings_appearance::library::{Mode, set_mode};
        t3_settings_appearance::register(app);
        set_mode(app, &mut Tx::default(), Mode::Light);
    }
    let shown = t3_store::fixtures::fill(app);
    let scene = std::env::var("SCENE").unwrap_or_default();
    if ["hooks", "file", "preview", "key", "child", "review"].contains(&scene.as_str()) {
        let thread = connect(app, scene);
        app.insert(Scene { thread, items: Vec::new(), message: TextEdit::default() });
        return;
    }
    let items = match scene.as_str() {
        "secret" => vec![
            json!({
                "id": "s1", "type": "secret_request", "label": "STRIPE_API_KEY",
                "reason": "The billing tests call Stripe's test mode, which needs a restricted key.",
                "url": "https://dashboard.stripe.com/test/apikeys", "fields": [],
                "secretStatus": "pending",
            }),
            json!({
                "id": "s2", "type": "secret_request", "label": "Database login", "delivery": "file",
                "reason": "The export runs against the reporting replica.", "secretStatus": "pending",
                "fields": [
                    { "name": "user", "label": "User", "secret": false, "placeholder": "readonly" },
                    { "name": "password", "label": "Password" },
                    { "name": "ca", "label": "Certificate", "optional": true },
                ],
            }),
        ],
        "link" => vec![
            json!({
                "id": "l1", "type": "link_request", "linkStatus": "pending", "hint": "studio",
                "reason": "The iOS build has to run on a Mac, and this machine runs Linux.",
            }),
            json!({
                "id": "l2", "type": "link_request", "linkStatus": "pending",
                "url": "https://studio.tail1234.ts.net/pair", "requestedAccess": "auto",
                "reason": "The build cache lives there.",
            }),
        ],
        _ => Vec::new(),
    };
    let items = items.into_iter().filter_map(item).collect();
    app.insert(Scene { thread: shown.asking, items, message: TextEdit::default() });
}

fn item(mut fields: Value) -> Option<Arc<Item>> {
    fields["threadId"] = "asking".into();
    fields["status"] = "waiting".into();
    Item::from_wire(fields).map(Arc::new)
}

/// Stands where the composer would be until something waits.
fn composer(app: &App) -> El {
    t3_ui::text_area(&app.get::<Scene>().message, "Message", 1, 5)
        .on_edit(|app: &mut App| &mut app.get_mut::<Scene>().message)
        .build(&app.kit)
        .key("composer")
}

fn view(app: &App, cx: &mut Cx<App>) -> El {
    let scene = app.get::<Scene>();
    let column = col().w_full().max_w(720.0).gap(16.0);
    let content = if scene.items.is_empty() {
        let waiting = t3_requests::waiting(app, &scene.thread);
        let card = t3_requests::card(app, cx, &scene.thread);
        column.child(card).children((!waiting).then(|| composer(app)))
    } else {
        let cards = scene.items.iter().filter_map(|item| {
            let card = t3_requests::item_card(app, &scene.thread, item)?;
            Some(t3_ui::card(app).child(card))
        });
        column.children(cards.collect::<Vec<_>>())
    };
    if std::env::var("SCENE").is_ok_and(|scene| scene == "review") {
        return col().w_full().h_full().padding(16.0).items_center().child(content);
    }
    col().w_full().h_full().padding(16.0).items_center().child(el().grow(1.0)).child(content)
}

fn connect(app: &mut App, scene: String) -> ThreadRef {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let url = format!("ws://{}/ws", listener.local_addr().expect("an address"));
    let pictures = (scene == "review").then(picture_server);
    std::thread::spawn(move || {
        let stream = listener.accept().expect("the app connects").0;
        serve(tungstenite::accept(stream).expect("a WebSocket"), &scene, pictures);
    });
    let client = t3_rpc::Client::connect(&url, |_| {}).expect("the stand-in server is up");
    let connected = Environment {
        label: "This computer".into(),
        http_base: String::new(),
        access_token: String::new(),
        client,
    };
    let thread = ThreadRef { environment: "stand-in".into(), thread: "parent".into() };
    // Opened before the server is known, so that `Connected` makes the only subscription.
    t3_store::open_thread(app, &thread);
    app.environments.insert(thread.environment.clone(), connected);
    let (handle, id) = (app.handle.clone().expect("a handle"), thread.environment.clone());
    handle.update(move |app: &mut App, tx: &mut Tx| app.emit(tx, Connected(id)));
    thread
}

fn serve(mut socket: WebSocket<TcpStream>, scene: &str, pictures: Option<String>) {
    let mut open: HashMap<String, Value> = HashMap::new();
    let mut answered = false;
    let mut version = std::env::var("CARD_VERSION").unwrap_or_else(|_| "v2".into());
    let mut stale_once = std::env::var_os("STALE").is_some();
    let base = pictures.unwrap_or_default();
    while let Ok(message) = socket.read() {
        let Message::Text(frame) = message else { continue };
        let request: Value = serde_json::from_str(&frame).expect("JSON");
        if request["_tag"] != "Request" {
            continue;
        }
        let id = &request["id"];
        let mut send = |message: Value| {
            let _ = socket.send(Message::text(message.to_string()));
        };
        let chunk =
            |id: &Value, it: Value| json!({ "_tag": "Chunk", "requestId": id, "values": [it] });
        match request["tag"].as_str().unwrap_or_default() {
            "orchestration.subscribeShell" => {
                let threads = json!([shell("parent", scene), shell("child", scene)]);
                let snapshot = json!({ "snapshotSequence": 1, "projects": [], "threads": threads });
                send(chunk(id, json!({ "kind": "snapshot", "snapshot": snapshot })));
            }
            "orchestration.subscribeThread" => {
                let thread = request["payload"]["threadId"].as_str().unwrap_or_default().to_owned();
                if std::env::var_os("LATE").is_some() {
                    send(chunk(id, projection(&thread, "", false, &base, &version)));
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                }
                send(chunk(id, projection(&thread, scene, answered, &base, &version)));
                open.insert(thread, id.clone());
            }
            tag if tag.starts_with("subscribe") => {}
            tag => {
                eprintln!("SENT {tag} {}", request["payload"]);
                std::thread::sleep(std::time::Duration::from_millis(150));
                let refused = std::env::var_os("FAIL").is_some();
                if scene == "review" && !refused {
                    let payload = &request["payload"];
                    eprintln!("REVIEW submit {payload}");
                    let written = payload["answers"]
                        .as_object()
                        .and_then(|map| map.values().next())
                        .and_then(|value| value.get("version"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if stale_once {
                        stale_once = false;
                        let next = "v3";
                        let error = json!({ "_tag": "Refused", "message": format!(
                            "stale review card: this card is at version {next}, but the answer was written for {}",
                            if written.is_empty() { "an older version" } else { &written }
                        ) });
                        send(
                            json!({ "_tag": "Exit", "requestId": id, "exit": { "_tag": "Failure", "cause": [{ "_tag": "Fail", "error": error }] } }),
                        );
                        version = next.to_string();
                        for (thread, sub) in &open {
                            send(chunk(sub, projection(thread, scene, answered, &base, &version)));
                        }
                        continue;
                    }
                    if !answered {
                        answered = true;
                        send(
                            json!({ "_tag": "Exit", "requestId": id, "exit": { "_tag": "Success", "value": { "sequence": 2 } } }),
                        );
                        for (thread, sub) in &open {
                            send(chunk(sub, projection(thread, scene, answered, &base, &version)));
                        }
                        continue;
                    }
                }
                let exit = if refused {
                    let error = json!({ "_tag": "Refused", "message": "The agent has moved on." });
                    json!({ "_tag": "Failure", "cause": [{ "_tag": "Fail", "error": error }] })
                } else {
                    json!({ "_tag": "Success", "value": { "sequence": 2 } })
                };
                send(json!({ "_tag": "Exit", "requestId": id, "exit": exit }));
                if !refused && !answered {
                    answered = true;
                    for (thread, id) in &open {
                        send(chunk(id, projection(thread, scene, true, &base, &version)));
                    }
                }
            }
        }
    }
}

fn shell(id: &str, scene: &str) -> Value {
    let child = id == "child";
    let request = json!({ "id": "r1", "kind": "command", "createdAt": AT });
    json!({
        "id": id, "projectId": "p", "createdAt": AT, "updatedAt": AT, "status": "running",
        "title": if child { "Check the billing tests" } else { "Fix the billing export" },
        "modelSelection": { "instanceId": "codex", "model": "gpt" },
        "lineage": { "rootThreadId": "parent", "parentThreadId": child.then_some("parent") },
        "pendingRuntimeRequest": (child && scene == "child").then_some(request),
    })
}

const AT: &str = "2026-01-01T09:00:00.000Z";

fn projection(thread: &str, scene: &str, answered: bool, base: &str, version: &str) -> Value {
    let mut fields = match (thread, scene) {
        ("child", "child") => json!({
            "requestKind": "command", "prompt": "rm -rf target && cargo test -p billing",
        }),
        ("parent", "hooks") => json!({
            "requestKind": "command", "prompt": "git push",
            "pushHooks": {
                "branch": "fix/export", "files": [".husky/pre-push"],
                "commands": [{ "name": "hook.lint.command", "command": "bun run lint --max-warnings 0" }],
            },
        }),
        ("parent", "file") => json!({
            "requestKind": "file-change", "prompt": "src/billing/export.ts\nsrc/billing/\u{202e}total.ts",
            "fullAccessOverride": "ask_rule",
            "options": [
                { "decision": "decline", "label": "No" },
                { "decision": "accept", "label": "Yes" },
                { "decision": "acceptForSession", "label": "Always", "scope": "project",
                  "warning": "Also covers files outside this folder" },
            ],
        }),
        ("parent", "preview") => json!({
            "questions": [
                { "id": "q1", "header": "Layout", "question": "Which layout reads best?", "options": [
                    { "label": "Table", "description": "One row each", "value": "table",
                      "preview": "| Month | Total |\n| --- | ---: |\n| May | 1,204 |" },
                    { "label": "Lines", "description": "", "value": "lines",
                      "preview": "```ts\nprint(month, total);\n```" },
                ] },
                { "id": "q2", "header": "Name", "question": "What should the file be called?", "options": [] },
            ],
        }),
        ("parent", "key") => json!({
            "label": "STRIPE_API_KEY", "reason": "The billing tests need a restricted key.",
            "fields": [], "secretStatus": "pending",
        }),
        ("parent", "review") => json!({
            "questions": [{
                "id": "design",
                "header": "Design review",
                "question": "Compare account picker designs",
                "version": version,
                "multiSelect": true,
                "allowCustomAnswer": true,
                "options": [
                    { "label": "A. Auto account", "description": "One suggested account, filled in by default",
                      "value": "A", "recommended": true,
                      "shots": [
                        { "id": "a-desktop", "group": "Desktop", "label": "A desktop", "caption": "1440\u{d7}900",
                          "url": format!("{base}/a-desktop.png"),
                          "alt": "Auto account desktop mock with one suggested account" },
                        { "id": "a-mobile", "group": "Mobile", "label": "A mobile", "caption": "390\u{d7}844",
                          "url": format!("{base}/a-mobile.png") }
                      ] },
                    { "label": "B. One picker", "description": "A single picker for every account",
                      "value": "B",
                      "shots": [
                        { "id": "b-light", "group": "Light", "label": "B light", "caption": "1440\u{d7}900",
                          "url": format!("{base}/b-light.png") },
                        { "id": "b-dark", "group": "Dark", "label": "B dark", "caption": "1440\u{d7}900",
                          "url": format!("{base}/b-dark.png") }
                      ] },
                    { "label": "C. Account pools", "description": "Grouped accounts sharing one pool",
                      "value": "C",
                      "shots": [
                        { "id": "c-desktop", "group": "Desktop", "label": "C desktop", "caption": "1440\u{d7}900",
                          "url": format!("{base}/c-desktop.png") },
                        { "id": "c-missing", "group": "Desktop", "label": "C updated", "caption": "missing asset",
                          "url": format!("{base}/c-missing.png") }
                      ] },
                    { "label": "D. Moving mid-thread", "description": "Reference only: keeps the dialog open",
                      "value": "D", "reference": true }
                ]
            }]
        }),
        _ => Value::Null,
    };
    let (item, kind) = match scene {
        "preview" | "review" => ("user_input_request", "user_input"),
        "key" => ("secret_request", ""),
        _ => ("approval_request", "command"),
    };
    let mut items = Vec::new();
    let mut requests = Vec::new();
    if fields.is_object() && !answered {
        for (key, value) in
            [("id", "i1"), ("type", item), ("requestId", "r1"), ("status", "waiting")]
        {
            fields[key] = value.into();
        }
        fields["threadId"] = thread.into();
        items.push(fields);
        if !kind.is_empty() {
            requests.push(json!({
                "id": "r1", "nodeId": "n", "kind": kind, "status": "pending", "createdAt": AT,
                "responseCapability": { "type": "live" },
            }));
        }
    }
    let rows = items
        .iter()
        .map(|it| json!({ "item": it, "visibility": "local", "sourceThreadId": thread }));
    let rows: Vec<Value> = rows.collect();
    let settings = json!({
        "id": thread, "projectId": "p", "title": thread, "createdAt": AT, "updatedAt": AT,
        "modelSelection": { "instanceId": "codex", "model": "gpt" },
        "lineage": { "rootThreadId": "parent" },
    });
    json!({
        "kind": "snapshot", "snapshotSequence": if answered { 3 } else { 1 },
        "projection": {
            "thread": settings, "updatedAt": AT, "visibleTurnItems": rows, "turnItems": items,
            "messages": [], "runs": [], "runtimeRequests": requests,
        },
    })
}

/// Synthetic mock screenshots for the review card's shots, served over loopback HTTP with real
/// PNG bytes. Unknown names answer 404 so a missing asset can be seen in the card and viewer.
fn picture_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    std::thread::spawn(move || {
        let shots: Vec<(&'static str, u32, u32, u8)> = vec![
            ("a-desktop", 640, 400, 0),
            ("a-mobile", 320, 560, 2),
            ("b-light", 640, 400, 4),
            ("b-dark", 640, 400, 1),
            ("c-desktop", 640, 400, 3),
        ];
        let pictures: HashMap<&'static str, Vec<u8>> = shots
            .into_iter()
            .map(|(name, w, h, variant)| (name, mock_png(w, h, variant)))
            .collect();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).unwrap_or(0);
            let head = String::from_utf8_lossy(&request[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/");
            let name = path.trim_start_matches('/').trim_end_matches(".png");
            let (status, body): (&str, &[u8]) = match pictures.get(name) {
                Some(png) => ("200 OK", png),
                None => ("404 Not Found", b"missing shot"),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: image/png\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body));
        }
    });
    base
}

fn blend(a: [u8; 3], b: [u8; 3], amount: f32) -> [u8; 3] {
    [0, 1, 2].map(|i| (a[i] as f32 * (1.0 - amount) + b[i] as f32 * amount) as u8)
}

/// A made-up mock screenshot: a window frame, a side rail and a card, in the variant's palette.
fn mock_png(width: u32, height: u32, variant: u8) -> Vec<u8> {
    let (bg, accent): ([u8; 3], [u8; 3]) = match variant {
        0 => ([236, 241, 250], [37, 99, 235]),
        1 => ([28, 32, 44], [96, 165, 250]),
        2 => ([250, 244, 232], [217, 119, 6]),
        3 => ([22, 46, 40], [52, 211, 153]),
        _ => ([244, 236, 248], [147, 51, 234]),
    };
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let bar = blend(bg, accent, 0.35);
    let rail = blend(bg, [0, 0, 0], 0.08);
    let card = blend(bg, accent, 0.55);
    let (cx, cy, cw, ch) = (width / 3, height / 3, width / 3, height / 4);
    let (dx, dy) = (width as i32 * 85 / 100, height as i32 * 20 / 100);
    for y in 0..height {
        for x in 0..width {
            let mut px = bg;
            if y < height / 9 {
                px = bar;
            } else if x < width / 4 {
                px = rail;
            } else if x >= cx && x < cx + cw && y >= cy && y < cy + ch {
                px = card;
            }
            let dot = (x as i32 - dx).pow(2) + (y as i32 - dy).pow(2);
            if dot < 16 * 16 {
                px = accent;
            }
            let i = ((y * width + x) * 4) as usize;
            rgba[i] = px[0];
            rgba[i + 1] = px[1];
            rgba[i + 2] = px[2];
            rgba[i + 3] = 255;
        }
    }
    rune::encode_png_rgba8(width, height, &rgba).expect("a PNG")
}
