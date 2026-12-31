//! The reasoning effort of the selected route.

use akort_client::StoreSnapshot;
use gpui::{
    ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use super::view::{picker_state, segment_button};
use super::{EFFORT_H, RouteCandidate};
use crate::v1;
use akort_ui_kit::{components, theme};
use akort_ui_session::effort;
use akort_ui_session::session::DesktopSession;

/// Whether any route has efforts, so the row keeps its place while the selection moves.
pub(super) fn offers_effort(snapshot: &StoreSnapshot, routes: &[RouteCandidate]) -> bool {
    routes.iter().any(|route| {
        let route = route.to_route_target();
        !effort::choices_for(snapshot, Some(&route), None).is_empty()
    })
}

/// Empty for a model without published efforts, unless one was chosen before.
pub(super) fn render_effort_row(
    snapshot: &StoreSnapshot,
    route: Option<&v1::RouteTarget>,
    selected: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> impl IntoElement + use<> {
    let session_id = cx.entity_id();
    let choices = effort::choices_for(snapshot, route, selected);
    let row = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .h(px(EFFORT_H))
        .px(px(12.0))
        .border_t_1()
        .border_color(theme::HAIRLINE);
    if choices.is_empty() {
        return row;
    }
    let segments: Vec<_> = choices
        .into_iter()
        .map(|choice| {
            let is_active = choice.key.as_deref() == selected;
            let name = choice.key.as_deref().unwrap_or("default");
            let id = SharedString::from(format!("route-effort-{name}"));
            let selector = id.clone();
            let segment = segment_button(id, choice.label, is_active, bump)
                .debug_selector(move || selector.to_string())
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    picker_state(session_id, cx).effort.clone_from(&choice.key);
                    cx.notify();
                }));
            if choice.is_supported {
                segment
            } else {
                segment.text_color(theme::DANGER)
            }
        })
        .collect();
    row.child(components::text(
        theme::size::TRAY_LABEL + bump,
        theme::MUTED,
        "Effort",
    ))
    .child(components::segmented(segments))
}
