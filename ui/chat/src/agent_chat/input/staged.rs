//! Staged attachment chips and the staged handoff notice.

use super::*;
use akort_ui_kit::theme::radius;

fn format_staged_byte_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn chip_frame(id: &str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("staged-attachment-{id}")))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .max_w(px(280.0))
        .min_w_0()
        .h(px(26.0))
        .pl(px(7.0))
        .pr(px(4.0))
        .rounded(px(radius::CHIP))
        .bg(theme::RAISED)
        .border_1()
}

fn status_badge_box(
    id: &str,
    label: &'static str,
    bg: impl Into<gpui::Hsla>,
    fg: theme::Token,
    bump: f32,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("staged-attachment-status-{id}")))
        .flex_none()
        .h(px(16.0))
        .px(px(5.0))
        .flex()
        .items_center()
        .rounded(px(radius::CHIP))
        .bg(bg.into())
        .child(components::text(
            theme::size::TRAY_LABEL + bump - 1.0,
            fg,
            label,
        ))
}

fn remove_button(id: &str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("staged-attachment-remove-{id}")))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(18.0))
        .rounded(px(radius::CHIP))
        .hover(|s| s.bg(theme::PANEL))
        .cursor_pointer()
        .child(components::icon("x", 11.0, theme::MUTED))
}

fn render_reading_chip(
    target: &AgentTarget,
    reading: &ReadingAttachment,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let thread_id = target.thread_id.clone();
    let id = reading.id.clone();
    chip_frame(&reading.id)
        .debug_selector(|| "attachment-reading".to_owned())
        .border_color(theme::CARD_EDGE.alpha(1.0))
        .tooltip(components::text_tooltip("Reading attachment…"))
        .child(components::icon("paperclip", 12.0, theme::MUTED))
        .child(
            components::text(
                theme::size::TRAY_LABEL + bump,
                theme::INK,
                reading.name.clone(),
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
        .child(status_badge_box(
            &reading.id,
            "Reading…",
            theme::PANEL,
            theme::MUTED,
            bump,
        ))
        .child(
            remove_button(&reading.id)
                .debug_selector(|| "attachment-reading-remove".to_owned())
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    remove_reading_attachment(&thread_id, &id, cx);
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_staged_chip(
    target: &AgentTarget,
    attachment: &StagedComposerAttachment,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let thread_for_remove = target.thread_id.clone();
    let id_for_remove = attachment.id.clone();
    let (tooltip_text, border_color, badge_bg, badge_fg, icon_color) =
        match &attachment.upload_state {
            AttachmentUploadState::Pending => (
                "Waiting to upload".to_owned(),
                theme::CARD_EDGE.alpha(1.0),
                theme::PANEL.alpha(1.0),
                theme::MUTED,
                theme::MUTED,
            ),
            AttachmentUploadState::Uploading => (
                "Uploading attachment …".to_owned(),
                theme::ACCENT.alpha(0.5),
                theme::STATUS_PURPLE.alpha(1.0),
                theme::ACCENT,
                theme::ACCENT,
            ),
            AttachmentUploadState::Uploaded { .. } => (
                "Uploaded — will be attached when you send".to_owned(),
                theme::CARD_EDGE.alpha(1.0),
                theme::PANEL.alpha(1.0),
                theme::ACCENT,
                theme::ACCENT,
            ),
            AttachmentUploadState::Failed(error) => (
                format!("Upload failed: {error} — click Retry"),
                theme::DANGER.alpha(0.65),
                theme::DANGER.alpha(0.18),
                theme::DANGER,
                theme::DANGER,
            ),
        };
    let status_badge = {
        let label = attachment.upload_status_label();
        let base = status_badge_box(&attachment.id, label, badge_bg, badge_fg, bump);
        if attachment.is_failed() {
            let retry_target = target.clone();
            let retry_id = attachment.id.clone();
            base.cursor_pointer()
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    StagedComposerAttachment::retry_failed_upload(
                        session,
                        &retry_target,
                        &retry_id,
                        cx,
                    );
                }))
                .into_any_element()
        } else {
            base.into_any_element()
        }
    };
    chip_frame(&attachment.id)
        .border_color(border_color)
        .tooltip(components::text_tooltip(tooltip_text))
        .child(components::icon("paperclip", 12.0, icon_color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    components::text(
                        theme::size::TRAY_LABEL + bump,
                        theme::INK,
                        attachment.name.clone(),
                    )
                    .min_w_0()
                    .truncate(),
                )
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump - 1.0,
                        theme::MUTED,
                        format!(
                            "{} · {}×{} · {}",
                            attachment.format.label(),
                            attachment.width,
                            attachment.height,
                            format_staged_byte_size(attachment.byte_size)
                        ),
                    )
                    .min_w_0()
                    .truncate(),
                ),
        )
        .child(status_badge)
        .child(remove_button(&attachment.id).on_click(cx.listener(
            move |_, _: &ClickEvent, _, cx| {
                remove_staged_attachment(&thread_for_remove, &id_for_remove, cx);
                cx.notify();
            },
        )))
        .into_any_element()
}

pub(super) fn render_staged_strip(
    target: &AgentTarget,
    entries: &[StagedComposerAttachment],
    reading: &[ReadingAttachment],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .min_w_0();
    for entry in entries {
        row = row.child(render_staged_chip(target, entry, bump, cx));
    }
    for entry in reading.iter().take(MAX_STAGED_ATTACHMENTS) {
        row = row.child(render_reading_chip(target, entry, bump, cx));
    }
    row.into_any_element()
}

pub(crate) fn handoff_context_mode_label(mode: HandoffContextMode) -> &'static str {
    match mode {
        HandoffContextMode::SmartSummary => "Smart summary",
        HandoffContextMode::FullContext => "Full context",
        HandoffContextMode::FreshStart => "Fresh start",
    }
}

pub(crate) fn format_staged_handoff_pill_summary(
    staged: &StagedHandoff,
    backend_queued: bool,
) -> String {
    let mode_label = handoff_context_mode_label(staged.context_mode);
    if backend_queued {
        format!(
            "Queued for next turn → {} · {mode_label}",
            staged.display_label
        )
    } else {
        format!("Next message → {} · {mode_label}", staged.display_label)
    }
}

pub(crate) fn render_staged_handoff_pill(
    agent_id: &str,
    staged: &StagedHandoff,
    backend_queued: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let summary = format_staged_handoff_pill_summary(staged, backend_queued);
    let mut pill = div()
        .id(SharedString::from(format!("staged-handoff-{agent_id}")))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(radius::INPUT))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .overflow_hidden()
                .child(components::icon("arrow-left-right", 13.0, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::INK, summary)
                        .min_w_0()
                        .truncate(),
                ),
        );

    if !backend_queued {
        let now_agent = agent_id.to_owned();
        let now_handoff = StagedHandoff {
            timing: HandoffTiming::Immediate,
            ..staged.clone()
        };
        let undo_agent = agent_id.to_owned();
        pill = pill.child(
            div()
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    components::ghost_button(
                        SharedString::from(format!("staged-handoff-now-{agent_id}")),
                        "Hand off now",
                    )
                    .h(px(22.0))
                    .px(px(8.0))
                    .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.handoff_agent_route(&now_agent, now_handoff.clone(), cx);
                    })),
                )
                .child(
                    components::ghost_button(
                        SharedString::from(format!("staged-handoff-undo-{agent_id}")),
                        "Undo",
                    )
                    .h(px(22.0))
                    .px(px(8.0))
                    .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.cancel_staged_handoff(&undo_agent, cx);
                    })),
                ),
        );
    }

    pill.into_any_element()
}
