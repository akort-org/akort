//! The results of a settings search: grouped rows with their current values, moved through by keyboard.

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, ElementId, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, canvas, px,
};

use super::page;
use super::parts::page_title;
use super::search_field::{fold_back, render_search, search_ui};
use super::search_index::{SearchEntry, SearchGroup, SearchTarget, load_values, search_settings};
use super::widgets::{col, is_open, row, rows_card, title_block, toggle_open};
use crate::components;
use crate::layout::{LayoutMode, LayoutRects};
use crate::session::{DesktopSession, ManagementView};
use crate::theme::{self, radius};
use crate::views::routing::{ensure_cooldown_ticker, search_facts::open_usage};

/// More than this in one group is counted instead of listed.
const MAX_LISTED: usize = 20;
/// Space kept between the marked row and the edge of the page.
const REVEAL_MARGIN: f32 = 24.0;

/// One group as it is drawn: its rows, and how many more there are.
struct Listed {
    group: SearchGroup,
    rows: Vec<SearchEntry>,
    more: usize,
}

fn listed(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> Vec<Listed> {
    search_settings(session, &session.settings_query, cx)
        .into_iter()
        .map(|(group, mut rows)| {
            let more = rows.len().saturating_sub(MAX_LISTED);
            rows.truncate(MAX_LISTED);
            Listed { group, rows, more }
        })
        .collect()
}

fn marked(session: &DesktopSession, groups: &[Listed], cx: &mut App) -> Option<SearchEntry> {
    let selected = search_ui(session.entity_id, cx).selected.clone();
    let rows = || groups.iter().flat_map(|group| &group.rows);
    rows()
        .find(|entry| Some(&entry.id) == selected.as_ref())
        .or_else(|| rows().next())
        .cloned()
}

/// Enter: opens the marked result.
pub(in crate::views) fn open_selected(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    let groups = listed(session, cx);
    if let Some(entry) = marked(session, &groups, cx) {
        activate(session, entry.target, cx);
    }
}

/// Up and Down: the next result, also in another group, and round again at the ends.
pub(in crate::views) fn move_selection(
    session: &mut DesktopSession,
    delta: isize,
    cx: &mut Context<DesktopSession>,
) {
    let groups = listed(session, cx);
    let Some(from) = marked(session, &groups, cx) else {
        return;
    };
    let ids: Vec<SharedString> = groups
        .into_iter()
        .flat_map(|group| group.rows)
        .map(|entry| entry.id)
        .collect();
    let at = ids.iter().position(|id| *id == from.id).unwrap_or(0);
    let next = (at as isize + delta).rem_euclid(ids.len() as isize) as usize;
    let ui = search_ui(session.entity_id, cx);
    ui.selected = ids.into_iter().nth(next);
    ui.reveal = true;
    cx.notify();
}

/// Jumps to the setting, or does what a result outside Settings stands for. The search is over then.
pub(in crate::views) fn activate(
    session: &mut DesktopSession,
    target: SearchTarget,
    cx: &mut Context<DesktopSession>,
) {
    session.clear_settings_query(cx);
    fold_back(session, cx);
    session.set_drawer_open(false, cx);
    match target {
        SearchTarget::Setting {
            page,
            anchor,
            expand,
        } => {
            if let Some(key) = expand
                && !is_open(key, cx)
            {
                toggle_open(key.into(), cx);
            }
            match anchor {
                Some(anchor) => session.open_settings_at(page, anchor, cx),
                None => session.open_settings(page, cx),
            }
        }
        SearchTarget::Usage(by) => open_usage(session, by, cx),
        SearchTarget::SwitchModel => session.open_route_picker_for(None, cx),
        SearchTarget::NewThread => session.open_new_thread_popover(cx),
        SearchTarget::Docs => session.open_management(Some(ManagementView::Docs), cx),
        SearchTarget::Schedules => session.open_schedules(cx),
        SearchTarget::Import => session.open_import_modal(cx),
    }
}

pub(in crate::views) fn render_results(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let portrait = layout.mode == LayoutMode::Portrait;
    search_ui(session.entity_id, cx).in_page = portrait;
    load_values(session, cx);
    let groups = listed(session, cx);
    let query = session.settings_query.trim();
    let found: usize = groups
        .iter()
        .map(|group| group.rows.len() + group.more)
        .sum();
    let title = match found {
        0 => format!("No results for “{query}”"),
        1 => format!("1 result for “{query}”"),
        n => format!("{n} results for “{query}”"),
    };
    let subtitle = "Shows the current value. Press Enter to jump to the setting.";
    let field = (portrait && !session.drawer_open)
        .then(|| render_search(&session.settings_query, cx).w_full());
    let page = col()
        .debug_selector(|| "settings-results".to_owned())
        .gap(px(24.0))
        .children(field)
        .child(
            page_title(
                title.clone(),
                (found > 0).then(|| subtitle.into()),
                None,
                bump,
            )
            .debug_selector(move || title),
        );
    let Some(marked) = marked(session, &groups, cx) else {
        return page.child(
            components::card()
                .debug_selector(|| "settings-results-none".to_owned())
                .child(components::empty_state(
                    "search",
                    "No setting matches",
                    "Try fewer or other words, such as quota, update or the name of a project.",
                )),
        );
    };
    let counting = groups
        .iter()
        .flat_map(|group| &group.rows)
        .any(|entry| entry.counts_down);
    ensure_cooldown_ticker(counting, cx);
    let first = groups[0].rows[0].id.clone();
    let last = groups[groups.len() - 1].rows.last().map(|e| e.id.clone());
    let groups = groups.into_iter().map(|Listed { group, rows, more }| {
        let bottom = rows.len().checked_sub(1).filter(|_| more == 0);
        let mut lines: Vec<AnyElement> = rows
            .into_iter()
            .enumerate()
            .map(|(at, entry)| {
                let is_marked = entry.id == marked.id;
                let edge = if entry.id == first {
                    Edge::First
                } else if last.as_ref() == Some(&entry.id) {
                    Edge::Last
                } else {
                    Edge::Neither
                };
                let line = render_entry(session, entry, is_marked.then_some(edge), bump, cx);
                round_with_card(line, at == 0, bottom == Some(at)).into_any_element()
            })
            .collect();
        if more > 0 {
            lines.push(render_more(group, more, bump));
        }
        col()
            .debug_selector(move || format!("settings-results-{}", group.label().to_lowercase()))
            .gap(px(8.0))
            .child(
                row()
                    .h(px(20.0))
                    .child(components::section_label(group.label())),
            )
            .child(rows_card(lines))
    });
    let groups: Vec<Div> = groups.collect();
    page.children(groups).child(render_hints(bump))
}

/// The card does not clip its rows, so a filled one follows its corners.
fn round_with_card(line: Stateful<Div>, top: bool, bottom: bool) -> Stateful<Div> {
    let inner = px(radius::CARD - 1.0);
    let line = if top { line.rounded_t(inner) } else { line };
    if bottom { line.rounded_b(inner) } else { line }
}

fn render_more(group: SearchGroup, more: usize, bump: f32) -> AnyElement {
    let text = format!("{more} more. Add a word to narrow the search.");
    row()
        .debug_selector(move || format!("settings-results-more-{}", group.label().to_lowercase()))
        .h(px(40.0))
        .px(px(16.0))
        .child(components::metadata(theme::size::CHROME_SMALL + bump, text))
        .into_any_element()
}

/// Whether the marked row is at an end of the list, where the rest of the page is shown too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    First,
    Last,
    Neither,
}

fn render_entry(
    session: &DesktopSession,
    entry: SearchEntry,
    marked: Option<Edge>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let small = theme::size::CHROME_SMALL + bump;
    let selector = format!("settings-result-{}", entry.id);
    let value = entry.value.map(|value| {
        let selector = format!("settings-result-{}:{value}", entry.id);
        components::metadata(small, value)
            .min_w_0()
            .truncate()
            .debug_selector(move || selector)
    });
    let outside = !matches!(entry.target, SearchTarget::Setting { .. });
    let has_keys = !entry.keys.is_empty();
    let end = if marked.is_some() {
        Some(
            components::keycap("↵")
                .flex_none()
                .debug_selector(|| "settings-result-marked".to_owned())
                .into_any_element(),
        )
    } else if has_keys {
        None
    } else {
        let icon = if outside {
            "arrow-up-right"
        } else {
            "chevron-right"
        };
        Some(components::icon(icon, 14.0, theme::TERTIARY).into_any_element())
    };
    let line = row()
        .id(ElementId::from(SharedString::from(selector.clone())))
        .debug_selector(move || selector)
        .relative()
        .gap(px(12.0))
        .min_h(px(56.0))
        .px(px(16.0))
        .py(px(8.0))
        .cursor_pointer()
        .child(title_block(entry.title, Some(entry.location), bump).min_w(px(140.0)))
        .child(
            row()
                .flex_shrink(1.0)
                .justify_end()
                .gap(px(12.0))
                .children(value)
                .children(
                    entry
                        .keys
                        .into_iter()
                        .map(|key| components::keycap(key).flex_none()),
                )
                .children(end),
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            activate(s, entry.target.clone(), cx);
        }));
    match marked {
        Some(edge) => line.bg(theme::TINT).child(reveal(session, edge, cx)),
        None => line.hover(|s| s.bg(theme::RAISED)),
    }
}

/// Scrolls the row it fills into view once after the mark moved.
fn reveal(session: &DesktopSession, edge: Edge, cx: &mut App) -> impl IntoElement + use<> {
    let session_id = session.entity_id;
    let handle = page::scroll_handle(session, cx);
    canvas(
        move |bounds, _, cx: &mut App| {
            if !std::mem::take(&mut search_ui(session_id, cx).reveal) {
                return;
            }
            let (view, before) = (handle.bounds(), handle.offset());
            let (top, bottom) = (
                view.top() + px(REVEAL_MARGIN),
                view.bottom() - px(REVEAL_MARGIN),
            );
            let mut offset = before;
            offset.y = match edge {
                Edge::First => px(0.0),
                Edge::Last => -handle.max_offset().y,
                Edge::Neither if bounds.top() < top => before.y + (top - bounds.top()),
                Edge::Neither if bounds.bottom() > bottom => before.y - (bounds.bottom() - bottom),
                Edge::Neither => before.y,
            };
            offset.y = offset.y.clamp(-handle.max_offset().y, px(0.0));
            if offset != before {
                handle.set_offset(offset);
                cx.defer(move |cx| cx.notify(session_id));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

fn render_hints(bump: f32) -> Div {
    let hint = |keys: &[&'static str], text: &'static str| {
        row()
            .gap(px(6.0))
            .children(keys.iter().map(|key| components::keycap(*key)))
            .child(components::metadata(theme::size::CHROME_SMALL + bump, text))
    };
    row()
        .debug_selector(|| "settings-results-hints".to_owned())
        .gap(px(20.0))
        .child(hint(&["↑", "↓"], "to move"))
        .child(hint(&["↵"], "to open"))
        .child(hint(&["Esc"], "to clear"))
}
