use akort_host_fs::discovery::{DiscoveredWorkspace, RecencyBucket};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme::{self, Token};
use akort_ui_session::session::DesktopSession;

use super::model::build_import_source_ref;
use super::scan::{SCANNING_COPY, ensure_discovery_scan, scan_pending};
use super::state::{
    bind_session_scope, ensure_auto_source_previews, ensure_initial_hydration,
    ensure_session_selection, ui_state, workspace_filter_input,
};
use super::workspace_card::{
    bucket_pill, bulk_btn, render_opt_in_row, render_primary_footer, render_repo_card,
};
use super::workspace_data::{
    WorkspacePickerOptions, WorkspacePickerSummary, discover_workspaces_from_session,
    reference_now_ms, summarize_workspaces, try_add_folder_path,
};
use super::workspace_ops::unpreviewed_local_sources;
use super::{
    BG_ELEVATED, BG_SELECTED_TINT, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_HAIRLINE,
    BORDER_PRIMARY, STATUS_BLUE, TEXT_BODY, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY,
};

fn render_top_bar(
    session: &DesktopSession,
    discovered: usize,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> (Div, String) {
    let filter_input = workspace_filter_input(discovered, cx);
    let query = filter_input.read(cx).text().trim().to_ascii_lowercase();
    let open_input = filter_input.clone();
    let unpreviewed = unpreviewed_local_sources(session, cx);
    ensure_auto_source_previews(session, &unpreviewed, cx);

    let mut bar = div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_1()
                .min_w_0()
                .h(px(38.0))
                .px(px(12.0))
                .gap(px(8.0))
                .rounded(px(8.0))
                .bg(BG_SIDEBAR)
                .border_1()
                .border_color(BORDER_CARD)
                .child(components::icon("search", 14.0, TEXT_TERTIARY))
                .child(div().flex_1().min_w_0().child(filter_input)),
        )
        .child(
            div()
                .id("workspace-picker-open-folder")
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .h(px(38.0))
                .px(px(14.0))
                .gap(px(7.0))
                .rounded(px(8.0))
                .bg(BG_ELEVATED)
                .border_1()
                .border_color(BORDER_CARD)
                .hover(|s| s.bg(BG_TONAL).border_color(BORDER_PRIMARY))
                .cursor_pointer()
                .child(components::icon("folder", 14.0, TEXT_BODY))
                .child(
                    components::text(theme::size::CHROME + bump, TEXT_INK, "+ Open folder")
                        .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |session, _: &ClickEvent, window, cx| {
                    let raw = open_input.read(cx).text().to_owned();
                    if try_add_folder_path(session, &raw, cx) {
                        open_input.update(cx, |ti, cx| ti.clear(cx));
                    } else {
                        open_input.update(cx, |ti, cx| {
                            if ti.text().trim().is_empty() {
                                ti.set_text("~/", cx);
                            }
                            ti.focus(window, cx);
                        });
                    }
                    cx.notify();
                })),
        );

    if !unpreviewed.is_empty() {
        let n = unpreviewed.len();
        bar = bar.child(
            div()
                .id("workspace-picker-scan-sources")
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .h(px(38.0))
                .px(px(12.0))
                .gap(px(6.0))
                .rounded(px(8.0))
                .bg(STATUS_BLUE)
                .border_1()
                .border_color(BORDER_PRIMARY)
                .hover(|s| s.bg(BG_SELECTED_TINT))
                .cursor_pointer()
                .child(components::icon("scan", 14.0, Token(0x93C5FD)))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        TEXT_INK,
                        format!("Scan {n} source{}", if n == 1 { "" } else { "s" }),
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    let env_id = session.snapshot.environment_id.clone();
                    for src in &unpreviewed {
                        if let Ok(r) = build_import_source_ref(src.kind, &src.full_path, &env_id) {
                            session.preview_import(r, cx);
                        }
                    }
                    cx.notify();
                })),
        );
    }
    (bar, query)
}

pub fn render_workspace_picker(
    session: &DesktopSession,
    layout: &LayoutRects,
    options: WorkspacePickerOptions,
    cx: &mut Context<DesktopSession>,
) -> (AnyElement, WorkspacePickerSummary) {
    let bump = layout.type_bump;
    bind_session_scope(cx.entity_id(), cx);
    ensure_initial_hydration(session, cx);
    ensure_discovery_scan(cx);

    let workspaces = discover_workspaces_from_session(session, cx);
    ensure_session_selection(session, &workspaces, cx);
    let summary = summarize_workspaces(session, &workspaces, cx);
    let now_ms = reference_now_ms(session);

    let (top_bar, query) = render_top_bar(session, summary.total_discovered, bump, cx);
    let (active_bucket, selected_paths, keep_older) = {
        let st = ui_state(cx);
        (
            st.active_bucket,
            st.selected_paths.clone(),
            st.keep_older_history_background,
        )
    };
    let visible: Vec<&DiscoveredWorkspace> = workspaces
        .iter()
        .filter(|ws| ws.bucket == active_bucket)
        .filter(|ws| {
            query.is_empty()
                || ws.display_name.to_ascii_lowercase().contains(&query)
                || ws.canonical_path.to_ascii_lowercase().contains(&query)
        })
        .collect();
    let all_paths: Vec<String> = visible.iter().map(|w| w.canonical_path.clone()).collect();
    let none_paths = all_paths.clone();

    let bucket_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_wrap()
        .min_w_0()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(bucket_pill(
                    "workspace-bucket-active",
                    format!("Active · 14d ({})", summary.active_count),
                    active_bucket == RecencyBucket::Active14d,
                    true,
                    bump,
                    RecencyBucket::Active14d,
                    cx,
                ))
                .child(bucket_pill(
                    "workspace-bucket-older",
                    format!("Older · 15–90d ({})", summary.older_count),
                    active_bucket == RecencyBucket::Older15To90d,
                    false,
                    bump,
                    RecencyBucket::Older15To90d,
                    cx,
                ))
                .child(bucket_pill(
                    "workspace-bucket-stale",
                    format!("Archived / Stale ({})", summary.stale_count),
                    active_bucket == RecencyBucket::ArchivedStale,
                    false,
                    bump,
                    RecencyBucket::ArchivedStale,
                    cx,
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_shrink_0()
                .gap(px(6.0))
                .child(
                    bulk_btn("workspace-picker-select-all", "All", TEXT_BODY, bump).on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            let st = ui_state(cx);
                            st.selected_paths.extend(all_paths.iter().cloned());
                            st.selection_initialized = true;
                            st.user_edited_selection = true;
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    bulk_btn("workspace-picker-select-none", "None", TEXT_MUTED, bump).on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            let st = ui_state(cx);
                            for p in &none_paths {
                                st.selected_paths.remove(p);
                            }
                            st.selection_initialized = true;
                            st.user_edited_selection = true;
                            cx.notify();
                        }),
                    ),
                ),
        );

    let bucket_heading = match active_bucket {
        RecencyBucket::Active14d => "ACTIVE · LAST 14 DAYS",
        RecencyBucket::Older15To90d => "OLDER · 15–90 DAYS",
        RecencyBucket::ArchivedStale => "ARCHIVED / STALE",
    };
    let two_col = !options.compact && layout.window.w >= 720.0;
    let mut grid = div()
        .id("workspace-picker-grid")
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(10.0))
        .p(px(12.0))
        .max_h(px(options.max_grid_height_px))
        .overflow_y_scroll();
    if visible.is_empty() {
        let msg = if summary.scanning {
            "Scanning for local repos…"
        } else if summary.total_discovered == 0 {
            "No discovered repos yet. Paste a folder path above or scan local sources."
        } else if !query.is_empty() {
            "No repos in this bucket match your filter."
        } else {
            "No repos in this recency bucket."
        };
        grid = grid.child(
            div()
                .py(px(24.0))
                .flex()
                .justify_center()
                .when(summary.scanning, |el| {
                    el.debug_selector(|| "workspace-picker-scanning".to_owned())
                })
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_MUTED,
                    msg,
                )),
        );
    } else if two_col {
        for (r, pair) in visible.chunks(2).enumerate() {
            let mut row = div().flex().flex_row().min_w_0().gap(px(10.0));
            for (c, ws) in pair.iter().enumerate() {
                let sel = selected_paths.contains(&ws.canonical_path);
                row = row.child(render_repo_card(ws, r * 2 + c, sel, now_ms, bump, cx));
            }
            if pair.len() == 1 {
                row = row.child(div().flex_1().min_w_0());
            }
            grid = grid.child(row);
        }
    } else {
        for (idx, ws) in visible.iter().enumerate() {
            let sel = selected_paths.contains(&ws.canonical_path);
            grid = grid.child(render_repo_card(ws, idx, sel, now_ms, bump, cx));
        }
    }

    let other_count = summary.older_count + summary.stale_count;
    let footer_hint = if active_bucket == RecencyBucket::Active14d && other_count > 0 {
        format!("+ {other_count} older/stale repos available anytime from Import")
    } else if summary.active_count > 0 {
        format!(
            "{} active repos ready in Active · 14d",
            summary.active_count
        )
    } else {
        "Add any local folder path above to include it".to_owned()
    };

    let container = div()
        .flex()
        .flex_col()
        .min_w_0()
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(36.0))
                .px(px(14.0))
                .border_b_1()
                .border_color(BORDER_HAIRLINE)
                .child(
                    components::text(theme::size::SECTION + bump, TEXT_TERTIARY, bucket_heading)
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    TEXT_MUTED,
                    format!(
                        "{} of {} selected · {} threads",
                        summary.selected_count, summary.total_discovered, summary.selected_threads
                    ),
                )),
        )
        .child(grid)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(36.0))
                .px(px(14.0))
                .border_t_1()
                .border_color(BORDER_HAIRLINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(components::icon("arrow-down", 12.0, TEXT_TERTIARY))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                TEXT_TERTIARY,
                                footer_hint,
                            )
                            .overflow_hidden(),
                        ),
                )
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        TEXT_TERTIARY,
                        if !session.is_shadow() && scan_pending(cx) {
                            format!("{} discovered · {SCANNING_COPY}", summary.total_discovered)
                        } else {
                            format!("{} total discovered", summary.total_discovered)
                        },
                    )
                    .flex_shrink_0(),
                ),
        );

    let root = div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(12.0))
        .child(top_bar)
        .child(bucket_row)
        .child(container)
        .child(render_opt_in_row(keep_older, bump, cx))
        .when(options.show_primary_action, |el| {
            el.child(render_primary_footer(
                &summary,
                &session.onboarding_workspaces_batch,
                bump,
                cx,
            ))
        });

    (root.into_any_element(), summary)
}
