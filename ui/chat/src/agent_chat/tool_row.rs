//! The row of one tool call.

use super::message::{inset, time_label};
use super::rows::{row_shell, row_side};
use super::*;
use akort_ui_kit::components::Tone;

fn tool_icon_name(tool_key: &str) -> &'static str {
    let key = tool_key.to_ascii_lowercase();
    if key.contains("file") || key.contains("diff") || key.contains("patch") || key.contains("edit")
    {
        "file-code"
    } else if key.contains("command")
        || key.contains("shell")
        || key.contains("bash")
        || key.contains("exec")
        || key.contains("code")
        || key.contains("test")
    {
        "code-xml"
    } else {
        "wrench"
    }
}

/// `None` for success, which only earns a quiet check.
pub(super) fn tool_outcome_pill(outcome: Option<i32>) -> Option<(&'static str, Tone)> {
    match outcome.and_then(|raw| v1::ToolOutcome::try_from(raw).ok()) {
        Some(v1::ToolOutcome::Succeeded) => None,
        Some(v1::ToolOutcome::Failed) => Some(("Failed", Tone::Danger)),
        Some(v1::ToolOutcome::Ambiguous) => Some(("Ambiguous", Tone::Warn)),
        Some(v1::ToolOutcome::Pending) | None => Some(("Pending", Tone::Info)),
    }
}

pub(crate) fn render_tool_item(tool: &v1::ToolSummary, time: &str, bump: f32) -> AnyElement {
    let outcome = match tool_outcome_pill(tool.outcome) {
        Some((label, tone)) => {
            components::state_pill(label, tone.fg(), tone.fill()).into_any_element()
        }
        None => components::icon("check", 14.0, theme::TERTIARY).into_any_element(),
    };
    let line_height = px(20.0 + bump);
    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .overflow_hidden()
        .child(
            div()
                .flex_none()
                .h(line_height)
                .flex()
                .items_center()
                .child(components::icon(
                    tool_icon_name(&tool.tool_key),
                    14.0,
                    theme::TERTIARY,
                )),
        );
    if !tool.tool_key.is_empty() {
        left = left.child(
            components::mono(
                theme::size::MONO_LOG + bump,
                theme::MUTED,
                tool.tool_key.clone(),
            )
            .flex_none()
            .whitespace_nowrap()
            .line_height(line_height),
        );
    }
    if !tool.summary.is_empty() && tool.summary != tool.tool_key {
        left = left.child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::BODY,
                tool.summary.clone(),
            )
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .line_height(line_height),
        );
    }
    inset(
        row_shell().child(left).child(
            row_side(bump)
                .children(time_label(time, bump))
                .child(outcome),
        ),
    )
}
