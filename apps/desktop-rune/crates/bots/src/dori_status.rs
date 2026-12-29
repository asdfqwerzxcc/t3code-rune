//! The HelmR Dori adapter's compact status: role and supervisor chips plus counts for the chat
//! card and the details panel. Only the human fields the shim sends are read; transport refs,
//! pids and unit lists never reach the UI.

use rune::{El, col, el, row, text};
use t3_core::App;
use t3_prefs::{Arg, t};
use t3_ui::{Tone, font, section_label, status_dot};

use crate::model::{Bot, DoriStatus};

pub const SUMMARY_PREFIX: &str = "Dori status";

/// The host seeds the first Dori chat message with the compact status text; the UI draws a card.
pub fn is_summary(text: &str) -> bool {
    text.trim_start().starts_with(SUMMARY_PREFIX)
}

/// The small sidebar status: what the HelmR bridge is doing for the latest sent message.
pub fn bridge_label(app: &App, status: &DoriStatus) -> Option<String> {
    match &*status.bridge {
        "waiting" => Some(t(app, "Waiting for Dori", &[])),
        "failed" => Some(t(app, "Not sent", &[])),
        _ => None,
    }
}

fn role_words(app: &App, role: &str, state: &str) -> String {
    let key = match (role, state) {
        ("Lead", "active") => "Lead active",
        ("Lead", "configured") => "Lead configured",
        ("Lead", _) => "Lead not set",
        ("Duty", "active") => "Duty active",
        ("Duty", "configured") => "Duty configured",
        _ => "Duty not set",
    };
    t(app, key, &[])
}

fn supervisor_words(app: &App, state: &str) -> String {
    let key = match state {
        "up" => "Supervisor up",
        "stale" => "Supervisor stale",
        _ => "Supervisor down",
    };
    t(app, key, &[])
}

fn state_tone(state: &str) -> Tone {
    match state {
        "active" | "up" => Tone::Success,
        "configured" | "stale" => Tone::Warning,
        _ => Tone::Neutral,
    }
}

fn chip(app: &App, words: String, tone: Tone) -> El {
    let c = &app.colors;
    let ink = tone.color(app);
    row()
        .h(22.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .radius(11.0)
        .fill(c.text.alpha(0.06))
        .child(status_dot(if tone == Tone::Neutral { c.text_faint } else { ink }, 6.0))
        .child(text(words).font(font::SMALL).color(c.text_muted))
}

fn role_chips(app: &App, status: &DoriStatus) -> Vec<El> {
    vec![
        chip(app, role_words(app, "Lead", &status.lead), state_tone(&status.lead)),
        chip(app, role_words(app, "Duty", &status.duty), state_tone(&status.duty)),
        chip(app, supervisor_words(app, &status.supervisor), state_tone(&status.supervisor)),
    ]
}

fn lanes_words(status: &DoriStatus) -> String {
    if status.lanes_total > 0 {
        format!("{} open of {}", status.lanes_open, status.lanes_total)
    } else {
        format!("{} open", status.lanes_open)
    }
}

fn backlog_words(status: &DoriStatus) -> String {
    if status.backlog_decide > 0 {
        format!("{} open · {} to decide", status.backlog_open, status.backlog_decide)
    } else {
        format!("{} open", status.backlog_open)
    }
}

fn pending_words(app: &App, count: u64) -> String {
    t(app, "{count} pending", &[("count", Arg::from(count as i64))])
}

fn files_words(app: &App, count: u64) -> String {
    if count == 1 {
        t(app, "1 file", &[])
    } else {
        t(app, "{count} files", &[("count", Arg::from(count as i64))])
    }
}

fn backlog_line(app: &App, status: &DoriStatus) -> Option<String> {
    let items: Vec<String> = status
        .backlog_items
        .iter()
        .map(|item| {
            let name = item.id.to_string();
            if !item.decision.trim().is_empty() {
                t(app, "{id} (to decide)", &[("id", Arg::from(name))])
            } else {
                name
            }
        })
        .collect();
    (!items.is_empty()).then(|| items.join(", "))
}

fn stat(app: &App, label: String, value: String) -> El {
    let c = &app.colors;
    col()
        .gap(1.0)
        .child(text(label).font(font::SMALL).color(c.text_muted))
        .child(text(value).font(font::SMALL_MEDIUM).color(c.text))
}

/// The chat card that replaces the old bullet status message.
pub fn card(app: &App, bot: &Bot) -> El {
    let c = &app.colors;
    let Some(status) = bot.dori_status.as_ref() else { return el() };
    let title = text(t(app, "Dori status", &[])).font(font::SMALL_MEDIUM).color(c.text_muted);
    if !status.available {
        return row().key("dori-status").w_full().pb(16.0).child(
            col()
                .max_w(560.0)
                .min_w(0.0)
                .gap(8.0)
                .px(14.0)
                .py(12.0)
                .radius(16.0)
                .fill(c.text.alpha(0.05))
                .border(1.0, c.hairline)
                .child(title)
                .child(chip(app, t(app, "Dori state unavailable", &[]), Tone::Neutral)),
        );
    }
    let stats = row().w_full().gap(18.0).flex_wrap().children([
        stat(app, t(app, "Lanes", &[]), lanes_words(status)),
        stat(app, t(app, "Backlog", &[]), backlog_words(status)),
        stat(app, t(app, "Approvals", &[]), pending_words(app, status.approvals_pending)),
        stat(app, t(app, "Inbound", &[]), files_words(app, status.inbound_files)),
    ]);
    let mut body = col()
        .max_w(560.0)
        .min_w(0.0)
        .gap(10.0)
        .px(14.0)
        .py(12.0)
        .radius(16.0)
        .fill(c.text.alpha(0.05))
        .border(1.0, c.hairline)
        .child(title)
        .child(row().w_full().flex_wrap().gap(6.0).items_center().children(role_chips(app, status)))
        .child(stats);
    if let Some(line) = backlog_line(app, status) {
        body = body.child(
            row()
                .w_full()
                .gap(6.0)
                .items_start()
                .child(text(t(app, "Open backlog", &[])).font(font::SMALL).color(c.text_muted))
                .child(text(line).font(font::SMALL).color(c.text_muted).wrap().grow(1.0).shrink()),
        );
    }
    row().key("dori-status").w_full().pb(16.0).items_start().child(body)
}

/// The compact details section: state chips, then one row per count.
pub fn details(app: &App, bot: &Bot) -> Option<El> {
    if !t3_prefs::server::is_helmr(app) {
        return None;
    }
    let status = bot.dori_status.as_ref()?;
    let c = &app.colors;
    let head = row()
        .w_full()
        .h(28.0)
        .px(8.0)
        .items_center()
        .child(section_label(app, &t(app, "Dori status", &[])).grow(1.0));
    if !status.available {
        return Some(col().key("part-dori-status").w_full().child(head).child(
            row().w_full().px(8.0).pb(6.0).child(
                text(t(app, "Dori state unavailable", &[])).font(font::SMALL).color(c.text_muted),
            ),
        ));
    }
    let rows = vec![
        (t(app, "Lanes", &[]), lanes_words(status)),
        (t(app, "Backlog", &[]), backlog_words(status)),
        (t(app, "Approvals", &[]), pending_words(app, status.approvals_pending)),
        (t(app, "Inbound", &[]), files_words(app, status.inbound_files)),
    ]
    .into_iter()
    .map(|(label, value)| {
        row()
            .w_full()
            .min_h(28.0)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .child(text(label).font(font::SMALL).color(c.text_muted).grow(1.0))
            .child(text(value).font(font::SMALL_MEDIUM).color(c.text))
    });
    let backlog = backlog_line(app, status).map(|line| {
        row()
            .w_full()
            .min_h(28.0)
            .px(8.0)
            .gap(8.0)
            .items_start()
            .child(text(t(app, "Open backlog", &[])).font(font::SMALL).color(c.text_muted))
            .child(text(line).font(font::SMALL).color(c.text_muted).wrap().grow(1.0).shrink())
    });
    Some(
        col()
            .key("part-dori-status")
            .w_full()
            .child(head)
            .child(
                row()
                    .w_full()
                    .px(8.0)
                    .pb(4.0)
                    .flex_wrap()
                    .gap(6.0)
                    .children(role_chips(app, status)),
            )
            .child(col().w_full().children(rows).children(backlog)),
    )
}
