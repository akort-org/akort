//! Where the pipelining notices and the node panel sit around the canvas and the list.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
};

use super::super::camera::plan_canvas_viewport;
use super::super::labels::plan_node_title_by_id;
use super::super::ui_state::plan_ui_state;
use super::super::{PLAN_FIT_BOTTOM, PLAN_FOOTER_H};
use super::drawer::render_drawer;
use super::{Load, node, state};
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::form::notice;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

const DRAWER_W: f32 = 320.0;
const INSET: f32 = 12.0;
const NOTICE_MAX_W: f32 = 520.0;
/// Below this width the panel goes under the plan instead of beside it.
const SIDE_MIN_W: f32 = 640.0;

struct Place {
    beside: bool,
    width: f32,
    max_height: f32,
}

fn place(layout: &LayoutRects) -> Place {
    let (vp_w, vp_h, _) = plan_canvas_viewport(layout);
    let beside = vp_w >= SIDE_MIN_W;
    let free = (vp_h - PLAN_FIT_BOTTOM - INSET * 2.0).max(0.0);
    Place {
        beside,
        width: if beside {
            DRAWER_W
        } else {
            (vp_w - INSET * 2.0).max(0.0)
        },
        max_height: if beside { free } else { free * 0.6 },
    }
}

/// The selected node, unless its panel was closed or it has no pipelining state.
fn open_node(mission_id: &str, cx: &mut Context<DesktopSession>) -> Option<String> {
    let selected = {
        let ui = plan_ui_state().lock();
        let id = ui.selected_lane_id.clone()?;
        (ui.closed_panel.as_deref() != Some(id.as_str())).then_some(id)?
    };
    node(mission_id, &selected, cx).map(|_| selected)
}

fn notices(
    session: &DesktopSession,
    mission_id: &str,
    open: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let Some(state) = state(mission_id, cx) else {
        return Vec::new();
    };
    let load = state.slot.load.clone();
    let has_rows = state.slot.rows.is_some();
    let unsupported = state.unsupported;
    let cut = state.slot.rows.as_ref().and_then(|rows| rows.cut);
    let refused = state
        .refused
        .clone()
        .filter(|(node_id, _)| open != Some(node_id.as_str()));
    let mut strips = Vec::new();
    match load {
        Load::Failed(_) if unsupported => {
            let text = "Pipelining state is unavailable: this host's daemon doesn't support it.";
            strips.push(notice(Tone::Info, text, bump).into_any_element());
        }
        Load::Failed(message) => {
            let text = if has_rows {
                format!(
                    "Couldn't refresh pipelining state: {message}. Showing the last loaded state."
                )
            } else {
                format!("Couldn't load pipelining state: {message}")
            };
            let retry_mission = mission_id.to_owned();
            let retry = components::secondary_button("plan-pipelining-retry", "Retry")
                .debug_selector(|| "plan-pipelining-retry".to_owned())
                .flex_none()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    if let Some(state) = self::state(&retry_mission, cx) {
                        state.slot.force();
                    }
                    cx.notify();
                }));
            strips.push(
                notice(Tone::Danger, text, bump)
                    .child(retry)
                    .into_any_element(),
            );
        }
        Load::NotLoaded | Load::Loading | Load::Loaded => {}
    }
    if let Some(read) = cut {
        let text =
            format!("Pipelining state is incomplete: only the first {read} nodes were read.");
        strips.push(notice(Tone::Warn, text, bump).into_any_element());
    }
    if let Some((node_id, message)) = refused {
        let title = plan_node_title_by_id(session, &node_id);
        let mission_id = mission_id.to_owned();
        let dismiss = components::ghost_button("plan-reconcile-dismiss", "Dismiss").on_click(
            cx.listener(move |_, _: &ClickEvent, _, cx| {
                if let Some(state) = self::state(&mission_id, cx) {
                    state.refused = None;
                }
                cx.notify();
            }),
        );
        strips.push(
            notice(Tone::Danger, format!("{title}: {message}"), bump)
                .child(dismiss)
                .into_any_element(),
        );
    }
    strips
}

/// Floats over the canvas, whose camera is computed for the whole body.
pub(in crate::plan) fn over_canvas(
    session: &DesktopSession,
    mission_id: &str,
    layout: &LayoutRects,
    canvas: AnyElement,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let at = place(layout);
    let open = open_node(mission_id, cx);
    let strips = notices(session, mission_id, open.as_deref(), bump, cx);
    let (vp_w, _, _) = plan_canvas_viewport(layout);
    let taken = if open.is_some() && at.beside {
        at.width + INSET
    } else {
        0.0
    };
    let strip_w = (vp_w - taken - INSET * 2.0).clamp(0.0, NOTICE_MAX_W);
    let drawer = open.and_then(|id| {
        render_drawer(
            session,
            mission_id,
            &id,
            (at.width, at.max_height),
            bump,
            cx,
        )
    });
    div()
        .relative()
        .size_full()
        .child(canvas)
        .when(!strips.is_empty(), |body| {
            let solid = strips.into_iter().map(|strip| {
                div()
                    .rounded(px(theme::radius::INPUT))
                    .bg(theme::PANEL)
                    .child(strip)
            });
            body.child(
                div()
                    .absolute()
                    .top(px(INSET))
                    .left(px(INSET))
                    .w(px(strip_w))
                    .occlude()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .children(solid),
            )
        })
        .children(drawer.map(|drawer| {
            let spot = div().absolute().right(px(INSET)).occlude();
            if at.beside {
                spot.top(px(INSET)).child(drawer)
            } else {
                spot.bottom(px(PLAN_FOOTER_H + PLAN_FIT_BOTTOM + INSET))
                    .child(drawer)
            }
        }))
        .into_any_element()
}

/// Shares the body with the list, so no row is covered.
pub(in crate::plan) fn beside_list(
    session: &DesktopSession,
    mission_id: &str,
    layout: &LayoutRects,
    list: AnyElement,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let at = place(layout);
    let open = open_node(mission_id, cx);
    let strips = notices(session, mission_id, open.as_deref(), bump, cx);
    let drawer = open.and_then(|id| {
        render_drawer(
            session,
            mission_id,
            &id,
            (at.width, at.max_height),
            bump,
            cx,
        )
    });
    let list = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .child(list);
    div()
        .flex()
        .flex_col()
        .size_full()
        .when(!strips.is_empty(), |body| {
            body.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap(px(8.0))
                    .p(px(INSET))
                    .children(strips),
            )
        })
        .child(
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .map(|row| {
                    if at.beside {
                        row.flex_row()
                    } else {
                        row.flex_col()
                    }
                })
                .child(list)
                .children(drawer.map(|drawer| div().flex_none().p(px(INSET)).child(drawer))),
        )
        .into_any_element()
}
