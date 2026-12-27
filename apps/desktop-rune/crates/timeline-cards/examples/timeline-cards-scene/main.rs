//! Every card over a made-up server that runs inside this program:
//! `cargo run -p t3-timeline-cards --example timeline-cards-scene -- --realtime --at 2 --snap out.png`.
//! `SCENE` picks what is shown: `rows` (the default), `text` (the same
//! without pictures), `requests`, `limit`, `workflow`, `moved` or `panel`. `T3_MODE=light` draws it on the light theme.

mod data;
mod server;

use rune::{Cx, El, ScrollSpec, Tx, col, el, row};
use serde_json::json;
use t3_core::{App, Environment, ThreadRef, intent};
use t3_store::Store;
use t3_ui::Button;

fn main() {
    let size = if scene() == "panel" { (900.0, 860.0) } else { (900.0, 1500.0) };
    t3_core::demo::run("Timeline cards", size, setup, view);
}

fn scene() -> String {
    std::env::var("SCENE").unwrap_or_else(|_| "rows".into())
}

fn thread() -> ThreadRef {
    let thread = match scene().as_str() {
        "limit" => "limit",
        "workflow" => "review",
        "moved" => "moved",
        _ => "crew",
    };
    ThreadRef { environment: "fixtures".into(), thread: thread.into() }
}

fn setup(app: &mut App) {
    t3_prefs::register_in(app, &std::env::temp_dir().join("timeline-cards-scene"));
    t3_ui::register(app);
    t3_store::register(app);
    t3_markdown::register(app);
    t3_timeline_user::register(app);
    t3_timeline_cards::register(app);
    if std::env::var("T3_MODE").is_ok_and(|mode| mode == "light") {
        use t3_settings_appearance::library::{Mode, set_mode};
        t3_settings_appearance::register(app);
        set_mode(app, &mut Tx::default(), Mode::Light);
    }
    t3_store::fixtures::fill(app);
    let environment = Environment {
        label: "studio".into(),
        http_base: server::files(),
        access_token: String::new(),
        client: server::start(),
    };
    app.environments.insert("fixtures".into(), environment);
}

fn connect(app: &mut App, tx: &mut Tx) {
    t3_prefs::server::set_primary_environment(app, tx, "fixtures".into());
    app.emit(tx, intent::Connected("fixtures".into()));
    app.route = t3_core::Route::Thread(thread());
    t3_store::open_thread(app, &thread());
}

fn view(app: &App, cx: &mut Cx<App>) -> El {
    let page = el().w_full().h_full().on_mount(connect);
    let thread = thread();
    if scene() == "panel" {
        let panel = t3_timeline_cards::subagents_panel(app, cx, &thread, &[]);
        let docked = el().w(380.0).h_full().child(panel);
        return page.child(row().w_full().h_full().justify_end().child(docked));
    }
    let Some(detail) = app.get::<Store>().detail(&thread) else { return page };
    let mut rows = Vec::new();
    if scene() == "review-flow" {
        rows.push(review_flow_controls(app, &thread));
    }
    for item in detail.items() {
        if matches!(item.body, t3_store::ItemBody::UserMessage(_)) {
            rows.push(t3_timeline_user::row(app, cx, &thread, &item.id));
            continue;
        }
        // The pending review card belongs to the composer; this scene stands it in with a button
        // and shows the real read-only timeline card once the server accepts the answer.
        if scene() == "review-flow"
            && &*item.id == "request-flow-review"
            && item.status != t3_store::Status::Completed
        {
            continue;
        }
        let is_request = item.id.starts_with("request-");
        let is_picture = item.id.starts_with("viewed") || item.id.starts_with("shots");
        let requests_scene = matches!(scene().as_str(), "requests" | "review-flow");
        let wanted = is_request == requests_scene && !(is_picture && scene() == "text");
        if wanted && t3_timeline_cards::owns(item) && t3_timeline_cards::is_shown(item) {
            rows.push(t3_timeline_cards::row(app, cx, &thread, &item.id));
        }
    }
    if matches!(&*scene(), "rows" | "text") {
        rows.push(t3_timeline_cards::merge_back_row(app));
        rows.push(t3_timeline_cards::fresh_session_row(app, "message"));
        let created = detail.items().find(|item| item.id.starts_with("created"));
        rows.extend(created.map(|item| t3_timeline_cards::created_thread_card(app, &thread, item)));
    }
    let list = col().w_full().max_w(768.0).px(16.0).py(16.0).gap(6.0).children(rows);
    let list = col().w_full().items_center().child(list);
    page.child(col().key("rows").w_full().h_full().scroll(ScrollSpec::default()).child(list))
}

fn review_flow_controls(app: &App, thread: &ThreadRef) -> El {
    let answered = app
        .get::<Store>()
        .detail(thread)
        .and_then(|detail| detail.item("request-flow-review"))
        .is_some_and(|item| item.status == t3_store::Status::Completed);
    let mut controls = row().key("review-flow-controls").w_full().gap(8.0).items_center();
    if answered {
        let t = thread.clone();
        let reopen = Button::new("Reconnect (close and reopen thread)")
            .key("reopen-thread")
            .ghost()
            .on_press(move |app: &mut App, _tx: &mut Tx| {
                eprintln!("REOPEN close/open thread={}", t.thread);
                t3_store::close_thread(app, &t);
                t3_store::open_thread(app, &t);
            })
            .build(app);
        let t = thread.clone();
        let resubmit = Button::new("Submit again (must be refused)")
            .key("resubmit-review")
            .ghost()
            .on_press(move |app: &mut App, tx: &mut Tx| {
                let mut answers = serde_json::Map::new();
                answers
                    .insert("design".into(), json!({"version":"v2","picked":["B"],"none":false}));
                eprintln!("REVIEW ui resubmit");
                t3_store::answer_questions(
                    app,
                    tx,
                    &t,
                    "review",
                    t3_store::Answers { answers, ..Default::default() },
                    |_app, _tx, result| {
                        eprintln!("REVIEW ui resubmit ok={}", result.is_ok());
                    },
                );
            })
            .build(app);
        controls = controls.child(reopen).child(resubmit);
    } else {
        let t = thread.clone();
        let submit = Button::new("Submit design review")
            .key("submit-review")
            .primary()
            .on_press(move |app: &mut App, tx: &mut Tx| {
                let mut answers = serde_json::Map::new();
                answers.insert(
                    "design".into(),
                    json!({
                        "version": "v2", "picked": ["B"], "none": false,
                        "comment": "B, but keep A's spacing.",
                        "notes": { "B": "Use one shared button, not a split control." }
                    }),
                );
                eprintln!("REVIEW ui submit");
                t3_store::answer_questions(
                    app,
                    tx,
                    &t,
                    "review",
                    t3_store::Answers { answers, ..Default::default() },
                    |_app, _tx, result| {
                        eprintln!("REVIEW ui submit ok={}", result.is_ok());
                    },
                );
            })
            .build(app);
        controls = controls.child(submit);
    }
    col().key("review-flow").w_full().gap(6.0).child(controls)
}
