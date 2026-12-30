//! The token card: every token of the design, grouped by the kind of its value.

use gpui::uniform_list;

use super::layers::{LIST_MAX_H, ROW_H};
use super::loader::LoadedDesign;
use super::scene::{DesignToken, TokenValue};
use super::sections::swatch;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenLine {
    Group(&'static str),
    /// An index into the tokens of the scene.
    Token(usize),
}

fn group_of(value: &TokenValue) -> &'static str {
    match value {
        TokenValue::Color(_) => "Colors",
        TokenValue::Number(_) => "Numbers",
        TokenValue::Text(_) => "Texts",
        TokenValue::Switch(_) => "Switches",
    }
}

fn token_lines(tokens: &[DesignToken]) -> Vec<TokenLine> {
    let mut lines = Vec::with_capacity(tokens.len() + 4);
    for group in ["Colors", "Numbers", "Texts", "Switches"] {
        let start = lines.len();
        lines.push(TokenLine::Group(group));
        for (index, token) in tokens.iter().enumerate() {
            if group_of(&token.value) == group {
                lines.push(TokenLine::Token(index));
            }
        }
        if lines.len() == start + 1 {
            lines.pop();
        }
    }
    lines
}

fn token_value(value: &TokenValue) -> String {
    match value {
        TokenValue::Color(color) => color.to_hex_string(),
        TokenValue::Number(number) => format_number(f64::from(*number)),
        TokenValue::Text(text) => text.clone(),
        TokenValue::Switch(true) => "on".to_owned(),
        TokenValue::Switch(false) => "off".to_owned(),
    }
}

fn token_row(token: &DesignToken, bump: f32) -> gpui::Div {
    let color = match &token.value {
        TokenValue::Color(color) => Some(swatch(color)),
        _ => None,
    };
    row(8.0)
        .w_full()
        .h(px(ROW_H))
        .children(color)
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                token.name.clone(),
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                token_value(&token.value),
            )
            .max_w(px(120.0))
            .truncate(),
        )
}

pub(super) fn render_token_card(design: &Arc<LoadedDesign>, bump: f32) -> AnyElement {
    let count = design.scene.tokens.len();
    let badge = (count > 0)
        .then(|| components::count_pill(count, components::Tone::Neutral).into_any_element());
    let card =
        section_card_with("Tokens", badge, bump).debug_selector(|| "design-tokens-card".to_owned());
    if count == 0 {
        return card
            .child(quiet("This design defines no tokens.", bump))
            .into_any_element();
    }
    let (lines, design) = (token_lines(&design.scene.tokens), Arc::clone(design));
    let height = (lines.len() as f32 * ROW_H).min(LIST_MAX_H);
    let rows = uniform_list("design-tokens", lines.len(), move |range, _, _| {
        lines[range]
            .iter()
            .map(|line| match line {
                TokenLine::Group(label) => row(0.0).h(px(ROW_H)).child(quiet(*label, bump)),
                TokenLine::Token(index) => token_row(&design.scene.tokens[*index], bump),
            })
            .collect::<Vec<_>>()
    });
    card.child(rows.h(px(height)).w_full()).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_grouped_and_empty_groups_have_no_heading() {
        let token = |name: &str, value| DesignToken {
            name: name.to_owned(),
            value,
        };
        let tokens = [
            token("size.md", TokenValue::Number(12.5)),
            token("color.ink", TokenValue::Color(Default::default())),
            token("size.sm", TokenValue::Number(4.0)),
        ];
        assert_eq!(
            token_lines(&tokens),
            [
                TokenLine::Group("Colors"),
                TokenLine::Token(1),
                TokenLine::Group("Numbers"),
                TokenLine::Token(0),
                TokenLine::Token(2),
            ]
        );
        assert_eq!(token_value(&tokens[0].value), "12.5");
        assert_eq!(token_lines(&[]), []);
    }
}
