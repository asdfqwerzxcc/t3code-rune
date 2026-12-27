//! Requests that were answered, task lists, notices, and kinds this build does not know.

use rune::{Color, Cx, El, Tx, col, el, row, text};
use serde_json::{Map, Value};
use t3_core::{App, ThreadRef};
use t3_prefs::t;
use t3_store::{
    ApprovalRequest, Attachment, DynamicTool, Item, NotificationItem, PlanStep, Question,
    QuestionOption, QuestionShot, Status, SystemNotice, TodoList, UserInputRequest,
};
use t3_timeline_user::{Media, Source, open_media, thumbnail};
use t3_ui::{Icon, font, icon, text_button};

use crate::line::{self, Line};
use crate::{lifecycle, text as plain, tool_sign_in};

pub(crate) fn todo_list(app: &App, item: &Item, list: &TodoList) -> El {
    let done = list.steps.iter().filter(|step| step.status == Status::Completed).count();
    let next = |step: &&PlanStep| step.status == Status::Running;
    let current = list.steps.iter().find(next);
    let current = current.or_else(|| {
        list.steps
            .iter()
            .find(|step| !step.status.is_terminal())
            .filter(|_| item.status.is_active())
    });
    let args = [("done", done.into()), ("total", list.steps.len().into())];
    let mut label = t(app, "Tasks {done}/{total}", &args);
    if let Some(step) = current {
        label = format!("{label} \u{b7} {}", plain::one_line(&step.text));
    }
    let words = line::words(app, label.clone());
    Line::new(format!("todo-{}", item.id), line::mark(app, Icon::ListTodo), words, label)
        .detail(app, || {
            let why = list.explanation.as_deref().map(str::trim).filter(|why| !why.is_empty());
            col()
                .w_full()
                .gap(4.0)
                .children(why.map(|why| line::prose(why, app.colors.text_muted)))
                .children(list.steps.iter().map(|step| todo_step(app, step)))
        })
        .build(app)
}

fn todo_step(app: &App, step: &PlanStep) -> El {
    let c = &app.colors;
    let (glyph, ink) = match step.status {
        Status::Completed => (Icon::Check, c.success),
        Status::Failed => (Icon::X, c.error),
        Status::Running => (Icon::ArrowRight, c.text_strong),
        Status::Cancelled | Status::Interrupted => (Icon::Minus, c.text_faint),
        _ => (Icon::Circle, c.text_faint),
    };
    let words = if step.status == Status::Running { c.text } else { c.text_muted };
    row()
        .w_full()
        .gap(8.0)
        .items_start()
        .child(row().h(22.0).items_center().child(icon(glyph, 14.0).color(ink)))
        .child(line::prose(step.text.clone(), words))
}

/// Something the person answered, by question id: `{answers, attachmentsByQuestionId}`, or just
/// the answers from older servers.
struct Answers<'a> {
    answers: &'a Value,
    files: &'a Value,
}

impl<'a> Answers<'a> {
    fn new(answer: &'a Value) -> Self {
        let answers = answer.get("answers").filter(|answers| answers.is_object());
        Self { answers: answers.unwrap_or(answer), files: &answer["attachmentsByQuestionId"] }
    }

    fn of(&self, question: &Question) -> Vec<String> {
        let label = |value: &str| {
            let picked = question.options.iter().find(|option| option_key(option) == value);
            picked.map_or(value, |option| &option.label).to_owned()
        };
        let given = match &self.answers[&*question.id] {
            Value::Array(many) => many.iter().filter_map(Value::as_str).map(label).collect(),
            Value::String(one) if !one.trim().is_empty() => vec![label(one)],
            Value::Bool(yes) => vec![yes.to_string()],
            Value::Number(number) => vec![number.to_string()],
            // A review answer: { version, picked, none, comment, notes }.
            Value::Object(map) if map.contains_key("picked") => map
                .get("picked")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(label).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let files = self.files[&*question.id].as_array().into_iter().flatten();
        let files: Vec<&str> = files.filter_map(|file| file["name"].as_str()).collect();
        if files.is_empty() { given } else { given.into_iter().chain([files.join(", ")]).collect() }
    }

    fn review(&self, question: &Question) -> Option<&Map<String, Value>> {
        self.answers[&*question.id].as_object().filter(|map| map.contains_key("picked"))
    }
}

pub(crate) fn questions(
    app: &App,
    thread: &ThreadRef,
    item: &Item,
    request: &UserInputRequest,
) -> El {
    let c = &app.colors;
    let answers = request.question_answer.as_ref().map(Answers::new);
    let review = request.questions.iter().any(Question::is_review);
    let label = match (answers.is_some(), review) {
        (true, true) => "Design review \u{b7} answered",
        (false, true) => "Design review \u{b7} closed",
        (true, false) => "Answered questions",
        (false, false) => "Input requested",
    };
    let label = t(app, label, &[]);
    let given: Vec<Vec<String>> = request
        .questions
        .iter()
        .map(|question| answers.as_ref().map_or(Vec::new(), |answers| answers.of(question)))
        .collect();
    let asked = request.questions.first().map(|question| plain::one_line(&question.question));
    let said = given.iter().filter(|given| !given.is_empty()).map(|given| given.join(", "));
    let said = plain::one_line(&said.collect::<Vec<_>>().join(" \u{b7} "));
    let preview = if said.is_empty() { asked.unwrap_or_default() } else { said };

    let words = row()
        .gap(8.0)
        .items_center()
        .min_w(0.0)
        .shrink()
        .child(line::words(app, label.clone()).shrink_by(0.0))
        .child(text(preview).font(line::TEXT).color(c.text_faint).truncate().shrink());
    let by = request.answered_by.as_ref().map(|by| {
        row()
            .gap(4.0)
            .items_center()
            .child(text(t(app, "answered by", &[])).font(font::SMALL).color(c.text_faint))
            .child(lifecycle::thread_link(app, &item.id, thread, by))
    });
    let mark = line::mark(app, if review { Icon::Star } else { Icon::MessageCircleQuestion });
    let line = Line::new(format!("questions-{}", item.id), mark, words, label).end_opt(by);
    line.detail(app, || {
        if review {
            let entries = request
                .questions
                .iter()
                .map(|question| review_question(app, thread, question, answers.as_ref()));
            return col().w_full().gap(14.0).children(entries);
        }
        let entries = request.questions.iter().zip(given).map(|(question, given)| {
            let answer = match (given.is_empty(), answers.is_some()) {
                (false, _) => Some(given.join(", ")),
                (true, true) if question.multi_select => Some(t(app, "None selected", &[])),
                _ => None,
            };
            col()
                .w_full()
                .gap(2.0)
                .child(line::prose(question.question.clone(), c.text_muted))
                .children(answer.map(|answer| line::prose(answer, c.text)))
        });
        col().w_full().gap(10.0).children(entries)
    })
    .build(app)
}

fn chip_label(app: &App, label: String, ink: Color) -> El {
    let _ = app;
    row()
        .px(6.0)
        .py(1.0)
        .radius(6.0)
        .fill(ink.alpha(0.14))
        .child(text(label).font(font::SMALL).color(ink))
}

/// A submitted design review, read-only: what was picked, the comments, and the version that was
/// answered. Nothing here can be edited. The shot thumbnails still open the image viewer.
fn review_question(
    app: &App,
    thread: &ThreadRef,
    question: &Question,
    answers: Option<&Answers>,
) -> El {
    let c = &app.colors;
    let answer = answers.and_then(|answers| answers.review(question));
    let picked: Vec<&str> = answer
        .and_then(|map| map.get("picked"))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let none = answer.and_then(|map| map.get("none")).and_then(Value::as_bool) == Some(true);
    let comment = review_comment(question, answer);
    let notes = review_notes(question, answer);
    let mut meta = row().key("meta").gap(6.0).items_center();
    if let Some(version) = question.version.as_deref() {
        meta = meta.child(chip_label(app, version.to_string(), c.text_muted));
    }
    if answers.is_some() {
        meta = meta.child(chip_label(app, t(app, "Read-only", &[]), c.text_muted));
    }
    let mut out = col()
        .key(format!("review-{}", question.id))
        .w_full()
        .gap(8.0)
        .child(line::prose(question.question.clone(), c.text_muted))
        .child(meta);
    for (index, option) in question.options.iter().enumerate() {
        let key = option_key(option);
        let on = picked.contains(&key);
        let mut title = row().key("title").w_full().gap(6.0).items_center().child(
            text(&option.label)
                .font(font::BODY_MEDIUM)
                .color(if on { c.text_strong } else { c.text })
                .wrap(),
        );
        if on {
            title = title.child(icon(Icon::Check, 14.0).color(c.success));
        }
        if option.recommended == Some(true) {
            title = title.child(chip_label(app, t(app, "Recommended", &[]), c.attention));
        }
        if !option.pickable() {
            title = title.child(chip_label(app, t(app, "Reference", &[]), c.text_muted));
        }
        let detail = Some(option.description.trim())
            .filter(|text| !text.is_empty() && *text != option.label.trim());
        let note = review_note(notes, key, &picked, none);
        let shots = read_shots(app, thread, question, option);
        let mut entry = col()
            .key(format!("review-option-{index}"))
            .w_full()
            .gap(4.0)
            .padding(8.0)
            .radius(8.0)
            .fill(if on { c.accent_soft() } else { Color::TRANSPARENT })
            .child(title);
        if let Some(detail) = detail {
            entry = entry.child(text(detail).font(font::ROW).color(c.text_muted).wrap());
        }
        if let Some(shots) = shots {
            entry = entry.child(shots);
        }
        if let Some(note) = note {
            entry = entry.child(
                row()
                    .key("note")
                    .w_full()
                    .gap(6.0)
                    .child(text(t(app, "Comment:", &[])).font(font::SMALL).color(c.text_faint))
                    .child(text(note).font(font::ROW).color(c.text).wrap()),
            );
        }
        out = out.child(entry);
    }
    if none {
        out = out.child(text(t(app, "None of these", &[])).font(font::ROW).color(c.text_muted));
    }
    if let Some(comment) = comment {
        out = out.child(
            row()
                .key("comment")
                .w_full()
                .gap(6.0)
                .child(text(t(app, "Comment:", &[])).font(font::SMALL).color(c.text_faint))
                .child(text(comment).font(font::ROW).color(c.text).wrap()),
        );
    }
    out
}

/// The canonical answer value of an option: an explicit provider value stays exact, while a
/// label-only option uses its trimmed label, matching the client and shim validator.
fn option_key(option: &QuestionOption) -> &str {
    option.value.as_deref().unwrap_or(option.label.trim())
}

fn review_comment<'a>(
    question: &Question,
    answer: Option<&'a Map<String, Value>>,
) -> Option<&'a str> {
    if question.allow_custom_answer == Some(false) {
        return None;
    }
    answer
        .and_then(|map| map.get("comment"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn review_notes<'a>(
    question: &Question,
    answer: Option<&'a Map<String, Value>>,
) -> Option<&'a Map<String, Value>> {
    if question.allow_custom_answer == Some(false) {
        return None;
    }
    answer.and_then(|map| map.get("notes")).and_then(Value::as_object)
}

/// A per-choice comment is shown only on a choice that was actually picked, and never beside
/// "None of these"./
fn review_note<'a>(
    notes: Option<&'a Map<String, Value>>,
    key: &str,
    picked: &[&str],
    none: bool,
) -> Option<&'a str> {
    if none || !picked.contains(&key) {
        return None;
    }
    notes
        .and_then(|notes| notes.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn read_shots(
    app: &App,
    thread: &ThreadRef,
    question: &Question,
    option: &QuestionOption,
) -> Option<El> {
    if option.shots.is_empty() {
        return None;
    }
    let c = &app.colors;
    let prefix = format!("{}-{}", question.id, option.value.as_deref().unwrap_or(&option.label));
    let mut media: Vec<Media> = Vec::new();
    let mut groups: Vec<(String, Vec<(usize, QuestionShot, Media)>)> = Vec::new();
    for shot in &option.shots {
        let Some(item) = read_shot_media(thread, &prefix, shot) else { continue };
        let index = media.len();
        media.push(item.clone());
        let group = shot.group.to_string();
        match groups.iter_mut().find(|(name, _)| *name == group) {
            Some((_, list)) => list.push((index, shot.clone(), item)),
            None => groups.push((group, vec![(index, shot.clone(), item)])),
        }
    }
    if media.is_empty() {
        return None;
    }
    let groups: Vec<El> = groups
        .into_iter()
        .map(|(group, items)| {
            let thumbs: Vec<El> = items
                .into_iter()
                .map(|(index, shot, item)| {
                    let all = media.clone();
                    let thread = thread.clone();
                    let thumb = thumbnail(app, &item, [108.0, 68.0], 6.0).on_press(
                        move |app: &mut App, tx: &mut Tx| {
                            open_media(app, tx, all.clone(), index, Some(thread.clone()));
                        },
                    );
                    col().key(format!("shot-{}", shot.id)).gap(2.0).items_center().child(thumb)
                })
                .collect();
            col()
                .key(format!("shot-group-{group}"))
                .gap(3.0)
                .child(text(group).font(font::SMALL).color(c.text_faint))
                .child(row().gap(6.0).items_start().children(thumbs))
        })
        .collect();
    Some(col().key("shots").w_full().gap(6.0).children(groups))
}

fn read_shot_media(thread: &ThreadRef, prefix: &str, shot: &QuestionShot) -> Option<Media> {
    let name = if shot.label.trim().is_empty() { shot.id.to_string() } else { shot.label.clone() };
    let accessible = shot
        .alt
        .as_deref()
        .map(str::trim)
        .filter(|alt| !alt.is_empty())
        .or_else(|| (!shot.label.trim().is_empty()).then_some(shot.label.trim()))
        .or_else(|| shot.caption.as_deref().map(str::trim).filter(|caption| !caption.is_empty()))
        .unwrap_or(name.as_str())
        .to_string();
    let source = if let Some(id) = shot.attachment_id.clone() {
        let file = Attachment {
            kind: "image".into(),
            id,
            name: format!("{name}.png"),
            mime_type: "image/png".into(),
            size_bytes: 0,
            full_size_bytes: None,
            source: None,
        };
        Source::attachment(&thread.environment, &file)
    } else if let Some(url) = shot.url.as_deref() {
        Source::url(url)
    } else {
        return None;
    };
    Some(Media::image(format!("{prefix}-{}", shot.id), source, name).alt(accessible))
}

pub(crate) fn approval(app: &App, item: &Item, request: &ApprovalRequest) -> El {
    let title = item.title.as_deref().map(str::trim).filter(|title| !title.is_empty());
    let label = title.map_or_else(|| t(app, "Approval requested", &[]), str::to_owned);
    let kind = request.request_kind.as_str().replace(['_', '-'], " ");
    let prompt = request.prompt.as_deref().map(str::trim).filter(|prompt| !prompt.is_empty());
    let what = plain::one_line(prompt.unwrap_or(&kind));
    let words = row()
        .gap(8.0)
        .items_center()
        .min_w(0.0)
        .shrink()
        .child(line::words(app, label.clone()))
        .child(text(what).font(line::TEXT).color(app.colors.text_faint).truncate().shrink());
    let line = Line::new(
        format!("approval-{}", item.id),
        line::mark(app, Icon::ShieldCheck),
        words,
        label,
    );
    match prompt.or(request.reason.as_deref()) {
        Some(_) => line.detail(app, || {
            let parts = [prompt, request.reason.as_deref()].into_iter().flatten();
            col()
                .w_full()
                .gap(6.0)
                .children(parts.map(|part| line::prose(part.trim(), app.colors.text_muted)))
        }),
        None => line,
    }
    .build(app)
}

pub(crate) fn notice(app: &App, thread: &ThreadRef, item: &Item, notice: &SystemNotice) -> El {
    if let Some(card) = tool_sign_in::card(app, thread, item, notice) {
        return card;
    }
    let c = &app.colors;
    let quiet = notice.level.as_deref().is_none_or(|level| level == "info");
    let (glyph, ink) = match quiet {
        true => (Icon::Zap, c.text_faint),
        false => (Icon::TriangleAlert, c.attention),
    };
    let words = line::prose(notice.message.trim(), if quiet { c.text_muted } else { c.attention });
    let key = format!("notice-{}", item.id);
    Line::new(key, icon(glyph, 16.0).color(ink), words, notice.message.clone())
        .end_opt(tool_sign_in::offer(app, thread, item, notice))
        .build(app)
}

/// News about background work. A subagent's is drawn as its row, when it is known.
pub(crate) fn notification(
    app: &App,
    thread: &ThreadRef,
    item: &Item,
    news: &NotificationItem,
) -> El {
    let c = &app.colors;
    let kind = news.source["kind"].as_str().unwrap_or_default();
    let failed = &*news.outcome == "failed";
    let glyph = match kind {
        _ if failed => Icon::CircleAlert,
        "subagent" | "delegated_task" => Icon::Bot,
        "command" => Icon::Terminal,
        "monitor" => Icon::Eye,
        _ => Icon::Zap,
    };
    let mark = icon(glyph, 16.0).color(if failed { c.error } else { c.text_faint });
    let key = format!("news-{}", item.id);
    let mut line = Line::new(
        key.clone(),
        mark,
        line::words(app, plain::one_line(&news.summary)),
        news.summary.clone(),
    );
    let child = news.source["childThreadId"].as_str().filter(|_| kind == "subagent");
    if let Some(child) = child {
        let (parent, child) = (
            thread.clone(),
            ThreadRef { environment: thread.environment.clone(), thread: child.into() },
        );
        let open = text_button(app, format!("{key}-open"), t(app, "Open subagent", &[]), {
            move |app, tx| crate::subagent::open(app, tx, &parent, &child)
        });
        line = line.end(open);
    }
    let detail = news.detail.as_deref().map(str::trim).filter(|detail| !detail.is_empty());
    let line = match detail {
        Some(detail) => line.detail(app, || output(app, detail)),
        None => line,
    };
    let links = news.threads.iter().map(|to| lifecycle::thread_link(app, &key, thread, to));
    match news.threads.is_empty() {
        true => line,
        false => line.below(row().w_full().gap(8.0).flex_wrap().children(links)),
    }
    .build(app)
}

/// What an agent told the person with `send_to_user`, which reads as its own words.
pub(crate) fn sent<'a>(item: &Item, tool: &'a DynamicTool) -> Option<&'a str> {
    let is_message = tool.tool_name.as_deref()?.ends_with("send_to_user");
    let said = tool.input["message"].as_str()?.trim();
    (is_message && item.status == Status::Completed && !said.is_empty()).then_some(said)
}

pub(crate) fn message(
    app: &App,
    cx: &mut Cx<App>,
    thread: &ThreadRef,
    item: &Item,
    said: &str,
) -> El {
    let key = format!("sent-{}", item.id);
    let said = t3_markdown::markdown(app, cx, &key, said, false, Some(thread));
    col()
        .key(format!("{key}-row"))
        .w_full()
        .gap(4.0)
        .role("article")
        .label("T3 Code Rune")
        .child(text("T3 Code Rune").font(font::SMALL_MEDIUM).color(app.colors.text_muted))
        .child(said)
}

/// Raw output: monospaced, cut to what reads at a glance.
pub(crate) fn output(app: &App, value: &str) -> El {
    let c = &app.colors;
    let style = font::MONO;
    col()
        .w_full()
        .max_h(320.0)
        .radius(12.0)
        .fill(t3_markdown::code_fill(c))
        .scroll(rune::ScrollSpec::default())
        .child(
            el().w_full().px(12.0).py(10.0).child(
                text(plain::cut(value, 20_000, "\n..."))
                    .font(style)
                    .color(c.text_muted)
                    .wrap()
                    .w_full()
                    .selectable(true),
            ),
        )
}

/// A kind this build has never heard of still says that it happened.
pub(crate) fn unknown(app: &App, item: &Item, value: &Value) -> El {
    let kind = value["type"].as_str().unwrap_or_default().replace('_', " ");
    let title = item.title.clone().filter(|title| !title.trim().is_empty()).unwrap_or(kind);
    if title.trim().is_empty() {
        return el();
    }
    let words = line::words(app, title.clone());
    Line::new(format!("item-{}", item.id), line::mark(app, Icon::Zap), words, title).build(app)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn question(id: &str) -> Question {
        serde_json::from_value(json!({
            "id": id, "question": "Which?", "options": [{ "label": "Fifty", "value": "50" }],
        }))
        .unwrap()
    }

    #[test]
    fn answers_are_read_in_both_shapes_and_by_their_label() {
        let new = json!({
            "answers": { "a": ["50", "more"] },
            "attachmentsByQuestionId": { "b": [{ "name": "x.png" }, { "name": "y.png" }] },
        });
        let answers = Answers::new(&new);
        assert_eq!(answers.of(&question("a")), ["Fifty", "more"]);
        assert_eq!(answers.of(&question("b")), ["x.png, y.png"]);
        let old = json!({ "a": "50 MB" });
        assert_eq!(Answers::new(&old).of(&question("a")), ["50 MB"]);
        assert!(Answers::new(&old).of(&question("c")).is_empty());
    }

    #[test]
    fn a_review_answer_keeps_its_picks_notes_and_version() {
        let question: Question = serde_json::from_value(json!({
            "id": "design", "question": "Compare designs", "version": "v2", "multiSelect": true,
            "options": [
                { "label": "A. Auto", "value": "A" },
                { "label": "B. One picker", "value": "B" },
            ],
        }))
        .unwrap();
        assert!(question.is_review());
        let answer = json!({ "answers": { "design": {
            "version": "v2", "picked": ["B"], "none": false,
            "comment": "Calmer", "notes": { "B": "Use one button" }
        } } });
        let answers = Answers::new(&answer);
        assert_eq!(answers.of(&question), ["B. One picker"]);
        let review = answers.review(&question).expect("a review answer");
        assert_eq!(review["version"], "v2");
        assert_eq!(review["notes"]["B"], "Use one button");
    }

    #[test]
    fn a_review_answer_shows_notes_only_on_picked_choices() {
        let answer = json!({ "A": "Keep A", "B": "Use B" });
        let notes = answer.as_object();
        assert_eq!(review_note(notes, "B", &["B"], false), Some("Use B"));
        assert_eq!(review_note(notes, "A", &["B"], false), None, "A was not picked");
        assert_eq!(review_note(notes, "B", &["B"], true), None, "None hides comments");
        assert_eq!(review_note(notes, "B", &[], false), None, "no pick, no comment");
    }

    #[test]
    fn label_only_values_are_trimmed_and_custom_answers_respect_the_card() {
        let padded = QuestionOption { label: " A ".into(), ..Default::default() };
        assert_eq!(option_key(&padded), "A");
        let explicit =
            QuestionOption { label: " A ".into(), value: Some(" A ".into()), ..Default::default() };
        assert_eq!(option_key(&explicit), " A ", "explicit provider values stay exact");
        let question: Question = serde_json::from_value(json!({
            "id": "design", "question": "Which?", "version": "v2", "multiSelect": true,
            "allowCustomAnswer": false, "options": [{ "label": " A " }],
        }))
        .unwrap();
        let answer = json!({ "answers": { "design": {
            "version": "v2", "picked": ["A"], "none": false,
            "comment": "hidden", "notes": { "A": "hidden" }
        } } });
        let answers = Answers::new(&answer);
        assert_eq!(answers.of(&question), [" A "], "the canonical pick finds its option label");
        let review = answers.review(&question);
        assert_eq!(review_comment(&question, review), None);
        assert_eq!(review_notes(&question, review), None);
    }
}
