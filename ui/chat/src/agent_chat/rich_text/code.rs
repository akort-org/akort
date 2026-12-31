//! Code and diff blocks.

use super::syntax::highlight_style_for;
use super::*;

const DIFF_PADDING: f32 = 6.0;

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

/// Copies a block with its parts in later rows.
fn copy_block(
    id: String,
    source: &SharedString,
    edges: Edges,
    selection: Option<BodyRow<'_>>,
    bump: f32,
) -> CopyButton {
    let Some(row) = selection.filter(|_| edges.is_cut_below) else {
        return CopyButton::new(id, source.clone(), bump);
    };
    let (view, item) = (row.view.clone(), row.item_key.to_owned());
    let whole_block = move |cx: &App| view.read(cx).rows().block_source(&item);
    CopyButton::looking_up(id, whole_block, bump)
}

fn header(icon: &'static str, label: String, copy: CopyButton, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .h(px(26.0))
        .pl(px(10.0))
        .pr(px(4.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(components::icon(icon, 12.0, theme::ACCENT))
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, label)
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .child(copy)
}

/// The header stands on the first part of a block that is cut.
fn frame(edges: Edges, header: gpui::Div, body: impl IntoElement) -> AnyElement {
    edges
        .frame()
        .children((!edges.is_cut_above).then_some(header))
        .child(body)
        .into_any_element()
}

/// All lines of a block as one text, so that a drag selects across them.
fn mono_text(
    styled: StyledText,
    text: &SourceText,
    block_id: impl FnOnce(&str) -> String,
    selection: Option<BodyRow<'_>>,
) -> gpui::Div {
    let lines = div()
        .flex_none()
        .min_w_full()
        .flex()
        .flex_col()
        .px(px(10.0))
        .whitespace_nowrap()
        .font_family(theme::FONT_MONO)
        .text_color(theme::BODY);
    match selection {
        Some(sel) => {
            let block_id = block_id(sel.item_key);
            lines.child(build_selectable_text(sel, block_id, styled, text))
        }
        None => lines.child(styled),
    }
}

pub(super) fn render_code_block(
    message_key: &str,
    block_idx: usize,
    code: &PreparedCode,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    scroll: Option<ScrollHandle>,
) -> AnyElement {
    let label = code.language.clone().unwrap_or_else(|| "Code".to_owned());
    let id = format!("copy-code-{message_key}-{block_idx}");
    let copy = copy_block(id, &code.source, code.edges, selection, bump);
    let tokens = code.tokens.iter();
    let highlights = tokens.map(|(range, kind)| (range.clone(), highlight_style_for(*kind)));
    let styled = StyledText::new(code.code.shown().clone()).with_highlights(highlights);
    let block_id = |item: &str| format!("{item}:code:{block_idx}");
    let lines = mono_text(styled, &code.code, block_id, selection)
        .debug_selector(|| format!("rich-code-lines-{message_key}-{block_idx}"))
        .py(px(8.0))
        .text_size(px(theme::size::MONO_LOG + bump))
        .line_height(px(theme::size::MONO_LOG_LINE + bump));
    let id = format!("rich-code-{message_key}-{block_idx}");
    frame(
        code.edges,
        header("file-code", label, copy, bump),
        sideways(id, lines, scroll),
    )
}

/// The backgrounds of added and removed lines, painted behind the text of the whole diff.
fn bands(diff: &PreparedDiff, line_height: gpui::Pixels) -> gpui::Canvas<()> {
    let bands: Vec<(Range<usize>, gpui::Hsla)> = diff
        .stretches
        .iter()
        .filter_map(|stretch| {
            let color = match stretch.kind {
                DiffLineKind::Addition => theme::STATUS_POSITIVE,
                DiffLineKind::Deletion => theme::STATUS_RED,
                DiffLineKind::Hunk | DiffLineKind::Context => return None,
            };
            Some((stretch.lines.clone(), color.hsla()))
        })
        .collect();
    gpui::canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            // The text rounds its line height the same way.
            let line_height = window.pixel_snap(line_height);
            for (lines, color) in bands {
                let top = bounds.top() + line_height * lines.start as f32;
                let size = gpui::size(bounds.size.width, line_height * lines.len() as f32);
                let band = gpui::Bounds::new(gpui::point(bounds.left(), top), size);
                window.paint_quad(gpui::fill(band, color));
            }
        },
    )
    .absolute()
    .top(px(DIFF_PADDING))
    .bottom(px(DIFF_PADDING))
    .left_0()
    .right_0()
}

pub(super) fn render_diff_block(
    message_key: &str,
    block_idx: usize,
    diff: &PreparedDiff,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    scroll: Option<ScrollHandle>,
) -> AnyElement {
    let id = format!("copy-diff-{message_key}-{block_idx}");
    let copy = copy_block(id, &diff.source, diff.edges, selection, bump);
    let highlights = diff.stretches.iter().filter_map(|stretch| {
        let color = match stretch.kind {
            DiffLineKind::Hunk => theme::ACCENT,
            DiffLineKind::Addition => AgentState::Running.color(),
            DiffLineKind::Deletion => theme::DANGER,
            DiffLineKind::Context => return None,
        };
        Some((stretch.bytes.clone(), HighlightStyle::from(color.hsla())))
    });
    let styled = StyledText::new(diff.text.shown().clone()).with_highlights(highlights);
    let line_height = px(theme::size::MONO_LOG_LINE + bump + 1.0);
    let block_id = |item: &str| format!("{item}:diff:{block_idx}");
    let text = mono_text(styled, &diff.text, block_id, selection)
        .relative()
        .text_size(px(theme::size::MONO_LOG + bump - 0.5))
        .line_height(line_height);
    let lines = div()
        .debug_selector(|| format!("rich-diff-lines-{message_key}-{block_idx}"))
        .relative()
        .flex_none()
        .min_w_full()
        .py(px(DIFF_PADDING))
        .child(bands(diff, line_height))
        .child(text);
    let id = format!("rich-diff-{message_key}-{block_idx}");
    frame(
        diff.edges,
        header("file-diff", "Diff".to_owned(), copy, bump),
        sideways(id, lines, scroll),
    )
}
