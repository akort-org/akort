//! The quotes of a draft, shown as chips above the composer.

use super::*;
use akort_ui_kit::theme::radius;
use akort_ui_session::composer::draft_quotes::{join_draft, marker_location};

pub(crate) use akort_ui_session::composer::draft_quotes::{edited_draft, full_draft, split_draft};

pub(crate) fn render_quote_chips(
    session: &DesktopSession,
    thread_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let (markers, _) = split_draft(&session.thread_draft(thread_id));
    if markers.is_empty() {
        return None;
    }
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .w_full()
        .min_w_0()
        .gap(px(6.0));
    for (idx, marker) in markers.iter().enumerate() {
        let tid = thread_id.to_owned();
        row = row.child(
            div()
                .id(SharedString::from(format!("draft-quote-{thread_id}-{idx}")))
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .max_w_full()
                .gap(px(6.0))
                .h(px(26.0))
                .pl(px(8.0))
                .pr(px(4.0))
                .rounded(px(radius::BTN))
                .bg(theme::TINT)
                .border_1()
                .border_color(theme::BORDER_PRIMARY)
                .tooltip(components::text_tooltip(marker.clone()))
                .child(components::icon("quote", 12.0, theme::WAITING_DOT))
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        marker_location(marker).to_owned(),
                    )
                    .min_w_0()
                    .truncate(),
                )
                .child(
                    components::icon_button(
                        SharedString::from(format!("draft-quote-rm-{thread_id}-{idx}")),
                        "x",
                        false,
                    )
                    .size(px(18.0))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let (mut markers, body) = split_draft(&s.thread_draft(&tid));
                        if idx < markers.len() {
                            markers.remove(idx);
                            s.set_thread_draft(&tid, join_draft(&markers, &body), cx);
                            cx.notify();
                        }
                    })),
                ),
        );
    }
    Some(row.into_any_element())
}
