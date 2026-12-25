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
    use super::matrix_data::tests::{harness, provider, snapshot};
    use super::*;
    use v1::CapabilitySupport::{Partial, Supported, Unavailable};

    fn row(
        connection: v1::HarnessConnection,
        last: Option<v1::CapabilitySupport>,
    ) -> MatrixRowData {
        let mut registered = harness("sixth", "sixth");
        registered.connection = Some(connection as i32);
        let support = MATRIX_COLS.map(|(key, _)| match (key, last) {
            ("low_memory", Some(last)) => (key, last, ""),
            _ => (key, Supported, ""),
        });
        let listed = last.map(|_| provider("sixth", &support));
        let snapshot = snapshot(vec![registered], listed.into_iter().collect());
        build_matrix_rows(&snapshot, &HashMap::new()).remove(0)
    }

    #[test]
    fn provider_count_covers_full_support_only_and_never_guesses() {
        use v1::HarnessConnection::{Available, Connected};
        let text = |connection, last| summary(Some(&row(connection, last)));
        assert_eq!(text(Connected, Some(Supported)), "9 of 9");
        assert_eq!(text(Connected, Some(Partial)), "8 of 9");
        assert_eq!(text(Connected, Some(Unavailable)), "8 of 9");
        assert_eq!(text(Available, Some(Supported)), "Not checked yet");
        assert_eq!(text(Connected, None), "Not checked yet");
        assert_eq!(summary(None), "Not checked yet");
    }
}
