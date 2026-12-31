//! The card of one attachment in each of its states.

use super::cache::normalize_media_type;
use super::*;

fn format_byte_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn fit_preview_dimensions(width: u32, height: u32) -> (f32, f32) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let scale = (PREVIEW_MAX_W / w).min(PREVIEW_MAX_H / h).min(1.0);
    ((w * scale).max(1.0), (h * scale).max(1.0))
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

pub(super) fn security_card(
    id: String,
    icon: &'static str,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    bump: f32,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::DANGER.alpha(0.45))
        .child(
            div()
                .flex_none()
                .pt(px(1.0))
                .child(components::icon(icon, 14.0, theme::DANGER)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, title)
                        .font_weight(FontWeight::MEDIUM)
                        .truncate(),
                )
                .child(
                    components::metadata(theme::size::TRAY_LABEL + bump, detail)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .into_any_element()
}

pub(super) fn failed_attachment_card(
    id: String,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    cache_key: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let retry_id = SharedString::from(format!("{id}-retry"));
    div()
        .id(SharedString::from(id))
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::DANGER.alpha(0.45))
        .child(
            div()
                .flex_none()
                .child(components::icon("triangle", 14.0, theme::DANGER)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, title)
                        .font_weight(FontWeight::MEDIUM)
                        .truncate(),
                )
                .child(
                    components::metadata(theme::size::TRAY_LABEL + bump, detail)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            components::secondary_button(retry_id, "Retry")
                .h(px(22.0))
                .px(px(8.0))
                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.default_global::<MediaArtifactCache>()
                        .invalidate(&cache_key);
                    cx.notify();
                })),
        )
        .into_any_element()
}

pub(super) fn render_image_ready_card(
    session_entity: &gpui::Entity<DesktopSession>,
    item_key: &str,
    attachment: &v1::Attachment,
    preview_item: &MediaPreviewItem,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let title = if preview_item.title.is_empty() {
        attachment.name.clone()
    } else {
        preview_item.title.clone()
    };
    let (dw, dh) = fit_preview_dimensions(preview_item.width, preview_item.height);
    let lightbox_item = preview_item.clone();
    let preview_element = if let Some(image) = preview_item.image.clone() {
        div()
            .id(SharedString::from(format!(
                "attachment-image-{item_key}-{}",
                attachment.id
            )))
            .w_full()
            .min_w_0()
            .px(px(10.0))
            .py(px(8.0))
            .flex()
            .justify_center()
            .cursor_pointer()
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                overlays::open_lightbox_in_window(window_id, lightbox_item.clone(), window, cx);
                cx.notify();
            }))
            .child(
                img(ImageSource::from(image))
                    .w(px(dw))
                    .h(px(dh))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element()
    } else {
        div()
            .px(px(10.0))
            .py(px(8.0))
            .child(components::metadata(
                theme::size::TRAY_LABEL + bump,
                "Decoded preview unavailable",
            ))
            .into_any_element()
    };

    let inspect_item = preview_item.clone();
    let inspect_id = SharedString::from(format!("attachment-inspect-{item_key}-{}", attachment.id));
    let metadata = format!(
        "{} · {}×{} · {}",
        preview_item.media_type,
        preview_item.width,
        preview_item.height,
        format_byte_size(preview_item.byte_size)
    );
    let _ = session_entity;

    div()
        .id(SharedString::from(format!(
            "attachment-card-{item_key}-{}",
            attachment.id
        )))
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .h(px(28.0))
                .px(px(10.0))
                .bg(theme::RAISED)
                .border_b_1()
                .border_color(theme::LINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(components::icon("scan-eye", 12.0, theme::ACCENT))
                        .child(
                            components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, title)
                                .min_w_0()
                                .truncate(),
                        ),
                )
                .child(
                    div()
                        .id(inspect_id)
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .h(px(20.0))
                        .px(px(7.0))
                        .rounded(px(5.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
                        .cursor_pointer()
                        .child(components::icon("maximize-2", 11.0, theme::BODY))
                        .child(components::text(
                            theme::size::TRAY_LABEL + bump,
                            theme::BODY,
                            "Inspect",
                        ))
                        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                            overlays::open_lightbox_in_window(
                                window_id,
                                inspect_item.clone(),
                                window,
                                cx,
                            );
                            cx.notify();
                        })),
                ),
        )
        .child(preview_element)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .px(px(10.0))
                .py(px(5.0))
                .border_t_1()
                .border_color(theme::LINE)
                .child(components::icon("shield-check", 11.0, theme::ACCENT))
                .child(
                    components::mono(theme::size::TRAY_LABEL + bump, theme::MUTED, metadata)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .into_any_element()
}

pub(super) fn render_inert_html_card(
    item_key: &str,
    attachment: &v1::Attachment,
    name: &str,
    preview: &InertHtmlResult,
    bump: f32,
) -> AnyElement {
    let violation_count = preview.violations.len();
    let (icon, color, label) = if violation_count == 0 {
        (
            "shield-check",
            theme::ACCENT,
            "Inert HTML · no active content".to_owned(),
        )
    } else {
        (
            "triangle",
            theme::RECONNECT,
            format!("Inert HTML · {violation_count} violation(s) blocked in preview"),
        )
    };
    let plain = if preview.plain_preview.trim().is_empty() {
        "(no text preview)".to_owned()
    } else {
        truncate_preview(&preview.plain_preview, 1200)
    };
    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w_full()
        .min_w_0()
        .p(px(10.0));
    for violation in preview.violations.iter().take(3) {
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .min_w_0()
                .child(components::icon("circle-x", 11.0, theme::DANGER))
                .child(
                    components::metadata(theme::size::TRAY_LABEL + bump, violation.to_string())
                        .min_w_0()
                        .truncate(),
                ),
        );
    }
    body = body.child(
        div()
            .w_full()
            .min_w_0()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(theme::BG)
            .font_family(theme::FONT_MONO)
            .text_size(px(theme::size::MONO_COUNTER + bump))
            .line_height(px(theme::size::MONO_COUNTER_LINE + bump))
            .text_color(theme::BODY)
            .child(SharedString::from(plain)),
    );

    div()
        .id(SharedString::from(format!(
            "attachment-html-{item_key}-{}",
            attachment.id
        )))
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .h(px(28.0))
                .px(px(10.0))
                .bg(theme::RAISED)
                .border_b_1()
                .border_color(theme::LINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(components::icon(icon, 12.0, color))
                        .child(
                            components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, label)
                                .min_w_0()
                                .truncate(),
                        ),
                )
                .child(
                    components::text(
                        theme::size::TRAY_LABEL + bump,
                        theme::MUTED,
                        name.to_owned(),
                    )
                    .min_w_0()
                    .truncate(),
                ),
        )
        .child(body)
        .into_any_element()
}

pub(super) fn render_attachment_chip(
    item_key: &str,
    attachment: &v1::Attachment,
    bump: f32,
) -> AnyElement {
    let name = if attachment.name.is_empty() {
        attachment.id.clone()
    } else {
        attachment.name.clone()
    };
    let media_type = normalize_media_type(&attachment.media_type);
    let media_type = if media_type.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        media_type
    };
    let meta = format!(
        "{} · {}",
        media_type,
        format_byte_size(usize::try_from(attachment.byte_size).unwrap_or(usize::MAX))
    );
    div()
        .id(SharedString::from(format!(
            "attachment-chip-{item_key}-{}",
            attachment.id
        )))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .max_w(px(320.0))
        .min_w_0()
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .child(components::icon("paperclip", 13.0, theme::MUTED))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::INK, name)
                        .min_w_0()
                        .truncate(),
                )
                .child(
                    components::mono(theme::size::TRAY_LABEL + bump, theme::MUTED, meta)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .into_any_element()
}
