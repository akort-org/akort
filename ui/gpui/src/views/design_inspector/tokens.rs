//! Deterministic CSS and token declaration formatting for the design inspector.

use std::fmt::Write as _;

use super::model::{FlatLayerRow, LayerKind, Stack, Tokens};
use super::redline::format_px;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenGroup {
    Color,
    Spacing,
    FontSize,
}

impl TokenGroup {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Color => "color",
            Self::Spacing => "spacing",
            Self::FontSize => "font-size",
        }
    }
}

pub fn css_var_name(group: TokenGroup, name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            sanitized.push(ch);
        } else {
            sanitized.push('-');
        }
    }
    format!("--{}-{sanitized}", group.prefix())
}

pub fn format_token_declaration(group: TokenGroup, name: &str, value: &str) -> String {
    format!("{}: {value};", css_var_name(group, name))
}

pub fn format_all_tokens_css(tokens: &Tokens) -> String {
    let mut out = String::from(":root {\n");
    for (name, value) in &tokens.colors {
        let _ = writeln!(
            out,
            "  {}",
            format_token_declaration(TokenGroup::Color, name, value)
        );
    }
    for (name, value) in &tokens.spacing {
        let _ = writeln!(
            out,
            "  {}",
            format_token_declaration(TokenGroup::Spacing, name, &format_px(*value))
        );
    }
    for (name, value) in &tokens.font_sizes {
        let _ = writeln!(
            out,
            "  {}",
            format_token_declaration(TokenGroup::FontSize, name, &format_px(*value))
        );
    }
    out.push_str("}\n");
    out
}

fn color_value(layer: &FlatLayerRow, tokens: &Tokens) -> Option<String> {
    let fill = layer.fill.as_deref()?;
    if let Some(name) = fill.strip_prefix('$') {
        let resolved = layer
            .resolved_fill
            .clone()
            .or_else(|| tokens.colors.get(name).cloned());
        let var = css_var_name(TokenGroup::Color, name);
        return Some(match resolved {
            Some(resolved) => format!("var({var}, {resolved})"),
            None => format!("var({var})"),
        });
    }
    Some(fill.to_owned())
}

pub fn format_layer_css(layer: &FlatLayerRow, tokens: &Tokens) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/* {} ({}) */", layer.id, layer.kind.label());
    out.push_str("{\n");
    let _ = writeln!(out, "  width: {};", format_px(layer.bounds.width));
    let _ = writeln!(out, "  height: {};", format_px(layer.bounds.height));
    let _ = writeln!(out, "  left: {};", format_px(layer.bounds.x));
    let _ = writeln!(out, "  top: {};", format_px(layer.bounds.y));
    if let Some(color) = color_value(layer, tokens) {
        let property = if layer.kind == LayerKind::Text {
            "color"
        } else {
            "background"
        };
        let _ = writeln!(out, "  {property}: {color};");
    }
    if let Some(radius) = layer.radius {
        let _ = writeln!(out, "  border-radius: {};", format_px(radius));
    }
    if let Some(font_size) = layer.font_size {
        let _ = writeln!(out, "  font-size: {};", format_px(font_size));
    }
    if matches!(layer.kind, LayerKind::Artboard | LayerKind::Frame)
        && let Some(layout) = layer.layout
    {
        let direction = match layout {
            Stack::Row => "row",
            Stack::Column => "column",
        };
        out.push_str("  display: flex;\n");
        let _ = writeln!(out, "  flex-direction: {direction};");
        let _ = writeln!(out, "  gap: {};", format_px(layer.gap));
        let _ = writeln!(out, "  padding: {};", format_px(layer.padding));
    }
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::design_inspector::model::Bounds;

    fn row(kind: LayerKind) -> FlatLayerRow {
        FlatLayerRow {
            id: "layer-1".to_owned(),
            artboard_id: "board".to_owned(),
            parent_id: None,
            kind,
            label: "Layer".to_owned(),
            depth: 1,
            has_children: false,
            collapsed: false,
            bounds: Bounds {
                x: 12.0,
                y: 34.5,
                width: 120.0,
                height: 48.0,
            },
            fill: None,
            resolved_fill: None,
            radius: None,
            font_size: None,
            text: None,
            asset: None,
            layout: None,
            gap: 0.0,
            padding: 0.0,
        }
    }

    #[test]
    fn css_var_names_sanitize_dots_and_use_group_prefixes() {
        assert_eq!(css_var_name(TokenGroup::Color, "brand"), "--color-brand");
        assert_eq!(
            css_var_name(TokenGroup::Color, "brand.primary"),
            "--color-brand-primary"
        );
        assert_eq!(css_var_name(TokenGroup::Spacing, "md"), "--spacing-md");
        assert_eq!(
            css_var_name(TokenGroup::FontSize, "title"),
            "--font-size-title"
        );
        assert_eq!(
            format_token_declaration(TokenGroup::Color, "brand.alt", "#112233"),
            "--color-brand-alt: #112233;"
        );
        assert_eq!(
            format_token_declaration(TokenGroup::FontSize, "title", "24px"),
            "--font-size-title: 24px;"
        );
    }

    #[test]
    fn all_tokens_css_is_deterministic_and_sorted() {
        let mut tokens = Tokens::default();
        tokens
            .colors
            .insert("brand.primary".to_owned(), "#112233".to_owned());
        tokens.colors.insert("ink".to_owned(), "#fff".to_owned());
        tokens.spacing.insert("md".to_owned(), 12.0);
        tokens.spacing.insert("sm".to_owned(), 4.5);
        tokens.font_sizes.insert("title".to_owned(), 24.0);
        let css = format_all_tokens_css(&tokens);
        assert_eq!(
            css,
            ":root {\n  --color-brand-primary: #112233;\n  --color-ink: #fff;\n  --spacing-md: 12px;\n  --spacing-sm: 4.5px;\n  --font-size-title: 24px;\n}\n"
        );
        assert_eq!(format_all_tokens_css(&tokens), css);
        assert_eq!(format_all_tokens_css(&Tokens::default()), ":root {\n}\n");
    }

    #[test]
    fn layer_css_emits_token_var_fallbacks_and_stack_properties() {
        let mut tokens = Tokens::default();
        tokens
            .colors
            .insert("brand.primary".to_owned(), "#112233".to_owned());
        let mut layer = row(LayerKind::Rect);
        layer.fill = Some("$brand.primary".to_owned());
        layer.resolved_fill = Some("#112233".to_owned());
        layer.radius = Some(8.0);
        let css = format_layer_css(&layer, &tokens);
        assert_eq!(
            css,
            "/* layer-1 (Rect) */\n{\n  width: 120px;\n  height: 48px;\n  left: 12px;\n  top: 34.5px;\n  background: var(--color-brand-primary, #112233);\n  border-radius: 8px;\n}\n"
        );

        let mut text = row(LayerKind::Text);
        text.fill = Some("#abc".to_owned());
        text.resolved_fill = Some("#abc".to_owned());
        text.font_size = Some(13.0);
        let text_css = format_layer_css(&text, &tokens);
        assert!(text_css.contains("  color: #abc;\n"), "{text_css}");
        assert!(text_css.contains("  font-size: 13px;\n"), "{text_css}");
        assert!(!text_css.contains("background"), "{text_css}");

        let mut frame = row(LayerKind::Frame);
        frame.layout = Some(Stack::Column);
        frame.gap = 6.0;
        frame.padding = 2.5;
        frame.fill = Some("$missing".to_owned());
        let frame_css = format_layer_css(&frame, &tokens);
        assert!(frame_css.contains("  background: var(--color-missing);\n"));
        assert!(frame_css.contains("  display: flex;\n"));
        assert!(frame_css.contains("  flex-direction: column;\n"));
        assert!(frame_css.contains("  gap: 6px;\n"));
        assert!(frame_css.contains("  padding: 2.5px;\n"));

        let mut rect_stack = row(LayerKind::Rect);
        rect_stack.layout = Some(Stack::Row);
        let rect_css = format_layer_css(&rect_stack, &tokens);
        assert!(!rect_css.contains("display: flex"), "{rect_css}");

        let mut board = row(LayerKind::Artboard);
        board.layout = Some(Stack::Row);
        board.gap = 4.0;
        board.padding = 8.0;
        let board_css = format_layer_css(&board, &tokens);
        assert!(board_css.contains("/* layer-1 (Artboard) */"));
        assert!(board_css.contains("  flex-direction: row;"));
        assert!(board_css.contains("  gap: 4px;"));
        assert!(board_css.contains("  padding: 8px;"));
    }

    #[test]
    fn css_normalizes_negative_zero_dimensions() {
        let mut layer = row(LayerKind::Rect);
        layer.bounds = Bounds {
            x: -0.0,
            y: -0.0,
            width: 10.0,
            height: 10.0,
        };
        let css = format_layer_css(&layer, &Tokens::default());
        assert!(css.contains("  left: 0px;"));
        assert!(css.contains("  top: 0px;"));
    }
}
