//! The reasoning effort of the starting route, drawn only for models that publish efforts.

use gpui::{
    ClickEvent, Context, InteractiveElement, IntoElement, StatefulInteractiveElement, Styled,
};

use super::chip_button;
use crate::v1;
use crate::views::overlays::OverlayUiStore;
use akort_ui_kit::{components, theme};
use akort_ui_session::effort;
use akort_ui_session::session::DesktopSession;

pub(super) fn render_effort_chip(
    session: &DesktopSession,
    route: Option<&v1::RouteTarget>,
    selected: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<impl IntoElement + use<>> {
    let choices = effort::choices_for(&session.snapshot, route, selected);
    let chosen = effort::selected_choice(&choices, selected)?;
    let next = effort::next_choice(&choices, selected);
    let is_supported = chosen.is_supported;
    let label = format!("Effort: {}", chosen.label);
    let shown = label.clone();
    let session_id = cx.entity_id();
    let chip = chip_button("new-thread-effort-chip", "zap", label, bump)
        .debug_selector(move || format!("new-thread-effort:{shown}"))
        .tooltip(components::text_tooltip(if is_supported {
            "Click to change how hard the model thinks"
        } else {
            "This model does not support this effort. Click to choose another"
        }))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            let store = cx.default_global::<OverlayUiStore>();
            let st = &mut store.sessions.entry(session_id).or_default().new_thread;
            st.effort.clone_from(&next);
            st.error = None;
            cx.notify();
        }));
    Some(if is_supported {
        chip
    } else {
        chip.border_color(theme::DANGER.alpha(0.55))
    })
}
