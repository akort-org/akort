//! Notices when no window shows the inspector any more, however it was closed.

use gpui::{App, Global, IntoElement, Styled, canvas, px};

use super::state::release_designs;

/// How many places show the inspector right now.
#[derive(Default)]
struct OpenInspectors(usize);

impl Global for OpenInspectors {}

/// Lives as long as the element is part of consecutive frames of its window.
struct Presence;

impl Presence {
    fn begin(cx: &mut gpui::Context<Self>) -> Self {
        cx.default_global::<OpenInspectors>().0 += 1;
        cx.on_release(|_, cx| Self::end(cx)).detach();
        Self
    }

    fn end(cx: &mut App) {
        let open = cx.default_global::<OpenInspectors>();
        open.0 = open.0.saturating_sub(1);
        if open.0 == 0 {
            release_designs(cx);
        }
    }
}

pub(super) fn render_presence() -> impl IntoElement {
    canvas(
        |_, window, cx| {
            window.use_keyed_state("design-inspector-presence", cx, |_, cx| Presence::begin(cx));
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size(px(0.0))
}
