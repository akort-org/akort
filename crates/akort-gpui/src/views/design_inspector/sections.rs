//! The right column: selected layer, spacing, layers, tokens and design file details.

use super::*;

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

fn swatch(color: gpui::Hsla) -> gpui::Div {
    div()
        .flex_none()
        .size(px(16.0))
        .rounded(px(radius::CHIP))
        .border_1()
        .border_color(theme::HOVER_EDGE)
        .bg(color)
}

fn copy_to_clipboard(value: String, status: String, cx: &mut Context<DesktopSession>) {
    cx.write_to_clipboard(ClipboardItem::new_string(value));
    cx.default_global::<DesignInspectorUiState>().last_status = Some(status);
    cx.notify();
}

fn copy_button(
    id: &'static str,
    value: String,
    status: &'static str,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    components::ghost_button(id, "Copy CSS")
        .debug_selector(move || id.to_owned())
        .h(px(24.0))
        .px(px(8.0))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            copy_to_clipboard(value.clone(), status.to_owned(), cx);
        }))
}

fn render_selected_layer(
    layer: &FlatLayerRow,
    doc: &DesignDocument,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let css = tokens::format_layer_css(layer, &doc.tokens);
    let head = row(8.0)
        .child(components::icon(
            layers::layer_kind_icon(layer.kind),
            14.0,
            theme::MUTED,
        ))
        .child(
            components::title(theme::size::NODE_TITLE + bump, layer.label.clone())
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
    let bounds = layer.bounds;
    let mut card = section_card("Selected layer", bump)
        .child(head)
        .child(fact(
            "Position",
            format!("{}, {}", format_number(bounds.x), format_number(bounds.y)),
            bump,
        ))
        .child(fact(
            "Size",
            format!(
                "{} × {}",
                format_number(bounds.width),
                format_number(bounds.height)
            ),
            bump,
        ));
    if let Some(fill) = layer.fill.as_deref() {
        let color = layer
            .resolved_fill
            .as_deref()
            .and_then(model::parse_hex_color);
        card = card.child(
            row(8.0)
                .justify_between()
                .min_h(px(24.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Fill",
                ))
                .child(
                    row(6.0).children(color.map(swatch)).child(
                        components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::BODY,
                            fill.to_owned(),
                        )
                        .truncate(),
                    ),
                ),
        );
    }
    card.child(components::sub_card().p(px(10.0)).child(components::mono(
        theme::size::MONO_COUNTER + bump,
        theme::BODY,
        css.trim_end().to_owned(),
    )))
    .child(row(0.0).justify_end().child(copy_button(
        "design-copy-css",
        css,
        "Copied layer CSS",
        cx,
    )))
    .into_any_element()
}

fn render_spacing(
    layer: &FlatLayerRow,
    flat: &FlatLayerList,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let hovered = cx
        .default_global::<DesignInspectorUiState>()
        .hovered_layer_id
        .clone();
    let target = canvas::redline_target(&flat.rows, layer, hovered.as_deref())?;
    let m = redline::compute_redlines(
        (layer.id.as_str(), layer.bounds),
        (target.id.as_str(), target.bounds),
    );
    let facts: Vec<_> = [
        ("Gap across", m.horizontal_gap),
        ("Gap down", m.vertical_gap),
        ("Top", m.top_inset),
        ("Right", m.right_inset),
        ("Bottom", m.bottom_inset),
        ("Left", m.left_inset),
    ]
    .into_iter()
    .filter_map(|(label, value)| Some(fact(label, redline::format_px(value?), bump)))
    .collect();
    let empty = facts.is_empty();
    Some(
        section_card("Spacing", bump)
            .child(quiet(format!("Measured against {}", target.label), bump).truncate())
            .children(facts)
            .when(empty, |card| {
                card.child(quiet("These layers overlap.", bump))
            })
            .into_any_element(),
    )
}

#[allow(clippy::too_many_arguments)]
fn token_row(
    id: String,
    color: Option<gpui::Hsla>,
    name: &str,
    copied: String,
    value: String,
    declaration: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    row(8.0)
        .id(SharedString::from(id))
        .min_h(px(28.0))
        .px(px(6.0))
        .rounded(px(radius::CHIP))
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .tooltip(components::text_tooltip("Copy as CSS"))
        .children(color.map(swatch))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                name.to_owned(),
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, value).flex_none(),
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            copy_to_clipboard(declaration.clone(), copied.clone(), cx);
        }))
        .into_any_element()
}

fn render_tokens(doc: &DesignDocument, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    use tokens::{TokenGroup, format_token_declaration};
    let tokens = &doc.tokens;
    let mut groups: Vec<(&'static str, Vec<AnyElement>)> = Vec::new();
    let colors = tokens
        .colors
        .iter()
        .map(|(name, value)| {
            let color = model::parse_hex_color(value);
            token_row(
                format!("design-token-color-{name}"),
                color,
                name,
                format!("Copied {name}"),
                value.clone(),
                format_token_declaration(TokenGroup::Color, name, value),
                bump,
                cx,
            )
        })
        .collect();
    groups.push(("Colors", colors));
    let sized = [
        ("Spacing", "spacing", TokenGroup::Spacing, &tokens.spacing),
        (
            "Text sizes",
            "font",
            TokenGroup::FontSize,
            &tokens.font_sizes,
        ),
    ];
    for (label, key, group, values) in sized {
        let rows = values
            .iter()
            .map(|(name, value)| {
                let value = redline::format_px(*value);
                token_row(
                    format!("design-token-{key}-{name}"),
                    None,
                    name,
                    format!("Copied {name}"),
                    value.clone(),
                    format_token_declaration(group, name, &value),
                    bump,
                    cx,
                )
            })
            .collect();
        groups.push((label, rows));
    }
    groups.retain(|(_, rows)| !rows.is_empty());

    let copy = copy_button(
        "design-copy-root-css",
        tokens::format_all_tokens_css(tokens),
        "Copied all tokens as CSS",
        cx,
    );
    let mut card = section_card_with("Tokens", Some(copy.into_any_element()), bump);
    if groups.is_empty() {
        card = card.child(quiet("This design defines no tokens.", bump));
    }
    for (label, rows) in groups {
        card = card.child(
            col(2.0)
                .child(quiet(label, bump).pb(px(2.0)))
                .children(rows),
        );
    }
    card.into_any_element()
}

/// Facts about a linked Figma file; Akort shows the reference and never downloads it.
pub(super) fn render_external_fig_card(
    artifact: Option<&v1::DesignArtifact>,
    fig: Option<&FigRef>,
    bump: f32,
) -> AnyElement {
    let meta = artifact.and_then(|a| model::external_fig_metadata(a, fig));
    let source = artifact.map(|artifact| match artifact.source.as_ref() {
        Some(v1::design_artifact::Source::ExternalRef(r)) => r.clone(),
        Some(v1::design_artifact::Source::Path(p)) => p.clone(),
        None => "Linked file".to_owned(),
    });
    let mut card = section_card("Figma file", bump)
        .debug_selector(|| "design-external-fig-card".to_owned())
        .child(quiet(
            "Linked for reference. Open it in Figma to see the design.",
            bump,
        ));
    let link = meta
        .as_ref()
        .and_then(|m| m.url.clone())
        .or_else(|| fig.and_then(|f| f.url.clone()));
    let source = meta.as_ref().map(|m| m.source_ref.clone()).or(source);
    let facts = [
        ("Source", source.filter(|s| link.as_ref() != Some(s))),
        (
            "File",
            meta.as_ref()
                .and_then(|m| m.file_key.clone())
                .or_else(|| fig.map(|f| f.file_key.clone())),
        ),
        (
            "Frame",
            meta.as_ref()
                .and_then(|m| m.node_id.clone())
                .or_else(|| fig.and_then(|f| f.node_id.clone())),
        ),
        ("Link", link),
    ];
    for (label, value) in facts {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            card = card.child(fact(label, value, bump));
        }
    }
    card.into_any_element()
}

pub(super) struct Inspected<'a> {
    pub doc: &'a DesignDocument,
    pub artifact: Option<&'a v1::DesignArtifact>,
    pub key: Option<&'a ArtifactCacheKey>,
    pub artboard_id: &'a str,
    pub tree: &'a Arc<FlatLayerList>,
    pub canvas: &'a FlatLayerList,
}

/// `lead` sits above the layer sections, for findings.
pub(super) fn render_inspector_pane(
    session: &DesktopSession,
    inspected: Option<Inspected<'_>>,
    lead: Option<AnyElement>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut pane = col(12.0)
        .id("design-inspector-pane-scroll")
        .flex_shrink(1.0)
        .w(px(RIGHT_PANE_W))
        .min_w(px(RIGHT_PANE_MIN_W))
        .h_full()
        .p(px(12.0))
        .border_l_1()
        .border_color(theme::HAIRLINE)
        .overflow_y_scroll()
        .children(lead);
    let Some(Inspected {
        doc,
        artifact,
        key,
        artboard_id,
        tree,
        canvas,
    }) = inspected
    else {
        return pane.into_any_element();
    };
    let selected_id = cx
        .default_global::<DesignInspectorUiState>()
        .selected_layer_id
        .clone();
    let layer = selected_id.and_then(|id| canvas.rows.iter().find(|row| row.id == id));
    pane = match layer {
        Some(layer) => pane
            .child(render_selected_layer(layer, doc, bump, cx))
            .children(render_spacing(layer, canvas, bump, cx)),
        None => pane.child(section_card("Selected layer", bump).child(quiet(
            "Click a layer in the design or the list to see its size, spacing and CSS.",
            bump,
        ))),
    };
    pane = pane
        .child(layers::render_layer_card(
            session,
            doc,
            artboard_id,
            tree,
            key,
            bump,
            cx,
        ))
        .child(render_tokens(doc, bump, cx));
    if doc.fig.is_some() {
        pane = pane.child(render_external_fig_card(artifact, doc.fig.as_ref(), bump));
    }
    pane.into_any_element()
}
