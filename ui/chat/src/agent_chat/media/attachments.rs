//! All attachments of one transcript item.

use super::cache::{attachment_cache_key, is_html_media_type};
use super::cards::{
    failed_attachment_card, render_attachment_chip, render_image_ready_card,
    render_inert_html_card, security_card,
};
use super::*;
use akort_ui_design::design_inspector::attachment_design_kind;

#[allow(clippy::too_many_arguments)]
pub fn render_item_attachments_for_window(
    session: &DesktopSession,
    target: &AgentTarget,
    item: &v1::TranscriptItem,
    item_key: &str,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if item.attachments.is_empty() {
        return None;
    }

    let session_entity = cx.entity();
    let mut cards: Vec<AnyElement> = Vec::new();
    let mut ready_images: Vec<MediaPreviewItem> = Vec::new();

    for attachment in &item.attachments {
        let name = if attachment.name.is_empty() {
            attachment.id.clone()
        } else {
            attachment.name.clone()
        };
        let format = SupportedImageFormat::from_media_type(&attachment.media_type);
        let html = is_html_media_type(&attachment.media_type);

        if format.is_some() {
            let state = ensure_attachment_loaded(session, target, item, attachment, cx);
            match state {
                MediaLoadState::Loading => {
                    cards.push(
                        div()
                            .id(SharedString::from(format!(
                                "attachment-loading-{item_key}-{}",
                                attachment.id
                            )))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(8.0))
                            .bg(theme::PANEL)
                            .border_1()
                            .border_color(theme::LINE)
                            .child(components::icon("scan-eye", 13.0, theme::MUTED))
                            .child(components::metadata(
                                theme::size::TRAY_LABEL + bump,
                                format!("Loading {name}…"),
                            ))
                            .into_any_element(),
                    );
                }
                MediaLoadState::Ready(preview) => {
                    if preview.image.is_some() {
                        ready_images.push(preview.clone());
                    }
                    cards.push(render_image_ready_card(
                        &session_entity,
                        item_key,
                        attachment,
                        &preview,
                        bump,
                        window_id,
                        cx,
                    ));
                }
                MediaLoadState::Blocked {
                    name: blocked_name,
                    reason,
                } => cards.push(security_card(
                    format!("attachment-blocked-{item_key}-{}", attachment.id),
                    "circle-x",
                    format!("Blocked · {blocked_name}"),
                    reason,
                    bump,
                )),
                MediaLoadState::Failed {
                    name: failed_name,
                    reason,
                } => cards.push(failed_attachment_card(
                    format!("attachment-failed-{item_key}-{}", attachment.id),
                    format!("Unavailable · {failed_name}"),
                    reason,
                    attachment_cache_key(session, attachment),
                    bump,
                    cx,
                )),
                MediaLoadState::InertHtml {
                    name: html_name,
                    preview,
                } => cards.push(render_inert_html_card(
                    item_key, attachment, &html_name, &preview, bump,
                )),
            }
        } else if html {
            let state = ensure_attachment_loaded(session, target, item, attachment, cx);
            match state {
                MediaLoadState::Loading => cards.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::LINE)
                        .child(components::icon("scan-eye", 13.0, theme::MUTED))
                        .child(components::metadata(
                            theme::size::TRAY_LABEL + bump,
                            format!("Loading {name}…"),
                        ))
                        .into_any_element(),
                ),
                MediaLoadState::InertHtml {
                    name: html_name,
                    preview,
                } => cards.push(render_inert_html_card(
                    item_key, attachment, &html_name, &preview, bump,
                )),
                MediaLoadState::Blocked {
                    name: blocked_name,
                    reason,
                } => cards.push(security_card(
                    format!("attachment-blocked-{item_key}-{}", attachment.id),
                    "circle-x",
                    format!("Blocked · {blocked_name}"),
                    reason,
                    bump,
                )),
                MediaLoadState::Failed {
                    name: failed_name,
                    reason,
                } => cards.push(failed_attachment_card(
                    format!("attachment-failed-{item_key}-{}", attachment.id),
                    format!("Unavailable · {failed_name}"),
                    reason,
                    attachment_cache_key(session, attachment),
                    bump,
                    cx,
                )),
                MediaLoadState::Ready(preview) => cards.push(render_image_ready_card(
                    &session_entity,
                    item_key,
                    attachment,
                    &preview,
                    bump,
                    window_id,
                    cx,
                )),
            }
        } else if let Some(kind) = attachment_design_kind(attachment) {
            cards.push(super::super::design_card::render_attachment_design_card(
                session,
                &session_entity,
                target,
                item,
                attachment,
                kind,
                format!("att-{item_key}-{}", attachment.id),
                Some(RowRef::new(&target.thread_id, item_key)),
                bump,
                cx,
            ));
        } else {
            cards.push(render_attachment_chip(item_key, attachment, bump));
        }
    }

    if ready_images.len() >= 2 {
        let before = ready_images[0].clone();
        let after = ready_images[1].clone();
        let compare_button = div()
            .id(SharedString::from(format!("attachment-compare-{item_key}")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(9.0))
            .rounded(px(6.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::ACCENT.alpha(0.45))
            .hover(|s| {
                s.bg(theme::RAISED)
                    .border_color(theme::ACCENT)
                    .text_color(theme::INK)
            })
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::ACCENT)
            .cursor_pointer()
            .child(components::icon("arrow-left-right", 12.0, theme::ACCENT))
            .child("Compare Before/After")
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                overlays::open_swipe_diff_in_window(
                    window_id,
                    before.clone(),
                    after.clone(),
                    window,
                    cx,
                );
                cx.notify();
            }));
        cards.push(compare_button.into_any_element());
    }

    if cards.is_empty() {
        return None;
    }

    let mut column = div().w_full().min_w_0().flex().flex_col().gap(px(6.0));
    for card in cards {
        column = column.child(card);
    }
    Some(column.into_any_element())
}
