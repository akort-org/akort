//! The right column: findings, artboards, the selected layer, layers and tokens.

use akort_design::ir::ColorRgba;

use super::scene::{ArtifactSource, LayerRow};
use super::viewer::Viewed;
use super::*;

/// Longer texts are cut in the details; the picture shows them in full.
const TEXT_MAX_CHARS: usize = 400;

fn fact(label: &'static str, value: impl Into<SharedString>, bump: f32) -> gpui::Div {
    row(12.0)
        .justify_between()
        .min_h(px(24.0))
        .child(components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, label).flex_none())
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, theme::BODY, value)
                .min_w_0()
                .truncate(),
        )
}

pub(super) fn swatch(color: &ColorRgba) -> gpui::Div {
    let &ColorRgba { r, g, b, a } = color;
    div()
        .flex_none()
        .size(px(16.0))
        .rounded(px(radius::CHIP))
        .border_1()
        .border_color(theme::HOVER_EDGE)
        .bg(gpui::Rgba { r, g, b, a })
}

pub(super) fn format_size(width: f64, height: f64) -> String {
    format!("{} × {}", format_number(width), format_number(height))
}

fn shortened(text: &str) -> String {
    match text.char_indices().nth(TEXT_MAX_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn render_selected_layer(layer: Option<&LayerRow>, bump: f32) -> AnyElement {
    let card = section_card("Selected layer", bump)
        .debug_selector(|| "design-selected-layer-card".to_owned());
    let Some(layer) = layer else {
        return card
            .child(quiet(
                "Click a layer in the design or the list to see its size, position and fill.",
                bump,
            ))
            .into_any_element();
    };
    let head = row(8.0)
        .child(components::icon(layer.kind.icon(), 14.0, theme::MUTED))
        .child(
            components::title(theme::size::NODE_TITLE + bump, layer.name.clone())
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                layer.kind.label(),
            )
            .flex_none(),
        );
    let (position, size) = match layer.bounds {
        Some(place) => (
            format!("{}, {}", format_number(place.x), format_number(place.y)),
            format_size(place.width, place.height),
        ),
        None => ("Unknown".to_owned(), "Unknown".to_owned()),
    };
    let fill = layer.fill.as_ref().map(|fill| {
        row(8.0)
            .justify_between()
            .min_h(px(24.0))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                "Fill",
            ))
            .child(
                row(6.0).children(fill.color.as_ref().map(swatch)).child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        fill.label.clone(),
                    )
                    .truncate(),
                ),
            )
    });
    let text = layer.text.as_deref().filter(|text| !text.is_empty());
    let text = text.map(|text| {
        components::sub_card().p(px(10.0)).child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::BODY,
            shortened(text),
        ))
    });
    card.child(head)
        .child(fact("Position", position, bump))
        .child(fact("Size", size, bump))
        .children(fill)
        .children(text)
        .into_any_element()
}

/// Facts about a linked Figma file; Akort shows the reference and never downloads it.
pub(super) fn render_linked_figma_card(
    source: ArtifactSource<'_>,
    reference: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let link = source.figma_url().map(|url| {
        let url = url.to_owned();
        components::secondary_button("design-open-figma", "Open in Figma")
            .debug_selector(|| "design-open-figma".to_owned())
            .child(components::icon("external-link", 12.0, theme::MUTED))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| cx.open_url(&url)))
    });
    section_card("Figma file", bump)
        .debug_selector(|| "design-external-fig-card".to_owned())
        .child(quiet(
            "Linked for reference. Open it in Figma to see the design.",
            bump,
        ))
        .child(fact("Source", reference.to_owned(), bump))
        .children(link.map(|link| row(0.0).justify_end().child(link)))
        .into_any_element()
}

/// `findings` is the first card; without a design on show it is the only one.
pub(super) fn render_inspector_pane(
    findings: AnyElement,
    viewed: Option<Viewed<'_>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let pane = col(12.0)
        .id("design-inspector-pane-scroll")
        .flex_shrink(1.0)
        .w(px(RIGHT_PANE_W))
        .min_w(px(RIGHT_PANE_MIN_W))
        .h_full()
        .p(px(12.0))
        .border_l_1()
        .border_color(theme::HAIRLINE)
        .overflow_y_scroll()
        .child(findings);
    let Some(viewed) = viewed else {
        return pane.into_any_element();
    };
    let selected = cx
        .default_global::<DesignInspectorUiState>()
        .selected_layer_id
        .clone();
    let layer = selected.and_then(|id| viewed.artboard.layer(&id));
    pane.children(layers::render_artboard_card(viewed, bump, cx))
        .child(render_selected_layer(layer, bump))
        .child(layers::render_layer_card(viewed, bump, cx))
        .child(tokens::render_token_card(viewed.design, bump))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_texts_are_cut_between_characters_and_say_so() {
        assert_eq!(shortened("Größe"), "Größe");
        let long = "ü".repeat(TEXT_MAX_CHARS + 1);
        let cut = shortened(&long);
        assert_eq!(cut.chars().count(), TEXT_MAX_CHARS + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(format_size(99.999_999, -0.0), "100 × 0");
    }
}
