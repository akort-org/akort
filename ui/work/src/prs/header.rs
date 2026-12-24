//! PR switcher, the one PR header and its tabs.

use super::ui::{GUTTER, PrContext, row};
use super::*;
use akort_ui_kit::components::Tone;

/// Scroll position of this window's switcher, revealing the selected PR when it changes.
fn switcher_scroll(
    ctx: &PrContext<'_>,
    selected_idx: Option<usize>,
    cx: &mut Context<DesktopSession>,
) -> gpui::ScrollHandle {
    let window = match ctx.target {
        PrInteractionTarget::MainWindow => None,
        PrInteractionTarget::Popout(local) => Some(local.entity_id()),
    };
    let (handle, revealed) = cx
        .default_global::<PrFetchState>()
        .ui_local
        .switcher
        .entry(window)
        .or_default();
    if let Some(idx) = selected_idx
        && revealed.as_str() != ctx.pr_id
    {
        handle.scroll_to_item(idx);
        *revealed = ctx.pr_id.to_owned();
    }
    handle.clone()
}

pub(super) fn render_switcher(ctx: &PrContext<'_>, cx: &mut Context<DesktopSession>) -> AnyElement {
    let bump = ctx.bump;
    let items = pr_selector_items(&ctx.session.snapshot, false);
    let selected_idx = items.iter().position(|(id, _)| id == ctx.pr_id);
    let mut selectors = row()
        .id("pr-switcher")
        .track_scroll(&switcher_scroll(ctx, selected_idx, cx))
        .flex_1()
        .h_full()
        .gap(px(6.0))
        .pr(px(16.0))
        .overflow_x_scroll();
    if items.is_empty() {
        selectors = selectors.child(ctx.meta("No linked PRs"));
    }
    for (idx, (id, label)) in items.into_iter().enumerate() {
        let active = ctx.pr_id == id;
        let select_target = ctx.target.clone();
        selectors = selectors.child(
            components::pill_chip(label, active)
                .id(("pr-selector", idx))
                .cursor_pointer()
                .on_click(cx.listener(move |session, _, _, cx| {
                    let next_id = id.clone();
                    select_target.update(session, cx, |v| {
                        v.selected_pr_id = next_id;
                    });
                })),
        );
    }

    let mut bar = row()
        .flex_none()
        .h(px(layout::PANEL_TOOLBAR_H))
        .pl(px(GUTTER))
        .pr(px(12.0))
        .gap(px(8.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(selectors);
    if let Some(pr) = ctx.pr {
        let watch_pr_id = ctx.pr_id.to_owned();
        let (label, color, hint) = if pr.watched {
            ("Watching", theme::BODY, "Stop watching this PR")
        } else {
            (
                "Watch",
                theme::MUTED,
                "Watch this PR for CI and review updates",
            )
        };
        bar = bar.child(components::hairline_v().h(px(16.0))).child(
            components::ghost_button("pr-watch-toggle", "")
                .h(px(24.0))
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(color)
                .child(components::icon("bell", 12.0, color))
                .child(label)
                .tooltip(components::text_tooltip(hint))
                .on_click(cx.listener(move |session, _, _, cx| {
                    session.toggle_watch_pr(&watch_pr_id, cx);
                })),
        );
    }
    bar.into_any_element()
}

pub(super) fn render_pr_header(
    ctx: &PrContext<'_>,
    checks: &[&v1::PrCheck],
    threads: &[&v1::ReviewThread],
    changes: &[&v1::ChangedFile],
    active_tab: PrSubTab,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (session, pr, bump) = (ctx.session, ctx.pr, ctx.bump);
    let lane_gate = ctx
        .lane_id
        .and_then(|id| session.snapshot.lane_gates.get(id));
    let (badge_text, badge_tone) = pr_header_status_badge(pr, checks, lane_gate);
    let badge_tone = match badge_tone {
        PrBadgeTone::Positive => Tone::Positive,
        PrBadgeTone::Failed => Tone::Danger,
        PrBadgeTone::Running => Tone::Info,
        PrBadgeTone::Neutral => Tone::Neutral,
    };
    let title_row = row()
        .gap(px(12.0))
        .child(
            components::heading(theme::size::HEADING + bump, pr_title(ctx.pr_id, pr))
                .min_w_0()
                .truncate(),
        )
        .when(pr.is_some(), |r| {
            r.child(components::tone_pill(badge_text, badge_tone))
        });

    let mut header = div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(12.0))
        .px(px(GUTTER))
        .py(px(14.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(title_row);

    if let Some(p) = pr {
        let branches = match (p.branch.is_empty(), p.base.is_empty()) {
            (false, false) => format!("{} → {}", p.branch, p.base),
            (false, true) => p.branch.clone(),
            _ => "No branch".to_owned(),
        };
        let diffstat = compute_pr_diffstat(changes);
        let short_head: String = p.head_sha.chars().take(7).collect();
        let head = p.head_sha.clone();
        let lane = ctx.lane_id.map(|id| {
            session
                .snapshot
                .plan_nodes
                .get(id)
                .and_then(|n| n.title.clone())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| id.to_owned())
        });
        header = header.child(
            row()
                .flex_wrap()
                .gap(px(12.0))
                .child(ctx.code_meta(branches).text_color(theme::BODY))
                .when(!head.is_empty(), |r| {
                    r.child(
                        ctx.code_meta(short_head)
                            .id("pr-head-sha")
                            .tooltip(components::text_tooltip(format!("Head commit {head}"))),
                    )
                })
                .child(ctx.line_counts(diffstat.additions, diffstat.deletions))
                .children(lane.map(|lane| {
                    row()
                        .gap(px(5.0))
                        .child(components::icon("flag", 12.0, theme::TERTIARY))
                        .child(ctx.meta(lane))
                })),
        );
    }

    let untriaged = pr_untriaged_count(session, ctx.lane_id);
    let counted = |label: &str, count: usize| {
        if count == 0 {
            label.to_owned()
        } else {
            format!("{label} {count}")
        }
    };
    let tabs = [
        (PrSubTab::Overview, "Review guide".to_owned()),
        (PrSubTab::Checks, counted("Checks", checks.len())),
        (PrSubTab::Threads, counted("Threads", threads.len())),
        (PrSubTab::Changes, counted("Changes", changes.len())),
        (PrSubTab::Guide, counted("Follow-ups", untriaged)),
    ];
    let segments = tabs.map(|(tab, label)| {
        let tab_target = ctx.target.clone();
        components::segment(("pr-subtab", tab as usize), label, active_tab == tab).on_click(
            cx.listener(move |session, _, _, cx| {
                tab_target.update(session, cx, |v| {
                    v.pr_sub_tab = tab;
                    v.pr_diff_open = tab == PrSubTab::Changes;
                });
            }),
        )
    });
    header
        .child(
            row()
                .id("pr-tabs")
                .overflow_x_scroll()
                .child(components::segmented(segments)),
        )
        .into_any_element()
}
