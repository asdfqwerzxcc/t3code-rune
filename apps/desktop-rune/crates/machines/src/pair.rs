//! Real HelmR LAN direct device pairing dialog (Goat2-style code + mutual approval + SAS).

use std::time::Duration;

use rune::{TextEdit, Tx, col, row, text};
use serde_json::{Value, json};
use t3_core::App;
use t3_prefs::server::primary_environment;
use t3_prefs::t;
use t3_ui::{
    Button, ButtonSize, Dialog, FieldSize, Icon, after, close, font, input, is_open, open, tabs,
};

use crate::live::{self, Machines};

pub const DIALOG: &str = "machines-pair";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    Accept,
    #[default]
    Connect,
}

pub struct Pairing {
    pub open: bool,
    pub mode: Mode,
    pub busy: bool,
    pub discovering: bool,
    pub status: Option<Value>,
    pub discovered: Vec<Value>,
    pub discover_error: Option<String>,
    pub error: Option<String>,
    pub address: TextEdit,
    pub code: TextEdit,
    pub opened: u64,
    pub polling: bool,
    refreshed_pair: bool,
}

impl Default for Pairing {
    fn default() -> Self {
        Self {
            open: false,
            mode: Mode::Connect,
            busy: false,
            discovering: false,
            status: None,
            discovered: Vec::new(),
            discover_error: None,
            error: None,
            address: TextEdit::default(),
            code: TextEdit::default(),
            opened: 0,
            polling: false,
            refreshed_pair: false,
        }
    }
}

fn text_field(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}

fn active_status(part: &Value) -> bool {
    part.get("active").and_then(Value::as_bool).unwrap_or(false)
}

fn format_sas(value: &str) -> String {
    if value.len() == 6 && value.chars().all(|ch| ch.is_ascii_digit()) {
        format!("{} {}", &value[..3], &value[3..])
    } else {
        value.to_owned()
    }
}

fn ensure_poll(app: &mut App) {
    let pairing = &mut app.get_mut::<Machines>().pairing;
    if !pairing.open || pairing.polling {
        return;
    }
    pairing.polling = true;
    after(app, Duration::from_millis(400), poll_tick);
}

fn schedule_poll(app: &mut App) {
    let pairing = &mut app.get_mut::<Machines>().pairing;
    if pairing.open && !pairing.polling {
        pairing.polling = true;
        after(app, Duration::from_millis(400), poll_tick);
    }
}

fn poll_tick(app: &mut App, _tx: &mut Tx) {
    let Some(environment) = primary_environment(app) else {
        app.get_mut::<Machines>().pairing.polling = false;
        return;
    };
    let (opened, open_now) = {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        pairing.polling = false;
        (pairing.opened, pairing.open)
    };
    if !open_now {
        return;
    }
    app.call(&environment, "machines.pairStatus", json!({}), move |app, tx, result| {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if !pairing.open || pairing.opened != opened {
            return;
        }
        match result {
            Ok(value) => {
                let paired =
                    value.get("accept").is_some_and(|part| text_field(part, "status") == "paired")
                        || value
                            .get("requester")
                            .is_some_and(|part| text_field(part, "status") == "paired");
                pairing.status = Some(value);
                if paired && !pairing.refreshed_pair {
                    pairing.refreshed_pair = true;
                    live::refresh_now(app, tx);
                }
            }
            Err(error) => {
                if pairing.status.is_none() {
                    pairing.error = Some(error.to_string());
                }
            }
        }
        schedule_poll(app);
        tx.animated();
    });
    ensure_poll(app);
}

pub fn open_dialog(app: &mut App, tx: &mut Tx) {
    let pairing = &mut app.get_mut::<Machines>().pairing;
    let opened = pairing.opened + 1;
    *pairing = Pairing { opened, ..Pairing::default() };
    pairing.open = true;
    open(app, tx, DIALOG);
    ensure_poll(app);
    start_connect(app, tx);
}

fn cancel_request(app: &mut App) {
    let Some(environment) = primary_environment(app) else { return };
    app.call(&environment, "machines.pairCancel", json!({}), |_app, _tx, _result| {});
}

fn dismiss(app: &mut App, tx: &mut Tx) {
    let pairing = &mut app.get_mut::<Machines>().pairing;
    if !pairing.open {
        return;
    }
    pairing.open = false;
    pairing.polling = false;
    pairing.mode = Mode::Connect;
    cancel_request(app);
    close(app, tx, DIALOG);
    tx.animated();
}

fn select_tab(app: &mut App, index: usize, tx: &mut Tx) {
    let target = if index == 0 { Mode::Accept } else { Mode::Connect };
    if app.get::<Machines>().pairing.mode == target {
        return;
    }
    cancel_request(app);
    {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        pairing.mode = target;
        pairing.error = None;
        pairing.busy = false;
        pairing.discovering = false;
        pairing.status = None;
        pairing.discovered.clear();
        pairing.discover_error = None;
        pairing.refreshed_pair = false;
    }
    match target {
        Mode::Accept => start_accept(app, tx),
        Mode::Connect => start_connect(app, tx),
    }
}

fn start_accept(app: &mut App, tx: &mut Tx) {
    let Some(environment) = primary_environment(app) else { return };
    let opened = {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        pairing.mode = Mode::Accept;
        pairing.status = None;
        pairing.error = None;
        pairing.busy = true;
        pairing.refreshed_pair = false;
        pairing.opened
    };
    app.call(&environment, "machines.pairStart", json!({}), move |app, tx, result| {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if pairing.opened != opened {
            return;
        }
        pairing.busy = false;
        match result {
            Ok(value) => pairing.status = Some(value),
            Err(error) => pairing.error = Some(error.to_string()),
        }
        schedule_poll(app);
        tx.animated();
    });
    ensure_poll(app);
    tx.animated();
}

fn start_connect(app: &mut App, tx: &mut Tx) {
    let pairing = &mut app.get_mut::<Machines>().pairing;
    pairing.mode = Mode::Connect;
    pairing.status = None;
    pairing.error = None;
    pairing.discover_error = None;
    pairing.discovered.clear();
    pairing.refreshed_pair = false;
    tx.animated();
    discover_now(app, tx);
}

fn discover_now(app: &mut App, tx: &mut Tx) {
    let Some(environment) = primary_environment(app) else { return };
    let opened = {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if pairing.discovering {
            return;
        }
        pairing.discovering = true;
        pairing.discover_error = None;
        pairing.opened
    };
    app.call(&environment, "machines.pairDiscover", json!({}), move |app, tx, result| {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if pairing.opened != opened {
            return;
        }
        pairing.discovering = false;
        match result {
            Ok(value) => {
                pairing.discovered =
                    value.get("peers").and_then(Value::as_array).cloned().unwrap_or_default();
                pairing.discover_error =
                    value.get("error").and_then(Value::as_str).map(str::to_string);
            }
            Err(error) => pairing.discover_error = Some(error.to_string()),
        }
        tx.animated();
    });
    tx.animated();
}

fn use_peer(app: &mut App, tx: &mut Tx, address: String) {
    let pairing = &mut app.get_mut::<Machines>().pairing;
    pairing.address.text = address;
    pairing.error = None;
    tx.animated();
}

fn connect_now(app: &mut App, tx: &mut Tx) {
    let Some(environment) = primary_environment(app) else { return };
    let opened = {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        let address = pairing.address.text.trim().to_owned();
        let code = pairing.code.text.trim().to_owned();
        if pairing.busy {
            return;
        }
        if address.is_empty() || code.len() != 6 || !code.chars().all(|ch| ch.is_ascii_digit()) {
            pairing.error =
                Some("Enter the device LAN address (IP:port) and its 6-digit code.".into());
            return;
        }
        pairing.busy = true;
        pairing.error = None;
        pairing.refreshed_pair = false;
        pairing.opened
    };
    let payload = {
        let pairing = &app.get::<Machines>().pairing;
        json!({
            "address": pairing.address.text.trim(),
            "code": pairing.code.text.trim(),
        })
    };
    app.call(&environment, "machines.pairConnect", payload, move |app, tx, result| {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if pairing.opened != opened {
            return;
        }
        pairing.busy = false;
        match result {
            Ok(value) => pairing.status = Some(value),
            Err(error) => pairing.error = Some(error.to_string()),
        }
        schedule_poll(app);
        tx.animated();
    });
    ensure_poll(app);
    tx.animated();
}

fn approve_now(app: &mut App, tx: &mut Tx) {
    let Some(environment) = primary_environment(app) else { return };
    let opened = {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if pairing.busy {
            return;
        }
        pairing.busy = true;
        pairing.error = None;
        pairing.opened
    };
    app.call(&environment, "machines.pairApprove", json!({}), move |app, tx, result| {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if pairing.opened != opened {
            return;
        }
        pairing.busy = false;
        match result {
            Ok(value) => pairing.status = Some(value),
            Err(error) => pairing.error = Some(error.to_string()),
        }
        schedule_poll(app);
        tx.animated();
    });
    tx.animated();
}

fn reject_now(app: &mut App, tx: &mut Tx) {
    let Some(environment) = primary_environment(app) else { return };
    let opened = {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        pairing.error = None;
        pairing.opened
    };
    app.call(&environment, "machines.pairReject", json!({}), move |app, tx, result| {
        let pairing = &mut app.get_mut::<Machines>().pairing;
        if pairing.opened != opened {
            return;
        }
        match result {
            Ok(value) => pairing.status = Some(value),
            Err(error) => pairing.error = Some(error.to_string()),
        }
        tx.animated();
    });
    tx.animated();
}

fn cancel_and_close(app: &mut App, tx: &mut Tx) {
    dismiss(app, tx);
}

fn status_part(app: &App) -> (Value, Value) {
    let Some(status) = app.get::<Machines>().pairing.status.as_ref() else {
        return (Value::Null, Value::Null);
    };
    let accept =
        status.get("accept").filter(|part| part.is_object()).cloned().unwrap_or(Value::Null);
    let requester =
        status.get("requester").filter(|part| part.is_object()).cloned().unwrap_or(Value::Null);
    (accept, requester)
}

fn compact_status(app: &App, part: &Value) -> String {
    match text_field(part, "status").as_str() {
        "connecting" => t!(app, "Connecting…"),
        "waiting_other" => t!(app, "Waiting for peer"),
        "paired" => t!(app, "Paired"),
        "rejected" => t!(app, "Rejected"),
        "cancelled" => t!(app, "Cancelled"),
        "expired" => t!(app, "Expired"),
        "locked" => t!(app, "Locked · too many attempts"),
        "failed" => t!(app, "Failed"),
        _ => String::new(),
    }
}

fn peer_block(app: &App, part: &Value) -> Option<rune::El> {
    let peer = part.get("peer").filter(|peer| peer.is_object())?;
    let c = &app.colors;
    let name = text_field(peer, "name");
    let fingerprint = text_field(peer, "fingerprint");
    let sas = format_sas(&text_field(peer, "sas"));
    Some(
        col()
            .w_full()
            .gap(6.0)
            .padding(12.0)
            .radius(8.0)
            .fill(c.text.alpha(0.05))
            .child(
                text(name)
                    .key("pair-peer-name")
                    .font(font::ROW_MEDIUM)
                    .color(c.text)
                    .wrap_anywhere(),
            )
            .child(
                text(fingerprint)
                    .key("pair-peer-fingerprint")
                    .font(font::SMALL)
                    .color(c.text_muted)
                    .wrap_anywhere()
                    .selectable(true),
            )
            .child(
                row()
                    .gap(8.0)
                    .items_center()
                    .child(text(t!(app, "SAS")).font(font::SMALL).color(c.text_muted))
                    .child(
                        text(sas)
                            .key("pair-sas")
                            .font(font::ROW_MEDIUM)
                            .color(c.text)
                            .selectable(true),
                    ),
            ),
    )
}

fn error_line(app: &App, error: Option<&String>) -> Option<rune::El> {
    error.map(|error| {
        text(error.clone())
            .key("pair-error")
            .font(font::SMALL)
            .color(app.colors.error)
            .wrap_anywhere()
            .role("alert")
    })
}

fn visible_error(
    app: &App,
    part: &Value,
    local: Option<&String>,
    status: &str,
) -> Option<rune::El> {
    let error = local.cloned().or_else(|| {
        part.get("error").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string)
    });
    let error =
        error.filter(|_| !matches!(status, "expired" | "cancelled" | "rejected" | "locked"));
    error_line(app, error.as_ref())
}

fn accept_body(app: &App) -> rune::El {
    let c = &app.colors;
    let pairing = &app.get::<Machines>().pairing;
    let (accept, _) = status_part(app);
    let status = text_field(&accept, "status");
    let code = text_field(&accept, "code");
    let address = text_field(&accept, "lanAddress");
    let remaining_ms = accept.get("ttlRemainingMs").and_then(Value::as_u64).unwrap_or(0);
    let seconds = remaining_ms.div_ceil(1000);
    let mut body = col().w_full().gap(12.0);
    if accept.is_object() {
        if status == "waiting" && !code.is_empty() {
            body = body.child(
                col()
                    .w_full()
                    .gap(4.0)
                    .child(text(t!(app, "Code")).font(font::SMALL).color(c.text_muted))
                    .child(
                        row()
                            .w_full()
                            .gap(12.0)
                            .items_end()
                            .child(
                                text(code)
                                    .key("pair-code")
                                    .font(font::TITLE.features("'tnum' 1"))
                                    .color(c.text)
                                    .selectable(true),
                            )
                            .child(
                                text(format!("{seconds}s"))
                                    .key("pair-countdown")
                                    .font(font::SMALL)
                                    .color(c.text_muted),
                            ),
                    ),
            );
            body = body.child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(text(t!(app, "LAN")).font(font::SMALL).color(c.text_muted))
                    .child(
                        text(address)
                            .key("pair-address")
                            .font(font::MONO)
                            .color(c.text)
                            .wrap_anywhere()
                            .selectable(true)
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0),
                    ),
            );
        }
        if let Some(peer) = peer_block(app, &accept) {
            body = body.child(peer);
        }
        let label = compact_status(app, &accept);
        if !label.is_empty() {
            body = body
                .child(text(label).key("pair-status-text").font(font::SMALL).color(c.text_muted));
        }
    }
    if let Some(line) = visible_error(app, &accept, pairing.error.as_ref(), &status) {
        body = body.child(line);
    }
    if let Some(message) =
        accept.get("discoveryError").and_then(Value::as_str).filter(|value| !value.is_empty())
    {
        if let Some(line) = error_line(app, Some(&message.to_string())) {
            body = body.child(line);
        }
    }
    body
}

fn connect_body(app: &App) -> rune::El {
    let c = &app.colors;
    let pairing = &app.get::<Machines>().pairing;
    let (_, requester) = status_part(app);
    let req_status = text_field(&requester, "status");
    let active = active_status(&requester);
    let waiting = matches!(req_status.as_str(), "pending" | "waiting_other" | "paired");
    let mut body = col().w_full().gap(12.0);
    if waiting {
        if let Some(peer) = peer_block(app, &requester) {
            body = body.child(peer);
        }
        let label = compact_status(app, &requester);
        if !label.is_empty() {
            body = body
                .child(text(label).key("pair-status-text").font(font::SMALL).color(c.text_muted));
        }
    } else {
        body = body.child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(text(t!(app, "Devices")).font(font::SMALL).color(c.text_muted).grow(1.0))
                .child(
                    Button::icon(Icon::RefreshCw, t!(app, "Refresh"))
                        .key("pair-discover")
                        .size(ButtonSize::Sm)
                        .ghost()
                        .disabled(pairing.discovering)
                        .on_press(discover_now)
                        .build(app),
                ),
        );
        if pairing.discovering {
            body = body.child(
                text(t!(app, "Searching…"))
                    .key("pair-discover-empty")
                    .font(font::SMALL)
                    .color(c.text_muted),
            );
        } else if pairing.discovered.is_empty() {
            let message = pairing.discover_error.clone().unwrap_or_else(|| t!(app, "No devices"));
            body = body.child(
                text(message)
                    .key("pair-discover-empty")
                    .font(font::SMALL)
                    .color(if pairing.discover_error.is_some() { c.error } else { c.text_muted })
                    .wrap_anywhere(),
            );
        } else {
            for (index, peer) in pairing.discovered.iter().enumerate() {
                let address = text_field(peer, "address");
                let name = text_field(peer, "name");
                let use_address = address.clone();
                let choose = Button::new(t!(app, "Use"))
                    .key(format!("pair-use-peer-{index}"))
                    .size(ButtonSize::Sm)
                    .disabled(pairing.busy || active)
                    .on_press(move |app, tx| use_peer(app, tx, use_address.clone()))
                    .build(app);
                body = body.child(
                    row()
                        .key(format!("pair-peer-{index}"))
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .padding(8.0)
                        .radius(8.0)
                        .fill(c.text.alpha(0.05))
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(
                                    text(name).font(font::ROW_MEDIUM).color(c.text).wrap_anywhere(),
                                )
                                .child(
                                    text(address)
                                        .font(font::SMALL)
                                        .color(c.text_muted)
                                        .wrap_anywhere(),
                                ),
                        )
                        .child(choose),
                );
            }
        }
        let address_label = t!(app, "Address");
        let address_input = input(&pairing.address, address_label.clone(), FieldSize::Md)
            .placeholder("192.168.0.12:54321")
            .on_edit(|app: &mut App| &mut app.get_mut::<Machines>().pairing.address)
            .on_submit(connect_now)
            .disabled(pairing.busy || active)
            .build(&app.kit)
            .key("pair-manual-address")
            .w_full();
        let code_label = t!(app, "Code");
        let code_input = input(&pairing.code, code_label.clone(), FieldSize::Md)
            .placeholder("000000")
            .on_edit(|app: &mut App| &mut app.get_mut::<Machines>().pairing.code)
            .on_submit(connect_now)
            .disabled(pairing.busy || active)
            .build(&app.kit)
            .key("pair-code-input")
            .w_full();
        body = body.child(
            col()
                .w_full()
                .gap(4.0)
                .child(text(address_label).font(font::SMALL).color(c.text_muted))
                .child(address_input),
        );
        body = body.child(
            col()
                .w_full()
                .gap(4.0)
                .child(text(code_label).font(font::SMALL).color(c.text_muted))
                .child(code_input),
        );
        let label = compact_status(app, &requester);
        if !label.is_empty() {
            body = body
                .child(text(label).key("pair-status-text").font(font::SMALL).color(c.text_muted));
        }
    }
    if let Some(line) = visible_error(app, &requester, pairing.error.as_ref(), &req_status) {
        body = body.child(line);
    }
    body
}

pub fn dialog(app: &App) {
    if !is_open(app, DIALOG) {
        return;
    }
    let pairing = &app.get::<Machines>().pairing;
    let labels = [t!(app, "This PC"), t!(app, "Connect to device")];
    let selected = usize::from(pairing.mode == Mode::Connect);
    let tabbar = tabs(app, "pair-tabs", &labels, selected, select_tab);
    let mut dialog =
        Dialog::new(DIALOG, t!(app, "Add device")).width(480.0).on_close(dismiss).child(tabbar);
    match pairing.mode {
        Mode::Accept => {
            dialog = dialog.child(accept_body(app));
            let (accept, _) = status_part(app);
            let status = text_field(&accept, "status");
            let approved = accept.get("approved").and_then(Value::as_bool).unwrap_or(false);
            if status == "pending" {
                dialog = dialog
                    .action(Button::new(t!(app, "Reject")).key("pair-reject").on_press(reject_now))
                    .action(
                        Button::new(t!(app, "Approve"))
                            .key("pair-approve")
                            .primary()
                            .disabled(approved)
                            .on_press(approve_now),
                    );
            } else if status == "paired" {
                dialog = dialog.action(
                    Button::new(t!(app, "Done"))
                        .key("pair-done")
                        .primary()
                        .on_press(cancel_and_close),
                );
            }
        }
        Mode::Connect => {
            dialog = dialog.child(connect_body(app));
            let (_, requester) = status_part(app);
            let status = text_field(&requester, "status");
            let approved = requester.get("approved").and_then(Value::as_bool).unwrap_or(false);
            if status == "pending" {
                dialog = dialog
                    .action(Button::new(t!(app, "Reject")).key("pair-reject").on_press(reject_now))
                    .action(
                        Button::new(t!(app, "Confirm"))
                            .key("pair-approve")
                            .primary()
                            .disabled(approved)
                            .on_press(approve_now),
                    );
            } else if status == "waiting_other" {
                dialog = dialog
                    .action(Button::new(t!(app, "Reject")).key("pair-reject").on_press(reject_now))
                    .action(
                        Button::new(t!(app, "Confirm"))
                            .key("pair-approve")
                            .primary()
                            .disabled(true),
                    );
            } else if status == "paired" {
                dialog = dialog.action(
                    Button::new(t!(app, "Done"))
                        .key("pair-done")
                        .primary()
                        .on_press(cancel_and_close),
                );
            } else {
                let address = pairing.address.text.trim();
                let code = pairing.code.text.trim();
                let valid = !address.is_empty()
                    && code.len() == 6
                    && code.chars().all(|ch| ch.is_ascii_digit());
                let label = if pairing.busy || status == "connecting" {
                    t!(app, "Connecting…")
                } else {
                    t!(app, "Connect")
                };
                dialog = dialog.action(
                    Button::new(label)
                        .key("pair-connect")
                        .primary()
                        .disabled(pairing.busy || status == "connecting" || !valid)
                        .on_press(connect_now),
                );
            }
        }
    }
    dialog.build(app, |dialog| dialog);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sas_is_displayed_in_two_groups() {
        assert_eq!(format_sas("123456"), "123 456");
        assert_eq!(format_sas("000042"), "000 042");
        assert_eq!(format_sas("bad"), "bad");
    }
}
