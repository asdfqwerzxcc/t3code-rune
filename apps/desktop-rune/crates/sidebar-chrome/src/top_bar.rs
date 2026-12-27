//! The first line of the window: hide the sidebar, home, back and forward.

use rune::{Cx, El, Tx, el, row, text};
use t3_core::intent::Navigate;
use t3_core::{App, Route, Slot};
use t3_prefs::client::{self, EnvironmentIdentification};
use t3_prefs::{server, t, ui_state};
use t3_ui::{Button, ButtonSize, Icon, font};

use crate::history;

/// The thread header beside it is as tall, so their lines meet.
pub const HEIGHT: f32 = 52.0;
/// Edge of the window to the button that hides the sidebar, clear of the system's own buttons.
const LEFT: f32 = 10.0;
const CONTROL: f32 = 28.0;
const GAP: f32 = 12.0;
const OPEN: &str = "sidebar.open";

struct Sidebar {
    open: bool,
}

pub fn register(app: &mut App) {
    let open = ui_state::get(app, OPEN).unwrap_or(true);
    app.insert(Sidebar { open });
    app.command("sidebar.toggle", toggle);
    app.fill(Slot::Overlay("sidebar-toggle"), toggle_button);
}

/// Whether the sidebar shows. `sidebar` animates its own width by this.
pub fn is_open(app: &App) -> bool {
    app.get::<Sidebar>().open
}

pub fn toggle(app: &mut App, tx: &mut Tx) {
    let sidebar = app.get_mut::<Sidebar>();
    sidebar.open = !sidebar.open;
    let open = sidebar.open;
    ui_state::set(app, OPEN, &open);
    tx.animated();
}

/// How far the content beside a hidden sidebar starts from the window's left edge, so it clears
/// the system's buttons and the one that brings the sidebar back.
pub fn content_inset(app: &App, cx: &Cx<App>) -> f32 {
    match app.window() {
        // Another window has no sidebar, and no button for one.
        Some(_) => cx.chrome_insets().leading,
        None if is_open(app) => 0.0,
        None => controls_end(cx),
    }
}

/// Pads a bar along the window's top so its ends stay clear of the window's own buttons and of
/// the one that brings the sidebar back. `pad` is what each end gets away from those.
pub fn fit_bar(app: &App, cx: &Cx<App>, key: &'static str, pad: [f32; 2], bar: El) -> El {
    let start = content_inset(app, cx);
    let end = match cx.chrome_insets().trailing {
        taken if taken > 0.0 => taken + 4.0,
        _ => 0.0,
    };
    let window = cx.window_width();
    let gaps = cx.window_layout_with(key, move |[x, _, width, _]| [x, window - x - width]);
    let [left, right] = gaps.unwrap_or_default();
    bar.key(key).pl(pad[0].max(start - left)).pr(pad[1].max(end - right)).window_drag()
}

fn controls_end(cx: &Cx<App>) -> f32 {
    cx.chrome_insets().leading + LEFT + CONTROL + GAP
}

/// Above the window rather than in the sidebar, so it stays put while the sidebar goes.
fn toggle_button(app: &App, cx: &mut Cx<App>) -> El {
    if matches!(app.route, Route::Page("welcome" | "pair")) {
        return el().absolute(0.0, 0.0).size(0.0, 0.0);
    }
    Button::icon(Icon::PanelLeft, t(app, "Toggle main sidebar", &[]))
        .key("sidebar.toggle")
        .expanded(is_open(app))
        .size(ButtonSize::Sm)
        .on_press(toggle)
        .build(app)
        .absolute(cx.chrome_insets().leading + LEFT, (HEIGHT - CONTROL) / 2.0)
        .no_window_drag()
}

pub fn view(app: &App, cx: &mut Cx<App>) -> El {
    let c = &app.colors;
    let helmr = std::env::var("HELMR_ACTIVE").is_ok_and(|value| value == "1");
    let code = font::BODY_MEDIUM.tracking(-0.35);
    let brand_name = if helmr { "Helmr" } else { "T3 Code Rune" };
    let brand_home = if helmr { "Helmr home" } else { "T3 Code Rune home" };
    let code = text(brand_name).font(code).color(c.text_muted).group_color(c.text).nowrap();
    let mark = if helmr {
        el().size(16.5, 16.5)
            .radius(4.5)
            .fill(c.text)
            .center()
            .child(text("H").font(rune::TextStyle::new(10.5, 800.0)).color(c.canvas))
    } else {
        t3_ui::app_icon(16.5)
    };
    let brand = row()
        .key("sidebar-home")
        .h(CONTROL)
        .px(2.0)
        .gap(4.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        // Without room for both, "Code" wraps out of sight whole.
        .flex_wrap()
        .clip_y()
        .radius(8.0)
        .hover_group()
        .role("link")
        .label(t(app, brand_home, &[]))
        .focusable(true)
        .press_on_return()
        .focus_ring(1.5, 1.0, c.focus)
        .no_window_drag()
        .on_press(|app: &mut App, tx: &mut Tx| app.emit(tx, Navigate(Route::Home)))
        .child(row().h(CONTROL).center_y().child(mark))
        .child(row().h(CONTROL).center_y().child(code));
    let step = |icon, label: &str, id: &str, enabled: bool, go: t3_core::Command| {
        Button::icon(icon, t(app, label, &[]))
            .disabled(!enabled)
            .key(id)
            .size(ButtonSize::Compact)
            .on_press(go)
            .build(app)
            .no_window_drag()
    };
    let steps = row()
        .child(step(
            Icon::ArrowLeft,
            "Go back",
            "navigation.back",
            history::can_go_back(app),
            history::go_back,
        ))
        .child(step(
            Icon::ArrowRight,
            "Go forward",
            "navigation.forward",
            history::can_go_forward(app),
            history::go_forward,
        ));
    row()
        .w_full()
        .h(HEIGHT)
        .pl(cx.chrome_insets().leading + LEFT + CONTROL)
        .pr(10.0)
        .gap(4.0)
        .center_y()
        .window_drag()
        .child(brand)
        .children(stage(app).map(|stage| t3_ui::badge(app, stage, t3_ui::Tone::Neutral)))
        .child(el().grow(1.0))
        .child(steps.shrink_by(0.0))
}

/// Marks builds that are not a release, for people who run several side by side.
fn stage(app: &App) -> Option<&'static str> {
    if client::settings(app).environment_identification_mode != EnvironmentIdentification::Pill {
        return None;
    }
    let primary = server::primary_environment(app)?;
    let version = server::config(app, &primary)?.get("environment")?["serverVersion"].as_str()?;
    if version.contains("nightly") {
        return Some("Nightly");
    }
    cfg!(debug_assertions).then_some("Dev")
}
