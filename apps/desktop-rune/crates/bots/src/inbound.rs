//! The bot's persistent Inbound list, mirrored from helmr-host's per-bot store.
//! Messages stay real: selecting marks seen, Reply/Approve/Reject route through the host back to
//! the originating source (paired LAN device or the Dori bridge).

use rune::{El, Tx, col, row, text};
use serde_json::{Value, json};
use t3_core::App;
use t3_prefs::{Arg, t, tr};
use t3_ui::{Button, ButtonKind, ButtonSize, Tone, badge, font, motion};

use crate::data::{self, BotRef, bots, state};
use crate::model::{Bot, InboundItem};

fn source_label(source: &str) -> &'static str {
    match source {
        "dori" => "Dori",
        "paired-device" => "LAN",
        _ => "HelmR",
    }
}

fn stamp(app: &App, at: t3_store::Timestamp) -> String {
    tr(app).ago_short(at.0, t3_prefs::now_ms())
}

fn status_word(item: &InboundItem) -> String {
    match &*item.status {
        "new" => "New".into(),
        "seen" => "Seen".into(),
        "answered" => "Answered".into(),
        "ignored" => "Ignored".into(),
        other => other.to_string(),
    }
}

fn preview(words: &str, longest: usize) -> String {
    let line = words.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() <= longest {
        return line.to_string();
    }
    format!("{}…", line.chars().take(longest.saturating_sub(1)).collect::<String>().trim_end())
}

pub fn view(app: &App, _at: &BotRef, bot: &Bot) -> Option<El> {
    let chat = bots(app).chat.as_ref()?;
    if &*bot.id != "dori" && chat.inbound.is_empty() {
        return None;
    }
    let c = &app.colors;
    let items = &chat.inbound;
    let unread = items.iter().filter(|item| &*item.status == "new").count();
    let badge = (unread > 0).then(|| t(app, "{count} new", &[("count", Arg::from(unread as i64))]));
    let head = row()
        .w_full()
        .h(28.0)
        .px(8.0)
        .items_center()
        .gap(6.0)
        .child(t3_ui::section_label(app, &t(app, "Inbound", &[])).grow(1.0))
        .children(badge.map(|words| {
            text(words).font(font::SMALL_MEDIUM).color(if unread > 0 {
                c.accent
            } else {
                c.text_muted
            })
        }));
    if items.is_empty() {
        return Some(
            col().key("part-inbound").w_full().child(head).child(
                row()
                    .w_full()
                    .px(8.0)
                    .pb(6.0)
                    .child(text(t(app, "No inbound", &[])).font(font::SMALL).color(c.text_muted)),
            ),
        );
    }
    let rows = items.iter().take(8).enumerate().map(|(index, item)| {
        motion::list_item(entry(app, item, chat.inbound_selected.as_ref() == Some(&item.id)), index)
    });
    Some(
        col()
            .key("part-inbound")
            .w_full()
            .child(head)
            .child(col().w_full().gap(2.0).children(rows)),
    )
}

fn channel_label(channel: &str) -> Option<String> {
    let channel = channel.trim();
    if channel.is_empty() || matches!(channel, "helmr" | "paired-device" | "direct") {
        return None;
    }
    if channel.to_ascii_lowercase().starts_with("discord") {
        return Some("Discord".into());
    }
    Some(channel.to_string())
}

fn entry(app: &App, item: &InboundItem, selected: bool) -> El {
    let c = &app.colors;
    let id = item.id.clone();
    let source = source_label(&item.source);
    let label = format!(
        "{} · {} · {} · {}",
        item.sender,
        source,
        status_word(item),
        preview(&item.text, 120)
    );
    let dot = row().size(6.0, 6.0).shrink_by(0.0).radius(3.0).fill(if &*item.status == "new" {
        c.accent
    } else {
        c.text_faint
    });
    let summary = row()
        .key(format!("inbound-{}", item.id))
        .w_full()
        .px(8.0)
        .py(5.0)
        .gap(6.0)
        .items_center()
        .radius(8.0)
        .hover_fill(c.hover())
        .role("button")
        .label(label)
        .focusable(true)
        .press_on_return()
        .focus_ring(1.5, -1.5, c.focus)
        .on_press(move |app: &mut App, tx: &mut Tx| select(app, tx, &id))
        .child(dot)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_center()
                        .child(
                            text(item.sender.clone())
                                .font(if &*item.status == "new" {
                                    font::ROW_MEDIUM
                                } else {
                                    font::ROW
                                })
                                .color(c.text)
                                .truncate()
                                .shrink(),
                        )
                        .child(badge(app, source, Tone::Neutral))
                        .child(row().grow(1.0))
                        .child(
                            text(stamp(app, item.received_at))
                                .font(font::SMALL)
                                .color(c.text_faint),
                        ),
                )
                .children((!selected).then(|| {
                    text(preview(&item.text, 90)).font(font::SMALL).color(c.text_muted).truncate()
                })),
        );
    if !selected {
        return col().key(format!("inbound-card-{}", item.id)).w_full().child(summary);
    }
    let detail = detail_view(app, item);
    col()
        .key(format!("inbound-card-{}", item.id))
        .w_full()
        .child(summary)
        .child(col().w_full().pl(20.0).pr(8.0).pb(10.0).gap(6.0).child(detail))
}

fn detail_view(app: &App, item: &InboundItem) -> El {
    let c = &app.colors;
    let mut lines = col()
        .w_full()
        .gap(4.0)
        .child(text(item.text.clone()).font(font::SMALL).color(c.text).wrap());
    if let Some(channel) = channel_label(&item.channel) {
        lines = lines.child(text(channel).font(font::SMALL).color(c.text_faint));
    }
    if let Some(reply) = &item.reply {
        let via = match item.reply_status.as_deref() {
            Some("delivered") => "Reply delivered",
            Some("queued") => "Reply queued",
            Some("failed") => "Reply failed",
            _ => "Reply",
        };
        let who = if item.source == "helmr" { "Dori" } else { "You" };
        let mut reply_lines = col()
            .w_full()
            .gap(2.0)
            .child(
                text(format!("{} · {via}", status_word(item)))
                    .font(font::SMALL)
                    .color(c.text_muted),
            )
            .child(text(format!("{who}: {reply}")).font(font::SMALL).color(c.text));
        if let Some(error) = item.reply_error.as_deref().filter(|error| !error.is_empty()) {
            reply_lines =
                reply_lines.child(text(error.to_string()).font(font::SMALL).color(c.error).wrap());
        }
        lines = lines.child(reply_lines);
    } else if &*item.source == "helmr" {
        let (words, tint) = match item.dori_push_status.as_deref() {
            Some("failed") => ("Not sent to Dori", c.error),
            Some("pending") => ("Sending to Dori…", c.text_muted),
            _ => ("Waiting for Dori", c.text_muted),
        };
        lines = lines.child(text(t(app, words, &[])).font(font::SMALL).color(tint));
        if let Some(error) = item.dori_push_error.as_deref().filter(|error| !error.is_empty()) {
            lines = lines.child(text(error.to_string()).font(font::SMALL).color(c.error).wrap());
        }
    } else {
        lines = lines.child(text(status_word(item)).font(font::SMALL).color(c.text_muted));
        if let Some(error) = item.dori_push_error.as_deref().filter(|error| !error.is_empty()) {
            lines = lines.child(text(error.to_string()).font(font::SMALL).color(c.error).wrap());
        }
    }
    if !matches!(&*item.status, "answered" | "ignored") && item.source != "helmr" {
        let row_id = item.id.clone();
        let reply_id = item.id.clone();
        let approve_id = item.id.clone();
        let reject_id = item.id.clone();
        let ignore_id = item.id.clone();
        let chat = bots(app).chat.as_ref();
        if let Some(chat) = chat {
            let empty = chat.inbound_reply.text.trim().is_empty();
            let field = rune::text_input(&chat.inbound_reply, font::SMALL)
                .key(format!("inbound-reply-{}", item.id))
                .label(t(app, "Reply", &[]))
                .w_full()
                .color(c.text)
                .placeholder(t(app, "Reply…", &[]), c.text_faint)
                .wrap_anywhere()
                .on_edit_opt(|app: &mut App| {
                    state(app).chat.as_mut().map(|chat| &mut chat.inbound_reply)
                })
                .on_input_change(|_: &mut App, tx: &mut Tx| tx.animated())
                .on_submit(submit_reply);
            let send = Button::new(t(app, "Send", &[]))
                .key(format!("inbound-send-{}", item.id))
                .size(ButtonSize::Xs)
                .primary()
                .disabled(empty)
                .on_press(submit_reply)
                .build(app);
            lines = lines
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_end()
                        .child(col().grow(1.0).min_w(0.0).child(field))
                        .child(send),
                )
                .child(
                    row()
                        .w_full()
                        .gap(4.0)
                        .flex_wrap()
                        .child(
                            Button::new(t(app, "Approve", &[]))
                                .key(format!("inbound-approve-{}", approve_id))
                                .kind(ButtonKind::Outline)
                                .size(ButtonSize::Xs)
                                .on_press(move |app: &mut App, tx: &mut Tx| {
                                    reply(app, tx, &approve_id, "Approved", "approve")
                                })
                                .build(app),
                        )
                        .child(
                            Button::new(t(app, "Reject", &[]))
                                .key(format!("inbound-reject-{}", reject_id))
                                .kind(ButtonKind::Outline)
                                .size(ButtonSize::Xs)
                                .on_press(move |app: &mut App, tx: &mut Tx| {
                                    reply(app, tx, &reject_id, "Rejected", "reject")
                                })
                                .build(app),
                        )
                        .child(
                            Button::new(t(app, "Ignore", &[]))
                                .key(format!("inbound-ignore-{}", ignore_id))
                                .kind(ButtonKind::GhostMuted)
                                .size(ButtonSize::Xs)
                                .on_press(move |app: &mut App, tx: &mut Tx| {
                                    ignore(app, tx, &ignore_id)
                                })
                                .build(app),
                        ),
                );
        }
        let _ = row_id;
        let _ = reply_id;
    }
    lines
}

fn select(app: &mut App, tx: &mut Tx, id: &str) {
    let mut mark_seen = false;
    if let Some(chat) = state(app).chat.as_mut() {
        chat.inbound_selected = Some(id.to_string().into());
        chat.inbound_reply = rune::TextEdit::default();
        mark_seen = chat
            .inbound
            .iter()
            .find(|item| &*item.id == id)
            .is_some_and(|item| &*item.status == "new");
    }
    tx.animated();
    if mark_seen {
        let Some(environment) = bots(app).chat.as_ref().map(|chat| chat.at.environment.clone())
        else {
            return;
        };
        data::ask(
            app,
            &environment,
            "bots.inboundSeen",
            json!({ "botId": "dori", "id": id }),
            "Could not mark the message seen",
            move |app, _, answer| {
                if let Some(value) = answer {
                    apply(app, value);
                }
            },
        );
    }
}

fn apply(app: &mut App, mut value: Value) -> bool {
    if value.get("pending").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let Some(list) = value.get_mut("inbound").map(Value::take).filter(Value::is_array) else {
        return false;
    };
    let items: Vec<InboundItem> = serde_json::from_value(list).unwrap_or_default();
    if let Some(chat) = state(app).chat.as_mut() {
        chat.inbound = items;
        if chat
            .inbound_selected
            .as_ref()
            .is_some_and(|id| !chat.inbound.iter().any(|item| &item.id == id))
        {
            chat.inbound_selected = None;
        }
    }
    true
}

fn submit_reply(app: &mut App, tx: &mut Tx) {
    let Some(chat) = bots(app).chat.as_ref() else { return };
    let Some(id) = chat.inbound_selected.clone() else { return };
    let words = chat.inbound_reply.text.trim().to_string();
    if words.is_empty() {
        return;
    }
    reply(app, tx, &id, &words, "reply");
}

fn reply(app: &mut App, tx: &mut Tx, id: &str, words: &str, action: &str) {
    let Some(environment) = bots(app).chat.as_ref().map(|chat| chat.at.environment.clone()) else {
        return;
    };
    let clear = action == "reply";
    let (id, words, action) = (id.to_string(), words.to_string(), action.to_string());
    let sent = words.clone();
    data::ask(
        app,
        &environment,
        "bots.inboundReply",
        json!({ "botId": "dori", "id": id, "text": words, "action": action }),
        "Could not send the reply",
        move |app, _, answer| {
            if let Some(value) = answer {
                apply(app, value);
                if clear
                    && let Some(chat) = state(app).chat.as_mut()
                    && chat.inbound_reply.text.trim() == sent
                {
                    chat.inbound_reply = rune::TextEdit::default();
                }
            }
        },
    );
    tx.animated();
}

fn ignore(app: &mut App, tx: &mut Tx, id: &str) {
    let Some(environment) = bots(app).chat.as_ref().map(|chat| chat.at.environment.clone()) else {
        return;
    };
    let id = id.to_string();
    data::ask(
        app,
        &environment,
        "bots.inboundIgnore",
        json!({ "botId": "dori", "id": id }),
        "Could not ignore the message",
        move |app, _, answer| {
            if let Some(value) = answer {
                apply(app, value);
            }
        },
    );
    tx.animated();
}
