//! Buttons and segmented controls.

use gpui::{
    Div, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, div, px,
};

use super::{icon, sans, text_tooltip};
use crate::theme::{self, Token, radius};

fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    fill: Token,
    text: Token,
    edge: Option<Token>,
) -> Stateful<Div> {
    let base = sans(theme::size::CHROME)
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(28.0))
        .px(px(12.0))
        .rounded(px(radius::BTN))
        .bg(fill)
        .text_color(text)
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .active(|s| s.bg(theme::SURFACE_ACTIVE))
        .focus(|s| s.border_color(theme::FOCUS))
        .child(label.into());
    match edge {
        Some(edge) => base.border_1().border_color(edge),
        None => base,
    }
}

/// The single filled CTA a view may show.
pub fn primary_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    button(id, label, theme::PRIMARY, theme::ON_PRIMARY, None)
        .hover(|s| s.bg(theme::PRIMARY.alpha(0.92)))
        .active(|s| s.bg(theme::PRIMARY.alpha(0.82)))
        .focus(|s| s.border_1().border_color(theme::FOCUS))
}

/// Shortcut hint inside a [`primary_button`]; the dark wash keeps its label above 4.5:1.
pub fn primary_keycap(label: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(18.0))
        .min_w(px(18.0))
        .px(px(4.0))
        .rounded(px(radius::CHIP))
        .bg(theme::BG.alpha(0.28))
        .font_family(theme::FONT_MONO)
        .text_size(px(theme::size::MONO_COUNTER))
        .text_color(theme::ON_PRIMARY)
        .child(label.into())
}

pub fn secondary_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    button(id, label, theme::PANEL, theme::BODY, Some(theme::CARD_EDGE))
        .hover(|s| {
            s.bg(theme::RAISED)
                .border_color(theme::HOVER_EDGE)
                .text_color(theme::INK)
        })
        .active(|s| s.bg(theme::SURFACE_ACTIVE).border_color(theme::HOVER_EDGE))
        .focus(|s| s.border_color(theme::FOCUS))
}

/// Destructive actions stay neutral at rest and reveal danger on hover or focus.
pub fn danger_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    button(id, label, theme::PANEL, theme::BODY, Some(theme::CARD_EDGE))
        .hover(|s| {
            s.bg(theme::STATUS_RED)
                .text_color(theme::DANGER)
                .border_color(theme::DANGER)
        })
        .active(|s| {
            s.bg(theme::STATUS_RED)
                .text_color(theme::DANGER)
                .border_color(theme::DANGER)
        })
        .focus(|s| s.text_color(theme::DANGER).border_color(theme::FOCUS))
}

pub fn disabled_cta(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    reason: impl Into<SharedString>,
) -> Stateful<Div> {
    sans(theme::size::CHROME)
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(28.0))
        .px(px(12.0))
        .rounded(px(radius::BTN))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .text_color(theme::DISABLED)
        .font_weight(FontWeight::MEDIUM)
        .cursor_not_allowed()
        .child(icon("ban", 12.0, theme::DISABLED))
        .child(label.into())
        .tooltip(text_tooltip(reason))
}

/// A text-only tertiary action.
pub fn ghost_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    sans(theme::size::CHROME)
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .border_1()
        .border_color(gpui::transparent_black())
        .text_color(theme::MUTED)
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
        .active(|s| s.bg(theme::SURFACE_ACTIVE))
        .focus(|s| s.border_color(theme::FOCUS).text_color(theme::INK))
        .child(label.into())
}

/// A 28px square icon action; give it a tooltip.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon_name: &'static str,
    active: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.0))
        .rounded(px(radius::BTN))
        .border_1()
        .border_color(gpui::transparent_black())
        .cursor_pointer()
        .active(|s| s.bg(theme::SURFACE_ACTIVE))
        .focus(|s| s.border_color(theme::FOCUS))
        .child(icon(
            icon_name,
            14.0,
            if active { theme::INK } else { theme::MUTED },
        ));
    if active {
        base.bg(theme::SURFACE_ACTIVE)
    } else {
        base.hover(|s| s.bg(theme::RAISED))
    }
}

/// The track holding [`segment`]s.
pub fn segmented(items: impl IntoIterator<Item = impl IntoElement>) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(radius::BTN + 2.0))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .children(items)
}

fn segment_box(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    sans(theme::size::CHROME)
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(24.0))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .child(label.into())
}

pub fn segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
) -> Stateful<Div> {
    let base = segment_box(id, label).cursor_pointer();
    if active {
        base.bg(theme::RAISED)
            .text_color(theme::INK)
            .font_weight(FontWeight::MEDIUM)
    } else {
        base.text_color(theme::MUTED)
            .hover(|s| s.text_color(theme::INK))
    }
}

/// A [`segment`] that cannot be picked now, for `reason`.
pub fn disabled_segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    reason: impl Into<SharedString>,
) -> Stateful<Div> {
    segment_box(id, label)
        .text_color(theme::DISABLED)
        .cursor_not_allowed()
        .tooltip(text_tooltip(reason))
}

#[cfg(test)]
mod tests {
    use gpui::{Fill, Hsla, Rgba};

    use super::*;

    fn luminance(c: Rgba) -> f32 {
        let linear = |v: f32| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
    }

    #[test]
    fn primary_keycap_text_meets_wcag_aa_over_the_button_fill() {
        let mut keycap = primary_keycap("↵");
        let style = keycap.style();
        let Some(Fill::Color(background)) = style.background.clone() else {
            panic!("keycap needs a fill");
        };
        let wash: Hsla = background.as_solid().expect("solid fill");
        let text = style.text.color.expect("keycap sets its own text colour");
        let under = Rgba::from(theme::PRIMARY);
        let fill = under.blend(Rgba::from(wash));
        let (text, fill) = (luminance(Rgba::from(text)), luminance(fill));
        let ratio = (text.max(fill) + 0.05) / (text.min(fill) + 0.05);
        assert!(ratio >= 4.5, "keycap contrast {ratio:.2}");
    }
}
