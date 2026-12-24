//! The search field of Settings, and what the sidebar does for it while it is folded or in a drawer.

use std::collections::HashMap;

use gpui::{
    App, ClickEvent, Context, Div, Entity, EntityId, Focusable as _, Global, InteractiveElement,
    IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
    div, px,
};

use super::{needs_subscription, search};
use akort_ui_kit::components;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

const INPUT_KEY: &str = "settings-search-query";

#[derive(Default)]
struct SearchUis(HashMap<EntityId, SearchUi>);

impl Global for SearchUis {}

#[derive(Default)]
pub(super) struct SearchUi {
    /// Id of the marked result; without one, or when it is gone, the first is marked.
    pub(super) selected: Option<SharedString>,
    /// Scroll the marked result into view at the next draw.
    pub(super) reveal: bool,
    /// The results show the field themselves, because the sidebar is a drawer.
    pub(super) in_page: bool,
    /// The sidebar was folded and is open only for the search.
    unfolded: bool,
}

pub(super) fn search_ui(session_id: EntityId, cx: &mut App) -> &mut SearchUi {
    cx.default_global::<SearchUis>()
        .0
        .entry(session_id)
        .or_default()
}

fn search_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let input = field(cx);
    if needs_subscription(&input, cx) {
        cx.subscribe(&input, |s, _, event, cx| match event {
            TextInputEvent::Change(next) => {
                s.settings_query.clone_from(next);
                s.settings_menu = None;
                query_changed(s, cx);
            }
            TextInputEvent::Submit => search::open_selected(s, cx),
            TextInputEvent::Up => search::move_selection(s, -1, cx),
            TextInputEvent::Down => search::move_selection(s, 1, cx),
            _ => {}
        })
        .detach();
    }
    input
}

/// Marks the first result again; in a drawer the field is where there is room to read them.
fn query_changed(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let ui = search_ui(session.entity_id, cx);
    ui.selected = None;
    ui.reveal = true;
    let in_page = ui.in_page;
    if session.settings_searching() {
        session.set_drawer_open(false, cx);
    } else if in_page {
        session.set_drawer_open(true, cx);
    }
    cx.notify();
}

fn field(cx: &mut App) -> Entity<TextInput> {
    let mut config = TextInputConfig::single_line("Search settings");
    config.font_size = theme::size::NODE_TITLE;
    config.line_height = 20.0;
    input_for(INPUT_KEY, config, cx)
}

#[doc(hidden)]
pub fn focus_search(window: &mut Window, cx: &mut App) {
    field(cx).update(cx, |input, cx| input.focus(window, cx));
}

#[doc(hidden)]
pub fn is_search_focused(window: &Window, cx: &mut App) -> bool {
    field(cx).read(cx).is_focused(window)
}

pub(super) fn is_unfolded(session_id: EntityId, cx: &App) -> bool {
    cx.try_global::<SearchUis>()
        .and_then(|uis| uis.0.get(&session_id))
        .is_some_and(|ui| ui.unfolded)
}

/// Opens a folded sidebar until the search is over.
#[doc(hidden)]
pub fn unfold(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    if session.sidebar_collapsed {
        session.sidebar_collapsed = false;
        search_ui(session.entity_id, cx).unfolded = true;
        cx.notify();
    }
}

/// Folds a sidebar that was open only for the search.
#[doc(hidden)]
pub fn fold_back(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    if std::mem::take(&mut search_ui(session.entity_id, cx).unfolded) && !session.sidebar_collapsed
    {
        session.sidebar_collapsed = true;
        cx.notify();
    }
}

/// Before each draw: the search is over once its field is empty and left, or Settings is closed.
#[doc(hidden)]
pub fn fold_when_done(session: &Entity<DesktopSession>, window: &Window, cx: &mut App) {
    if !is_unfolded(session.entity_id(), cx) {
        return;
    }
    let focused = is_search_focused(window, cx);
    session.update(cx, |session, cx| {
        let in_use = focused || !session.settings_query.is_empty();
        if session.sidebar_collapsed || !session.settings_open || !in_use {
            fold_back(session, cx);
        }
    });
}

#[doc(hidden)]
pub fn render_search(query: &str, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    let input = search_input(cx);
    if input.read(cx).text() != query {
        input.update(cx, |field, cx| field.sync_external(query, cx));
    }
    let trailing = if query.is_empty() {
        components::keycap("/").flex_none().into_any_element()
    } else {
        components::icon_button("settings-search-clear", "x", false)
            .debug_selector(|| "settings-search-clear".to_owned())
            .size(px(22.0))
            .tooltip(components::tooltip_with_shortcut("Clear search", "Esc"))
            .on_click(cx.listener(|s, _: &ClickEvent, window, cx| {
                s.clear_settings_query(cx);
                query_changed(s, cx);
                focus_search(window, cx);
            }))
            .into_any_element()
    };
    let shell = components::input_shell();
    let shell = if query.is_empty() {
        shell
            .bg(gpui::transparent_black())
            .border_color(gpui::transparent_black())
    } else {
        shell
    };
    shell
        .id("settings-search")
        .track_focus(&input.focus_handle(cx))
        .debug_selector(|| "settings-search".to_owned())
        .flex_none()
        .h(px(34.0))
        .px(px(9.0))
        .cursor_text()
        .child(components::icon("search", 14.0, theme::MUTED))
        .child(div().flex_1().min_w_0().child(input))
        .child(trailing)
        .on_click(|_, window, cx| focus_search(window, cx))
}
