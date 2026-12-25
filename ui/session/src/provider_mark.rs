//! The two-letter mark that stands for a provider.

use akort_ui_kit::components;
use akort_ui_kit::theme::Token;
use gpui::{Div, FontWeight, ParentElement, Styled, div, px};

use crate::v1;

/// Fill, edge and text of the mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMark {
    pub letters: String,
    pub fill: Token,
    pub edge: Token,
    pub text: Token,
}

impl ProviderMark {
    /// Neutral for a provider the host gives no badge.
    pub fn of(badge: Option<&v1::ProviderBadge>) -> Self {
        let Some(badge) = badge else {
            return Self {
                letters: "··".to_owned(),
                fill: Token(0x1E222D),
                edge: Token(0x32394B),
                text: Token(0xD5D9E4),
            };
        };
        Self {
            letters: badge.letters.clone(),
            fill: Token(badge.fill_rgb),
            edge: Token(badge.edge_rgb),
            text: Token(badge.text_rgb),
        }
    }

    pub fn render(&self, size: f32, bump: f32) -> Div {
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(size))
            .rounded(px(if size < 32.0 { 6.0 } else { 8.0 }))
            .bg(self.fill)
            .border_1()
            .border_color(self.edge)
            .child(
                components::mono(12.0 + bump, self.text, self.letters.clone())
                    .font_weight(FontWeight::MEDIUM),
            )
    }
}
