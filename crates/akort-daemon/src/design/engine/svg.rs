// SPDX-License-Identifier: AGPL-3.0-only
//! Deterministic SVG rendering: document order, fixed attribute order, escaped text, no links or scripts.
//! The raster variant draws text as glyph paths so PNGs show it without loading fonts.

use std::fmt;

use super::glyphs::{count_visible_segments, has_visible_segments, write_text_path};
use super::layout::{Bounds, LayerNode, try_layout_artboard};
use super::model::{Artboard, Design, Layer, Tokens};
use super::png::raster_size;
use super::{
    DesignError, MAX_RENDER_GLYPH_SEGMENTS, MAX_RENDER_PAINT_PIXELS, MAX_RENDER_SVG_BYTES,
};

const IMAGE_PLACEHOLDER: &str = "#d9d9d9";
const DEFAULT_TEXT_FILL: &str = "#000000";

pub(super) fn num(v: f64) -> Result<String, DesignError> {
    if !v.is_finite() {
        return Err(DesignError::Invalid {
            at: "svg".to_owned(),
            reason: "non-finite number".to_owned(),
        });
    }
    Ok(if v == 0.0 {
        "0".to_owned()
    } else {
        v.to_string()
    })
}

/// SVG output that rejects any append which would take it past `limit`, so it never grows beyond it.
pub(super) struct SvgBuf {
    buf: String,
    limit: usize,
}

impl SvgBuf {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            buf: String::new(),
            limit,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(super) fn push(&mut self, s: &str) -> Result<(), DesignError> {
        let need = self.buf.len().saturating_add(s.len());
        if need > self.limit {
            return Err(DesignError::Limit {
                what: "render_svg_bytes",
                limit: self.limit,
            });
        }
        if need > self.buf.capacity() {
            // Amortized doubling, but never past `limit`, so capacity stays within the budget too.
            let target = need
                .max(self.buf.capacity().saturating_mul(2))
                .min(self.limit);
            self.buf.reserve_exact(target - self.buf.len());
        }
        self.buf.push_str(s);
        Ok(())
    }

    pub(super) fn fmt(&mut self, args: fmt::Arguments<'_>) -> Result<(), DesignError> {
        fmt::Write::write_fmt(self, args).map_err(|_| DesignError::Limit {
            what: "render_svg_bytes",
            limit: self.limit,
        })
    }

    fn truncate(&mut self, len: usize) {
        self.buf.truncate(len);
    }

    pub(super) fn into_string(self) -> String {
        self.buf
    }
}

impl fmt::Write for SvgBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push(s).map_err(|_| fmt::Error)
    }
}

fn esc(out: &mut SvgBuf, s: &str) -> Result<(), DesignError> {
    let mut rest = s;
    while let Some(i) = rest.find(['&', '<', '>', '"', '\'']) {
        out.push(&rest[..i])?;
        out.push(match rest.as_bytes()[i] {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => "&apos;",
        })?;
        rest = &rest[i + 1..];
    }
    out.push(rest)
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
    out: &mut SvgBuf,
    id: &str,
    asset: Option<&str>,
    b: Bounds,
    radius: Option<f64>,
    fill: &str,
) -> Result<(), DesignError> {
    out.push("<rect data-id=\"")?;
    esc(out, id)?;
    out.push("\"")?;
    if let Some(asset) = asset {
        out.push(" data-asset=\"")?;
        esc(out, asset)?;
        out.push("\"")?;
    }
    out.fmt(format_args!(
        " x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"",
        num(b.x)?,
        num(b.y)?,
        num(b.width)?,
        num(b.height)?
    ))?;
    if let Some(r) = radius {
        out.fmt(format_args!(" rx=\"{}\"", num(r)?))?;
    }
    out.push(" fill=\"")?;
    esc(out, fill)?;
    out.push("\"/>\n")
}

#[derive(Clone, Copy)]
enum Mode {
    Semantic,
    Raster { canvas: Bounds },
}

fn layers(
    out: &mut SvgBuf,
    tokens: &Tokens,
    mode: Mode,
    layers_: &[Layer],
    nodes: &[LayerNode],
) -> Result<(), DesignError> {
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
                )?;
                layers(out, tokens, mode, &f.children, &node.children)?;
            }
            Layer::Rect(r) => rect(
                out,
                &r.id,
                None,
                b,
                r.radius,
                resolve(tokens, r.fill.as_deref(), "none"),
            )?,
            Layer::Image(i) => rect(out, &i.id, Some(&i.asset), b, None, IMAGE_PLACEHOLDER)?,
            Layer::Text(t) => {
                let fill = resolve(tokens, t.fill.as_deref(), DEFAULT_TEXT_FILL);
                match mode {
                    Mode::Semantic => {
                        out.push("<text data-id=\"")?;
                        esc(out, &t.id)?;
                        out.fmt(format_args!(
                            "\" x=\"{}\" y=\"{}\" font-size=\"{}\" font-family=\"sans-serif\" fill=\"",
                            num(b.x)?,
                            num(b.y + t.font_size)?,
                            num(t.font_size)?
                        ))?;
                        esc(out, fill)?;
                        out.push("\">")?;
                        esc(out, &t.text)?;
                        out.push("</text>\n")?;
                    }
                    Mode::Raster { canvas } => {
                        glyph_path(out, &t.id, &t.text, t.font_size, b, canvas, fill)?
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn glyph_path(
    out: &mut SvgBuf,
    id: &str,
    text: &str,
    font_size: f64,
    b: Bounds,
    canvas: Bounds,
    fill: &str,
) -> Result<(), DesignError> {
    if !has_visible_segments(text, b, font_size, canvas) {
        return Ok(());
    }
    let element = out.len();
    out.push("<path data-id=\"")?;
    esc(out, id)?;
    out.push("\" d=\"")?;
    let d = out.len();
    write_text_path(out, text, b, font_size, canvas)?;
    if out.len() == d {
        out.truncate(element);
        return Ok(());
    }
    out.push("\" fill=\"")?;
    esc(out, fill)?;
    out.push("\"/>\n")
}

// Extents are measured from the minimum origin so coincident boards never pick up rounding slack.
fn canvas_bounds(nodes: &[LayerNode]) -> Result<Bounds, DesignError> {
    if nodes.is_empty() {
        return Err(DesignError::Invalid {
            at: "artboards".to_owned(),
            reason: "nothing to render".to_owned(),
        });
    }
    let min_x = nodes
        .iter()
        .map(|n| n.bounds.x)
        .fold(f64::INFINITY, f64::min);
    let min_y = nodes
        .iter()
        .map(|n| n.bounds.y)
        .fold(f64::INFINITY, f64::min);
    let width = nodes
        .iter()
        .map(|n| (n.bounds.x - min_x) + n.bounds.width)
        .fold(0.0_f64, f64::max);
    let height = nodes
        .iter()
        .map(|n| (n.bounds.y - min_y) + n.bounds.height)
        .fold(0.0_f64, f64::max);
    let finite = [min_x, min_y, width, height].iter().all(|v| v.is_finite());
    if !finite || width <= 0.0 || height <= 0.0 {
        return Err(DesignError::Invalid {
            at: "artboards".to_owned(),
            reason: "canvas must be finite with positive size".to_owned(),
        });
    }
    Ok(Bounds {
        x: min_x,
        y: min_y,
        width,
        height,
    })
}

struct Prepared<'a> {
    boards: Vec<&'a Artboard>,
    nodes: Vec<LayerNode>,
    canvas: Bounds,
}

fn prepare<'a>(doc: &'a Design, artboard: Option<&str>) -> Result<Prepared<'a>, DesignError> {
    super::validate::validate(doc)?;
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
    let nodes = boards
        .iter()
        .map(|b| try_layout_artboard(b))
        .collect::<Result<Vec<LayerNode>, _>>()?;
    let canvas = canvas_bounds(&nodes)?;
    Ok(Prepared {
        boards,
        nodes,
        canvas,
    })
}

fn emit(doc: &Design, p: &Prepared<'_>, mode: Mode) -> Result<String, DesignError> {
    emit_bounded(
        doc,
        p,
        mode,
        match mode {
            Mode::Semantic => usize::MAX,
            Mode::Raster { .. } => MAX_RENDER_SVG_BYTES,
        },
    )
}

fn emit_bounded(
    doc: &Design,
    p: &Prepared<'_>,
    mode: Mode,
    limit: usize,
) -> Result<String, DesignError> {
    let canvas = p.canvas;
    let mut out = SvgBuf::new(limit);
    out.fmt(format_args!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"{} {} {w} {h}\">\n",
        num(canvas.x)?,
        num(canvas.y)?,
        w = num(canvas.width)?,
        h = num(canvas.height)?
    ))?;
    let clip = matches!(mode, Mode::Raster { .. })
        && (canvas.width.fract() != 0.0 || canvas.height.fract() != 0.0);
    if clip {
        out.fmt(format_args!(
            "<defs><clipPath id=\"akort-vp\"><rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\"/></clipPath></defs><g clip-path=\"url(#akort-vp)\">\n",
            num(canvas.x)?,
            num(canvas.y)?,
            num(canvas.width)?,
            num(canvas.height)?
        ))?;
    }
    for (board, node) in p.boards.iter().zip(&p.nodes) {
        rect(
            &mut out,
            &board.id,
            None,
            node.bounds,
            None,
            resolve(&doc.tokens, board.fill.as_deref(), "none"),
        )?;
        layers(&mut out, &doc.tokens, mode, &board.children, &node.children)?;
    }
    if clip {
        out.push("</g>\n")?;
    }
    out.push("</svg>\n")?;
    Ok(out.into_string())
}

/// Renders one artboard (by id) or all artboards as a single standalone SVG. The same document always
/// yields the same bytes. Output contains only `svg`, `rect` and `text` elements with escaped attributes
/// and text: no scripts, no `href`, no `foreignObject`; images become placeholders.
pub fn render_svg(doc: &Design, artboard: Option<&str>) -> Result<String, DesignError> {
    let prepared = prepare(doc, artboard)?;
    emit(doc, &prepared, Mode::Semantic)
}

/// The SVG `render_png` rasterizes: text as glyph paths, clipped to the canvas it covers.
pub(super) struct RasterSvg {
    pub svg: String,
    pub canvas: Bounds,
}

/// Like [`render_svg`], but checks every raster budget before emitting a byte: canvas dimension and
/// area, cumulative viewport-clipped paint area, then visible glyph segments; emission itself stops at
/// [`MAX_RENDER_SVG_BYTES`]. Text becomes deterministic glyph paths in z-order.
pub(super) fn render_svg_for_raster(
    doc: &Design,
    artboard: Option<&str>,
) -> Result<RasterSvg, DesignError> {
    let prepared = prepare(doc, artboard)?;
    let canvas = prepared.canvas;
    raster_size(canvas)?;
    paint_pixels(&prepared)?;
    glyph_segments(&prepared)?;
    let svg = emit(doc, &prepared, Mode::Raster { canvas })?;
    Ok(RasterSvg { svg, canvas })
}

/// Cumulative viewport-clipped area of every painted primitive, failing as soon as it passes the budget.
fn paint_pixels(p: &Prepared<'_>) -> Result<u64, DesignError> {
    let mut total = 0;
    for (board, node) in p.boards.iter().zip(&p.nodes) {
        if board.fill.is_some() {
            add_paint(&mut total, node.bounds, p.canvas)?;
        }
        paint(&mut total, &board.children, &node.children, p.canvas)?;
    }
    Ok(total)
}

fn add_paint(total: &mut u64, b: Bounds, canvas: Bounds) -> Result<(), DesignError> {
    let (ix0, iy0) = (b.x.max(canvas.x), b.y.max(canvas.y));
    let ix1 = (b.x + b.width).min(canvas.x + canvas.width);
    let iy1 = (b.y + b.height).min(canvas.y + canvas.height);
    if ix1 > ix0 && iy1 > iy0 {
        let w = ((ix1 - canvas.x).ceil() - (ix0 - canvas.x).floor()).max(0.0) as u64;
        let h = ((iy1 - canvas.y).ceil() - (iy0 - canvas.y).floor()).max(0.0) as u64;
        *total = total.saturating_add(w.saturating_mul(h));
    }
    if *total > MAX_RENDER_PAINT_PIXELS {
        return Err(DesignError::Limit {
            what: "render_paint_pixels",
            limit: MAX_RENDER_PAINT_PIXELS as usize,
        });
    }
    Ok(())
}

fn paint(
    total: &mut u64,
    layers_: &[Layer],
    nodes: &[LayerNode],
    canvas: Bounds,
) -> Result<(), DesignError> {
    for (layer, node) in layers_.iter().zip(nodes) {
        let painted = match layer {
            Layer::Frame(f) => {
                if f.fill.is_some() {
                    add_paint(total, node.bounds, canvas)?;
                }
                paint(total, &f.children, &node.children, canvas)?;
                false
            }
            Layer::Rect(r) => r.fill.is_some(),
            Layer::Image(_) => true,
            Layer::Text(t) => !t.text.is_empty(),
        };
        if painted {
            add_paint(total, node.bounds, canvas)?;
        }
    }
    Ok(())
}

/// Total glyph subpaths the raster SVG will contain, failing as soon as it passes the budget.
fn glyph_segments(p: &Prepared<'_>) -> Result<usize, DesignError> {
    let mut total = 0;
    for (board, node) in p.boards.iter().zip(&p.nodes) {
        segments(&mut total, &board.children, &node.children, p.canvas)?;
    }
    Ok(total)
}

fn segments(
    total: &mut usize,
    layers_: &[Layer],
    nodes: &[LayerNode],
    canvas: Bounds,
) -> Result<(), DesignError> {
    for (layer, node) in layers_.iter().zip(nodes) {
        match layer {
            Layer::Frame(f) => segments(total, &f.children, &node.children, canvas)?,
            Layer::Text(t) => {
                let n = count_visible_segments(&t.text, node.bounds, t.font_size, canvas);
                *total = total.saturating_add(n);
                if *total > MAX_RENDER_GLYPH_SEGMENTS {
                    return Err(DesignError::Limit {
                        what: "render_glyph_segments",
                        limit: MAX_RENDER_GLYPH_SEGMENTS,
                    });
                }
            }
            Layer::Rect(_) | Layer::Image(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::design::engine::parse_design;

    fn parse(value: &Value) -> Design {
        parse_design(&serde_json::to_vec(value).expect("json")).expect("valid")
    }

    #[test]
    fn output_is_deterministic() {
        let value = json!({"schema_version": 1, "tokens": {"colors": {"brand": "#123456"}},
            "artboards": [{"id": "b", "width": 40.5, "height": 30, "layout": "row", "gap": 1.5, "fill": "$brand",
                "children": [{"type": "rect", "id": "r", "width": 3.3, "height": 2}, {"type": "text", "id": "t", "text": "x&y", "font_size": 7}]}]});
        let first = render_svg(&parse(&value), None).expect("render");
        for _ in 0..8 {
            assert_eq!(render_svg(&parse(&value), None).expect("render"), first);
        }
        assert!(first.contains("x=\"4.8\""), "{first}");
        assert!(first.contains("fill=\"#123456\""), "{first}");
    }

    #[test]
    fn multiple_artboards_share_a_union_view_box() {
        let doc = parse(&json!({"schema_version": 1, "artboards": [
            {"id": "a", "x": -20, "y": 10, "width": 30, "height": 40},
            {"id": "b", "x": 50, "y": -5, "width": 10, "height": 10}
        ]}));
        let (svg, canvas) = (
            render_svg(&doc, None).expect("render"),
            prepare(&doc, None).expect("prepare").canvas,
        );
        assert_eq!(
            canvas,
            Bounds {
                x: -20.0,
                y: -5.0,
                width: 80.0,
                height: 55.0
            }
        );
        assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"80\" height=\"55\" viewBox=\"-20 -5 80 55\">\n"), "{svg}");
        let (single, canvas) = (
            render_svg(&doc, Some("b")).expect("render"),
            prepare(&doc, Some("b")).expect("prepare").canvas,
        );
        assert_eq!(
            canvas,
            Bounds {
                x: 50.0,
                y: -5.0,
                width: 10.0,
                height: 10.0
            }
        );
        assert!(!single.contains("data-id=\"a\""), "{single}");
    }

    #[test]
    fn negative_coordinates_render_verbatim() {
        let doc = parse(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "x": -100, "y": -60, "width": 50, "height": 50,
            "children": [{"type": "rect", "id": "r", "x": 10, "y": 5, "width": 4, "height": 4}]}]}),
        );
        let svg = render_svg(&doc, None).expect("render");
        assert!(svg.contains("viewBox=\"-100 -60 50 50\""), "{svg}");
        assert!(
            svg.contains(
                "<rect data-id=\"r\" x=\"-90\" y=\"-55\" width=\"4\" height=\"4\" fill=\"none\"/>"
            ),
            "{svg}"
        );
    }

    #[test]
    fn negative_zero_and_non_finite_numbers_are_handled() {
        assert_eq!(num(-0.0).expect("finite"), "0");
        assert_eq!(num(0.0).expect("finite"), "0");
        assert_eq!(num(-1.5).expect("finite"), "-1.5");
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(num(bad), Err(DesignError::Invalid { .. })));
        }
        let doc = parse(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "x": -10, "y": -10, "width": 20, "height": 20,
            "children": [{"type": "rect", "id": "r", "x": 10, "y": 10, "width": 1, "height": 1}]}]}),
        );
        let svg = render_svg(&doc, None).expect("render");
        assert!(svg.contains("x=\"0\" y=\"0\" width=\"1\""), "{svg}");
        assert!(!svg.contains("-0"), "{svg}");
    }

    #[test]
    fn unvalidated_non_finite_geometry_is_rejected() {
        let mut doc = parse(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 20, "height": 20}]}),
        );
        doc.artboards[0].width = f64::INFINITY;
        assert!(matches!(
            render_svg(&doc, None),
            Err(DesignError::Invalid { .. })
        ));
        doc.artboards[0].width = 0.0;
        assert!(matches!(
            render_svg(&doc, None),
            Err(DesignError::Invalid { .. })
        ));
    }

    fn raster(value: &Value) -> String {
        render_svg_for_raster(&parse(value), None)
            .expect("render")
            .svg
    }

    #[test]
    fn coincident_boards_far_from_the_origin_keep_an_exact_canvas() {
        let doc = parse(&json!({"schema_version": 1, "artboards": [
            {"id": "a", "x": 2048.1, "width": 2048, "height": 2048},
            {"id": "c", "x": 2048.1, "width": 2048, "height": 2048}
        ]}));
        assert_eq!(
            prepare(&doc, None).expect("prepare").canvas,
            Bounds {
                x: 2048.1,
                y: 0.0,
                width: 2048.0,
                height: 2048.0
            }
        );
    }

    #[test]
    fn raster_text_is_glyph_paths_in_painter_order() {
        let svg = raster(
            &json!({"schema_version": 1, "tokens": {"colors": {"ink": "#11223380"}},
            "artboards": [{"id": "b", "width": 40, "height": 20,
                "children": [
                    {"type": "text", "id": "t", "x": 1, "y": 1, "text": "-", "font_size": 10, "fill": "$ink"},
                    {"type": "rect", "id": "cover", "width": 40, "height": 20, "fill": "#ffffff"}
                ]}]}),
        );
        let path = "<path data-id=\"t\" d=\"M1 6.5h5v1h-5z\" fill=\"#11223380\"/>\n";
        let text = svg.find(path).unwrap_or_else(|| panic!("{svg}"));
        let cover = svg.find("data-id=\"cover\"").expect("cover rect");
        assert!(text < cover, "{svg}");
        assert!(!svg.contains("<text"), "{svg}");
        assert!(
            !svg.contains("clip-path"),
            "integer canvas needs no clip: {svg}"
        );
    }

    #[test]
    fn raster_text_outside_the_canvas_emits_nothing() {
        let long = "W".repeat(4096);
        let below = raster(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 10, "height": 10,
            "children": [{"type": "text", "id": "t", "y": 50, "text": long, "font_size": 10}]}]}),
        );
        assert!(!below.contains("<path"), "{below}");
        let wide = raster(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 10, "height": 10,
            "children": [{"type": "text", "id": "t", "text": long, "font_size": 10}]}]}),
        );
        let mut first_two = SvgBuf::new(usize::MAX);
        let canvas = Bounds {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        write_text_path(&mut first_two, "WW", canvas, 10.0, canvas).expect("path");
        let first_two = first_two.into_string();
        assert!(wide.contains(&format!(" d=\"{first_two}\"")), "{wide}");
        assert!(wide.len() < 2048, "{} bytes", wide.len());
    }

    #[test]
    fn glyph_path_with_no_visible_segments_leaves_a_full_buffer_unchanged() {
        let canvas = Bounds {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        let inside = Bounds {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        let off_canvas = Bounds {
            x: 500.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        let head = "<path data-id=\"empty-id\" d=\"";
        let cases = [
            ("", inside),
            ("   ", inside),
            ("\u{00A0}\u{00A0}", inside),
            ("\u{2003}", inside),
            ("visible text", off_canvas),
            ("漢字", off_canvas),
        ];
        for (text, b) in cases {
            for remaining in [0, head.len() - 1] {
                let limit = 100 + remaining;
                let mut out = SvgBuf::new(limit);
                let prefix = "x".repeat(100);
                out.push(&prefix).expect("prefix fits");
                glyph_path(&mut out, "empty-id", text, 10.0, b, canvas, "#000000")
                    .unwrap_or_else(|e| panic!("{text:?}, remaining {remaining}: {e:?}"));
                assert_eq!(out.len(), 100, "{text:?}, remaining {remaining}");
                assert_eq!(out.into_string(), prefix);
            }
        }
        let mut out = SvgBuf::new(head.len() - 1);
        assert!(matches!(
            glyph_path(&mut out, "id", "A", 10.0, inside, canvas, "#000000"),
            Err(DesignError::Limit {
                what: "render_svg_bytes",
                ..
            })
        ));
    }

    #[test]
    fn trailing_empty_text_layers_fit_a_raster_svg_at_the_exact_byte_ceiling() {
        let mut base = json!({"schema_version": 1, "artboards": [{"id": "b", "width": 10, "height": 10,
            "children": [{"type": "rect", "id": "r", "width": 4, "height": 4, "fill": "#000000"}]}]});
        let doc = parse(&base);
        let prepared = prepare(&doc, None).expect("prepare");
        let canvas = prepared.canvas;
        let base_svg = emit_bounded(
            &doc,
            &prepared,
            Mode::Raster { canvas },
            MAX_RENDER_SVG_BYTES,
        )
        .expect("base svg");
        let limit = base_svg.len();
        let long_id = |i: usize| format!("{}{i}", "e".repeat(60));
        base["artboards"][0]["children"]
            .as_array_mut()
            .expect("children")
            .extend([
                json!({"type": "text", "id": long_id(1), "text": "", "font_size": 10}),
                json!({"type": "text", "id": long_id(2), "text": "   ", "font_size": 10}),
                json!({"type": "text", "id": long_id(3), "text": "\u{00A0}\u{00A0}", "font_size": 10}),
                json!({"type": "text", "id": long_id(4), "x": 500, "text": "visible", "font_size": 10}),
            ]);
        let with_empty = parse(&base);
        let p = prepare(&with_empty, None).expect("prepare");
        assert_eq!(
            emit_bounded(&with_empty, &p, Mode::Raster { canvas: p.canvas }, limit)
                .expect("exact ceiling ignores empty text"),
            base_svg
        );
    }

    #[test]
    fn raster_svg_near_the_byte_ceiling_ignores_trailing_empty_text_layers() {
        let base_value = |n: usize| {
            json!({"schema_version": 1, "artboards": [{"id": "b", "width": 1, "height": 1,
                "children": [{"type": "text", "id": "t", "text": "#".repeat(n), "font_size": 1e-300}]}]})
        };
        let (mut lo, mut hi) = (0_usize, 2730_usize);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if render_svg_for_raster(&parse(&base_value(mid)), None).is_ok() {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let n = lo.max(1);
        let base = parse(&base_value(n));
        let base_svg = render_svg_for_raster(&base, None).expect("base fits").svg;
        let long_id = |i: usize| format!("{}{i}", "e".repeat(60));
        let mut with_empty = base_value(n);
        with_empty["artboards"][0]["children"]
            .as_array_mut()
            .expect("children")
            .extend([
                json!({"type": "text", "id": long_id(1), "text": "", "font_size": 10}),
                json!({"type": "text", "id": long_id(2), "text": " ", "font_size": 10}),
                json!({"type": "text", "id": long_id(3), "x": 50, "text": "off", "font_size": 10}),
            ]);
        let with_empty = parse(&with_empty);
        assert_eq!(
            render_svg_for_raster(&with_empty, None)
                .expect("trailing empty text fits")
                .svg,
            base_svg
        );
    }

    #[test]
    fn fractional_raster_canvases_are_clipped_to_the_view_box() {
        let svg = raster(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "x": 0.5, "width": 1.1, "height": 2}]}),
        );
        assert!(svg.contains("<defs><clipPath id=\"akort-vp\"><rect x=\"0.5\" y=\"0\" width=\"1.1\" height=\"2\"/></clipPath></defs><g clip-path=\"url(#akort-vp)\">\n"), "{svg}");
        assert!(svg.ends_with("</g>\n</svg>\n"), "{svg}");
    }

    #[test]
    fn paint_pixels_sum_clipped_painted_primitives_only() {
        let doc = parse(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 10, "height": 10, "fill": "#fff",
            "children": [
                {"type": "rect", "id": "unfilled", "width": 10, "height": 10},
                {"type": "rect", "id": "half_off", "x": 5, "y": 0, "width": 10, "height": 2, "fill": "#000"},
                {"type": "frame", "id": "f", "x": -100, "width": 5, "height": 5,
                 "children": [{"type": "image", "id": "i", "x": 99, "width": 3.2, "height": 1, "asset": "a.png"}]},
                {"type": "text", "id": "empty", "text": "", "font_size": 10},
                {"type": "text", "id": "t", "x": 0, "y": 9, "text": "ab", "font_size": 1}
            ]}]}),
        );
        let prepared = prepare(&doc, None).expect("prepare");
        assert_eq!(
            paint_pixels(&prepared).expect("within budget"),
            100 + 10 + 3 + 2
        );
    }

    #[test]
    fn fractional_paint_charges_every_touched_pixel() {
        let one = |x: f64, y: f64, width: f64, height: f64| {
            let mut total = 0;
            let canvas = Bounds {
                x: 0.0,
                y: 0.0,
                width: 2048.0,
                height: 2048.0,
            };
            add_paint(
                &mut total,
                Bounds {
                    x,
                    y,
                    width,
                    height,
                },
                canvas,
            )
            .expect("within budget");
            total
        };
        assert_eq!(one(0.5, 0.5, 1.0, 1.0), 4);
        assert_eq!(one(0.0, 0.0, 1.0, 1.0), 1);
        assert_eq!(one(0.0, 0.0, 2048.0, 2048.0), 4_194_304);
        let mut total = 0;
        add_paint(
            &mut total,
            Bounds {
                x: 10.25,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            Bounds {
                x: 0.5,
                y: 0.0,
                width: 20.0,
                height: 2.0,
            },
        )
        .expect("within budget");
        assert_eq!(total, 2, "pixel grid is anchored at the canvas origin");
    }

    fn dense_text(rows: usize, cols: usize) -> Value {
        let line = "#".repeat(cols);
        let children: Vec<Value> = (0..rows)
            .map(|r| {
                json!({"type": "text", "id": format!("t{r}"), "x": 0, "y": r as f64 * 0.12,
                "text": line, "font_size": 0.1})
            })
            .collect();
        json!({"schema_version": 1, "artboards": [{"id": "b", "width": 100, "height": 20, "children": children}]})
    }

    #[test]
    fn glyph_segment_budget_rejects_dense_text_before_emitting_paths() {
        let segments_per_row = 1666 * 12;
        let over = parse(&dense_text(2, 1666));
        let prepared = prepare(&over, None).expect("prepare");
        assert!(paint_pixels(&prepared).expect("paint is tiny") < 1_000);
        assert_eq!(
            render_svg_for_raster(&over, None).map(|r| r.svg.len()),
            Err(DesignError::Limit {
                what: "render_glyph_segments",
                limit: MAX_RENDER_GLYPH_SEGMENTS
            })
        );
        let under = parse(&dense_text(1, 1666));
        assert_eq!(
            glyph_segments(&prepare(&under, None).expect("prepare")).expect("within budget"),
            segments_per_row
        );
        let svg = render_svg_for_raster(&under, None).expect("render").svg;
        assert_eq!(svg.matches('M').count(), segments_per_row);
    }

    #[test]
    fn svg_buffer_rejects_any_append_past_its_limit() {
        let mut out = SvgBuf::new(4);
        out.push("ab").expect("fits");
        assert_eq!(
            out.push("abc"),
            Err(DesignError::Limit {
                what: "render_svg_bytes",
                limit: 4
            })
        );
        assert_eq!(out.len(), 2, "rejected append writes nothing");
        assert!(out.fmt(format_args!("{}", 123)).is_err());
        out.fmt(format_args!("{}", 12)).expect("fits exactly");
        assert_eq!(out.into_string(), "ab12");
        let limit = 1000;
        let mut out = SvgBuf::new(limit);
        while out.push("0123456789abc").is_ok() {}
        assert!(
            out.len() <= limit && out.buf.capacity() <= limit,
            "{}",
            out.buf.capacity()
        );
    }

    fn tiny_text(text: &str) -> Value {
        json!({"schema_version": 1, "artboards": [{"id": "b", "width": 1, "height": 1,
            "children": [{"type": "text", "id": "t", "text": text, "font_size": 1e-300}]}]})
    }

    #[test]
    fn svg_byte_budget_stops_a_text_layer_mid_path_in_raster_mode_only() {
        let doc = parse(&tiny_text(&"#".repeat(2730)));
        let prepared = prepare(&doc, None).expect("prepare");
        assert!(
            glyph_segments(&prepared).expect("within segment budget") <= MAX_RENDER_GLYPH_SEGMENTS
        );
        let started = std::time::Instant::now();
        assert_eq!(
            render_svg_for_raster(&doc, None).map(|r| r.svg.len()),
            Err(DesignError::Limit {
                what: "render_svg_bytes",
                limit: MAX_RENDER_SVG_BYTES
            })
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(
            render_svg(&doc, None)
                .expect("semantic svg is unbounded")
                .contains("<text")
        );
        let small = render_svg_for_raster(&parse(&tiny_text("#")), None).expect("one glyph fits");
        assert!(small.svg.ends_with("</svg>\n"), "{}", small.svg);
    }

    #[test]
    fn invalid_documents_are_rejected_before_rendering() {
        let mut doc = parse(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 10, "height": 10,
            "children": [{"type": "text", "id": "t", "text": "ok", "font_size": 10}]}]}),
        );
        let Layer::Text(t) = &mut doc.artboards[0].children[0] else {
            panic!("text layer");
        };
        t.text = "\u{FFFE}".to_owned();
        assert!(matches!(
            render_svg(&doc, None),
            Err(DesignError::Invalid { .. })
        ));
        assert!(matches!(
            render_svg_for_raster(&doc, None),
            Err(DesignError::Invalid { .. })
        ));
    }
}
