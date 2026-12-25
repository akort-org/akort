//! Capability matrix: what each provider supports, with one legend and one search box.

use super::*;
use crate::settings::page::content_width;
use crate::settings::parts::page_title;

const COLLAPSED_ROWS: usize = 12;
const NAME_W: f32 = 168.0;
/// Below this the nine column names no longer fit, so each provider lists its own.
const TABLE_MIN_W: f32 = 820.0;
const LISTED_PER_LINE: usize = 3;

pub(crate) fn render_compare(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    account_setup::ensure_listing(session, cx);
    ensure_capabilities_fetched(session, cx);
    let search = search_input(bump, cx);
    let query = search.read(cx).text().to_owned();
    let (filter, show_all, selected_cell, cache, unread) = {
        let st = ui_state().lock();
        (
            st.matrix_filter,
            st.matrix_show_all,
            st.selected_cell.clone(),
            st.capabilities_cache.clone(),
            st.capabilities_unread.clone(),
        )
    };
    let all_rows = build_matrix_rows(&session.snapshot, &cache);
    let selected_cell = selected_or_first(selected_cell, &all_rows);
    let needle = query.trim().to_ascii_lowercase();
    let filtered: Vec<&MatrixRowData> = all_rows
        .iter()
        .filter(|row| in_group(row.group, filter) && matches_query(row, &needle))
        .collect();
    let limit = if show_all || !needle.is_empty() {
        filtered.len()
    } else {
        COLLAPSED_ROWS
    };

    let as_table = content_width(layout) >= TABLE_MIN_W;
    let mut table = components::card().debug_selector(|| "matrix-table".to_owned());
    if as_table {
        table = table.child(render_header_row(bump));
    }
    if filtered.is_empty() {
        let (title, body) = if all_rows.is_empty() {
            (
                "No providers yet",
                "Capabilities appear once a provider is registered.",
            )
        } else {
            (
                "Nothing matches",
                "Try another provider, capability or filter.",
            )
        };
        let mut empty = components::empty_state("search", title, body);
        if !query.is_empty() {
            let clear = search.clone();
            empty = empty.child(
                components::secondary_button("matrix-clear-empty-search", "Clear search")
                    .debug_selector(|| "matrix-clear-empty-search".to_owned())
                    .mt(px(8.0))
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        clear.update(cx, |ti, cx| ti.clear(cx));
                        cx.notify();
                    })),
            );
        }
        table = table.child(empty);
    }
    for (ix, data) in filtered.iter().take(limit).enumerate() {
        if ix > 0 || as_table {
            table = table.child(components::hairline_h());
        }
        table = table
            .child(render_row(data, selected_cell.as_ref(), as_table, bump, cx))
            .children(render_selected(data, selected_cell.as_ref(), bump));
    }

    let mut content = col()
        .gap(px(16.0))
        .child(page_title(
            "Compare providers",
            Some("What each provider can do. Select a cell to see why.".into()),
            None,
            bump,
        ))
        .children(built_in_notice(&all_rows, &unread).map(|text| {
            notice(components::Tone::Warn, text, bump)
                .debug_selector(|| "matrix-built-in".to_owned())
        }))
        .child(render_toolbar(&all_rows, filter, &search, &query, cx))
        .child(col().gap(px(10.0)).child(render_legend(bump)).child(table));
    if filtered.len() > COLLAPSED_ROWS && needle.is_empty() {
        content = content.child(
            row().child(
                components::secondary_button(
                    "matrix-show-all",
                    if show_all {
                        "Show fewer".to_owned()
                    } else {
                        format!("Show all {} providers", filtered.len())
                    },
                )
                .debug_selector(|| "matrix-show-all".to_owned())
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    st.matrix_show_all = !st.matrix_show_all;
                    cx.notify();
                })),
            ),
        );
    }
    content
}

/// The picked cell, else the last column of the first row; `None` without rows.
fn selected_or_first(
    picked: Option<(String, usize)>,
    rows: &[MatrixRowData],
) -> Option<(String, usize)> {
    picked.or_else(|| Some((rows.first()?.harness_key.clone(), MATRIX_COLS.len() - 1)))
}

fn search_input(bump: f32, cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("Search providers or capabilities");
    cfg.font_size = theme::size::CHROME_SMALL + bump;
    cfg.line_height = theme::size::CHROME_SMALL + bump + 6.0;
    cfg.submit_on_enter = false;
    let input = text_input::input_for("routing-matrix-search", cfg, cx);
    let id = input.entity_id();
    let subscribe = ui_state().lock().matrix_search_subscribed.replace(id) != Some(id);
    if subscribe {
        cx.subscribe(&input, |_, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Change(_)) {
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn in_group(group: MatrixFilter, filter: MatrixFilter) -> bool {
    match filter {
        MatrixFilter::All => true,
        MatrixFilter::Connected => {
            matches!(group, MatrixFilter::Connected | MatrixFilter::CustomAcp)
        }
        other => group == other,
    }
}

fn matches_query(row: &MatrixRowData, needle: &str) -> bool {
    needle.is_empty()
        || row.label.to_ascii_lowercase().contains(needle)
        || row.harness_key.to_ascii_lowercase().contains(needle)
        || MATRIX_COLS.iter().enumerate().any(|(idx, (key, label))| {
            key.contains(needle)
                || label.to_ascii_lowercase().contains(needle)
                || row.caps[idx].reason.to_ascii_lowercase().contains(needle)
        })
}

fn render_toolbar(
    all_rows: &[MatrixRowData],
    filter: MatrixFilter,
    search: &Entity<TextInput>,
    query: &str,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let filters = [
        (MatrixFilter::All, "All"),
        (MatrixFilter::Connected, "Connected"),
        (MatrixFilter::CustomAcp, "Custom"),
        (MatrixFilter::Available, "Available"),
        (MatrixFilter::Disabled, "Turned off"),
    ];
    let chips = row()
        .flex_wrap()
        .gap(px(6.0))
        .children(filters.into_iter().map(|(target, label)| {
            let count = all_rows
                .iter()
                .filter(|r| in_group(r.group, target))
                .count();
            div()
                .id(SharedString::from(format!("matrix-filter-{label}")))
                .debug_selector(move || format!("matrix-filter-{label}"))
                .cursor_pointer()
                .child(components::pill_chip(
                    format!("{label} {count}"),
                    filter == target,
                ))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().matrix_filter = target;
                    cx.notify();
                }))
        }));
    let mut search_bar = components::input_shell()
        .id("matrix-harness-search")
        .debug_selector(|| "matrix-harness-search".to_owned())
        .flex_none()
        .w(px(260.0))
        .child(components::icon("search", 13.0, theme::TERTIARY))
        .child(div().flex_1().min_w_0().child(search.clone()));
    if !query.is_empty() {
        let clear = search.clone();
        search_bar = search_bar.child(
            components::icon_button("matrix-harness-search-clear", "x", false)
                .size(px(22.0))
                .tooltip(components::text_tooltip("Clear search"))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    clear.update(cx, |ti, cx| ti.clear(cx));
                    cx.notify();
                })),
        );
    }
    row()
        .flex_wrap()
        .justify_between()
        .gap(px(12.0))
        .child(chips)
        .child(search_bar)
}

fn render_legend(bump: f32) -> Div {
    row().flex_wrap().gap(px(18.0)).children(
        [
            CapLevel::Full,
            CapLevel::Partial,
            CapLevel::None,
            CapLevel::Unverified,
        ]
        .map(|level| {
            row()
                .gap(px(6.0))
                .child(cap_level_glyph(level, 13.0, level.color()))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    level.label(),
                ))
        }),
    )
}

fn render_header_row(bump: f32) -> Div {
    let label = |text: &'static str| {
        components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, text).whitespace_nowrap()
    };
    row()
        .h(px(40.0))
        .px(px(16.0))
        .rounded_t(px(theme::radius::CARD - 1.0))
        .bg(theme::RAISED)
        .child(label("Provider").w(px(NAME_W)).flex_none())
        .children(
            MATRIX_COLS
                .iter()
                .map(|(_, name)| row().flex_1().justify_center().child(label(name))),
        )
}

fn render_cell(
    data: &MatrixRowData,
    col_idx: usize,
    selected_cell: Option<&(String, usize)>,
    named: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let cell = &data.caps[col_idx];
    let selected = selected_cell.is_some_and(|(k, col)| *k == data.harness_key && *col == col_idx);
    let key = data.harness_key.clone();
    let color = if cell.level == CapLevel::Unverified && !selected {
        theme::EDGE
    } else {
        cell.level.cell_color(selected)
    };
    let id = format!("cell-{}-{col_idx}", data.harness_key);
    let selector = id.clone();
    let base = div()
        .id(SharedString::from(id))
        .debug_selector(move || selector)
        .flex()
        .flex_1()
        .min_w_0()
        .h(px(30.0))
        .items_center()
        .rounded(px(theme::radius::BTN))
        .cursor_pointer()
        .border_1()
        .border_color(if selected {
            theme::PRIMARY
        } else {
            theme::PANEL
        })
        .bg(if selected { theme::TINT } else { theme::PANEL })
        .hover(|s| s.bg(theme::RAISED))
        .tooltip(components::text_tooltip(format!(
            "{}, {}: {}",
            data.label,
            MATRIX_COLS[col_idx].1,
            cell.level.label().to_lowercase()
        )))
        .child(cap_level_glyph(cell.level, 14.0, color))
        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
            ui_state().lock().selected_cell = Some((key.clone(), col_idx));
            cx.notify();
        }));
    if named {
        base.gap(px(6.0)).px(px(6.0)).child(
            components::text(
                theme::size::TRAY_LABEL + bump,
                theme::MUTED,
                MATRIX_COLS[col_idx].1,
            )
            .min_w_0()
            .truncate(),
        )
    } else {
        base.justify_center()
    }
}

fn render_row(
    data: &MatrixRowData,
    selected_cell: Option<&(String, usize)>,
    as_table: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let unchecked = data
        .caps
        .iter()
        .all(|cell| cell.level == CapLevel::Unverified);
    let color = if unchecked {
        theme::TERTIARY
    } else {
        theme::BODY
    };
    let selector = format!("matrix-row-{}", data.harness_key);
    let name = components::text(theme::size::NODE_TITLE + bump, color, data.label.clone())
        .debug_selector(move || selector)
        .truncate();
    if as_table {
        let mut line = row()
            .h(px(40.0))
            .px(px(16.0))
            .child(name.w(px(NAME_W)).flex_none().pr(px(8.0)));
        for col_idx in 0..MATRIX_COLS.len() {
            line = line.child(render_cell(data, col_idx, selected_cell, false, bump, cx));
        }
        return line;
    }
    let mut block = col()
        .gap(px(2.0))
        .px(px(10.0))
        .py(px(10.0))
        .child(name.px(px(6.0)).pb(px(4.0)));
    for start in (0..MATRIX_COLS.len()).step_by(LISTED_PER_LINE) {
        let mut line = row().gap(px(4.0));
        for col_idx in start..(start + LISTED_PER_LINE).min(MATRIX_COLS.len()) {
            line = line.child(render_cell(data, col_idx, selected_cell, true, bump, cx));
        }
        block = block.child(line);
    }
    block
}

/// Why the selected cell says what it says, under its own row.
fn render_selected(
    data: &MatrixRowData,
    selected_cell: Option<&(String, usize)>,
    bump: f32,
) -> Option<Div> {
    let (_, col_idx) = selected_cell.filter(|(key, _)| *key == data.harness_key)?;
    let idx = (*col_idx).min(MATRIX_COLS.len() - 1);
    let cell = &data.caps[idx];
    Some(
        row()
            .debug_selector(|| "matrix-explanation".to_owned())
            .gap(px(12.0))
            .px(px(16.0))
            .py(px(12.0))
            .bg(theme::NAV)
            .child(cap_level_glyph(cell.level, 16.0, cell.level.color()))
            .child(title_block(
                format!(
                    "{}, {}: {}",
                    data.label,
                    MATRIX_COLS[idx].1,
                    cell.level.label().to_lowercase()
                ),
                Some(cell.reason.clone().into()),
                bump,
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::matrix_data::tests::{harness, provider, snapshot};
    use super::*;

    #[test]
    fn matrix_selection_starts_at_the_first_row_and_needs_one() {
        let snapshot = snapshot(
            vec![harness("alpha", "alpha"), harness("zeta", "zeta")],
            vec![provider("zeta", &[]), provider("alpha", &[])],
        );
        let rows = build_matrix_rows(&snapshot, &HashMap::new());
        assert_eq!(selected_or_first(None, &rows), Some(("zeta".to_owned(), 8)));
        let picked = Some(("alpha".to_owned(), 2));
        assert_eq!(selected_or_first(picked.clone(), &rows), picked);
        assert_eq!(selected_or_first(None, &[]), None);
    }
}
