//! What an open tool row shows below its header: the input, then the output.

mod output;

use std::borrow::Cow;

use gpui::Div;

use super::copy_button::CopyButton;
use super::media::build_transcript_attachment_target;
use super::row_height::RowRef;
use super::*;
use crate::thread_chat::row::RowContext;
use output::{OutputRequest, OutputState, ToolOutput};

const OUTPUT_NAME: &str = "output.txt";
const OUTPUT_ID_PREFIX: &str = "tool-output-";

/// The artifact ID when the attachment is the output of a tool call.
fn output_id(attachment: &v1::Attachment) -> Option<&str> {
    let id = attachment.artifact.as_ref()?.id.as_str();
    (attachment.name == OUTPUT_NAME && id.starts_with(OUTPUT_ID_PREFIX)).then_some(id)
}

/// The stored output of a tool call, with its artifact ID; nothing else in the item tells whether there is one.
fn stored_output(item: &v1::TranscriptItem) -> Option<(&v1::Attachment, &str)> {
    if !matches!(item.body, Some(v1::transcript_item::Body::Tool(_))) {
        return None;
    }
    let mut attachments = item.attachments.iter();
    attachments.find_map(|attachment| Some((attachment, output_id(attachment)?)))
}

/// The item with only the attachments that are drawn as files.
pub(crate) fn without_output(item: &v1::TranscriptItem) -> Cow<'_, v1::TranscriptItem> {
    if stored_output(item).is_none() {
        return Cow::Borrowed(item);
    }
    let mut item = item.clone();
    item.attachments
        .retain(|attachment| output_id(attachment).is_none());
    Cow::Owned(item)
}

/// What the call was given; a summary that only repeats the tool's name says nothing about it.
pub(super) fn input_of(tool: &v1::ToolSummary) -> Option<&str> {
    let input = tool.summary.as_str();
    (!input.is_empty() && input != tool.tool_key).then_some(input)
}

/// What stands in place of the output of a call that has none stored.
fn note_without_output(outcome: Option<i32>) -> &'static str {
    match outcome.and_then(|raw| v1::ToolOutcome::try_from(raw).ok()) {
        Some(v1::ToolOutcome::Succeeded | v1::ToolOutcome::Failed) => "No output available",
        Some(v1::ToolOutcome::Ambiguous) => "No result",
        Some(v1::ToolOutcome::Pending) | None => "Running",
    }
}

fn section(label: &'static str, copy: Option<CopyButton>, bump: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(px(2.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .h(px(20.0 + bump))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    label,
                ))
                .children(copy),
        )
}

fn mono_text(text: SharedString, bump: f32) -> Div {
    components::mono(theme::size::MONO_LOG + bump, theme::BODY, text)
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .line_height(px(theme::size::MONO_LOG_LINE + bump))
}

fn note(key: &str, text: impl Into<SharedString>, bump: f32) -> Div {
    let text = text.into();
    let selector = format!("tool-note-{key}:{text}");
    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, text)
        .min_w_0()
        .debug_selector(|| selector)
}

fn render_text(key: &str, output: &ToolOutput, bump: f32) -> Div {
    section(
        "Output",
        Some(CopyButton::new(
            format!("copy-tool-output-{key}"),
            output.text().clone(),
            bump,
        )),
        bump,
    )
    .child(mono_text(output.shown(), bump).debug_selector(|| format!("tool-output-{key}")))
    .children(output.more().map(|more| note(key, more, bump)))
}

fn render_failure(
    key: &str,
    reason: SharedString,
    cache_key: String,
    row: RowRef,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let id = format!("tool-output-retry-{key}");
    let retry = components::ghost_button(SharedString::from(id.clone()), "Retry")
        .debug_selector(|| id)
        .h(px(24.0))
        .px(px(6.0))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            output::forget(&cache_key, cx);
            row.height_changed(cx);
            cx.notify();
        }));
    section("Output", None, bump).child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(note(key, reason, bump).flex_1())
            .child(retry),
    )
}

fn render_output(
    row: &RowContext<'_>,
    key: &str,
    item: &v1::TranscriptItem,
    tool: &v1::ToolSummary,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = row.bump;
    let plain = |text: SharedString| section("Output", None, bump).child(note(key, text, bump));
    let Some((attachment, artifact_id)) = stored_output(item) else {
        return plain(note_without_output(tool.outcome).into());
    };
    let session = row.session;
    let request = OutputRequest {
        artifact_id,
        sha256: &attachment.sha256,
        row: RowRef::new(row.thread_id, key),
    };
    let cache_key = request.cache_key(session);
    let target = || build_transcript_attachment_target(session, &row.target(), item, attachment);
    match output::ensure_loaded(session, &request, target, cx) {
        OutputState::Loading => plain("Loading output…".into()),
        OutputState::Ready(output) => render_text(key, &output, bump),
        OutputState::Removed(text) => plain(text),
        OutputState::Failed(reason) => {
            render_failure(key, reason, cache_key, request.row, bump, cx)
        }
    }
}

pub(super) fn render_tool_detail(
    row: &RowContext<'_>,
    key: &str,
    item: &v1::TranscriptItem,
    tool: &v1::ToolSummary,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = row.bump;
    let input = input_of(tool).map(|input| {
        let input = SharedString::from(input.to_owned());
        let copy = CopyButton::new(format!("copy-tool-input-{key}"), input.clone(), bump);
        section("Input", Some(copy), bump).child(mono_text(input, bump))
    });
    components::sub_card()
        .w_full()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .children(input)
        .child(render_output(row, key, item, tool, cx))
}

#[cfg(test)]
mod tests;
