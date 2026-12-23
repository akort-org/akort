use gpui::prelude::FluentBuilder as _;
use gpui::{ClickEvent, Context, Div, ParentElement, StatefulInteractiveElement, Styled, div, px};

use crate::components;
use crate::session::DesktopSession;

use super::catalog_ops::add_custom_v1_provider;
use super::chrome::{
    BG_SELECTED_TINT, BG_SIDEBAR, BORDER_CARD, BORDER_HAIRLINE, STATUS_ERROR_FG, ghost_link_btn,
    primary_cta_btn,
};
use super::state::{custom_v1_slug_input, custom_v1_url_input, ui_state};

pub(super) fn render_custom_v1_form(
    error: Option<String>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let slug_in = custom_v1_slug_input(cx);
    let url_in = custom_v1_url_input(cx);
    let submit_slug = slug_in.clone();
    let submit_url = url_in.clone();

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .px(px(14.0))
        .py(px(10.0))
        .bg(BG_SELECTED_TINT)
        .border_b_1()
        .border_color(BORDER_HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(32.0))
                        .w(px(160.0))
                        .px(px(10.0))
                        .rounded(px(7.0))
                        .bg(BG_SIDEBAR)
                        .border_1()
                        .border_color(BORDER_CARD)
                        .child(div().flex_1().min_w_0().child(slug_in)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_1()
                        .min_w(px(200.0))
                        .h(px(32.0))
                        .px(px(10.0))
                        .rounded(px(7.0))
                        .bg(BG_SIDEBAR)
                        .border_1()
                        .border_color(BORDER_CARD)
                        .child(div().flex_1().min_w_0().child(url_in)),
                )
                .child(
                    primary_cta_btn("onboard-custom-v1-add", "Add endpoint", true, bump)
                        .h(px(32.0))
                        .px(px(12.0))
                        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                            let slug = submit_slug.read(cx).text().to_owned();
                            let url = submit_url.read(cx).text().to_owned();
                            match add_custom_v1_provider(session, &slug, &url) {
                                Ok(_) => {
                                    submit_slug.update(cx, |ti, cx| ti.clear(cx));
                                    submit_url.update(cx, |ti, cx| ti.clear(cx));
                                }
                                Err(err) => {
                                    ui_state().lock().custom_v1_error = Some(err);
                                }
                            }
                            cx.notify();
                        })),
                )
                .child(
                    ghost_link_btn("onboard-custom-v1-cancel", "Cancel", bump)
                        .h(px(32.0))
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            st.custom_v1_open = false;
                            st.custom_v1_error = None;
                            cx.notify();
                        })),
                ),
        )
        .when_some(error, |el, msg| {
            el.child(components::text(11.5 + bump, STATUS_ERROR_FG, msg))
        })
}
