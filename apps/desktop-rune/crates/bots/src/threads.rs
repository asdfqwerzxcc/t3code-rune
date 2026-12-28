//! Message threads in the Dori DM: the reply-in-thread panel beside the chat, reading a thread
//! when it is opened, and sending replies through the host reply pipeline.

use serde_json::json;

use rune::{Cx, El, ScrollSpec, Tx, col, el, row, text};
use t3_core::App;
use t3_prefs::{Arg, t};
use t3_store::{Id, Item, Store};

use crate::bubbles;
use crate::copy;
use crate::data::{BotRef, Chat, state};
use crate::model::BotThread;
use crate::rows::{self, Bubble};
use t3_ui::{Button, ButtonSize, Icon, font, icon};

const FIELD: &str = "bot-thread-composer";
const WIDTH: f32 = 380.0;

/// The thread group for a parent item id (or its message id as a fallback).
pub fn group<'a>(chat: &'a Chat, item_id: &Id) -> Option<&'a BotThread> {
    chat.threads.iter().find(|group| group.parent_item_id == *item_id)
}

/// Opens the docked thread panel for a parent message and marks the thread read.
pub fn open(app: &mut App, tx: &mut Tx, item_id: &Id) {
    let target = {
        let Some(chat) = &mut state(app).chat else { return };
        if chat.open_thread.as_ref() == Some(item_id) {
            return;
        }
        chat.open_thread = Some(item_id.clone());
        chat.thread_draft = rune::TextEdit::default();
        chat.revision += 1;
        group(chat, item_id).map(|group| (chat.at.clone(), group.parent_id.clone()))
    };
    tx.animated();
    if let Some((at, parent_id)) = target {
        visit(app, tx, &at, &parent_id);
    }
}

/// Closes the thread panel; the main DM timeline is unchanged.
pub fn close(app: &mut App, tx: &mut Tx) {
    if let Some(chat) = &mut state(app).chat {
        chat.open_thread = None;
        chat.revision += 1;
        tx.animated();
    }
}

/// Records that the user read this thread. The host moves the marker forward and persists it in
/// threads.json; the new snapshot arrives through `bots.subscribeThreads`.
pub fn visit(app: &mut App, _tx: &mut Tx, at: &BotRef, parent_id: &Id) {
    let environment = at.environment.clone();
    let payload = json!({
        "botId": at.bot,
        "parentId": parent_id,
        "visitedAt": t3_store::Timestamp::now().0,
    });
    app.call(&environment, "bots.threadVisit", payload, |_, tx, _| {
        tx.animated();
    });
}

fn send(app: &mut App, tx: &mut Tx) {
    let target = {
        let Some(chat) = &mut state(app).chat else { return };
        let Some(item_id) = chat.open_thread.clone() else { return };
        let Some(parent_id) = group(chat, &item_id).map(|group| group.parent_id.clone()) else {
            return;
        };
        let words = chat.thread_draft.text.trim().to_owned();
        if words.is_empty() {
            return;
        }
        chat.thread_seq += 1;
        let message_id = format!("thread-{}-{}", t3_store::Timestamp::now().0, chat.thread_seq);
        chat.thread_draft = rune::TextEdit::default();
        chat.revision += 1;
        tx.animated();
        (chat.at.clone(), parent_id, words, message_id)
    };
    let (at, parent_id, words, message_id) = target;
    let environment = at.environment.clone();
    let payload = json!({
        "botId": at.bot,
        "parentId": parent_id,
        "text": words,
        "messageId": message_id,
    });
    app.call(&environment, "bots.threadReply", payload, move |app, tx, answer| {
        if let Err(error) = answer {
            // A failed send keeps the user's words: put them back if they did not type since.
            if let Some(chat) = state(app).chat.as_mut().filter(|chat| chat.at == at) {
                if chat.thread_draft.text.trim().is_empty() {
                    chat.thread_draft = rune::TextEdit::new(words);
                }
                chat.revision += 1;
            }
            copy::say_failed(app, tx, "Could not send the thread reply", &error);
            tx.animated();
        }
    });
}

/// The docked thread panel: parent message, replies in order, honest send state, and a composer.
/// Replies stay out of the main DM timeline; the parent card folds them.
pub fn panel(app: &App, cx: &mut Cx<App>, chat: &Chat) -> Option<El> {
    let item_id = chat.open_thread.as_ref()?;
    let group = group(chat, item_id)?;
    let c = &app.colors;
    let detail = app.get::<Store>().detail(&chat.thread);
    let parent_bubble = detail
        .and_then(|detail| detail.item(item_id))
        .and_then(|item| bubble(item, true))
        .map(|bubble| bubbles::message(app, cx, chat, &bubble));
    let replies: Vec<El> = group
        .replies
        .iter()
        .filter_map(|reply| {
            if reply.item_id.is_empty() {
                return None;
            }
            let item = detail.and_then(|detail| detail.item(&reply.item_id))?;
            let bubble = bubble(item, true)?;
            Some(bubbles::message(app, cx, chat, &bubble))
        })
        .collect();
    let count = if group.reply_count == 1 {
        t(app, "1 reply", &[])
    } else {
        t(app, "{count} replies", &[("count", Arg::from(group.reply_count as i64))])
    };
    let divider = row()
        .key("thread-divider")
        .w_full()
        .items_center()
        .gap(8.0)
        .py(6.0)
        .child(el().h(1.0).grow(1.0).fill(c.hairline))
        .child(text(count).font(font::SMALL_MEDIUM).color(c.text_muted))
        .child(el().h(1.0).grow(1.0).fill(c.hairline));
    let bridge = bridge(app, chat, &group.parent_id);
    let header = row()
        .key("bot-thread-header")
        .w_full()
        .h(44.0)
        .items_center()
        .gap(8.0)
        .pl(14.0)
        .pr(8.0)
        .child(icon(Icon::MessageSquare, 15.0).color(c.text_muted))
        .child(text(t(app, "Thread", &[])).font(font::SMALL_MEDIUM).color(c.text).grow(1.0))
        .child(
            Button::icon(Icon::X, t(app, "Close thread", &[]))
                .key("thread-close")
                .size(ButtonSize::Xs)
                .on_press(close)
                .build(app),
        );
    let body = col()
        .key("bot-thread-rows")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::stick_bottom())
        .px(12.0)
        .py(10.0)
        .children(parent_bubble)
        .child(divider)
        .children(replies)
        .children(bridge);
    let field = composer_field(app, chat);
    let panel = col()
        .key("bot-thread-panel")
        .w(WIDTH)
        .shrink()
        .h_full()
        .fill(c.canvas)
        .child(header)
        .child(el().w_full().h(1.0).fill(c.hairline))
        .child(body)
        .child(el().w_full().px(10.0).pb(10.0).child(field));
    Some(row().h_full().shrink().child(el().w(1.0).h_full().fill(c.hairline)).child(panel))
}

fn bubble(item: &Item, in_thread: bool) -> Option<Bubble> {
    let words = rows::words(item)?;
    Some(Bubble {
        item: item.id.clone(),
        message: words.message.clone(),
        mine: words.mine,
        in_thread,
        ..Bubble::default()
    })
}

fn composer_field(app: &App, chat: &Chat) -> El {
    let c = &app.colors;
    let hint = t(app, "Reply in thread", &[]);
    let editor = rune::text_input(&chat.thread_draft, font::BODY)
        .key(FIELD)
        .label(hint.clone())
        .w_full()
        .color(c.text)
        .placeholder(hint, c.text_faint)
        .wrap_anywhere()
        .on_edit_opt(|app: &mut App| state(app).chat.as_mut().map(|chat| &mut chat.thread_draft))
        .on_input_change(|_: &mut App, tx: &mut Tx| tx.animated())
        .on_submit(send);
    let empty = chat.thread_draft.text.trim().is_empty();
    let send_button = Button::icon(Icon::ArrowUp, t(app, "Send reply in thread", &[]))
        .key("thread-send")
        .size(ButtonSize::Sm)
        .primary()
        .pill()
        .disabled(empty)
        .on_press(send)
        .build(app);
    let line = row()
        .w_full()
        .items_end()
        .gap(6.0)
        .padding(8.0)
        .child(el().grow(1.0).shrink().min_w(0.0).py(4.0).child(rune::auto_grow(editor, 1, 8)))
        .child(send_button);
    col().w_full().radius(22.0).fill(c.composer).border(1.0, c.composer_border).child(line)
}

/// The honest send state of the newest inbound row in this thread: waiting for Dori, or the real
/// reason the push failed. None once the row was answered or ignored.
fn bridge(app: &App, chat: &Chat, parent_id: &Id) -> Option<El> {
    let latest = chat
        .inbound
        .iter()
        .filter(|item| &*item.source == "helmr" && item.parent_id.as_ref() == Some(parent_id))
        .max_by_key(|item| item.received_at.0)?;
    if matches!(&*latest.status, "answered" | "ignored") {
        return None;
    }
    let c = &app.colors;
    if latest.dori_push_status.as_deref() == Some("failed") {
        let why = latest.dori_push_error.clone().filter(|error| !error.trim().is_empty());
        return Some(
            col()
                .key("thread-bridge")
                .w_full()
                .pb(10.0)
                .gap(4.0)
                .items_start()
                .role("status")
                .label(t(app, "Not sent to Dori", &[]))
                .child(
                    row()
                        .min_h(30.0)
                        .items_center()
                        .gap(8.0)
                        .px(12.0)
                        .radius(15.0)
                        .fill(c.hover())
                        .child(icon(Icon::TriangleAlert, 15.0).color(c.attention))
                        .child(text(t(app, "Not sent to Dori", &[])).font(font::ROW).color(c.text)),
                )
                .children(why.map(|why| {
                    text(why).font(font::SMALL).color(c.error).pl(12.0).wrap_anywhere()
                })),
        );
    }
    Some(
        row()
            .key("thread-bridge")
            .w_full()
            .pb(10.0)
            .role("status")
            .label(t(app, "Waiting for Dori", &[]))
            .child(
                row()
                    .min_h(30.0)
                    .items_center()
                    .gap(8.0)
                    .px(12.0)
                    .radius(15.0)
                    .fill(c.hover())
                    .child(
                        text(t(app, "Waiting for Dori…", &[])).font(font::ROW).color(c.text_muted),
                    ),
            ),
    )
}

/// Bridge state of a thread, kept pure for tests.
#[cfg(test)]
pub fn bridge_state(
    inbound: &[crate::model::InboundItem],
    parent_id: &str,
) -> Option<rows::BridgeState> {
    let latest = inbound
        .iter()
        .filter(|item| &*item.source == "helmr" && item.parent_id.as_deref() == Some(parent_id))
        .max_by_key(|item| item.received_at.0)?;
    if matches!(&*latest.status, "answered" | "ignored") {
        return None;
    }
    if latest.dori_push_status.as_deref() == Some("failed") {
        let error = latest.dori_push_error.clone().filter(|error| !error.trim().is_empty());
        return Some(rows::BridgeState::Failed(error));
    }
    Some(rows::BridgeState::Waiting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BotThreadReply, InboundItem};

    fn group(parent: &str, item: &str, unread: u64, replies: &[(&str, &str)]) -> BotThread {
        let mut group = BotThread::default();
        group.parent_id = parent.into();
        group.parent_item_id = item.into();
        group.reply_count = replies.len() as u64;
        group.unread = unread;
        group.last_reply_at = 500;
        group.replies = replies
            .iter()
            .map(|(id, item_id)| {
                let mut reply = BotThreadReply::default();
                reply.id = (*id).into();
                reply.item_id = (*item_id).into();
                reply
            })
            .collect();
        group
    }

    #[test]
    fn thread_lookup_and_reply_items_follow_the_parent_message() {
        let threads = vec![group("p1", "item-p1", 1, &[("r1", "item-r1"), ("r2", "item-r2")])];
        let info = rows::thread_info(&threads, &"item-p1".into(), &"m-p1".into()).unwrap();
        assert_eq!(info.parent_id, "p1".into());
        assert_eq!(info.reply_count, 2);
        assert_eq!(info.last_reply_at, 500);
        assert_eq!(info.unread, 1);
        assert!(rows::thread_info(&threads, &"item-r1".into(), &"m-r1".into()).is_none());
        let reply_items = rows::thread_reply_items(&threads);
        assert!(reply_items.contains("item-r1"));
        assert!(reply_items.contains("item-r2"));
        assert!(!reply_items.contains("item-p1"));
    }

    #[test]
    fn thread_bridge_reports_only_this_threads_pending_or_failed_push() {
        let mut waiting = InboundItem::default();
        waiting.source = "helmr".into();
        waiting.status = "seen".into();
        waiting.parent_id = Some("p1".into());
        waiting.dori_push_status = Some("queued".into());
        waiting.received_at = t3_store::Timestamp(10);
        assert_eq!(bridge_state(&[waiting.clone()], "p1"), Some(rows::BridgeState::Waiting));
        assert_eq!(bridge_state(&[waiting.clone()], "other"), None);

        let mut failed = waiting.clone();
        failed.dori_push_status = Some("failed".into());
        failed.dori_push_error = Some("dori send failed".into());
        assert_eq!(
            bridge_state(&[failed.clone()], "p1"),
            Some(rows::BridgeState::Failed(Some("dori send failed".into())))
        );

        let mut answered = failed;
        answered.status = "answered".into();
        assert_eq!(bridge_state(&[answered], "p1"), None);
    }
}
