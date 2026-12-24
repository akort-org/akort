//! What the inspector offers while the host has not answered: a retry of the same request.

use super::*;
use akort_ui_session::composer::delivery::RETRY_HINT;
use akort_ui_session::session::Retry;

/// Takes the place of the button that sent the request; it can never send a second one.
pub(super) fn retry_button(
    id: &'static str,
    retry: Retry,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    components::primary_button(id, "Retry")
        .tooltip(components::text_tooltip(RETRY_HINT))
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            if retry.send() {
                session.push_info_toast("Trying the same request again…", None, cx);
            } else {
                session.push_error_toast(
                    "This request cannot be followed any more",
                    Some("Restart Akort to check whether it arrived".into()),
                    cx,
                );
            }
        }))
}
