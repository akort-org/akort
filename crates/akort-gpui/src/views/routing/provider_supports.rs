//! What one provider supports, read from the same data as the comparison table.

use super::*;

pub(super) fn summary(row: Option<&MatrixRowData>) -> String {
    let checked = row.filter(|row| row.caps.iter().any(|c| c.level != CapLevel::Unverified));
    let Some(row) = checked else {
        return "Not checked yet".to_owned();
    };
    let full = row
        .caps
        .iter()
        .filter(|cap| cap.level == CapLevel::Full)
        .count();
    format!("{full} of {}", row.caps.len())
}

pub(super) fn render_list(
    row: Option<&MatrixRowData>,
    notice_text: Option<String>,
    bump: f32,
) -> Div {
    let Some(data) = row else {
        return col().px(px(16.0)).py(px(12.0)).child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "This machine has not listed the provider yet, so nothing was checked.",
        ));
    };
    let items = MATRIX_COLS
        .iter()
        .zip(&data.caps)
        .map(|((key, name), cap)| {
            let selector = format!("provider-supports-{key}");
            row_line(name, cap, bump)
                .debug_selector(move || selector)
                .into_any_element()
        });
    let warning = notice_text.map(|text| {
        notice(components::Tone::Warn, text, bump)
            .mx(px(16.0))
            .my(px(10.0))
            .debug_selector(|| "provider-supports-built-in".to_owned())
    });
    col().children(warning).child(divided(items))
}

fn row_line(name: &'static str, cap: &matrix_data::MatrixCellData, bump: f32) -> Div {
    let size = theme::size::CHROME_SMALL + bump;
    row()
        .gap(px(12.0))
        .min_h(px(40.0))
        .px(px(16.0))
        .py(px(8.0))
        .child(cap_level_glyph(cap.level, 14.0, cap.level.color()))
        .child(
            components::text(size, theme::INK, name)
                .flex_none()
                .w(px(88.0)),
        )
        .child(
            components::metadata(size, cap.reason.clone())
                .flex_1()
                .min_w_0()
                .line_height(px(17.0)),
        )
        .child(components::text(size, theme::BODY, cap.level.label()).flex_none())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn row(connection: v1::HarnessConnection, adapter: &str) -> Option<MatrixRowData> {
        let mut snapshot = StoreSnapshot::default();
        Arc::make_mut(&mut snapshot.harnesses).insert(
            adapter.to_owned(),
            v1::Harness {
                harness_key: adapter.to_owned(),
                adapter_key: adapter.to_owned(),
                connection: Some(connection as i32),
                ..Default::default()
            },
        );
        build_matrix_rows(&snapshot, &HashMap::new()).pop()
    }

    #[test]
    fn the_count_covers_full_support_only_and_never_guesses() {
        use v1::HarnessConnection::{Available, Connected};
        assert_eq!(summary(row(Connected, "codex").as_ref()), "9 of 9");
        assert_eq!(summary(row(Connected, "claude").as_ref()), "8 of 9");
        assert_eq!(summary(row(Available, "codex").as_ref()), "Not checked yet");
        assert_eq!(summary(None), "Not checked yet");
    }
}
