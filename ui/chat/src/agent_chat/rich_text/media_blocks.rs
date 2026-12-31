//! Inert HTML and sanitized SVG blocks, and the banner for blocked content.

use super::*;

pub(super) fn security_banner(
    icon_name: &'static str,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    bump: f32,
) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::STATUS_RED)
        .border_1()
        .border_color(theme::DANGER.alpha(0.45))
        .child(div().flex_none().pt(px(1.0)).child(components::icon(
            icon_name,
            14.0,
            theme::DANGER,
        )))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, title)
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(components::metadata(theme::size::TRAY_LABEL + bump, detail)),
        )
        .into_any_element()
}

pub(super) fn render_inert_html_block(inspected: &InertHtmlResult, bump: f32) -> AnyElement {
    let violation_count = inspected.violations.len();
    let (header_icon, header_color, badge) = if violation_count == 0 {
        (
            "shield-check",
            theme::ACCENT,
            format!("Inert HTML · {violation_count} violations"),
        )
    } else {
        (
            "triangle",
            theme::RECONNECT,
            format!("Inert HTML · {violation_count} violation(s) blocked in preview"),
        )
    };
    let badge = if violation_count == 0 {
        "Inert HTML · no active content".to_owned()
    } else {
        badge
    };

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w_full()
        .min_w_0()
        .p(px(10.0));
    if !inspected.violations.is_empty() {
        for violation in inspected.violations.iter().take(3) {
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
    }
    let preview_text = if inspected.plain_preview.trim().is_empty() {
        "(no text preview)".to_owned()
    } else {
        truncate_chars(inspected.plain_preview.trim(), 1200)
    };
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
            .child(SharedString::from(preview_text)),
    );

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .w_full()
        .h(px(26.0))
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
                .child(components::icon(header_icon, 12.0, header_color))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    badge,
                )),
        )
        .child(components::icon("code-xml", 12.0, theme::TERTIARY));

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
}

pub(super) fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn fit_dimensions(width: u32, height: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let scale = (max_w / w).min(max_h / h).min(1.0);
    ((w * scale).max(1.0), (h * scale).max(1.0))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_inline_svg_block(
    message_key: &str,
    block_idx: usize,
    sanitized: &sanitize::SanitizedSvg,
    bump: f32,
    live: Option<&LiveScope<'_>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let cache_key = media::inline_svg_cache_key(&sanitized.bytes);
    let state =
        media::ensure_inline_svg_decoded(&cache_key, "Inline SVG", sanitized.bytes.clone(), cx);

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .h(px(26.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(components::icon("shapes", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            "SVG · sanitized",
        ));

    let body: AnyElement = match state {
        Some(media::MediaLoadState::Ready(item)) => {
            let (dw, dh) = fit_dimensions(item.width, item.height, 420.0, 240.0);
            let preview = item.clone();
            if let Some(image) = item.image.clone() {
                let window_id = live.map(|live| live.window_id);
                div()
                    .id(SharedString::from(format!(
                        "rich-svg-{message_key}-{block_idx}"
                    )))
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(10.0))
                    .when_some(window_id, |el, window_id| {
                        el.cursor_pointer().on_click(cx.listener(
                            move |_, _: &ClickEvent, _, cx| {
                                overlays::open_lightbox_for_window(window_id, preview.clone(), cx);
                                cx.notify();
                            },
                        ))
                    })
                    .child(
                        img(ImageSource::from(image))
                            .w(px(dw))
                            .h(px(dh))
                            .object_fit(ObjectFit::Contain),
                    )
                    .into_any_element()
            } else {
                div()
                    .p(px(10.0))
                    .child(components::metadata(
                        theme::size::TRAY_LABEL + bump,
                        format!(
                            "Decoded preview unavailable · {}×{}",
                            item.width, item.height
                        ),
                    ))
                    .into_any_element()
            }
        }
        Some(media::MediaLoadState::Blocked { name, reason }) => {
            security_banner("circle-x", format!("SVG blocked · {name}"), reason, bump)
        }
        Some(media::MediaLoadState::Failed { name, reason }) => {
            security_banner("circle-x", format!("SVG failed · {name}"), reason, bump)
        }
        Some(media::MediaLoadState::InertHtml { name, preview }) => security_banner(
            "circle-x",
            format!("SVG preview unavailable · {name}"),
            truncate_chars(preview.plain_preview.trim(), 120),
            bump,
        ),
        Some(media::MediaLoadState::Loading) | None => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .p(px(10.0))
            .child(components::icon("scan-eye", 13.0, theme::MUTED))
            .child(components::metadata(
                theme::size::TRAY_LABEL + bump,
                "Decoding sanitized SVG…",
            ))
            .into_any_element(),
    };

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
}
