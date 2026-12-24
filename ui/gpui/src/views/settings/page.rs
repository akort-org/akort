//! Maps the open Settings page to its content and gives every page the same scroll area and column.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, App, Context, Div, EntityId, Global, InteractiveElement, IntoElement,
    ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use super::{app, keyboard, search, tools};
use crate::components;
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, SettingsPage};
use crate::theme;
use crate::views::environments;
use crate::views::project_settings;
use crate::views::routing;

/// Width of a page's content column.
pub(in crate::views) const PAGE_W: f32 = 880.0;
const USAGE_W: f32 = 1080.0;
const SIDE_PADDING: f32 = 24.0;

/// Pages of the rail in its order, with their icons; projects follow them.
pub(in crate::views) const EVERYDAY: [(SettingsPage, &str); 4] = [
    (SettingsPage::Accounts, "user-round"),
    (SettingsPage::Models, "sliders-horizontal"),
    (SettingsPage::App, "settings"),
    (SettingsPage::Keyboard, "keyboard"),
];
pub(in crate::views) const ADVANCED: [(SettingsPage, &str); 2] = [
    (SettingsPage::Tools, "blocks"),
    (SettingsPage::Machines, "monitor"),
];

#[derive(Default)]
struct PageUi(HashMap<EntityId, SessionPages>);

impl Global for PageUi {}

#[derive(Default)]
struct SessionPages {
    /// What `scroll` belongs to; another page starts at its top.
    shown: Option<(SettingsPage, bool)>,
    scroll: ScrollHandle,
    visit_seq: u64,
    /// What was already done for the visit `visit_seq`.
    done: HashSet<SharedString>,
}

/// The scroll position of the page on screen.
pub(in crate::views) fn scroll_handle(session: &DesktopSession, cx: &mut App) -> ScrollHandle {
    let shown = (session.settings_page.clone(), session.settings_searching());
    let ui = cx.default_global::<PageUi>();
    let pages = ui.0.entry(session.entity_id).or_default();
    if pages.shown.as_ref() != Some(&shown) {
        pages.shown = Some(shown);
        pages.scroll = ScrollHandle::new();
    }
    pages.scroll.clone()
}

/// True once per visit and `key`.
pub(in crate::views) fn first_time(
    session_id: EntityId,
    visit_seq: u64,
    key: impl Into<SharedString>,
    cx: &mut App,
) -> bool {
    let ui = cx.default_global::<PageUi>();
    let pages = ui.0.entry(session_id).or_default();
    if pages.visit_seq != visit_seq {
        pages.visit_seq = visit_seq;
        pages.done.clear();
    }
    pages.done.insert(key.into())
}

/// Width a page's content has, for views that choose their columns by it.
pub(in crate::views) fn content_width(layout: &LayoutRects) -> f32 {
    column_width(layout, PAGE_W)
}

pub(in crate::views) fn usage_width(layout: &LayoutRects) -> f32 {
    column_width(layout, USAGE_W)
}

fn column_width(layout: &LayoutRects, max_w: f32) -> f32 {
    let area = layout.window.w - layout.rail.map_or(0.0, |rail| rail.w);
    (area - 2.0 * SIDE_PADDING).min(max_w)
}

/// The name of a page that is not about one provider, machine or project.
pub(in crate::views) fn page_name_fixed(page: &SettingsPage) -> Option<&'static str> {
    Some(match page {
        SettingsPage::Accounts => "Accounts",
        SettingsPage::AddAccount(_) => "Add account",
        SettingsPage::CompareProviders => "Compare providers",
        SettingsPage::OtherProviders => "Other providers",
        SettingsPage::Models => "Models",
        SettingsPage::App => "App",
        SettingsPage::Keyboard => "Keyboard",
        SettingsPage::Tools => "Tools",
        SettingsPage::Machines => "Machines",
        SettingsPage::Provider(_) | SettingsPage::Machine(_) | SettingsPage::Project(_) => {
            return None;
        }
    })
}

/// The page's name in the rail, the breadcrumb and search results.
pub(in crate::views) fn page_name(session: &DesktopSession, page: &SettingsPage) -> String {
    match page {
        SettingsPage::Provider(key) => routing::provider_name(session, key),
        SettingsPage::Machine(id) => environments::machine_name(session, id),
        SettingsPage::Project(id) => session.project_name(id),
        page => page_name_fixed(page).unwrap_or_default().to_owned(),
    }
}

/// True while the page holds changes the host has not stored.
pub(in crate::views) fn has_unsaved(
    session: &DesktopSession,
    page: &SettingsPage,
    cx: &App,
) -> bool {
    match page {
        SettingsPage::Models => routing::has_unsaved_roles(session.entity_id, cx),
        SettingsPage::Project(id) => project_settings::has_unsaved(session.entity_id, id, cx),
        _ => false,
    }
}

pub(in crate::views) fn render_settings_page(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let scroll = scroll_handle(session, cx);
    let content = if session.settings_searching() {
        search::render_results(session, layout, cx)
    } else {
        match &session.settings_page {
            SettingsPage::Accounts => routing::accounts::render_accounts(session, layout, cx),
            SettingsPage::Provider(key) => {
                routing::provider::render_provider(session, key, layout, cx)
            }
            SettingsPage::AddAccount(key) => {
                routing::add_account::render_add_account(session, key.as_deref(), layout, cx)
            }
            SettingsPage::CompareProviders => routing::matrix::render_compare(session, layout, cx),
            SettingsPage::OtherProviders => {
                routing::registry::render_other_providers(session, layout, cx)
            }
            SettingsPage::Models => routing::models::render_models(session, layout, cx),
            SettingsPage::App => app::render_app(session, layout, cx),
            SettingsPage::Keyboard => keyboard::render_keyboard(session, layout, cx),
            SettingsPage::Tools => tools::render_tools(session, layout, cx),
            SettingsPage::Machines => environments::render_machines(session, layout, cx),
            SettingsPage::Machine(id) => environments::render_machine(session, id, layout, cx),
            SettingsPage::Project(id) => project_settings::render_project(session, id, layout, cx),
        }
    };
    page_frame("settings-scroll", PAGE_W, content)
        .track_scroll(&scroll)
        .into_any_element()
}

/// Usage lives outside Settings but is laid out like its pages.
pub(in crate::views) fn render_usage_page(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let content = routing::usage::render_usage(session, layout, cx);
    page_frame("usage-scroll", USAGE_W, content).into_any_element()
}

fn page_frame(id: &'static str, max_w: f32, content: Div) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .overflow_y_scroll()
        .px(px(SIDE_PADDING))
        .pt(px(32.0))
        .pb(px(48.0))
        .child(components::page_column(max_w).child(content))
}
