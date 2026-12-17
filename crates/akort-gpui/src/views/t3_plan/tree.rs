//! The Plan Tree sub-view: a deterministic spanning forest of the visible nodes.
//!
//! Rows come from [`build_plan_tree_rows`] (each visible node exactly once under its primary
//! prerequisite). A node's other visible prerequisites are shown as clickable `also` chips, so
//! the tree never hides a dependency. Selecting a row dims every row that is not part of the
//! selected node's dependency path.

use gpui::{
    AnyElement, ClickEvent, Context, ElementId, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
    relative,
};

use super::graph::{PlanNodeKind, PlanNodeStatus, PlanTreeRow, build_plan_tree_rows};
use super::inspector::render_filtered_empty_state;
use super::state::{PlanViewCtx, on_open_thread, on_slot};
use super::style::{self, icons};
use crate::components;
use crate::local_history::HistoryPlanNode;
use crate::session::DesktopSession;
use crate::theme;

const ROW_H: f32 = 38.0;
const GUIDE_W: f32 = 20.0;
/// At most this many `also` chips are drawn inline; the rest collapse into `+N`.
const ALSO_CHIP_LIMIT: usize = 3;
const DIMMED_OPACITY: f32 = 0.4;

fn eid(prefix: &str, key: &str) -> ElementId {
    SharedString::from(format!("{prefix}-{key}")).into()
}

/// Renders the whole Tree body (scrollable). Falls back to the shared empty state.
pub fn render_plan_tree(ctx: &PlanViewCtx<'_>, cx: &mut Context<DesktopSession>) -> AnyElement {
    let rows = build_plan_tree_rows(ctx.filtered, &ctx.ui.collapsed);
    if rows.is_empty() {
        return render_filtered_empty_state(ctx, cx);
    }
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        if let Some(element) = render_row(ctx, row, cx) {
            items.push(element);
        }
    }
    div()
        .id("t3-plan-tree-scroll")
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_col()
                .p(px(10.0))
                .pb(px(24.0))
                .children(items),
        )
        .into_any_element()
}

/// Ids of every node that currently has children in the fully expanded tree.
pub fn expandable_node_ids(ctx: &PlanViewCtx<'_>) -> Vec<String> {
    build_plan_tree_rows(ctx.filtered, &Default::default())
        .into_iter()
        .filter(|row| row.has_children)
        .map(|row| row.node_id)
        .collect()
}

/// Which ancestor columns draw a vertical guide for a row at `depth`.
///
/// A row at depth `d` owns `d - 1` ancestor columns plus its own connector column. The graph layer
/// may or may not include a leading entry for the (unconnected) root level, so only the trailing
/// `d - 1` flags are used.
pub fn guide_columns(depth: usize, guides: &[bool]) -> Vec<bool> {
    let columns = depth.saturating_sub(1);
    guides[guides.len().saturating_sub(columns)..].to_vec()
}

/// Splits `also` dependencies into the chips to draw and how many are folded into `+N`.
pub fn also_chips(also_deps: &[String]) -> (&[String], usize) {
    let shown = also_deps.len().min(ALSO_CHIP_LIMIT);
    (&also_deps[..shown], also_deps.len() - shown)
}

/// Badge text for prerequisites hidden by the current filters.
pub fn hidden_prereq_label(count: usize, only_done_hidden: bool) -> String {
    if only_done_hidden {
        format!("+{count} done")
    } else {
        format!("+{count} hidden")
    }
}

/// Plural-aware pill label such as `2 findings`.
pub fn count_label(count: usize, singular: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {singular}s")
    }
}

fn vline(top: f32, height: Option<f32>) -> gpui::Div {
    let line = div()
        .absolute()
        .left(px(GUIDE_W / 2.0))
        .top(px(top))
        .w(px(1.0))
        .bg(theme::LINE);
    match height {
        Some(height) => line.h(px(height)),
        None => line.h(relative(1.0)),
    }
}

fn guide_column(draw: bool) -> AnyElement {
    div()
        .relative()
        .flex_none()
        .w(px(GUIDE_W))
        .h_full()
        .when(draw, |column| column.child(vline(0.0, None)))
        .into_any_element()
}

fn connector_column(is_last: bool) -> AnyElement {
    let trunk = if is_last {
        vline(0.0, Some(ROW_H / 2.0))
    } else {
        vline(0.0, None)
    };
    div()
        .relative()
        .flex_none()
        .w(px(GUIDE_W))
        .h_full()
        .child(trunk)
        .child(
            div()
                .absolute()
                .left(px(GUIDE_W / 2.0))
                .top(px(ROW_H / 2.0))
                .w(px(GUIDE_W / 2.0))
                .h(px(1.0))
                .bg(theme::LINE),
        )
        .into_any_element()
}

/// Worst open finding on a node as `(count, severity label colour, fill)`.
fn finding_summary(
    ctx: &PlanViewCtx<'_>,
    node_id: &str,
) -> Option<(usize, theme::Token, theme::Token)> {
    let findings = ctx.filtered.findings_by_node.get(node_id)?;
    let open: Vec<_> = findings
        .iter()
        .filter(|finding| style::finding_is_open(&finding.status))
        .collect();
    if open.is_empty() {
        return None;
    }
    let rank = |severity: &str| match style::severity_style(severity).0 {
        "P0" => 0,
        "P1" => 1,
        "P2" => 2,
        _ => 3,
    };
    let worst = open
        .iter()
        .min_by_key(|finding| rank(&finding.severity))
        .map(|finding| style::severity_style(&finding.severity))?;
    Some((open.len(), worst.1, worst.2))
}

fn pending_decisions(ctx: &PlanViewCtx<'_>, node_id: &str) -> usize {
    ctx.filtered
        .decisions_by_node
        .get(node_id)
        .map_or(0, |decisions| {
            decisions
                .iter()
                .filter(|decision| style::decision_is_pending(&decision.status))
                .count()
        })
}

fn chevron_button(
    ctx: &PlanViewCtx<'_>,
    row: &PlanTreeRow,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if !row.has_children {
        return div().flex_none().w(px(18.0)).into_any_element();
    }
    let node_id = row.node_id.clone();
    let icon = if row.collapsed {
        icons::CHEVRON_RIGHT
    } else {
        icons::CHEVRON_DOWN
    };
    div()
        .id(eid("t3-tree-chevron", &row.node_id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(18.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme::SURFACE_ACTIVE))
        .tooltip(components::text_tooltip(if row.collapsed {
            "Expand"
        } else {
            "Collapse"
        }))
        .child(components::icon(icon, 13.0, theme::MUTED))
        .on_click(on_slot::<ClickEvent>(cx, ctx.window_id, move |slot| {
            slot.toggle_collapsed(&node_id);
        }))
        .into_any_element()
}

fn also_chip(
    ctx: &PlanViewCtx<'_>,
    row: &PlanTreeRow,
    dep: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let title = ctx
        .filtered
        .node_by_id(dep)
        .map_or_else(|| dep.to_owned(), |node| node.title.clone());
    let target = dep.to_owned();
    div()
        .id(eid(&format!("t3-tree-also-{}", row.node_id), dep))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(3.0))
        .h(px(18.0))
        .px(px(5.0))
        .rounded(px(5.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE).bg(theme::SURFACE_ACTIVE))
        .tooltip(components::text_tooltip(format!("Also depends on {title}")))
        .child(components::text(
            theme::size::TRAY_LABEL - 1.0 + ctx.bump,
            theme::TERTIARY,
            "also",
        ))
        .child(components::mono(
            theme::size::MONO_COUNTER - 0.5 + ctx.bump,
            theme::BODY,
            dep.to_owned(),
        ))
        .on_click(on_slot::<ClickEvent>(cx, ctx.window_id, move |slot| {
            slot.select_node(Some(target.clone()));
        }))
        .into_any_element()
}

fn open_thread_button(
    ctx: &PlanViewCtx<'_>,
    node: &HistoryPlanNode,
    thread_id: &str,
) -> AnyElement {
    div()
        .id(eid("t3-tree-open", &node.id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme::SURFACE_ACTIVE))
        .tooltip(components::text_tooltip("Open thread"))
        .child(components::icon(icons::EXTERNAL_LINK, 14.0, theme::ACCENT))
        .on_click(on_open_thread(ctx.on_navigate, thread_id.to_owned()))
        .into_any_element()
}

fn render_row(
    ctx: &PlanViewCtx<'_>,
    row: &PlanTreeRow,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let node = ctx.filtered.node_by_id(&row.node_id)?;
    let status: PlanNodeStatus = row.status;
    let kind = PlanNodeKind::parse(&node.kind);
    let bump = ctx.bump;
    let selected = ctx.ui.selected_node_id.as_deref() == Some(node.id.as_str());
    let dim = ctx.highlight.is_active() && !ctx.highlight.is_node_related(&node.id);
    let accent = style::status_color(status);

    let mut title_block = div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w(px(0.0))
        .items_center()
        .gap(px(8.0))
        .overflow_hidden()
        .child(
            components::title(theme::size::NODE_TITLE + bump, node.title.clone())
                .min_w(px(0.0))
                .truncate(),
        )
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                node.id.clone(),
            )
            .flex_none(),
        );
    if row.collapsed && row.hidden_descendants > 0 {
        title_block = title_block.child(style::mono_pill(
            format!("+{}", row.hidden_descendants),
            theme::MUTED,
            theme::RAISED,
            bump,
        ));
    }

    let mut card = div()
        .id(eid("t3-tree-row", &node.id))
        .flex()
        .flex_row()
        .flex_1()
        .min_w(px(0.0))
        .items_center()
        .gap(px(8.0))
        .my(px(3.0))
        .pr(px(8.0))
        .rounded(px(7.0))
        .overflow_hidden()
        .bg(if selected { theme::TINT } else { theme::PANEL })
        .border_1()
        .border_color(if selected {
            theme::PRIMARY
        } else {
            theme::CARD_EDGE
        })
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .when(dim, |card| card.opacity(DIMMED_OPACITY))
        .child(div().flex_none().self_stretch().w(px(3.0)).bg(accent))
        .child(chevron_button(ctx, row, cx))
        .child(style::status_icon(
            eid("t3-tree-status", &node.id),
            status,
            13.0,
        ))
        .child(style::kind_pill(kind, bump))
        .child(title_block);

    let (shown, folded) = also_chips(&row.also_deps);
    for dep in shown {
        card = card.child(also_chip(ctx, row, dep, cx));
    }
    if folded > 0 {
        card = card.child(style::mono_pill(
            format!("+{folded}"),
            theme::MUTED,
            theme::RAISED,
            bump,
        ));
    }
    if let Some((open, text, fill)) = finding_summary(ctx, &node.id) {
        card = card.child(style::pill(count_label(open, "finding"), text, fill, bump));
    }
    let decisions = pending_decisions(ctx, &node.id);
    if decisions > 0 {
        card = card.child(style::pill(
            count_label(decisions, "decision"),
            style::status_color(PlanNodeStatus::Blocked),
            theme::STATUS_WARN,
            bump,
        ));
    }
    if node.review_pending {
        card = card.child(style::review_pending_pill(bump));
    }
    if row.hidden_prereq_count > 0 {
        let filters_only_hide_done = ctx.ui.status_filter.is_none()
            && ctx.ui.kind_filter.is_none()
            && ctx.ui.search_query.trim().is_empty();
        let only_done = ctx.ui.hide_done && filters_only_hide_done;
        card = card.child(style::mono_pill(
            hidden_prereq_label(row.hidden_prereq_count, only_done),
            style::DONE_COLOR,
            style::DONE_FILL,
            bump,
        ));
    }
    card = card.child(style::status_pill(status, bump));
    if let Some(thread_id) = node.thread_id.as_deref() {
        card = card.child(open_thread_button(ctx, node, thread_id));
    }
    let card = card.on_click(on_slot::<ClickEvent>(cx, ctx.window_id, {
        let node_id = node.id.clone();
        move |slot| slot.select_node(Some(node_id.clone()))
    }));

    let mut line = div().flex().flex_row().flex_none().h(px(ROW_H)).w_full();
    for draw in guide_columns(row.depth, &row.guides) {
        line = line.child(guide_column(draw));
    }
    if row.depth > 0 {
        line = line.child(connector_column(row.is_last_sibling));
    }
    Some(line.child(card).into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_columns_use_only_the_trailing_ancestor_flags() {
        // Roots and first-level children have no ancestor guide columns.
        assert!(guide_columns(0, &[]).is_empty());
        assert!(guide_columns(1, &[]).is_empty());
        assert!(guide_columns(1, &[true]).is_empty());
        // Depth 3 owns two ancestor columns whichever way the graph layer counts the root level.
        assert_eq!(guide_columns(3, &[true, false, true]), vec![false, true]);
        assert_eq!(guide_columns(3, &[false, true]), vec![false, true]);
        // Never panics when fewer flags than columns are supplied.
        assert_eq!(guide_columns(5, &[true]), vec![true]);
    }

    #[test]
    fn also_chips_cap_inline_dependencies() {
        let deps: Vec<String> = (0..5).map(|i| format!("n{i}")).collect();
        let (shown, folded) = also_chips(&deps);
        assert_eq!(shown, &deps[..3]);
        assert_eq!(folded, 2);
        let (shown, folded) = also_chips(&deps[..2]);
        assert_eq!(shown.len(), 2);
        assert_eq!(folded, 0);
        assert_eq!(also_chips(&[]).1, 0);
    }

    #[test]
    fn labels_are_plural_aware_and_name_the_hidden_reason() {
        assert_eq!(count_label(1, "finding"), "1 finding");
        assert_eq!(count_label(2, "finding"), "2 findings");
        assert_eq!(hidden_prereq_label(3, true), "+3 done");
        assert_eq!(hidden_prereq_label(3, false), "+3 hidden");
    }
}
