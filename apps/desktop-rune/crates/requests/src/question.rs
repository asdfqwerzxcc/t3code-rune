//! Questions: one page each, answered by options, by words, or by both.

use std::sync::Arc;
use std::time::Duration;

use rune::{
    Color, Cursor, El, Key, KeyEvent, ScrollSpec, Spring, SpringPair, TextEdit, Transition, Tx,
    col, el, row, text,
};
use rune_kit::Markdown;
use t3_core::{App, ThreadRef};
use t3_prefs::{t, t_in};
use t3_store::{Attachment, Item, PendingQuestion, Question, QuestionOption, QuestionShot, Store};
use t3_timeline_user::{Media, Source, open_media, thumbnail};
use t3_ui::{Button, ButtonKind, ButtonSize, Toast, after, font, motion, toast};
use t3_ui::{Icon, icon};

use crate::answer::{Step, takes_text, value};
use crate::approval::{problem, stop_button};
use crate::send;
use crate::state::{Answered, Key as RequestKey, Requests};

/// Long enough to see the choice land before the page moves on.
const SETTLE: Duration = Duration::from_millis(200);
const SLIDE: f32 = 48.0;

/// The set of questions a thread waits on, with what its answer needs.
#[derive(Clone)]
struct Ask {
    key: RequestKey,
    item: Arc<Item>,
}

impl Ask {
    fn new(thread: &ThreadRef, pending: &PendingQuestion) -> Self {
        Self { key: (thread.clone(), pending.id.clone()), item: pending.item.clone() }
    }

    fn state<'a>(&self, app: &'a mut App) -> &'a mut Answered {
        let answered = &mut app.get_mut::<Requests>().answered;
        let entry = answered.entry(self.key.clone()).or_insert_with(|| Answered::new(&self.item));
        // A card sent again with a new version keeps its draft and says it changed elsewhere.
        entry.sync(&self.item);
        entry
    }

    fn is_sent(&self, app: &App) -> bool {
        app.get::<Requests>().outbox.contains(&self.key)
    }
}

fn is_answerable(app: &App, ask: &Ask) -> bool {
    let request = app.get::<Store>().detail(&ask.key.0).and_then(|it| it.request(&ask.key.1));
    request.is_some_and(|request| &*request.response_capability.kind != "not_resumable")
}

fn section_key(id: &str) -> String {
    format!("questions-{id}")
}

fn pick(app: &mut App, tx: &mut Tx, ask: &Ask, index: usize) {
    if ask.is_sent(app) || !is_answerable(app, ask) {
        return;
    }
    let answered = ask.state(app);
    let questions = answered.questions().to_vec();
    let Some(question) = answered.asking.current(&questions) else { return };
    let Some(option) = question.options.get(index) else { return };
    let Some(picked) = answered.asking.pick(question, option) else { return };
    let turn = answered.asking.turn;
    if let Some(aside) = picked.set_aside {
        answered.set_aside(aside);
        let title = t(app, "Your typed text was set aside", &[]);
        let words = "It will be back in the composer once the question is answered.";
        let notice = Toast::info(title).description(t(app, words, &[]));
        toast(app, tx, notice.key("answer-set-aside").thread(ask.key.0.clone()));
    }
    if picked.settles {
        let ask = ask.clone();
        after(app, SETTLE, move |app, tx| {
            let state = app.get::<Requests>().answered.get(&ask.key);
            if state.is_some_and(|it| it.asking.turn == turn && !it.asking.collapsed) {
                tx.animated();
                advance(app, tx, &ask);
            }
        });
    }
}

fn advance(app: &mut App, tx: &mut Tx, ask: &Ask) {
    if ask.is_sent(app) || !is_answerable(app, ask) {
        return;
    }
    let answered = ask.state(app);
    let questions = answered.questions().to_vec();
    match answered.asking.advance(&questions) {
        Step::Stay => {}
        Step::Next => focus_page(app, tx, ask),
        Step::Submit(answers) => send::submit(app, tx, ask.key.clone(), answers),
    }
}

fn back(app: &mut App, tx: &mut Tx, ask: &Ask) {
    let answered = ask.state(app);
    let questions = answered.questions().to_vec();
    if answered.asking.back(&questions) {
        focus_page(app, tx, ask);
    }
}

/// The field or option that had focus leaves with its page.
fn focus_page(app: &mut App, tx: &mut Tx, ask: &Ask) {
    let answered = ask.state(app);
    match answered.asking.current(answered.questions()) {
        Some(question) if question.options.is_empty() => {
            tx.focus_when_shown(answer_key(question), false);
        }
        _ => tx.focus_when_shown(section_key(&ask.key.1), false),
    }
}

fn answer_key(question: &Question) -> String {
    format!("answer-{}", question.id)
}

fn collapse(app: &mut App, ask: &Ask, collapsed: bool) {
    let asking = &mut ask.state(app).asking;
    asking.collapsed = collapsed;
    asking.turn += 1;
}

fn first(app: &App, thread: &ThreadRef) -> Option<Ask> {
    let pending = app.get::<Store>().detail(thread)?.pending_questions();
    pending.first().map(|pending| Ask::new(thread, pending))
}

/// The number of an option key, from zero.
fn digit(event: &KeyEvent) -> Option<usize> {
    let Key::Text(typed) = &event.key else { return None };
    let digit = typed.parse::<usize>().ok().filter(|digit| typed.len() == 1 && *digit > 0)?;
    Some(digit - 1)
}

/// Lets the number keys work as soon as a thread with a question opens.
pub fn take_focus(app: &mut App, tx: &mut Tx, thread: &ThreadRef) {
    if let Some(ask) = first(app, thread).filter(|_| !tx.text_focused()) {
        focus_page(app, tx, &ask);
    }
}

/// Number keys, Return and Escape while no field has the focus.
pub fn keys(app: &mut App, tx: &mut Tx, thread: &ThreadRef, event: &KeyEvent) -> bool {
    let Some(ask) = first(app, thread) else { return false };
    // A terminal or a list elsewhere keeps its own keys.
    let mine = match tx.focused_path() {
        Some(_) => tx.focus_within(&section_key(&ask.key.1)),
        None => true,
    };
    let mods = event.mods;
    let plain = !(mods.cmd || mods.ctrl || mods.alt || mods.logo || mods.shift);
    let collapsed = ask.state(app).asking.collapsed;
    if !mine || !plain || tx.text_focused() || tx.key_repeat() || collapsed {
        return false;
    }
    if app.get_mut::<Requests>().still_typing() {
        return true;
    }
    match &event.key {
        Key::Enter => advance(app, tx, &ask),
        Key::Escape => collapse(app, &ask, true),
        _ => match digit(event) {
            Some(index) => pick(app, tx, &ask, index),
            None => return false,
        },
    }
    true
}

pub fn view(app: &App, thread: &ThreadRef, pending: &PendingQuestion, room: f32) -> El {
    let ask = Ask::new(thread, pending);
    let fresh = Answered::new(&pending.item);
    let answered = app.get::<Requests>().answered.get(&ask.key).unwrap_or(&fresh);
    let questions = crate::state::questions(&pending.item);
    let asking = &answered.asking;
    let stale =
        answered.is_stale() || answered.card_version() != crate::state::card_version(&pending.item);
    let c = &app.colors;
    let came = ask.clone();
    let section = col()
        .key(section_key(&pending.id))
        .w_full()
        .role("group")
        .focusable(true)
        .no_focus_ring()
        .on_mount(move |app: &mut App, tx: &mut Tx| {
            if tx.focused_path().is_none() {
                focus_page(app, tx, &came);
            }
        });
    let Some(question) = asking.current(questions) else { return section };
    let off = ask.is_sent(app) || !is_answerable(app, &ask);

    let page = col()
        .key(format!("page-{}", question.id))
        .w_full()
        .px(8.0)
        .pb(10.0)
        .gap(8.0)
        .child(row().w_full().px(8.0).child(prose(app, &question.question, "question").shrink()))
        .children((!question.options.is_empty()).then(|| options(app, thread, &ask, question, off)))
        .children(none_row(app, &ask, question, off));
    // Keyed by page, so each question starts at its top.
    let scroller = col()
        .key(format!("scroll-{}", pending.id))
        .w_full()
        .max_h((room - 170.0).max(120.0))
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(16.0)
        .child(pages("pages", asking.backwards, page));
    let open = col()
        .w_full()
        .children(stale.then(|| review_stale(app)))
        .child(scroller)
        .children(
            takes_text(question)
                .then(|| pages("fields", asking.backwards, field(app, &ask, question, off))),
        )
        .children(problem(app, &ask.key).map(|line| row().w_full().px(16.0).pb(8.0).child(line)))
        .child(footer(app, &ask, answered, off, questions));
    let line = question.question.split_whitespace().collect::<Vec<_>>().join(" ");
    let closed = text(line).font(font::ROW).color(c.text).truncate();
    section
        .child(header(app, &ask, answered, question, pending.dismissible, questions))
        .child(motion::expand(
            "closed",
            asking.collapsed,
            row().w_full().px(16.0).pb(12.0).child(closed.shrink()),
        ))
        .child(motion::expand("open", !asking.collapsed, open))
}

/// Holds the page on show. The next one comes in from the side it is on, and this one leaves by
/// the other.
fn pages(key: &str, backwards: bool, page: El) -> El {
    let way = if backwards { -SLIDE } else { SLIDE };
    // The old words are gone before the new ones show, as both stand in the same place.
    let springs = SpringPair::new(motion::PANEL.enter, Spring::new(0.12, 0.0));
    let slide =
        |from: f32| Transition::opacity().combined(Transition::offset(from, 0.0)).springs(springs);
    let page = page.transition(slide(way)).enter_delay(0.08);
    col().key(key).w_full().clip_x().child_exit(slide(-way)).child(page)
}

fn prose(app: &App, words: &str, key: &str) -> El {
    Markdown::new(words)
        .key(key)
        .on_link_tx(|app: &mut App, url, tx| t3_ui::open_link(app, tx, url))
        .build(&app.kit)
        .w_full()
}

fn header(
    app: &App,
    ask: &Ask,
    answered: &Answered,
    question: &Question,
    dismissible: bool,
    questions: &[Question],
) -> El {
    let c = &app.colors;
    let asking = &answered.asking;
    let count = (questions.len() > 1)
        .then(|| format!("{}/{}", asking.page(questions) + 1, questions.len()));
    let label = if asking.collapsed {
        t(app, "Show the question and its options", &[])
    } else {
        t(app, "Hide the question and its options", &[])
    };
    let (fold, close) = (ask.clone(), ask.clone());
    let collapsed = asking.collapsed;
    let chevron = Button::icon(if collapsed { Icon::ChevronUp } else { Icon::ChevronDown }, label)
        .key("collapse")
        .kind(ButtonKind::GhostMuted)
        .size(ButtonSize::Xs)
        .expanded(!collapsed)
        .on_press(move |app, _| collapse(app, &fold, !collapsed));
    let dismiss = dismissible.then(|| {
        Button::icon(Icon::X, t(app, "Dismiss question without answering", &[]))
            .key("dismiss")
            .kind(ButtonKind::GhostMuted)
            .size(ButtonSize::Xs)
            .disabled(ask.is_sent(app))
            .on_press(move |app, tx| send::dismiss(app, tx, close.key.clone()))
            .build(app)
    });
    row()
        .w_full()
        .pl(16.0)
        .pr(8.0)
        .pt(10.0)
        .pb(6.0)
        .gap(8.0)
        .items_center()
        .child(icon(Icon::MessageCircleQuestion, 16.0).color(c.attention))
        .child(
            motion::label(question.header.clone(), font::SMALL_MEDIUM, c.text_muted)
                .shrink()
                .min_w(0.0),
        )
        .children(count.map(|count| motion::label(count, font::SMALL, c.text_faint).key("count")))
        .children(question.version.as_ref().map(|version| {
            motion::label(version.to_string(), font::SMALL, c.text_faint).key("version")
        }))
        .child(el().grow(1.0))
        .child(chevron.build(app))
        .children(dismiss)
}

fn options(app: &App, thread: &ThreadRef, ask: &Ask, question: &Question, off: bool) -> El {
    let role = if question.multi_select { "group" } else { "radiogroup" };
    let rows = question.options.iter().enumerate();
    col()
        .key("options")
        .w_full()
        .gap(2.0)
        .role(role)
        .children(rows.map(|(index, it)| option(app, thread, ask, question, it, index, off)))
}

fn option(
    app: &App,
    thread: &ThreadRef,
    ask: &Ask,
    question: &Question,
    option: &QuestionOption,
    index: usize,
    off: bool,
) -> El {
    let c = &app.colors;
    let answered = app.get::<Requests>().answered.get(&ask.key);
    let on = answered.is_some_and(|it| it.asking.is_selected(question, option));
    let reference = !option.pickable();
    let same = option.description.trim() == option.label.trim();
    let detail = Some(option.description.trim()).filter(|words| !words.is_empty() && !same);
    let mut title = row().key("title").w_full().gap(6.0).items_center().child(
        text(&option.label)
            .font(font::BODY_MEDIUM)
            .color(if reference { c.text_muted } else { c.text })
            .wrap(),
    );
    if option.recommended == Some(true) {
        title = title.child(chip(app, t(app, "Recommended", &[]), c.attention));
    }
    if reference {
        title = title.child(chip(app, t(app, "Reference", &[]), c.text_muted));
    }
    let words = col()
        .key("words")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(title)
        .children(detail.map(|it| text(it).font(font::ROW).color(c.text_muted).wrap()));
    let mark = mark(app, on, question.multi_select);
    let press = ask.clone();
    // The one choice slides. Several stay where they are.
    let slides = on && !question.multi_select;
    let group = format!("answer-{}", question.id);
    let selection = slides.then(|| motion::selection(app, &group, 8.0));
    let still = if on && !slides { c.accent_soft() } else { Color::TRANSPARENT };
    let choice = row()
        .key(format!("option-{index}"))
        .w_full()
        .gap(10.0)
        .px(8.0)
        .py(7.0)
        .items_start()
        .radius(8.0)
        .fill(still)
        .hover_fill(if on { still } else { c.hover() })
        .focus_ring(1.5, -1.5, c.focus)
        .role(if question.multi_select { "checkbox" } else { "radio" })
        .label(option.label.clone())
        .checked(on)
        .focusable(true)
        .press_on_return()
        .cursor(if reference { Cursor::Default } else { Cursor::Pointer })
        .disabled(off || reference)
        .children(selection)
        // Named, so the fill arriving before them does not shift the mark into the words.
        .child(row().key("mark").h(20.0).center_y().child(mark))
        .child(words)
        .on_press(move |app: &mut App, tx: &mut Tx| pick(app, tx, &press, index));
    let preview = option.preview.as_deref().filter(|it| !it.trim().is_empty()).map(|preview| {
        let key = format!("preview-{}", value(option));
        row().w_full().pl(34.0).pr(8.0).pb(6.0).child(prose(app, preview, &key).shrink())
    });
    let shots = shots(app, thread, question, option);
    let note = (question.is_review() && takes_text(question) && on && !reference)
        .then(|| note_field(app, ask, question, option, index, off));
    col()
        .key(format!("choice-{index}"))
        .w_full()
        .child(choice)
        .children(preview)
        .children(shots)
        .children(note)
}

fn chip(app: &App, label: String, ink: Color) -> El {
    let _ = app;
    row()
        .key(format!("chip-{label}"))
        .px(6.0)
        .py(1.0)
        .radius(6.0)
        .fill(ink.alpha(0.14))
        .child(text(label).font(font::SMALL).color(ink))
}

/// The screens of a review choice, grouped, each opening the shared image viewer (zoom, pan and
/// arrow/±/0 keys). A picture that cannot be loaded shows the viewer's own unavailable state.
fn shots(
    app: &App,
    thread: &ThreadRef,
    question: &Question,
    option: &QuestionOption,
) -> Option<El> {
    if option.shots.is_empty() {
        return None;
    }
    let prefix = format!("{}-{}", question.id, value(option));
    let mut media: Vec<Media> = Vec::new();
    let mut groups: Vec<(String, Vec<(usize, QuestionShot, Media)>)> = Vec::new();
    for shot in &option.shots {
        let Some(item) = shot_media(thread, &prefix, shot) else { continue };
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
    let colors = &app.colors;
    let groups: Vec<El> = groups
        .into_iter()
        .map(|(group, items)| {
            let thumbs: Vec<El> = items
                .into_iter()
                .map(|(index, shot, item)| {
                    let all = media.clone();
                    let thread = thread.clone();
                    let thumb = thumbnail(app, &item, [128.0, 80.0], 6.0).on_press(
                        move |app: &mut App, tx: &mut Tx| {
                            open_media(app, tx, all.clone(), index, Some(thread.clone()));
                        },
                    );
                    let caption =
                        shot.caption.as_deref().map(str::trim).filter(|it| !it.is_empty());
                    col()
                        .key(format!("shot-{}", shot.id))
                        .gap(3.0)
                        .items_center()
                        .child(thumb)
                        .children(caption.map(|line| {
                            text(line).font(font::SMALL).color(colors.text_faint).wrap()
                        }))
                })
                .collect();
            col()
                .key(format!("shot-group-{group}"))
                .gap(4.0)
                .child(text(group).font(font::SMALL).color(colors.text_muted))
                .child(row().gap(8.0).items_start().children(thumbs))
        })
        .collect();
    Some(col().key("shots").w_full().pl(34.0).pr(8.0).pb(4.0).gap(6.0).children(groups))
}

fn shot_media(thread: &ThreadRef, prefix: &str, shot: &QuestionShot) -> Option<Media> {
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

fn note_field(
    app: &App,
    ask: &Ask,
    question: &Question,
    option: &QuestionOption,
    index: usize,
    off: bool,
) -> El {
    let note = match app.get::<Requests>().answered.get(&ask.key) {
        Some(answered) => answered.asking.note(question, option).into_owned(),
        None => TextEdit::default(),
    };
    let placeholder = t(app, "Add a comment on this choice", &[]);
    let edited = ask.clone();
    let q = Arc::new(question.clone());
    let area = t3_ui::text_area(&note, placeholder.clone(), 1, 3)
        .placeholder(placeholder)
        .disabled(off)
        .on_edit(move |app: &mut App| edited.state(app).asking.note_mut(&q, &q.options[index]))
        .build(&app.kit)
        .key(format!("note-{}-{index}", question.id))
        .grow(1.0);
    row().key(format!("note-row-{index}")).w_full().pl(34.0).pr(8.0).pb(4.0).child(area)
}

fn toggle_none(app: &mut App, tx: &mut Tx, ask: &Ask, on: bool) {
    if ask.is_sent(app) || !is_answerable(app, ask) {
        return;
    }
    let answered = ask.state(app);
    let questions = answered.questions().to_vec();
    let Some(question) = answered.asking.current(&questions) else { return };
    if answered.asking.set_none(question, on) {
        tx.animated();
    }
}

/// "None of these" for a review card: the answer carries no pick, explicitly.
fn none_row(app: &App, ask: &Ask, question: &Question, off: bool) -> Option<El> {
    if !question.is_review() {
        return None;
    }
    let c = &app.colors;
    let on =
        app.get::<Requests>().answered.get(&ask.key).is_some_and(|it| it.asking.is_none(question));
    let still = if on { c.accent_soft() } else { Color::TRANSPARENT };
    let mark = mark(app, on, true);
    let press = ask.clone();
    Some(
        row()
            .key("none-of-these")
            .w_full()
            .gap(10.0)
            .px(8.0)
            .py(7.0)
            .items_center()
            .radius(8.0)
            .fill(still)
            .hover_fill(if on { still } else { c.hover() })
            .focus_ring(1.5, -1.5, c.focus)
            .role("checkbox")
            .label(t(app, "None of these", &[]))
            .checked(on)
            .focusable(true)
            .press_on_return()
            .cursor(Cursor::Pointer)
            .disabled(off)
            .child(row().key("mark").h(20.0).center_y().child(mark))
            .child(text(t(app, "None of these", &[])).font(font::BODY_MEDIUM).color(c.text))
            .on_press(move |app: &mut App, tx: &mut Tx| toggle_none(app, tx, &press, !on)),
    )
}

fn review_stale(app: &App) -> El {
    let c = &app.colors;
    row().key("review-stale").w_full().px(16.0).pb(8.0).child(
        row()
            .key("note")
            .w_full()
            .px(10.0)
            .py(6.0)
            .gap(8.0)
            .items_center()
            .radius(8.0)
            .fill(c.attention.alpha(0.12))
            .child(icon(Icon::TriangleAlert, 14.0).color(c.attention))
            .child(
                text(t(
                    app,
                    "This review changed elsewhere. Your draft is kept; send it for the version on show.",
                    &[],
                ))
                .font(font::SMALL)
                .color(c.attention)
                .wrap(),
            ),
    )
}

/// A checkbox where several can be picked, and a radio button where one can.
fn mark(app: &App, on: bool, several: bool) -> El {
    let c = &app.colors;
    let off_edge = if several { c.overlay_border } else { c.text_faint };
    let (fill, edge) = if on { (c.accent, c.accent) } else { (c.raised, off_edge) };
    let inner = if several {
        icon(Icon::Check, 12.0).color(Color::WHITE)
    } else {
        el().size(6.0, 6.0).radius(3.0).fill(Color::WHITE)
    };
    el().size(16.0, 16.0)
        .radius(if several { 4.0 } else { 8.0 })
        .fill(fill)
        .border(1.0, edge)
        .center()
        .children(on.then(|| inner.key("on").transition(motion::pop())))
}

#[derive(Clone)]
struct Field {
    key: RequestKey,
    question: Arc<Question>,
}

impl crate::pasted::Target for Field {
    fn thread(&self) -> &ThreadRef {
        &self.key.0
    }

    fn draft<'a>(&self, app: &'a App) -> Option<(&'a crate::pasted::Keys, &'a rune::TextEdit)> {
        let answered = app.get::<Requests>().answered.get(&self.key)?;
        let draft = answered.asking.existing(&self.question)?;
        Some((&draft.keys, &draft.text))
    }

    fn keys_mut<'a>(&self, app: &'a mut App) -> Option<&'a mut crate::pasted::Keys> {
        let answered = app.get_mut::<Requests>().answered.get_mut(&self.key)?;
        Some(&mut answered.asking.draft_mut(&self.question).keys)
    }

    fn replace(&self, app: &mut App, tx: &mut Tx, range: std::ops::Range<usize>, text: &str) {
        let Some(answered) = app.get_mut::<Requests>().answered.get_mut(&self.key) else { return };
        let edit = &mut answered.asking.draft_mut(&self.question).text;
        edit.set_selection(range.start, range.end);
        edit.insert(text);
        answered.asking.typed(&self.question);
        tx.animated();
    }
}

fn field(app: &App, ask: &Ask, question: &Question, off: bool) -> El {
    let fresh = Answered::new(&ask.item);
    let answered = app.get::<Requests>().answered.get(&ask.key).unwrap_or(&fresh);
    let draft = answered.asking.draft(question);
    let placeholder = if question.options.is_empty() {
        t(app, "Type your answer", &[])
    } else if question.is_review() {
        t(app, "Add a shared comment for the whole card (optional)", &[])
    } else {
        t(app, "Type your own answer, or leave this blank to use the selected option", &[])
    };
    let question = Arc::new(question.clone());
    let (edited, typed, keyed) = (ask.clone(), ask.clone(), ask.clone());
    let changed = question.clone();
    let keys = crate::pasted::row_of_keys(
        app,
        &Field { key: ask.key.clone(), question: question.clone() },
    );
    let (pasted, into) = (ask.clone(), question.clone());
    let area = t3_ui::text_area(&draft.text, placeholder.clone(), 1, 6)
        .placeholder(placeholder)
        .disabled(off)
        .on_edit({
            let question = question.clone();
            move |app: &mut App| &mut edited.state(app).asking.draft_mut(&question).text
        })
        .on_input_paste(move |app: &mut App, content: &rune::ClipboardContent, tx: &mut Tx| {
            let handled = crate::pasted::holds_keys(app, &pasted.key.0)
                && pasted.state(app).asking.paste(&into, content.text());
            if handled {
                tx.animated();
            }
            handled
        })
        .on_change(move |app: &mut App, _: &mut Tx| typed.state(app).asking.typed(&changed))
        .on_key_preview(move |app: &mut App, event: &KeyEvent, tx: &mut Tx| {
            let mods = event.mods;
            if mods.alt
                && let Some(index) = digit(event)
            {
                if !tx.key_repeat() {
                    pick(app, tx, &keyed, index);
                }
                return true;
            }
            let send = event.key == Key::Enter && !mods.shift && !mods.alt;
            if send && !tx.key_repeat() && !app.get_mut::<Requests>().still_typing() {
                advance(app, tx, &keyed);
            }
            send
        });
    let (key, answer) = (format!("field-{}", question.id), answer_key(&question));
    let area = row().w_full().px(16.0).pb(10.0).child(area.build(&app.kit).key(answer).grow(1.0));
    col().key(key).w_full().child(area).child(keys)
}

fn footer(app: &App, ask: &Ask, answered: &Answered, off: bool, questions: &[Question]) -> El {
    let asking = &answered.asking;
    let page = asking.page(questions);
    let sending = ask.is_sent(app);
    let label = match (sending, asking.is_last(questions), page) {
        (true, ..) => t(app, "Submitting...", &[]),
        (_, false, _) => t(app, "Next question", &[]),
        (_, _, 0) => t(app, "Submit answer", &[]),
        _ => t(app, "Submit answers", &[]),
    };
    let (previous, next) = (ask.clone(), ask.clone());
    let previous = (page > 0).then(|| {
        let context = "button that goes to the previous question";
        Button::new(t_in(app, context, "Previous", &[]))
            .key("previous")
            .ghost()
            .size(ButtonSize::Sm)
            .disabled(sending)
            .on_press(move |app, tx| back(app, tx, &previous))
            .build(app)
    });
    let stop = stop_button(app, &ask.key.0);
    let stop = stop.map(|stop| stop.kind(ButtonKind::GhostMuted).size(ButtonSize::Sm).build(app));
    row()
        .w_full()
        .px(16.0)
        .pb(12.0)
        .gap(8.0)
        .items_center()
        .children(previous)
        .child(el().grow(1.0))
        .children(stop)
        .child(
            Button::new(label)
                .key("next")
                .primary()
                .size(ButtonSize::Sm)
                .disabled(off || !asking.can_advance(questions))
                .on_press(move |app, tx| advance(app, tx, &next))
                .build(app),
        )
}
