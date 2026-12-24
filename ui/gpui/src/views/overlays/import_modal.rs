//! Frame of the workspace import dialog.

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::surface::placed;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::{import_modal_rect, overlay_keycap};

pub(super) fn render_import_modal(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let rect = import_modal_rect(layout);
    let header = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .h(px(42.0))
        .px(px(16.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("archive", 14.0, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Import workspaces")
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(overlay_keycap("Esc"))
                .child(
                    components::icon_button("import-modal-close", "x", false).on_click(
                        cx.listener(|s, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            s.close_import_modal(cx);
                        }),
                    ),
                ),
        );

    let surface = components::card()
        .key_context("ImportModal")
        .size_full()
        .shadow_lg()
        .child(header)
        .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(
            akort_ui_onboarding::import_wizard::render_import_wizard(session, layout, cx),
        ));

    placed(rect)
        .id("import-modal-card")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(surface)
        .into_any_element()
}
