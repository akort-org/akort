//! Code and diff blocks.

use super::syntax::highlight_style_for;
use super::*;

/// Shows lines wider than the block by scrolling; a vertical wheel stays with the conversation.
fn sideways(id: String, lines: gpui::Div, scroll: Option<ScrollHandle>) -> impl IntoElement {
    div()
        .id(SharedString::from(id))
        .flex()
        .w_full()
        .min_w_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .when_some(scroll, |el, scroll| el.track_scroll(&scroll))
        .child(lines)
}

/// The sideways scroll of a block, kept by the conversation while the row is off screen.
pub(super) fn code_scroll(
    live: Option<&LiveScope<'_>>,
    block: usize,
    cx: &mut App,
) -> Option<ScrollHandle> {
    let row = live?.row?;
    let item = SharedString::from(row.item_key.to_owned());
    Some(
        row.view
            .update(cx, |view, _| view.code_scroll(CodeBlock { item, block })),
    )
}

pub(super) fn render_code_block(
    message_key: &str,
    block_idx: usize,
    language: Option<&str>,
    code: &str,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    scroll: Option<ScrollHandle>,
) -> AnyElement {
    let label = language
        .filter(|s| !s.is_empty())
        .map_or_else(|| "Code".to_owned(), str::to_owned);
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
        .child(components::icon("file-code", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            label,
        ));

    let mut lines = div()
        .flex_none()
        .min_w_full()
        .flex()
        .flex_col()
        .px(px(10.0))
        .py(px(8.0));

    for (line_idx, line) in code.split('\n').enumerate() {
        let highlights: Vec<(Range<usize>, HighlightStyle)> = highlight_code_line(language, line)
            .into_iter()
            .map(|(range, kind)| (range, highlight_style_for(kind)))
            .collect();
        let styled = if highlights.is_empty() {
            StyledText::new(SharedString::from(line.to_owned()))
        } else {
            StyledText::new(SharedString::from(line.to_owned())).with_highlights(highlights)
        };
        let row = div()
            .flex_none()
            .whitespace_nowrap()
            .font_family(theme::FONT_MONO)
            .text_size(px(theme::size::MONO_LOG + bump))
            .line_height(px(theme::size::MONO_LOG_LINE + bump))
            .text_color(theme::BODY);
        let row = if let Some(sel) = selection {
            let block_id = format!("{}:code:{block_idx}:{line_idx}", sel.item_key);
            row.child(build_selectable_text(sel, block_id, styled, line))
        } else {
            row.child(styled)
        };
        lines = lines.child(row);
    }

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(sideways(
            format!("rich-code-{message_key}-{block_idx}"),
            lines,
            scroll,
        ))
        .into_any_element()
}

pub(super) fn render_diff_block(
    message_key: &str,
    block_idx: usize,
    lines: &[DiffLine],
    bump: f32,
    selection: Option<BodyRow<'_>>,
    scroll: Option<ScrollHandle>,
) -> AnyElement {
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
        .child(components::icon("file-diff", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            "Diff",
        ));

    let mut rows = div().flex_none().min_w_full().flex().flex_col().py(px(6.0));

    for (line_idx, line) in lines.iter().enumerate() {
        let (bg, fg) = match line.kind {
            DiffLineKind::Hunk => (None, theme::ACCENT),
            DiffLineKind::Addition => (Some(theme::STATUS_POSITIVE), AgentState::Running.color()),
            DiffLineKind::Deletion => (Some(theme::STATUS_RED), theme::DANGER),
            DiffLineKind::Context => (None, theme::BODY),
        };
        let mut row = div()
            .flex_none()
            .w_full()
            .px(px(10.0))
            .py(px(1.0))
            .whitespace_nowrap()
            .font_family(theme::FONT_MONO)
            .text_size(px(theme::size::MONO_LOG + bump - 0.5))
            .line_height(px(theme::size::MONO_LOG_LINE + bump - 0.5))
            .text_color(fg);
        row = if let Some(sel) = selection {
            let block_id = format!("{}:diff:{block_idx}:{line_idx}", sel.item_key);
            let styled = StyledText::new(SharedString::from(line.text.clone()));
            row.child(build_selectable_text(sel, block_id, styled, &line.text))
        } else {
            row.child(SharedString::from(line.text.clone()))
        };
        if let Some(bg) = bg {
            row = row.bg(bg);
        }
        rows = rows.child(row);
    }

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(sideways(
            format!("rich-diff-{message_key}-{block_idx}"),
            rows,
            scroll,
        ))
        .into_any_element()
}
