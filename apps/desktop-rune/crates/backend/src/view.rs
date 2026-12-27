//! The password an SSH host asks for. HelmR hosts are attached connections, so there is no local
//! server failure dialog.

use std::time::Duration;

use rune::{Cx, El, TextEdit, Tx, el, text};
use t3_core::App;
use t3_prefs::Arg;
use t3_ui::{Button, Dialog, FieldSize, font, input};

use crate::ssh::PasswordQuestion;
use crate::state::Backend;

const PASSWORD: &str = "backend-password";

pub fn overlay(app: &App, _: &mut Cx<App>) -> El {
    password(app);
    el()
}

/// Queues a question from an SSH connection that is waiting on another thread.
pub fn ask(app: &mut App, tx: &mut Tx, question: PasswordQuestion) {
    let left = question.expires_at_ms - t3_prefs::now_ms();
    let expires_at = question.expires_at_ms;
    let backend = app.get_mut::<Backend>();
    backend.questions.push_back(question);
    if backend.questions.len() == 1 {
        t3_ui::open(app, tx, PASSWORD);
    }
    let left = Duration::from_millis(left.max(0).unsigned_abs());
    // The answer box goes and the dialog says so.
    t3_ui::after(app, left, move |app, _| {
        let first = app.get::<Backend>().questions.front();
        if first.is_some_and(|question| question.expires_at_ms == expires_at) {
            app.get_mut::<Backend>().answer = TextEdit::default();
        }
    });
}

/// Answers the question on screen, or cancels it with `None`, and moves on to the next.
fn answer(app: &mut App, tx: &mut Tx, answer: Option<String>) {
    let backend = app.get_mut::<Backend>();
    backend.answer = TextEdit::default();
    if let Some(question) = backend.questions.pop_front() {
        let _ = question.answer.send(answer);
    }
    if backend.questions.is_empty() {
        t3_ui::close(app, tx, PASSWORD);
    } else {
        t3_ui::open(app, tx, PASSWORD);
    }
}

fn submit(app: &mut App, tx: &mut Tx) {
    let typed = app.get::<Backend>().answer.text.to_owned();
    if !typed.is_empty() {
        answer(app, tx, Some(typed));
    }
}

fn password(app: &App) {
    let backend = app.get::<Backend>();
    let Some(question) = backend.questions.front() else { return };
    let t = |source: &str, args: &[(&str, Arg)]| t3_prefs::t(app, source, args);
    let host = Arg::from(question.host.as_str());
    let title = t("SSH verification required", &[]);
    Dialog::new(PASSWORD, title).on_close(|app, tx| answer(app, tx, None)).build(app, |dialog| {
        let c = &app.colors;
        if question.expires_at_ms <= t3_prefs::now_ms() {
            let expired = t("This SSH verification prompt expired. Try connecting again.", &[]);
            return dialog.child(text(expired).font(font::BODY).color(c.error).wrap()).action(
                Button::new(t("Dismiss", &[]))
                    .key("backend-dismiss")
                    .on_press(|app, tx| answer(app, tx, None)),
            );
        }
        let label = t("Enter the SSH password or verification code for {hostSpec}.", &[("hostSpec", host.clone())]);
        let field = input(&backend.answer, label.clone(), FieldSize::Md)
            .secure()
            .autofocus()
            .on_edit(|app: &mut App| &mut app.get_mut::<Backend>().answer)
            .on_submit(submit);
        dialog
            .description(t("Enter the password or verification code required by {code}. T3 Code passes your response to the local SSH process and keeps it in memory to reuse for this host. T3 Code does not write it to disk.", &[("code", host)]))
            .child(t3_ui::labelled(app, &label, field.build(&app.kit).key("backend-answer"), None))
            .child(
                text(t("SSH keys may replace a password, but your server can still require a verification code.", &[]))
                    .font(font::SMALL)
                    .color(c.text_muted)
                    .wrap(),
            )
            .action(
                Button::new(t("Cancel", &[]))
                    .key("backend-cancel")
                    .on_press(|app, tx| answer(app, tx, None)),
            )
            .action(
                Button::new(t("Continue", &[]))
                    .key("backend-continue")
                    .primary()
                    .disabled(backend.answer.text.is_empty())
                    .on_press(submit),
            )
    });
}
