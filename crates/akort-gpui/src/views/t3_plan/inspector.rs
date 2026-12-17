//! Plan header (toolbar + fronts/kind filters), Node Inspector, Findings & Decisions sub-view and
//! the shared empty state.
//!
//! [`compose_plan_panel`] wraps whichever body (`dag` or `tree`) `mod.rs` rendered with the
//! two-row header and, when a node is selected, the docked inspector. All interaction goes through
//! [`on_slot`], so every clickable stops propagation and re-renders.

use gpui::{
    AnyElement, ClickEvent, Context, Div, ElementId, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder as _, px,
};

use super::graph::{PlanNodeKind, PlanNodeStatus};
use super::state::{PlanViewCtx, T3PlanSubView, on_open_thread, on_slot};
use super::style::{self, icons};
use super::tree::expandable_node_ids;
use crate::components;
use crate::local_history::{HistoryPlanDecision, HistoryPlanFinding};
use crate::session::DesktopSession;
use crate::theme;

/// Width of the right-docked inspector.
pub const INSPECTOR_RIGHT_W: f32 = 300.0;
/// Height of the bottom-docked inspector.
pub const INSPECTOR_BOTTOM_H: f32 = 220.0;
/// The panel body must be at least this wide to dock the inspector on the right.
pub const INSPECTOR_RIGHT_MIN_PANEL_W: f32 = 820.0;

/// Left-to-right order of the status counters.
const FRONT_ORDER: [PlanNodeStatus; 6] = [
    PlanNodeStatus::Running,
    PlanNodeStatus::Ready,
    PlanNodeStatus::Blocked,
    PlanNodeStatus::Pending,
    PlanNodeStatus::Failed,
    PlanNodeStatus::Done,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorDock {
    Right,
    Bottom,
}

/// Right dock when the panel body is wide enough, bottom dock otherwise.
pub fn dock_for_width(panel_body_w: f32) -> InspectorDock {
    if panel_body_w >= INSPECTOR_RIGHT_MIN_PANEL_W {
        InspectorDock::Right
    } else {
        InspectorDock::Bottom
    }
}

/// Truncates to `max` characters with a trailing ellipsis (character-safe).
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// At most 12 characters of a commit SHA.
pub fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

/// Human label for a review state; `None` hides the badge for empty/none states.
pub fn review_state_label(state: &str) -> Option<String> {
    let trimmed = state.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(trimmed.replace('_', " "))
    }
}

/// Label of a sub-view tab; Findings carries the number of items that need attention.
pub fn sub_view_label(view: T3PlanSubView, attention: usize) -> String {
    match view {
        T3PlanSubView::Findings if attention > 0 => format!("Findings {attention}"),
        other => other.label().to_owned(),
    }
}

fn eid(prefix: &str, key: &str) -> ElementId {
    SharedString::from(format!("{prefix}-{key}")).into()
}

fn chip_size(bump: f32) -> gpui::Pixels {
    px(theme::size::CHROME_SMALL + bump)
}

/// A pill-shaped toggle button; `active` tints it like the rest of Akort's chips.
fn toggle_chip(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    bump: f32,
) -> Stateful<Div> {
    components::pill_chip(label, active)
        .id(id)
        .h(px(24.0))
        .text_size(chip_size(bump))
        .cursor_pointer()
}

/// Stacks a caption over a body.
fn section(caption: &str, bump: f32, body: impl gpui::IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(style::caption(caption.to_owned(), bump))
        .child(body)
}

/// Wraps `body` with the header and, when a node is selected, the docked Node Inspector.
pub fn compose_plan_panel(
    ctx: &PlanViewCtx<'_>,
    cx: &mut Context<DesktopSession>,
    body: AnyElement,
) -> AnyElement {
    let header = render_plan_header(ctx, cx);
    let inspector = if ctx.ui.sub_view == T3PlanSubView::Findings {
        None
    } else {
        render_node_inspector(ctx, cx)
    };
    let dock = dock_for_width(ctx.layout.panel_body.w);
    let main = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .overflow_hidden()
        .child(body);
    let content = div()
        .flex()
        .flex_1()
        .min_h(px(0.0))
        .map(|content| match dock {
            InspectorDock::Right => content.flex_row(),
            InspectorDock::Bottom => content.flex_col(),
        })
        .child(main)
        .children(inspector);
    div()
        .flex()
        .flex_col()
        .size_full()
        .min_h(px(0.0))
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header)
        .child(content)
        .into_any_element()
}

// --- header -----------------------------------------------------------------------------------

/// Two-row header: toolbar (title, picker, sub-views, Hide done, tree actions, Reset) and the
/// fronts / kind filter strip.
pub fn render_plan_header(ctx: &PlanViewCtx<'_>, cx: &mut Context<DesktopSession>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(toolbar_row(ctx, cx))
        .child(fronts_row(ctx, cx))
        .into_any_element()
}

fn toolbar_row(ctx: &PlanViewCtx<'_>, cx: &mut Context<DesktopSession>) -> AnyElement {
    let bump = ctx.bump;
    let win = ctx.window_id;
    let plan = ctx.plan;
    let counts = &ctx.filtered.counts;

    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(10.0))
        .gap_y(px(6.0))
        .px(px(12.0))
        .py(px(7.0))
        .child(
            components::heading(theme::size::HEADING + bump - 1.0, plan.title.clone())
                .max_w(px(320.0))
                .truncate(),
        )
        .child(style::mono_pill(
            format!("rev {}", plan.revision),
            theme::BODY,
            theme::RAISED,
            bump,
        ));
    if let Some(label) = review_state_label(&plan.review_state) {
        let (text, fill) = style::workflow_status_style(&plan.review_state);
        row = row.child(style::pill(label, text, fill, bump));
    }
    if plan.truncated_nodes {
        row = row.child(style::pill(
            format!("first {} nodes", plan.nodes.len()),
            style::status_color(PlanNodeStatus::Blocked),
            theme::STATUS_WARN,
            bump,
        ));
    }
    if plan.compacted_count > 0 {
        row = row.child(style::mono_pill(
            format!("{} compacted", plan.compacted_count),
            theme::MUTED,
            theme::RAISED,
            bump,
        ));
    }
    if ctx.workspace.plans.len() > 1 {
        let mut picker = div().flex().flex_row().items_center().gap(px(4.0));
        for (index, other) in ctx.workspace.plans.iter().enumerate() {
            let plan_id = other.id.clone();
            picker = picker.child(
                toggle_chip(
                    ("t3-plan-picker", index),
                    clip(&other.title, 28),
                    other.id == plan.id,
                    bump,
                )
                .on_click(on_slot::<ClickEvent>(cx, win, move |slot| {
                    slot.select_plan(&plan_id);
                })),
            );
        }
        row = row.child(picker);
    }

    let attention = counts.open_findings + counts.pending_decisions;
    let mut switcher = div().flex().flex_row().items_center().gap(px(4.0));
    for (index, view) in T3PlanSubView::ALL.into_iter().enumerate() {
        switcher = switcher.child(
            toggle_chip(
                ("t3-plan-subview", index),
                sub_view_label(view, attention),
                ctx.ui.sub_view == view,
                bump,
            )
            .on_click(on_slot::<ClickEvent>(cx, win, move |slot| {
                slot.set_sub_view(view);
            })),
        );
    }
    row = row.child(switcher);

    let hide_done = ctx.ui.hide_done;
    row = row.child(
        toggle_chip(
            "t3-plan-hide-done",
            format!("Hide done ({})", counts.done),
            hide_done,
            bump,
        )
        .tooltip(components::text_tooltip(if hide_done {
            "Done nodes are hidden. Click to show them."
        } else {
            "Click to hide done nodes."
        }))
        .on_click(on_slot::<ClickEvent>(cx, win, move |slot| {
            slot.set_hide_done(!hide_done);
        })),
    );

    if ctx.ui.sub_view == T3PlanSubView::Tree {
        let parents = expandable_node_ids(ctx);
        row = row
            .child(
                toggle_chip("t3-plan-expand-all", "Expand all", false, bump).on_click(on_slot::<
                    ClickEvent,
                >(
                    cx,
                    win,
                    |slot| slot.expand_all(),
                )),
            )
            .child(
                toggle_chip("t3-plan-collapse-all", "Collapse all", false, bump).on_click(
                    on_slot::<ClickEvent>(cx, win, move |slot| {
                        slot.collapse_all(parents.iter().cloned());
                    }),
                ),
            );
    }
    if ctx.ui.filter().is_non_default() {
        row = row.child(
            toggle_chip("t3-plan-reset", "Reset", false, bump)
                .tooltip(components::text_tooltip("Reset Hide done and all filters"))
                .on_click(on_slot::<ClickEvent>(cx, win, |slot| slot.reset_filters())),
        );
    }
    row = row
        .child(div().flex_1().min_w(px(0.0)))
        .child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            format!(
                "{} of {} nodes",
                ctx.filtered.visible_nodes.len(),
                counts.total
            ),
        ));
    row.into_any_element()
}

fn fronts_row(ctx: &PlanViewCtx<'_>, cx: &mut Context<DesktopSession>) -> AnyElement {
    let counts = &ctx.filtered.counts;
    let bump = ctx.bump;
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(6.0))
        .gap_y(px(4.0))
        .px(px(12.0))
        .pb(px(8.0));
    for status in FRONT_ORDER {
        row = row.child(front_pill(ctx, status, cx));
    }
    if !ctx.filtered.present_kinds.is_empty() {
        row = row.child(
            div()
                .flex_none()
                .w(px(1.0))
                .h(px(16.0))
                .mx(px(4.0))
                .bg(theme::LINE),
        );
        for kind in ctx.filtered.present_kinds.iter().copied() {
            row = row.child(kind_filter_chip(ctx, kind, cx));
        }
    }
    if counts.p0_findings > 0 {
        row = row.child(style::pill(
            format!("P0 {}", counts.p0_findings),
            style::status_color(PlanNodeStatus::Failed),
            theme::STATUS_RED,
            bump,
        ));
    }
    if counts.review_pending > 0 {
        row = row.child(style::pill(
            format!("Review {}", counts.review_pending),
            style::status_color(PlanNodeStatus::Blocked),
            theme::STATUS_WARN,
            bump,
        ));
    }
    row.into_any_element()
}

fn front_pill(
    ctx: &PlanViewCtx<'_>,
    status: PlanNodeStatus,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let count = ctx.filtered.counts.count_for(status);
    let active = ctx.ui.status_filter == Some(status);
    let color = style::status_color(status);
    let size = theme::size::CHROME_SMALL + ctx.bump;
    let tooltip = if status == PlanNodeStatus::Done {
        "Show only done nodes (reveals hidden done nodes)".to_owned()
    } else {
        format!("Show only {} nodes", status.label().to_lowercase())
    };
    div()
        .id(("t3-plan-front", status as usize))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(6.0))
        .h(px(24.0))
        .px(px(9.0))
        .rounded_full()
        .border_1()
        .border_color(if active { color } else { theme::CARD_EDGE })
        .bg(if active {
            style::status_fill(status)
        } else {
            theme::PANEL
        })
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .when(count == 0 && !active, |pill| pill.opacity(0.55))
        .tooltip(components::text_tooltip(tooltip))
        .child(style::dot(color))
        .child(components::text(
            size,
            if active { theme::INK } else { theme::BODY },
            status.label(),
        ))
        .child(components::mono(size - 1.0, color, count.to_string()))
        .on_click(on_slot::<ClickEvent>(cx, ctx.window_id, move |slot| {
            slot.toggle_status_filter(status);
        }))
        .into_any_element()
}

fn kind_filter_chip(
    ctx: &PlanViewCtx<'_>,
    kind: PlanNodeKind,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let active = ctx.ui.kind_filter == Some(kind);
    let color = style::kind_color(kind);
    div()
        .id(("t3-plan-kind", kind as usize))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(9.0))
        .rounded_full()
        .border_1()
        .border_color(if active { color } else { theme::CARD_EDGE })
        .bg(if active {
            style::kind_fill(kind)
        } else {
            theme::PANEL
        })
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .tooltip(components::text_tooltip(format!(
            "Show only {} nodes",
            kind.label().to_lowercase()
        )))
        .child(components::icon(style::kind_icon_name(kind), 12.0, color))
        .child(components::text(
            theme::size::CHROME_SMALL + ctx.bump,
            if active { theme::INK } else { theme::BODY },
            kind.label(),
        ))
        .on_click(on_slot::<ClickEvent>(cx, ctx.window_id, move |slot| {
            slot.toggle_kind_filter(kind);
        }))
        .into_any_element()
}

// --- shared empty state -----------------------------------------------------------------------

/// Friendly empty state for the DAG and Tree when Hide done or a filter hides every node.
pub fn render_filtered_empty_state(
    ctx: &PlanViewCtx<'_>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let counts = &ctx.filtered.counts;
    let bump = ctx.bump;
    let win = ctx.window_id;
    let filters_active = ctx.ui.status_filter.is_some()
        || ctx.ui.kind_filter.is_some()
        || !ctx.ui.search_query.trim().is_empty();
    let (headline, detail) = if counts.total == 0 {
        (
            "This plan has no nodes".to_owned(),
            "Nodes appear here once the plan has been populated.".to_owned(),
        )
    } else if filters_active {
        (
            "No nodes match the current filters".to_owned(),
            "Clear the status, kind or search filter to see more of the plan.".to_owned(),
        )
    } else if counts.done == counts.total {
        (
            format!("All {} nodes are done", counts.total),
            "Done nodes are hidden while Hide done is on.".to_owned(),
        )
    } else {
        (
            "Nothing to show".to_owned(),
            "Every visible node is hidden by the current filters.".to_owned(),
        )
    };
    let mut actions = div().flex().flex_row().items_center().gap(px(8.0));
    if filters_active {
        actions = actions.child(
            components::secondary_button("t3-plan-empty-reset", "Reset filters")
                .on_click(on_slot::<ClickEvent>(cx, win, |slot| slot.reset_filters())),
        );
    } else if ctx.ui.hide_done && counts.done > 0 {
        actions = actions.child(
            components::primary_button(
                "t3-plan-empty-show-done",
                format!("Show {} done nodes", counts.done),
            )
            .on_click(on_slot::<ClickEvent>(cx, win, |slot| {
                slot.set_hide_done(false);
            })),
        );
    }
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(10.0))
        .p(px(24.0))
        .child(components::icon(icons::LAYERS, 28.0, theme::DISABLED))
        .child(components::heading(theme::size::HEADING + bump, headline))
        .child(components::metadata(theme::size::CHROME + bump, detail))
        .child(actions)
        .into_any_element()
}

// --- node inspector ---------------------------------------------------------------------------

fn node_chip(
    ctx: &PlanViewCtx<'_>,
    node_id: &str,
    tag: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = ctx.bump;
    let status = ctx.filtered.effective_statuses.get(node_id).copied();
    let title = ctx
        .filtered
        .node_by_id(node_id)
        .map_or_else(String::new, |node| node.title.clone());
    let color = status.map_or(theme::MUTED, style::status_color);
    let target = node_id.to_owned();
    div()
        .id(eid(&format!("t3-plan-chip-{tag}"), node_id))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(22.0))
        .max_w(px(260.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE).bg(theme::SURFACE_ACTIVE))
        .tooltip(components::text_tooltip(if title.is_empty() {
            node_id.to_owned()
        } else {
            title.clone()
        }))
        .child(style::dot(color))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            node_id.to_owned(),
        ))
        .when(!title.is_empty(), |chip| {
            chip.child(
                components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::MUTED,
                    clip(&title, 24),
                )
                .truncate(),
            )
        })
        .on_click(on_slot::<ClickEvent>(cx, ctx.window_id, move |slot| {
            slot.select_node(Some(target.clone()));
        }))
        .into_any_element()
}

fn node_chip_list(
    ctx: &PlanViewCtx<'_>,
    ids: &[String],
    tag: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if ids.is_empty() {
        return components::metadata(theme::size::TRAY_LABEL + ctx.bump, "None").into_any_element();
    }
    let chips: Vec<AnyElement> = ids.iter().map(|id| node_chip(ctx, id, tag, cx)).collect();
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(5.0))
        .children(chips)
        .into_any_element()
}

fn text_pills(values: &[String], bump: f32) -> AnyElement {
    if values.is_empty() {
        return components::metadata(theme::size::TRAY_LABEL + bump, "None").into_any_element();
    }
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(5.0))
        .children(values.iter().map(|value| {
            style::mono_pill(value.clone(), theme::BODY, theme::RAISED, bump)
                .max_w(px(270.0))
                .truncate()
        }))
        .into_any_element()
}

fn body_text(text: &str, bump: f32) -> Div {
    components::text(theme::size::CHROME + bump, theme::BODY, text.to_owned())
}

/// The Node Inspector for the selected node, or `None` when nothing is selected.
pub fn render_node_inspector(
    ctx: &PlanViewCtx<'_>,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let node_id = ctx.ui.selected_node_id.as_deref()?;
    let node = ctx.filtered.node_by_id(node_id)?;
    let bump = ctx.bump;
    let win = ctx.window_id;
    let status = ctx
        .filtered
        .effective_statuses
        .get(&node.id)
        .copied()
        .unwrap_or_else(|| PlanNodeStatus::parse_raw(&node.status));
    let kind = PlanNodeKind::parse(&node.kind);
    let none: Vec<String> = Vec::new();
    let prereqs = ctx.filtered.prereqs_by_node.get(&node.id).unwrap_or(&none);
    let dependents = ctx.filtered.deps_by_node.get(&node.id).unwrap_or(&none);

    let header = div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(3.0))
                .child(components::heading(
                    theme::size::HEADING + bump - 1.0,
                    node.title.clone(),
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    node.id.clone(),
                )),
        )
        .child(
            div()
                .id("t3-plan-inspector-close")
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(24.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme::SURFACE_ACTIVE))
                .tooltip(components::text_tooltip("Close inspector (Esc)"))
                .child(components::icon(icons::X, 14.0, theme::MUTED))
                .on_click(on_slot::<ClickEvent>(cx, win, |slot| {
                    slot.select_node(None)
                })),
        );

    let mut pills = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.0))
        .child(style::kind_pill(kind, bump))
        .child(style::status_pill(status, bump));
    if node.review_pending {
        pills = pills.child(style::review_pending_pill(bump));
    }

    let mut meta = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.0))
        .child(style::mono_pill(
            format!("rev {}", node.revision),
            theme::BODY,
            theme::RAISED,
            bump,
        ));
    if let Some(via) = node.done_via.as_deref().filter(|via| !via.is_empty()) {
        meta = meta.child(style::mono_pill(
            format!("via {via}"),
            theme::BODY,
            theme::RAISED,
            bump,
        ));
    }
    if let Some(sha) = node.head_sha.as_deref().filter(|sha| !sha.is_empty()) {
        meta = meta.child(style::mono_pill(
            short_sha(sha),
            theme::MUTED,
            theme::RAISED,
            bump,
        ));
    }

    let mut actions = div().flex().flex_row().flex_wrap().gap(px(6.0));
    if let Some(thread_id) = node.thread_id.as_deref().filter(|id| !id.is_empty()) {
        actions = actions.child(
            components::primary_button("t3-plan-inspector-open", "Open thread")
                .on_click(on_open_thread(ctx.on_navigate, thread_id.to_owned())),
        );
    }
    let visible = ctx.is_visible(&node.id);
    let focus_id = node.id.clone();
    actions = actions.child(
        components::secondary_button("t3-plan-inspector-focus", "Focus in DAG").on_click(
            on_slot::<ClickEvent>(cx, win, move |slot| {
                slot.jump_to_node(&focus_id, visible);
            }),
        ),
    );

    let mut content = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(12.0))
        .child(header)
        .child(pills)
        .child(meta)
        .child(actions)
        .child(section(
            "PREREQUISITES",
            bump,
            node_chip_list(ctx, prereqs, "prereq", cx),
        ))
        .child(section(
            "DEPENDENTS",
            bump,
            node_chip_list(ctx, dependents, "dependent", cx),
        ));
    if let Some(spec) = node.spec.as_deref().filter(|spec| !spec.trim().is_empty()) {
        content = content.child(section("SPEC", bump, body_text(spec, bump)));
    }
    if let Some(notes) = node
        .notes
        .as_deref()
        .filter(|notes| !notes.trim().is_empty())
    {
        content = content.child(section("NOTES", bump, body_text(notes, bump)));
    }
    content = content
        .child(section(
            "OWNED FILES",
            bump,
            text_pills(&node.owned_files, bump),
        ))
        .child(section("PRODUCES", bump, text_pills(&node.produces, bump)))
        .child(section("CONSUMES", bump, text_pills(&node.consumes, bump)));

    let findings = ctx
        .filtered
        .findings_by_node
        .get(&node.id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !findings.is_empty() {
        let cards: Vec<AnyElement> = findings
            .iter()
            .map(|finding| finding_card(ctx, finding, false, cx))
            .collect();
        content = content.child(section(
            "FINDINGS",
            bump,
            div().flex().flex_col().gap(px(6.0)).children(cards),
        ));
    }
    let decisions = ctx
        .filtered
        .decisions_by_node
        .get(&node.id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !decisions.is_empty() {
        let cards: Vec<AnyElement> = decisions
            .iter()
            .map(|decision| {
                let number = ctx
                    .plan
                    .decisions
                    .iter()
                    .position(|candidate| candidate.id == decision.id)
                    .map_or(0, |index| index + 1);
                decision_card(ctx, decision, number, false, cx)
            })
            .collect();
        content = content.child(section(
            "DECISIONS",
            bump,
            div().flex().flex_col().gap(px(6.0)).children(cards),
        ));
    }

    let scroll = div()
        .id("t3-plan-inspector-scroll")
        .size_full()
        .overflow_y_scroll()
        .child(content);
    let panel = div()
        .flex_none()
        .bg(theme::PANEL)
        .border_color(theme::HAIRLINE)
        .overflow_hidden();
    Some(match dock_for_width(ctx.layout.panel_body.w) {
        InspectorDock::Right => panel
            .w(px(INSPECTOR_RIGHT_W))
            .h_full()
            .border_l_1()
            .child(scroll)
            .into_any_element(),
        InspectorDock::Bottom => panel
            .w_full()
            .h(px(INSPECTOR_BOTTOM_H))
            .border_t_1()
            .child(scroll)
            .into_any_element(),
    })
}

// --- findings & decisions ---------------------------------------------------------------------

/// A clickable chip that jumps to a node in the DAG, or plain text when the node is unknown.
fn node_jump_chip(
    ctx: &PlanViewCtx<'_>,
    node_id: &str,
    tag: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = ctx.bump;
    if ctx.filtered.node_by_id(node_id).is_none() {
        return style::mono_pill(node_id.to_owned(), theme::MUTED, theme::RAISED, bump)
            .into_any_element();
    }
    let visible = ctx.is_visible(node_id);
    let target = node_id.to_owned();
    div()
        .id(eid(&format!("t3-plan-jump-{tag}"), node_id))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(4.0))
        .h(px(20.0))
        .px(px(6.0))
        .rounded(px(5.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE).bg(theme::SURFACE_ACTIVE))
        .tooltip(components::text_tooltip("Show this node in the DAG"))
        .child(components::icon(icons::NETWORK, 11.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            node_id.to_owned(),
        ))
        .on_click(on_slot::<ClickEvent>(cx, ctx.window_id, move |slot| {
            slot.jump_to_node(&target, visible);
        }))
        .into_any_element()
}

fn card_shell() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(px(10.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
}

fn finding_card(
    ctx: &PlanViewCtx<'_>,
    finding: &HistoryPlanFinding,
    show_node: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = ctx.bump;
    let mut head = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.0))
        .child(style::severity_pill(&finding.severity, bump))
        .child(style::workflow_pill(&finding.status, bump))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            finding.id.clone(),
        ));
    if show_node && let Some(node_id) = finding.node_id.as_deref() {
        head = head
            .child(div().flex_1().min_w(px(0.0)))
            .child(node_jump_chip(
                ctx,
                node_id,
                &format!("f-{}", finding.id),
                cx,
            ));
    }
    let mut card = card_shell().child(head).child(components::text(
        theme::size::CHROME + bump,
        theme::INK,
        finding.summary.clone(),
    ));
    if !finding.source.trim().is_empty() {
        card = card.child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            format!("Source: {}", finding.source),
        ));
    }
    if let Some(note) = finding
        .note
        .as_deref()
        .filter(|note| !note.trim().is_empty())
    {
        card = card.child(body_text(note, bump));
    }
    card.into_any_element()
}

fn decision_card(
    ctx: &PlanViewCtx<'_>,
    decision: &HistoryPlanDecision,
    number: usize,
    show_node: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = ctx.bump;
    let mut head = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.0))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::ACCENT,
            format!("D{number}"),
        ))
        .child(style::workflow_pill(&decision.status, bump));
    if show_node {
        head = head
            .child(div().flex_1().min_w(px(0.0)))
            .child(node_jump_chip(
                ctx,
                &decision.node_id,
                &format!("d-{}", decision.id),
                cx,
            ));
    }
    let mut card = card_shell().child(head).child(components::text(
        theme::size::CHROME + bump,
        theme::INK,
        decision.question.clone(),
    ));
    card = match decision
        .answer
        .as_deref()
        .filter(|answer| !answer.trim().is_empty())
    {
        Some(answer) => card.child(section("ANSWER", bump, body_text(answer, bump))),
        None => card.child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            "Awaiting an answer",
        )),
    };
    card.into_any_element()
}

/// The Findings & Decisions sub-view: structured cards for both lists.
pub fn render_findings_view(ctx: &PlanViewCtx<'_>, cx: &mut Context<DesktopSession>) -> AnyElement {
    let bump = ctx.bump;
    let plan = ctx.plan;
    if plan.findings.is_empty() && plan.decisions.is_empty() {
        return div()
            .flex()
            .flex_1()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(components::metadata(
                theme::size::CHROME + bump,
                "No findings or decisions recorded for this plan.",
            ))
            .into_any_element();
    }
    let mut content = div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .p(px(12.0))
        .pb(px(24.0));
    if !plan.findings.is_empty() {
        let cards: Vec<AnyElement> = plan
            .findings
            .iter()
            .map(|finding| finding_card(ctx, finding, true, cx))
            .collect();
        content = content.child(section(
            &format!("FINDINGS · {}", plan.findings.len()),
            bump,
            div().flex().flex_col().gap(px(8.0)).children(cards),
        ));
    }
    if !plan.decisions.is_empty() {
        let cards: Vec<AnyElement> = plan
            .decisions
            .iter()
            .enumerate()
            .map(|(index, decision)| decision_card(ctx, decision, index + 1, true, cx))
            .collect();
        content = content.child(section(
            &format!("DECISIONS · {}", plan.decisions.len()),
            bump,
            div().flex().flex_col().gap(px(8.0)).children(cards),
        ));
    }
    div()
        .id("t3-plan-findings-scroll")
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .child(content)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_docks_right_only_on_wide_panels() {
        assert_eq!(dock_for_width(819.9), InspectorDock::Bottom);
        assert_eq!(dock_for_width(820.0), InspectorDock::Right);
        assert_eq!(dock_for_width(1600.0), InspectorDock::Right);
        assert_eq!(dock_for_width(0.0), InspectorDock::Bottom);
    }

    #[test]
    fn clip_is_character_safe() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("abcdefghij", 5), "abcd…");
        assert_eq!(clip("ééééééé", 4), "ééé…");
        assert_eq!(clip("", 3), "");
    }

    #[test]
    fn short_sha_keeps_at_most_twelve_characters() {
        assert_eq!(short_sha("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_sha("abc"), "abc");
    }

    #[test]
    fn review_state_badge_hides_empty_states() {
        assert_eq!(review_state_label(""), None);
        assert_eq!(review_state_label(" none "), None);
        assert_eq!(
            review_state_label("changes_requested").as_deref(),
            Some("changes requested")
        );
    }

    #[test]
    fn findings_tab_carries_the_attention_count() {
        assert_eq!(sub_view_label(T3PlanSubView::Dag, 9), "DAG");
        assert_eq!(sub_view_label(T3PlanSubView::Tree, 9), "Tree");
        assert_eq!(sub_view_label(T3PlanSubView::Findings, 0), "Findings");
        assert_eq!(sub_view_label(T3PlanSubView::Findings, 14), "Findings 14");
    }

    #[test]
    fn front_order_covers_every_status_exactly_once() {
        let mut seen = std::collections::HashSet::new();
        for status in FRONT_ORDER {
            assert!(seen.insert(status));
        }
        for status in &PlanNodeStatus::ALL {
            assert!(seen.contains(status), "{status:?} has no front pill");
        }
    }
}
