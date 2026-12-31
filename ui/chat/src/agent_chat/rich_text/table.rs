//! Table blocks.

use super::*;

fn table_align(align: TableAlign) -> TextAlign {
    match align {
        TableAlign::Left => TextAlign::Left,
        TableAlign::Center => TextAlign::Center,
        TableAlign::Right => TextAlign::Right,
    }
}

pub(super) fn render_table_block(
    block_idx: usize,
    headers: &[String],
    alignments: &[TableAlign],
    rows: &[Vec<String>],
    bump: f32,
    selection: Option<BodyRow<'_>>,
) -> AnyElement {
    let mut header_row = div()
        .flex()
        .flex_row()
        .w_full()
        .min_w_0()
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE);
    for (col, header) in headers.iter().enumerate() {
        let align = alignments
            .get(col)
            .copied()
            .map(table_align)
            .unwrap_or(TextAlign::Left);
        let cell = div()
            .flex_1()
            .min_w_0()
            .px(px(10.0))
            .py(px(6.0))
            .overflow_hidden()
            .text_align(align)
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(theme::size::CHROME_SMALL + bump))
            .line_height(px(16.0 + bump))
            .text_color(theme::INK);
        let cell = if let Some(sel) = selection {
            let block_id = format!("{}:tbl:{block_idx}:h:{col}", sel.item_key);
            let styled = StyledText::new(SharedString::from(header.clone()));
            cell.child(build_selectable_text(sel, block_id, styled, header))
        } else {
            cell.child(SharedString::from(header.clone()))
        };
        header_row = header_row.child(cell);
    }

    let mut body = div().flex().flex_col().w_full().min_w_0();
    for (row_idx, row) in rows.iter().enumerate() {
        let mut row_el = div()
            .flex()
            .flex_row()
            .w_full()
            .min_w_0()
            .bg(if row_idx % 2 == 0 {
                theme::PANEL
            } else {
                theme::RAISED
            });
        for col in 0..headers.len() {
            let cell_text = row.get(col).cloned().unwrap_or_default();
            let align = alignments
                .get(col)
                .copied()
                .map(table_align)
                .unwrap_or(TextAlign::Left);
            let cell = div()
                .flex_1()
                .min_w_0()
                .px(px(10.0))
                .py(px(5.0))
                .overflow_hidden()
                .text_align(align)
                .text_size(px(theme::size::CHROME_SMALL + bump))
                .line_height(px(16.0 + bump))
                .text_color(theme::BODY);
            let cell = if let Some(sel) = selection {
                let block_id = format!("{}:tbl:{block_idx}:{row_idx}:{col}", sel.item_key);
                let styled = StyledText::new(SharedString::from(cell_text.clone()));
                cell.child(build_selectable_text(sel, block_id, styled, &cell_text))
            } else {
                cell.child(SharedString::from(cell_text))
            };
            row_el = row_el.child(cell);
        }
        body = body.child(row_el);
    }

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header_row)
        .child(body)
        .into_any_element()
}
