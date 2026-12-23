//! Capability matrix: what each provider supports, with one legend and one search box.

use super::*;
use crate::views::settings::parts::page_title;

const COLLAPSED_ROWS: usize = 12;
const NAME_W: f32 = 168.0;

pub(in crate::views) fn render_compare(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    ensure_capabilities_fetched(session, cx);
    let search = search_input(bump, cx);
    let query = search.read(cx).text().to_owned();
    let (filter, show_all, selected_cell, cache) = {
        let st = ui_state().lock();
        (
            st.matrix_filter,
            st.matrix_show_all,
            st.selected_cell.clone(),
            st.capabilities_cache.clone(),
        )
    };
    let all_rows = build_matrix_rows(&session.snapshot, &cache);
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

    let mut table = components::card().child(render_header_row(bump));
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
                    .mt(px(8.0))
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        clear.update(cx, |ti, cx| ti.clear(cx));
                        cx.notify();
                    })),
            );
        }
        table = table.child(empty);
    }
    for row in filtered.iter().take(limit) {
        table =
            table
                .child(components::hairline_h())
                .child(render_row(row, &selected_cell, bump, cx));
    }

    let mut content = col()
        .gap(px(16.0))
        .child(page_title("Compare providers", None, None, bump))
        .child(render_toolbar(&all_rows, filter, &search, &query, cx))
        .child(col().gap(px(10.0)).child(render_legend(bump)).child(table));
    if filtered.len() > COLLAPSED_ROWS && needle.is_empty() {
        content = content.child(
            row().child(
                components::secondary_button(
                    "matrix-show-all-17",
                    if show_all {
                        "Show fewer".to_owned()
                    } else {
                        format!("Show all {} providers", filtered.len())
                    },
                )
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    st.matrix_show_all = !st.matrix_show_all;
                    cx.notify();
                })),
            ),
        );
    }
    content.children(render_selected(&all_rows, &selected_cell, bump))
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

fn render_row(
    data: &MatrixRowData,
    selected_cell: &(String, usize),
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let unchecked = data
        .caps
        .iter()
        .all(|cell| cell.level == CapLevel::Unverified);
    let mut line = row().h(px(40.0)).px(px(16.0)).child(
        components::text(
            theme::size::NODE_TITLE + bump,
            if unchecked {
                theme::TERTIARY
            } else {
                theme::BODY
            },
            data.label.clone(),
        )
        .w(px(NAME_W))
        .flex_none()
        .pr(px(8.0))
        .truncate(),
    );
    for (col_idx, cell) in data.caps.iter().enumerate() {
        let selected = selected_cell.0 == data.harness_key && selected_cell.1 == col_idx;
        let key = data.harness_key.clone();
        let color = if cell.level == CapLevel::Unverified && !selected {
            theme::EDGE
        } else {
            cell.level.cell_color(selected)
        };
        line = line.child(
            div()
                .id(SharedString::from(format!(
                    "cell-{}-{col_idx}",
                    data.harness_key
                )))
                .flex()
                .flex_1()
                .min_w_0()
                .h(px(30.0))
                .items_center()
                .justify_center()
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
                    ui_state().lock().selected_cell = (key.clone(), col_idx);
                    cx.notify();
                })),
        );
    }
    line
}

fn render_selected(
    all_rows: &[MatrixRowData],
    selected_cell: &(String, usize),
    bump: f32,
) -> Option<Div> {
    let data = all_rows
        .iter()
        .find(|r| r.harness_key == selected_cell.0)
        .or_else(|| all_rows.first())?;
    let idx = selected_cell.1.min(MATRIX_COLS.len() - 1);
    let cell = &data.caps[idx];
    Some(
        components::card()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .px(px(16.0))
            .py(px(12.0))
            .child(cap_level_glyph(cell.level, 16.0, cell.level.color()))
            .child(title_block(
                format!(
                    "{}, {}: {}",
                    data.label,
                    MATRIX_COLS[idx].1.to_lowercase(),
                    cell.level.label().to_lowercase()
                ),
                Some(cell.reason.clone().into()),
                bump,
            )),
    )
}
