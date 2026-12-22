//! Pipelining badges and the Reconcile button on cards and list rows.

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div,
    px,
};

use super::super::badges::{PlanBadgeKind, PlanNodeBadge};
use super::super::ui_state::plan_ui_state;
use super::{NodeState, node, reconcile};
use crate::components::Tone;
use crate::perf::Lod;
use crate::session::DesktopSession;
use crate::{components, theme, v1};

const BUTTON_H: f32 = 20.0;
const BADGE_H: f32 = 18.0;

/// The badges of one node; the last one matters most.
fn badges(row: &v1::NodePipelining, reconciling: bool) -> Vec<PlanNodeBadge> {
    let badge = |kind, label: &str, tone: Tone| PlanNodeBadge {
        kind,
        label: label.to_owned(),
        bg: tone.fill(),
        fg: tone.fg(),
    };
    let code_ready = row
        .code_ready
        .then(|| badge(PlanBadgeKind::CodeReady, "Code ready", Tone::Info));
    let lineage = match row.state() {
        _ if reconciling => Some(badge(
            PlanBadgeKind::Reconciling,
            "Reconciling…",
            Tone::Info,
        )),
        v1::ReconcileStateKind::NeedsReconcile => Some(badge(
            PlanBadgeKind::NeedsReconcile,
            "Needs reconcile",
            Tone::Warn,
        )),
        v1::ReconcileStateKind::Reconciled => {
            Some(badge(PlanBadgeKind::Rebased, "Rebased", Tone::Positive))
        }
        v1::ReconcileStateKind::Clean
        | v1::ReconcileStateKind::None
        | v1::ReconcileStateKind::Unspecified => None,
    };
    code_ready.into_iter().chain(lineage).collect()
}

pub(super) fn pill(badge: &PlanNodeBadge, bump: f32) -> Div {
    components::state_pill(badge.label.clone(), badge.fg, badge.bg)
        .h(px(BADGE_H))
        .whitespace_nowrap()
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
}

/// Makes `look` open the node's panel without the click reaching the card or the canvas.
fn opener(
    node_id: &str,
    all: &[PlanNodeBadge],
    look: Div,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let id = format!("plan-pipelining-{node_id}");
    let labels: Vec<&str> = all.iter().map(|badge| badge.label.as_str()).collect();
    let tip = format!("{}. Click for details.", labels.join(" · "));
    let node_id = node_id.to_owned();
    look.id(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .cursor_pointer()
        .tooltip(components::text_tooltip(tip))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()),
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            plan_ui_state().lock().select_node(&node_id);
            cx.notify();
        }))
}

#[derive(Default)]
pub(in crate::views::plan) struct CardMarks {
    pub(in crate::views::plan) badge: Option<AnyElement>,
    pub(in crate::views::plan) reconcile: Option<AnyElement>,
}

/// What a card adds for its node; nothing without pipelining state. Small cards get a dot, not a label.
pub(in crate::views::plan) fn card_marks(
    mission_id: &str,
    node_id: &str,
    lod: Lod,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> CardMarks {
    let Some(state) = node(mission_id, node_id, cx) else {
        return CardMarks::default();
    };
    let all = badges(&state.row, state.reconciling);
    let badge = all.last().map(|badge| {
        let look = match lod {
            Lod::Full => pill(badge, bump),
            Lod::Compact | Lod::Micro => div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(14.0))
                .child(div().size(px(8.0)).rounded(px(2.0)).bg(badge.fg)),
        };
        opener(node_id, &all, look, cx).into_any_element()
    });
    let reconcile = (lod != Lod::Micro)
        .then(|| reconcile_button("plan-reconcile", mission_id, node_id, &state, bump, cx))
        .flatten()
        .map(|button| {
            button
                .h(px(BUTTON_H))
                .px(px(8.0))
                .flex_none()
                .whitespace_nowrap()
                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                .into_any_element()
        });
    CardMarks { badge, reconcile }
}

pub(in crate::views::plan) fn list_badges(
    mission_id: &str,
    node_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let state = node(mission_id, node_id, cx)?;
    let all = badges(&state.row, state.reconciling);
    if all.is_empty() {
        return None;
    }
    let look = div()
        .flex()
        .flex_row()
        .flex_none()
        .gap(px(6.0))
        .children(all.iter().map(|badge| pill(badge, bump)));
    Some(opener(node_id, &all, look, cx).into_any_element())
}

/// The button of a node that needs a reconcile, disabled while one is sent or runs.
pub(super) fn reconcile_button(
    prefix: &str,
    mission_id: &str,
    node_id: &str,
    state: &NodeState,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Stateful<Div>> {
    if !state.needs_reconcile() {
        return None;
    }
    let id = format!("{prefix}-{node_id}");
    let element_id = SharedString::from(id.clone());
    let button = if state.reconciling {
        components::disabled_cta(
            element_id,
            "Reconciling…",
            "The host is reconciling this node",
        )
    } else {
        let mission_id = mission_id.to_owned();
        let node_id = node_id.to_owned();
        components::secondary_button(element_id, "Reconcile")
            .border_color(theme::BORDER_AMBER)
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                reconcile(session, &mission_id, &node_id, cx);
            }))
    };
    Some(
        button
            .debug_selector(move || id)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _: &MouseDownEvent, _, cx| cx.stop_propagation()),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badges_follow_the_state_and_a_run_hides_it() {
        let labels = |code_ready, state: v1::ReconcileStateKind, reconciling| {
            let row = v1::NodePipelining {
                code_ready,
                state: Some(state as i32),
                ..Default::default()
            };
            let all = badges(&row, reconciling);
            all.into_iter().map(|b| b.label).collect::<Vec<_>>()
        };
        use v1::ReconcileStateKind as Kind;
        assert!(labels(false, Kind::None, false).is_empty());
        assert!(labels(false, Kind::Clean, false).is_empty());
        assert_eq!(labels(true, Kind::None, false), ["Code ready"]);
        assert_eq!(labels(false, Kind::Reconciled, false), ["Rebased"]);
        assert_eq!(
            labels(true, Kind::NeedsReconcile, false),
            ["Code ready", "Needs reconcile"]
        );
        assert_eq!(labels(false, Kind::NeedsReconcile, true), ["Reconciling…"]);
    }
}
