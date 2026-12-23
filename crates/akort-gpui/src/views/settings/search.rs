//! Settings search: what the rail's search field finds.

use gpui::{
    ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, px,
};

use super::page::{ADVANCED, EVERYDAY, page_name};
use super::parts::{link_row, page_title};
use super::widgets::{col, rows_card};
use crate::components;
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, SettingsPage};
use crate::views::sidebar::project_index;

fn matching_pages(session: &DesktopSession) -> Vec<(SettingsPage, String)> {
    let needle = session.settings_query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let projects = project_index(session);
    let projects = projects
        .active
        .iter()
        .map(|group| SettingsPage::Project(group.project.id.clone()));
    EVERYDAY
        .into_iter()
        .chain(ADVANCED)
        .map(|(page, _)| page)
        .chain([
            SettingsPage::AddAccount(None),
            SettingsPage::CompareProviders,
            SettingsPage::OtherProviders,
        ])
        .chain(projects)
        .map(|page| {
            let name = page_name(session, &page);
            (page, name)
        })
        .filter(|(_, name)| name.to_lowercase().contains(&needle))
        .collect()
}

pub(in crate::views) fn render_results(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let found = matching_pages(session);
    let query = session.settings_query.trim();
    let title = match found.len() {
        0 => format!("No results for “{query}”"),
        1 => format!("1 result for “{query}”"),
        n => format!("{n} results for “{query}”"),
    };
    let body = if found.is_empty() {
        components::card().child(components::empty_state(
            "search",
            "Nothing matches",
            "Try the name of a page or project.",
        ))
    } else {
        rows_card(found.into_iter().enumerate().map(|(ix, (page, name))| {
            link_row(format!("settings-result-{ix}"), name, None, None, bump)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.open_settings(page.clone(), cx);
                }))
                .into_any_element()
        }))
    };
    col()
        .debug_selector(|| "settings-results".to_owned())
        .gap(px(24.0))
        .child(page_title(title, None, None, bump))
        .child(body)
}

/// Enter in the search field: opens the first result.
pub(in crate::views) fn open_selected(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    if let Some((page, _)) = matching_pages(session).into_iter().next() {
        session.open_settings(page, cx);
    }
}

/// Up and Down in the search field; there is no selection to move yet.
pub(in crate::views) fn move_selection(
    _session: &mut DesktopSession,
    _delta: isize,
    _cx: &mut Context<DesktopSession>,
) {
}
