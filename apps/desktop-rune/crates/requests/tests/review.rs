//! The design-review card on the shared question path: version, shot groups, none-of-these,
//! per-choice comments and the stale-version notice, driven through the real Rune runtime and the
//! shared image viewer.

use rune::{Cx, El, ElementInfo, Env, Key, KeyEvent, Mods, Runtime, Tx, col};
use t3_core::{App, ThreadRef};
use t3_store::fixtures;

struct Scene {
    thread: ThreadRef,
}

fn view(app: &App, cx: &mut Cx<App>) -> El {
    let thread = app.get::<Scene>().thread.clone();
    let card = t3_requests::card(app, cx, &thread);
    app.compose(col().w_full().h_full().padding(16.0).child(card), cx)
}

fn start(n: u32) -> (Runtime<App>, ThreadRef) {
    let mut app = App::default();
    t3_store::register(&mut app);
    t3_prefs::register_in(
        &mut app,
        &std::env::temp_dir().join(format!("requests-review-{}-{n}", std::process::id())),
    );
    t3_ui::register(&mut app);
    t3_timeline_user::register(&mut app);
    t3_requests::register(&mut app);
    let shown = fixtures::fill(&mut app);
    app.insert(Scene { thread: shown.review.clone() });
    let mut rt = Runtime::new(app, view, (760.0, 1500.0), Env::new(true, 1.0));
    rt.set_system_reduced_motion(false);
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    (rt, shown.review)
}

fn has(rt: &Runtime<App>, key: &str) -> bool {
    rt.elements().iter().any(|el| el.key.as_deref() == Some(key) && !el.exiting)
}

fn authored(rt: &Runtime<App>, key: &str) -> ElementInfo {
    rt.elements()
        .into_iter()
        .find(|el| el.key.as_deref() == Some(key) && !el.exiting)
        .unwrap_or_else(|| panic!("missing element {key}"))
}

#[test]
fn the_review_card_shows_version_shots_and_none() {
    let (rt, _) = start(1);
    for key in [
        "version",
        "option-0",
        "option-1",
        "option-2",
        "option-3",
        "none-of-these",
        "chip-Recommended",
        "chip-Reference",
        "media-design-A-a-desktop",
        "media-design-A-a-mobile",
        "media-design-B-b-dark",
        "media-design-C-c-desktop",
        "shot-group-Desktop",
        "shot-group-Light",
    ] {
        assert!(has(&rt, key), "missing {key}");
    }
    assert!(!has(&rt, "note-design-0"), "a choice's comment field waits for the pick");
    assert!(!has(&rt, "review-stale"));
    assert!(has(&rt, "v2"), "the version is shown");
    let reference = authored(&rt, "option-3");
    assert!(reference.disabled, "reference-only choices cannot be picked");
    assert_eq!(reference.role, "checkbox");
    assert_eq!(
        authored(&rt, "media-design-A-a-desktop").label.as_deref(),
        Some("Auto account desktop mock with one suggested account"),
        "the shot's alt text is the thumbnail's accessible name"
    );
    assert_eq!(
        authored(&rt, "media-design-A-a-mobile").label.as_deref(),
        Some("A mobile"),
        "without alt text the shot label is the accessible name"
    );
}

#[test]
fn picking_a_choice_shows_its_comment_and_none_takes_it_back() {
    let (mut rt, _) = start(2);
    rt.click("option-1");
    rt.settle_all();
    rt.frame(0.0);
    assert!(has(&rt, "note-design-1"), "a picked choice gets its comment field");

    rt.click("option-3");
    rt.settle_all();
    rt.frame(0.0);
    assert!(!has(&rt, "note-design-3"), "a reference choice is never picked");

    rt.click("none-of-these");
    rt.settle_all();
    rt.frame(0.0);
    assert!(!has(&rt, "note-design-1"), "none of these takes the pick back");
    assert_eq!(authored(&rt, "none-of-these").role, "checkbox");
}

#[test]
fn a_shot_opens_the_shared_viewer_that_steps_and_zooms() {
    let (mut rt, _) = start(3);
    rt.click("media-design-A-a-desktop");
    rt.settle_all();
    rt.frame(0.0);
    assert!(has(&rt, "stage"), "the shared image viewer opens on the shot");
    assert!(has(&rt, "shown-design-A-a-desktop"));
    assert!(
        rt.elements().iter().any(|el| el.text.as_deref().is_some_and(|t| t == "A desktop (1/2)")),
        "the viewer opens on the clicked shot of two"
    );

    rt.key(KeyEvent { key: Key::Right, mods: Mods::default() });
    rt.settle_all();
    rt.frame(0.0);
    assert!(
        rt.elements().iter().any(|el| el.text.as_deref().is_some_and(|t| t == "A mobile (2/2)")),
        "the right arrow steps to the next shot"
    );

    rt.click("shown-design-A-a-mobile");
    rt.settle_all();
    rt.frame(0.0);
    assert!(
        rt.elements().iter().any(|el| el.label.as_deref() == Some("Zoom out")),
        "clicking the picture zooms to 2x and announces zoom out"
    );

    rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
    rt.settle_all();
    rt.frame(0.0);
    assert!(!has(&rt, "stage"), "Escape closes the viewer");
}

#[test]
fn a_new_version_keeps_the_draft_and_warns_it_changed() {
    let (mut rt, thread) = start(4);
    rt.click("option-1");
    rt.settle_all();
    rt.frame(0.0);
    assert!(has(&rt, "note-design-1"));
    rt.update(move |app: &mut App, tx: &mut Tx| {
        fixtures::review_version(app, tx, &thread, "v3");
    });
    rt.settle_all();
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(has(&rt, "review-stale"), "the card says it changed elsewhere");
    assert!(has(&rt, "note-design-1"), "the pick and its comment draft are kept");
    assert!(has(&rt, "v3"), "the version on show is the new one");
}

#[test]
fn a_new_multi_question_version_renders_counts_immediately() {
    let (mut rt, thread) = start(5);
    // Touch the card so a draft exists against the old one-question item.
    rt.click("option-1");
    rt.settle_all();
    rt.frame(0.0);
    rt.update(move |app: &mut App, tx: &mut Tx| {
        fixtures::review_two_questions(app, tx, &thread, "v3");
    });
    rt.settle_all();
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(has(&rt, "review-stale"));
    assert!(
        rt.elements().iter().any(|el| el.text.as_deref() == Some("1/2")),
        "the header count comes from the card on show, not the old answered item"
    );
    assert!(
        rt.elements().iter().any(|el| el.text.as_deref() == Some("Next question")),
        "the footer knows the new card has a second question"
    );
    assert!(!has(&rt, "v2"), "the stale version label is replaced");
    assert!(has(&rt, "v3"));
}

#[test]
fn a_single_select_review_card_still_offers_none_of_these() {
    let (mut rt, thread) = start(6);
    rt.update(move |app: &mut App, tx: &mut Tx| {
        fixtures::review_single_select(app, tx, &thread);
    });
    rt.settle_all();
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert_eq!(authored(&rt, "option-0").role, "radio", "the card is single-select");
    assert!(has(&rt, "none-of-these"), "None of these is available on a single-select card");
    assert_eq!(authored(&rt, "none-of-these").role, "checkbox");
    rt.click("none-of-these");
    rt.settle_all();
    rt.frame(0.0);
    assert!(has(&rt, "none-of-these"));
    assert!(!has(&rt, "note-design-0"), "no choice is selected with None");
}

#[test]
fn a_single_select_review_option_does_not_auto_submit() {
    let (mut rt, thread) = start(7);
    rt.update(move |app: &mut App, tx: &mut Tx| {
        fixtures::review_single_select(app, tx, &thread);
    });
    rt.settle_all();
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    rt.click("option-0");
    rt.settle_all();
    std::thread::sleep(std::time::Duration::from_millis(350));
    rt.settle_all();
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(has(&rt, "option-0"), "the card stays open after picking a single-select option");
    assert!(has(&rt, "note-design-0"), "a picked single-select choice gets its note field");
    assert!(has(&rt, "next"), "the explicit Submit button remains");
    assert!(
        rt.elements().iter().any(|el| el.text.as_deref() == Some("Submit answer")),
        "the footer waits for the person to submit"
    );
    assert!(
        rt.elements().iter().all(|el| el.role != "alert"),
        "picking did not attempt a submission (no error alert)"
    );
}

#[test]
fn a_review_card_without_custom_answers_hides_its_comment_fields() {
    let (mut rt, thread) = start(8);
    rt.update(move |app: &mut App, tx: &mut Tx| {
        fixtures::review_no_custom(app, tx, &thread);
    });
    rt.settle_all();
    for _ in 0..10 {
        rt.frame(1.0 / 60.0);
    }
    assert!(!has(&rt, "answer-design"), "the shared comment field is hidden");
    rt.click("option-1");
    rt.settle_all();
    rt.frame(0.0);
    assert!(has(&rt, "option-1"));
    assert!(!has(&rt, "note-design-1"), "the per-choice note field is hidden too");
}
