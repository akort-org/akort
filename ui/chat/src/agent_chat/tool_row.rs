//! The row of one tool call; a click shows its input and output.

use super::message::{inset, time_label};
use super::row_height::RowRef;
use super::rows::{row_shell, row_side};
use super::tool_detail::{input_of, render_tool_detail};
use super::*;
use crate::thread_chat::row::RowContext;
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
        Some(v1::ToolOutcome::Ambiguous) => Some(("No result", Tone::Warn)),
        Some(v1::ToolOutcome::Pending) | None => Some(("Running", Tone::Info)),
    }
}

pub(crate) fn render_tool_item(
    row: &RowContext<'_>,
    key: &str,
    item: &v1::TranscriptItem,
    tool: &v1::ToolSummary,
    time: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = row.bump;
    let is_open = row.view.read(cx).is_tool_open(key);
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
    if let Some(input) = input_of(tool) {
        let summary = components::text(
            theme::size::NODE_TITLE + bump,
            theme::BODY,
            input.to_owned(),
        )
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .line_height(line_height);
        // An open row has the whole input below.
        left = left.child(if is_open { summary.truncate() } else { summary });
    }
    let chevron = if is_open {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let side = row_side(bump)
        .children(time_label(time, bump))
        .child(outcome)
        .child(components::icon(chevron, 12.0, theme::TERTIARY));
    let (view, item_key) = (row.view.clone(), SharedString::from(key.to_owned()));
    let height = RowRef::new(row.thread_id, key);
    let id = format!("tool-row-{key}");
    let header = row_shell()
        .id(SharedString::from(id.clone()))
        .debug_selector(|| id)
        .cursor_pointer()
        .hover(|style| style.border_color(theme::HOVER_EDGE))
        .child(left)
        .child(side)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            view.update(cx, |view, _| view.toggle_tool(&item_key));
            height.height_changed(cx);
            cx.notify();
        }));
    if !is_open {
        return inset(header);
    }
    inset(
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .child(header)
            .child(render_tool_detail(row, key, item, tool, cx)),
    )
}
