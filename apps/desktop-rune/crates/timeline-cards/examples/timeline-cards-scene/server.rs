//! Speaks the server's side of the RPC protocol on a loopback socket, and serves one picture.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

use serde_json::{Value, json};
use t3_rpc::Client;
use tungstenite::{Message, WebSocket};

const PICTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../assets/small.png");

pub fn start() -> Client {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let url = format!("ws://{}/ws?wsTicket=t", listener.local_addr().expect("its address"));
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("the client");
        let _ = serve(tungstenite::accept(stream).expect("a socket"));
    });
    Client::connect(&url, |_| {}).expect("a connection")
}

pub fn files() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let base = format!("http://{}", listener.local_addr().expect("its address"));
    std::thread::spawn(move || {
        let picture = std::fs::read(PICTURE).expect("the picture");
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0; 4096];
            let _ = stream.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                picture.len()
            );
            let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&picture));
        }
    });
    base
}

fn serve(mut socket: WebSocket<TcpStream>) -> Result<(), tungstenite::Error> {
    let mut review_answer: Option<Value> = None;
    let mut review_subs: Vec<Value> = Vec::new();
    loop {
        let Message::Text(text) = socket.read()? else { continue };
        let request: Value = serde_json::from_str(&text).unwrap_or_default();
        if request["_tag"] == "Ping" {
            socket.send(Message::text(r#"{"_tag":"Pong"}"#))?;
        }
        if request["_tag"] != "Request" {
            continue;
        }
        let (id, method) = (&request["id"], request["tag"].as_str().unwrap_or_default());
        if std::env::var_os("TRACE").is_some() {
            eprintln!("{method} {}", request["payload"]);
        }
        if crate::scene() == "review-flow" {
            let payload = &request["payload"];
            if method == "orchestration.subscribeThread" && payload["threadId"] == "crew" {
                review_subs.push(id.clone());
                let snapshot = json!([{
                    "kind": "snapshot", "snapshotSequence": 1,
                    "projection": crate::data::review_flow(t3_store::Timestamp::now(), review_answer.as_ref())
                }]);
                socket.send(Message::text(
                    json!({ "_tag": "Chunk", "requestId": id, "values": snapshot }).to_string(),
                ))?;
                continue;
            }
            if method == "orchestration.dispatchCommand"
                && payload["type"] == "runtime-request.respond"
                && payload["requestId"] == "review"
            {
                eprintln!("REVIEW submit {payload}");
                let reply = if review_answer.is_some() {
                    eprintln!("REVIEW refused duplicate");
                    json!({ "_tag": "Exit", "requestId": id, "exit": { "_tag": "Failure", "cause": [
                        { "_tag": "Fail", "error": { "message": "this review card was already submitted" } }] } })
                } else {
                    review_answer = Some(payload["answers"]["design"].clone());
                    for sub in &review_subs {
                        let snapshot = json!([{
                            "kind": "snapshot", "snapshotSequence": 2,
                            "projection": crate::data::review_flow(t3_store::Timestamp::now(), review_answer.as_ref())
                        }]);
                        let _ = socket.send(Message::text(
                            json!({ "_tag": "Chunk", "requestId": sub, "values": snapshot })
                                .to_string(),
                        ));
                    }
                    json!({ "_tag": "Exit", "requestId": id, "exit": { "_tag": "Success", "value": { "sequence": 2 } } })
                };
                socket.send(Message::text(reply.to_string()))?;
                continue;
            }
        }
        let follows = method.to_lowercase().contains("subscribe");
        let values = crate::data::answer(method, &request["payload"]);
        let reply = match values {
            Some(values) if follows => {
                json!({ "_tag": "Chunk", "requestId": id, "values": values })
            }
            Some(value) => json!({ "_tag": "Exit", "requestId": id,
                "exit": { "_tag": "Success", "value": value } }),
            None if follows => continue,
            None => {
                json!({ "_tag": "Exit", "requestId": id, "exit": { "_tag": "Failure", "cause": [
                { "_tag": "Fail", "error": { "message": format!("This scene has no {method}.") } }] } })
            }
        };
        socket.send(Message::text(reply.to_string()))?;
    }
}
