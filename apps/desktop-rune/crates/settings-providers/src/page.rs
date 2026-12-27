//! The Providers page.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use rune::{Cx, El, ScrollSpec, Tx, col, el, row, text};
use t3_core::{App, EnvironmentId, Route, intent};
use t3_prefs::{next_ago_change, now_ms, server, t};
use t3_settings_general::scope;
use t3_ui::{
    Button, ButtonKind, ButtonSize, Empty, Icon, SettingsRow, SettingsSection, Tone, after, font,
    settings_card,
};

use crate::instances::{self, Row, Target, is_managed_codex};
use crate::setup::{Kind, kind};
use crate::{
    accounts, add, add_view, advanced, chatgpt, editor, generators_view, list, models_view, policy,
};
use crate::{updates, usage_sources, variables};

#[derive(Default)]
pub struct Page {
    selected: HashMap<EnvironmentId, String>,
    /// The instance a link asked for. Only that one is reported when it does not exist.
    linked: Option<Target>,
    is_shown: bool,
    detail: bool,
    saves: HashMap<Target, (i64, Option<bool>)>,
    /// Catalog rows whose model list is expanded, by environment and provider instance.
    models_open: HashSet<String>,
    /// The next change of "Checked 2m ago" is on its way.
    ticking: bool,
}

pub fn forget_saves(app: &mut App, env: &EnvironmentId) {
    app.get_mut::<Page>().saves.retain(|target, _| target.env != *env);
}

pub fn saving(app: &mut App, target: &Target) {
    app.get_mut::<Page>().saves.insert(target.clone(), (now_ms(), None));
}

pub fn saved(app: &mut App, result: &server::ProviderSave) {
    let target = Target::new(&result.environment, &result.instance);
    let at = now_ms();
    app.get_mut::<Page>().saves.insert(target.clone(), (at, Some(result.saved)));
    if result.saved {
        after(app, Duration::from_secs(2), move |app, _| {
            let saves = &mut app.get_mut::<Page>().saves;
            if saves.get(&target) == Some(&(at, Some(true))) {
                saves.remove(&target);
            }
        });
    }
}

pub fn save_mark(app: &App, target: &Target) -> Option<El> {
    let (_, saved) = app.get::<Page>().saves.get(target)?;
    let (words, color) = match saved {
        None => ("Saving…", app.colors.text_muted),
        Some(true) => ("Saved", app.colors.text_muted),
        Some(false) => ("Not saved", app.colors.error),
    };
    Some(rune::text(t!(app, words)).font(font::SMALL).color(color).role("status"))
}

const LIST: f32 = 264.0;
/// The width from which the list and the instance stand side by side.
const WIDE: f32 = 720.0;

pub fn environment_label(app: &App, env: &str) -> String {
    scope::environment_label(app, env)
}

fn selected(app: &App, env: &EnvironmentId, rows: &[Row]) -> Option<String> {
    let page = app.get::<Page>();
    let is_linked = |id: &str| page.linked.as_ref() == Some(&Target::new(env, id));
    let chosen = page.selected.get(env);
    let chosen = chosen.filter(|id| is_linked(id) || rows.iter().any(|row| row.id == **id));
    chosen.cloned().or_else(|| rows.first().map(|row| row.id.clone()))
}

pub fn select(app: &mut App, tx: &mut Tx, target: &Target) {
    let page = app.get_mut::<Page>();
    page.selected.insert(target.env.clone(), target.id.to_string());
    page.detail = true;
    page.linked = None;
    models_view::regroup(app);
    sync(app);
    tx.animated();
}

pub fn removed(app: &mut App, target: &Target) {
    let page = app.get_mut::<Page>();
    if page.linked.as_ref() == Some(target) {
        page.linked = None;
    }
    if page.selected.get(&target.env).is_some_and(|id| *id == *target.id) {
        page.selected.remove(&target.env);
        page.detail = false;
        models_view::regroup(app);
        sync(app);
    }
}

/// Opens the page on one provider instance.
pub fn show(app: &mut App, tx: &mut Tx, env: &EnvironmentId, instance: &str) {
    let target = Target::new(env, instance);
    select(app, tx, &target);
    app.get_mut::<Page>().linked = Some(target);
    let selection = scope::selection(app).with_environment(Some(env.clone()));
    scope::select(app, tx, selection);
    app.emit(tx, intent::Navigate(Route::Settings("providers")));
}

/// Follows the sign-in and set-up of the instances that have them, while the page is open.
pub fn sync(app: &mut App) {
    let env = scope::environment(app).filter(|_| app.get::<Page>().is_shown);
    let Some(env) = env else { return accounts::follow(app, &[]) };
    let rows = instances::rows(app, &env);
    let created = add::created(app, &env);
    let wanted: Vec<(Target, bool)> = rows
        .iter()
        .filter_map(|row| {
            let is_new = created.as_ref().is_some_and(|target| *target.id == *row.id);
            let provider = server::provider(app, &env, &row.id);
            let installs = is_managed_codex(&row.instance)
                || provider.is_some_and(|provider| {
                    crate::sign_in::setup_flag(provider, "canInstall") == Some(true)
                });
            let follows = installs || is_new || !matches!(kind(row, provider), Kind::None);
            follows.then(|| (Target::new(&env, &row.id), installs))
        })
        .collect();
    accounts::follow(app, &wanted);
    if let Some(id) = selected(app, &env, &rows) {
        variables::sync(app, &Target::new(&env, &id));
    }
    tick(app, &env);
}

fn tick(app: &mut App, env: &EnvironmentId) {
    let Some(at) = updates::checked_at(app, env) else { return };
    if std::mem::replace(&mut app.get_mut::<Page>().ticking, true) {
        return;
    }
    let now = now_ms();
    let wait = (next_ago_change(at, now) - now).max(1_000);
    after(app, Duration::from_millis(wait as u64), |app, _| {
        app.get_mut::<Page>().ticking = false;
        sync(app);
    });
}

pub fn view(app: &App, cx: &mut Cx<App>) -> El {
    let window = cx.window_height();
    col()
        .key("providers-page")
        .w_full()
        .gap(32.0)
        .on_mount(|app: &mut App, _: &mut Tx| {
            app.get_mut::<Page>().is_shown = true;
            models_view::regroup(app);
            sync(app);
        })
        .on_unmount(|app: &mut App, _: &mut Tx| {
            app.get_mut::<Page>().is_shown = false;
            sync(app);
        })
        .children(content(app, window))
}

fn content(app: &App, window: f32) -> Vec<El> {
    let Some(env) = scope::environment(app) else {
        let empty = Empty::new(t!(app, "No connected devices"))
            .description(t!(app, "Connect an execution environment before configuring providers."))
            .icon(Icon::Server);
        return vec![empty.build(app)];
    };
    if !app.environments.contains_key(&env) {
        let words = "Reconnect this device to set up its provider, or select another device.";
        let empty = Empty::new(t!(app, "Device unavailable"))
            .description(t!(app, words))
            .icon(Icon::Server);
        return vec![empty.build(app)];
    }
    if !server::is_loaded(app, &env) {
        let name = environment_label(app, &env);
        let words = "Waiting for {environment}'s configuration.";
        let empty = Empty::new(t!(app, "Loading provider settings"))
            .description(t!(app, words, environment = name))
            .icon(Icon::Server);
        return vec![empty.build(app)];
    }
    add_view::dialog(app);
    chatgpt::dialog(app);
    if t3_prefs::server::is_helmr(app) {
        return vec![helmr_catalog(app, &env)];
    }
    let mut sections = vec![providers(app, &env, window)];
    if server::has_setting(app, &env, "usageLimitSources") {
        sections.push(usage_sources::view(app, &env));
    }
    if server::has_setting(app, &env, "textGenerators") && !policy::limits_drivers(app, &env) {
        sections.push(generators_view::view(app, &env));
    }
    sections.push(advanced::view(app, &env));
    sections
}

fn helmr_catalog(app: &App, env: &EnvironmentId) -> El {
    let providers = server::providers(app, env);
    let mut rows = Vec::new();
    for provider in providers {
        let title = provider
            .display_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| provider.instance_id.clone());
        let auth = match provider.auth.status {
            server::AuthStatus::Authenticated => "Authenticated",
            server::AuthStatus::Unauthenticated => "Not authenticated",
            server::AuthStatus::Unknown => "Auth unknown",
        };
        let count = provider.models.len();
        let models = match count {
            0 => "No models listed".to_string(),
            1 => "1 model".to_string(),
            count => format!("{count} models"),
        };
        let row_state = format!("{}:{}", env, provider.instance_id);
        let open = app.get::<Page>().models_open.contains(&row_state);
        let toggle_state = row_state.clone();
        let toggle = Button::new(t!(app, "Models"))
            .key(format!("provider-models-toggle-{}", provider.instance_id))
            .kind(ButtonKind::GhostMuted)
            .size(ButtonSize::Xs)
            .chevron()
            .expanded(open)
            .on_press(move |app: &mut App, tx: &mut Tx| {
                let open = &mut app.get_mut::<Page>().models_open;
                if !open.remove(&toggle_state) {
                    open.insert(toggle_state.clone());
                }
                tx.animated();
            })
            .build(app);
        let mut row = SettingsRow::new(format!("provider:{}", provider.instance_id), title)
            .description(format!("{auth} · {models}"))
            .control(toggle);
        if open && !provider.models.is_empty() {
            row = row.below(model_chips(app, &provider));
        }
        rows.push(row.build(app));
    }
    let catalog = if rows.is_empty() {
        SettingsRow::new("providers-empty", t!(app, "No providers")).build(app)
    } else {
        rows.remove(0)
    };
    let mut section = SettingsSection::new(t!(app, "Providers")).row(catalog);
    for row in rows {
        section = section.row(row);
    }
    let note =
        rune::text(t!(app, "Read-only")).font(font::SMALL).color(app.colors.text_muted).wrap();
    col().key("providers-helmr-readonly").w_full().gap(12.0).child(section.build(app)).child(note)
}

/// The provider's model slugs as a wrapped chip list, shown only once the row is expanded.
fn model_chips(app: &App, provider: &server::ServerProvider) -> El {
    let c = &app.colors;
    let chips = provider.models.iter().map(|model| {
        row()
            .px(7.0)
            .py(2.0)
            .radius(6.0)
            .fill(c.text.alpha(0.06))
            .child(text(model.slug.clone()).font(font::SMALL).color(c.text_muted))
    });
    row().w_full().flex_wrap().gap(4.0).children(chips)
}

fn providers(app: &App, env: &EnvironmentId, window: f32) -> El {
    let c = &app.colors;
    let rows = instances::rows(app, env);
    let can_add = !add::drivers(app, env).is_empty();
    let to = env.clone();
    let plus = can_add.then(|| {
        Button::icon(Icon::Plus, t!(app, "Add provider"))
            .key("providers-add")
            .size(ButtonSize::Xs)
            .kind(ButtonKind::GhostMuted)
            .tooltip(t!(app, "Add provider"))
            .on_press(move |app, tx| add::open(app, tx, &to))
            .build(app)
    });
    let title = rune::text(t!(app, "Providers")).font(font::BODY_MEDIUM).color(c.text_strong);
    let head = row()
        .key("providers")
        .w_full()
        .min_h(28.0)
        .gap(6.0)
        .items_center()
        .flex_wrap()
        .child(title)
        .children(plus)
        .child(el().grow(1.0))
        .children(updates::update_all_button(app))
        .child(updates::refresh_button(app, env));

    let chosen = selected(app, env, &rows);
    let width = rune::memo::layout_size("providers-card").map_or(WIDE, |size| size[0]);
    let wide = width >= WIDE;
    let list = || list::view(app, env, &rows, if wide { chosen.as_deref() } else { None });
    let row_now = chosen.as_ref().and_then(|id| rows.iter().find(|row| row.id == *id));
    let editor = || match row_now {
        Some(row) => editor::view(app, &Target::new(env, &row.id), row),
        None => {
            let words = if chosen.is_some() {
                t!(app, "This provider is no longer available on this device.")
            } else {
                t!(app, "No providers yet. Add one to start working with an agent.")
            };
            Empty::new(words).tone(Tone::Info).compact().build(app)
        }
    };
    let body = if wide {
        let list = col()
            .key("providers-list")
            .w(LIST)
            .h_full()
            .scroll(ScrollSpec::default())
            .border_sides([0.0, 1.0, 0.0, 0.0], c.hairline)
            .child(list());
        let editor = col()
            .key(format!("providers-editor-{}", chosen.as_deref().unwrap_or_default()))
            .grow(1.0)
            .w(0.0)
            .h_full()
            .scroll(ScrollSpec::default())
            .child(editor());
        row().w_full().h((window - 176.0).clamp(512.0, 704.0)).child(list).child(editor)
    } else if app.get::<Page>().detail {
        let back = Button::new(t!(app, "All providers"))
            .key("providers-back")
            .kind(ButtonKind::GhostMuted)
            .size(ButtonSize::Sm)
            .lead(Icon::ChevronLeft)
            .on_press(|app, tx| {
                app.get_mut::<Page>().detail = false;
                tx.animated();
            });
        let switch = row_now.map(|provider| {
            let target = Target::new(env, &provider.id);
            let name = provider.label(server::provider(app, env, &provider.id));
            let on = crate::scoped::enablement(app, &target, provider);
            list::switches(app, &target, provider, &name, &on)
        });
        col()
            .key("providers-detail")
            .w_full()
            .items_start()
            .pt(8.0)
            .child(
                row()
                    .w_full()
                    .pl(8.0)
                    .pr(16.0)
                    .items_center()
                    .child(back.build(app))
                    .child(el().grow(1.0))
                    .children(switch),
            )
            .child(editor())
    } else {
        list()
    };
    let body = settings_card(app).key("providers-card").w_full().clip_rounded(12.0).child(body);
    col().key("providers-section").w_full().gap(10.0).child(head).child(body)
}
