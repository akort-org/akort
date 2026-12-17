// SPDX-License-Identifier: AGPL-3.0-only
//! Deterministic SVG rendering: document order, fixed attribute order, escaped text, no links or scripts.

use std::fmt::Write as _;

use super::DesignError;
use super::layout::{Bounds, LayerNode, layout_artboard};
use super::model::{Artboard, Design, Layer, Tokens};

const IMAGE_PLACEHOLDER: &str = "#d9d9d9";
const DEFAULT_TEXT_FILL: &str = "#000000";

fn num(v: f64) -> String {
    if v == 0.0 {
        "0".to_owned()
    } else {
        v.to_string()
    }
}

fn esc(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
}

fn resolve<'a>(tokens: &'a Tokens, fill: Option<&'a str>, default: &'a str) -> &'a str {
    match fill {
        None => default,
        Some(value) => match value.strip_prefix('$') {
            Some(name) => tokens.colors.get(name).map_or("none", String::as_str),
            None => value,
        },
    }
}

fn rect(
    out: &mut String,
    id: &str,
    asset: Option<&str>,
    b: Bounds,
    radius: Option<f64>,
    fill: &str,
) {
    out.push_str("<rect data-id=\"");
    esc(out, id);
    out.push('"');
    if let Some(asset) = asset {
        out.push_str(" data-asset=\"");
        esc(out, asset);
        out.push('"');
    }
    let _ = write!(
        out,
        " x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"",
        num(b.x),
        num(b.y),
        num(b.width),
        num(b.height)
    );
    if let Some(r) = radius {
        let _ = write!(out, " rx=\"{}\"", num(r));
    }
    out.push_str(" fill=\"");
    esc(out, fill);
    out.push_str("\"/>\n");
}

fn layers(out: &mut String, tokens: &Tokens, layers_: &[Layer], nodes: &[LayerNode]) {
    for (layer, node) in layers_.iter().zip(nodes) {
        let b = node.bounds;
        match layer {
            Layer::Frame(f) => {
                rect(
                    out,
                    &f.id,
                    None,
                    b,
                    f.radius,
                    resolve(tokens, f.fill.as_deref(), "none"),
                );
                layers(out, tokens, &f.children, &node.children);
            }
            Layer::Rect(r) => rect(
                out,
                &r.id,
                None,
                b,
                r.radius,
                resolve(tokens, r.fill.as_deref(), "none"),
            ),
            Layer::Image(i) => rect(out, &i.id, Some(&i.asset), b, None, IMAGE_PLACEHOLDER),
            Layer::Text(t) => {
                out.push_str("<text data-id=\"");
                esc(out, &t.id);
                let _ = write!(
                    out,
                    "\" x=\"{}\" y=\"{}\" font-size=\"{}\" font-family=\"sans-serif\" fill=\"",
                    num(b.x),
                    num(b.y + t.font_size),
                    num(t.font_size)
                );
                esc(out, resolve(tokens, t.fill.as_deref(), DEFAULT_TEXT_FILL));
                out.push_str("\">");
                esc(out, &t.text);
                out.push_str("</text>\n");
            }
        }
    }
}

fn union(a: Bounds, b: Bounds) -> Bounds {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Bounds {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

/// Renders one artboard (by id) or all artboards as a single standalone SVG. The same document always
/// yields the same bytes. Output contains only `svg`, `rect` and `text` elements with escaped attributes
/// and text: no scripts, no `href`, no `foreignObject`; images become placeholders.
pub fn render_svg(doc: &Design, artboard: Option<&str>) -> Result<String, DesignError> {
    let boards: Vec<&Artboard> =
        match artboard {
            Some(id) => vec![doc.artboards.iter().find(|b| b.id == id).ok_or_else(|| {
                DesignError::Invalid {
                    at: id.to_owned(),
                    reason: "unknown artboard".to_owned(),
                }
            })?],
            None => doc.artboards.iter().collect(),
        };
    let nodes: Vec<LayerNode> = boards.iter().map(|b| layout_artboard(b)).collect();
    let canvas = nodes
        .iter()
        .map(|n| n.bounds)
        .reduce(union)
        .ok_or_else(|| DesignError::Invalid {
            at: "artboards".to_owned(),
            reason: "nothing to render".to_owned(),
        })?;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"{} {} {w} {h}\">",
        num(canvas.x),
        num(canvas.y),
        w = num(canvas.width),
        h = num(canvas.height)
    );
    for (board, node) in boards.iter().zip(&nodes) {
        rect(
            &mut out,
            &board.id,
            None,
            node.bounds,
            None,
            resolve(&doc.tokens, board.fill.as_deref(), "none"),
        );
        layers(&mut out, &doc.tokens, &board.children, &node.children);
    }
    out.push_str("</svg>\n");
    Ok(out)
}
