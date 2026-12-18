// SPDX-License-Identifier: AGPL-3.0-only
//! PNG attached-asset validation and deterministic rasterization of the raster SVG through resvg.
//! resvg is built without default features: no font probing, no image decoding, no file or network access.

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree};

use super::layout::Bounds;
use super::model::Design;
use super::{
    DesignError, MAX_PNG_BYTES, MAX_PNG_DIMENSION, MAX_RENDER_DIMENSION, MAX_RENDER_PIXELS,
};

const MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
// Signature (8) + chunk length (4) + "IHDR" (4) + payload (13) + CRC (4).
const IHDR_END: usize = 33;

/// Pixel dimensions read from a validated PNG header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngInfo {
    pub width: u32,
    pub height: u32,
}

fn invalid(reason: &str) -> DesignError {
    DesignError::Invalid {
        at: "png".to_owned(),
        reason: reason.to_owned(),
    }
}

/// Validates magic bytes, the leading `IHDR` chunk, the size cap and the dimension cap. It never decodes pixels.
pub fn validate_png_asset(bytes: &[u8]) -> Result<PngInfo, DesignError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(DesignError::TooLarge {
            bytes: bytes.len(),
            limit: MAX_PNG_BYTES,
        });
    }
    if bytes.len() < IHDR_END || bytes[..8] != MAGIC {
        return Err(invalid("not a png"));
    }
    if bytes[8..12] != 13u32.to_be_bytes() || &bytes[12..16] != b"IHDR" {
        return Err(invalid("png must start with an IHDR chunk"));
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err(invalid("png dimensions must be non-zero"));
    }
    if width > MAX_PNG_DIMENSION || height > MAX_PNG_DIMENSION {
        return Err(DesignError::Limit {
            what: "png_dimension",
            limit: MAX_PNG_DIMENSION as usize,
        });
    }
    Ok(PngInfo { width, height })
}

/// Integer pixmap size for a canvas, rejecting any canvas over [`MAX_RENDER_DIMENSION`] or [`MAX_RENDER_PIXELS`].
pub(super) fn raster_size(canvas: Bounds) -> Result<(u32, u32), DesignError> {
    if !(canvas.width.is_finite()
        && canvas.height.is_finite()
        && canvas.width > 0.0
        && canvas.height > 0.0)
    {
        return Err(invalid("canvas must be finite with positive size"));
    }
    let (w_f, h_f) = (canvas.width.ceil(), canvas.height.ceil());
    if w_f > f64::from(MAX_RENDER_DIMENSION) || h_f > f64::from(MAX_RENDER_DIMENSION) {
        return Err(DesignError::Limit {
            what: "render_dimension",
            limit: MAX_RENDER_DIMENSION as usize,
        });
    }
    let (width, height) = (w_f as u32, h_f as u32);
    if u64::from(width) * u64::from(height) > MAX_RENDER_PIXELS {
        return Err(DesignError::Limit {
            what: "render_pixels",
            limit: MAX_RENDER_PIXELS as usize,
        });
    }
    Ok((width, height))
}

fn within_png_cap(bytes: Vec<u8>) -> Result<Vec<u8>, DesignError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(DesignError::TooLarge {
            bytes: bytes.len(),
            limit: MAX_PNG_BYTES,
        });
    }
    Ok(bytes)
}

/// Rasterizes one artboard (by id) or all artboards. Canvas size and cumulative paint area are checked
/// against [`MAX_RENDER_DIMENSION`], [`MAX_RENDER_PIXELS`] and [`MAX_RENDER_PAINT_PIXELS`](super::MAX_RENDER_PAINT_PIXELS) before any SVG
/// or pixel buffer exists, the output never exceeds [`MAX_PNG_BYTES`], and the same document always
/// yields the same bytes. Text is drawn with built-in bitmap glyphs because no fonts are loaded.
pub fn render_png(doc: &Design, artboard: Option<&str>) -> Result<Vec<u8>, DesignError> {
    let raster = super::svg::render_svg_for_raster(doc, artboard)?;
    let (width, height) = raster_size(raster.canvas)?;
    let tree = Tree::from_str(&raster.svg, &Options::default())
        .map_err(|e| invalid(&format!("svg rejected by rasterizer: {e}")))?;
    let mut pixmap =
        Pixmap::new(width, height).ok_or_else(|| invalid("pixmap allocation failed"))?;
    resvg::render(&tree, Transform::identity(), &mut pixmap.as_mut());
    let bytes = pixmap
        .encode_png()
        .map_err(|e| invalid(&format!("png encoding failed: {e}")))?;
    within_png_cap(bytes)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::design::engine::model::Layer;
    use crate::design::engine::{MAX_RENDER_PAINT_PIXELS, parse_design};

    fn doc(value: &Value) -> Design {
        parse_design(&serde_json::to_vec(value).expect("json")).expect("valid")
    }

    fn board(children: Value) -> Design {
        doc(
            &json!({"schema_version": 1, "tokens": {"colors": {"brand": "#00ff00"}},
            "artboards": [{"id": "b", "width": 40, "height": 20, "fill": "#ffffff", "children": children}]}),
        )
    }

    fn pixel(png: &[u8], x: u32, y: u32) -> [u8; 4] {
        let pixmap = Pixmap::decode_png(png).expect("decodes");
        let c = pixmap
            .pixel(x, y)
            .map(|c| c.demultiply())
            .expect("in bounds");
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    #[test]
    fn render_png_emits_a_valid_png_of_the_canvas_size() {
        let png = render_png(&board(json!([])), None).expect("render");
        assert_eq!(
            validate_png_asset(&png).expect("valid"),
            PngInfo {
                width: 40,
                height: 20
            }
        );
        assert_eq!(pixel(&png, 0, 0), [255, 255, 255, 255]);
        let fractional = doc(&json!({"schema_version": 1,
            "artboards": [{"id": "b", "width": 10.2, "height": 3.5, "fill": "#000000"}]}));
        let png = render_png(&fractional, None).expect("render");
        assert_eq!(
            validate_png_asset(&png).expect("valid"),
            PngInfo {
                width: 11,
                height: 4
            }
        );
        assert_eq!(pixel(&png, 9, 2), [0, 0, 0, 255]);
    }

    #[test]
    fn render_png_paints_fills_tokens_radius_alpha_and_placeholders() {
        let png = render_png(
            &board(json!([
                {"type": "rect", "id": "solid", "x": 0, "y": 0, "width": 8, "height": 8, "fill": "#ff0000"},
                {"type": "rect", "id": "token", "x": 10, "y": 0, "width": 8, "height": 8, "fill": "$brand"},
                {"type": "rect", "id": "round", "x": 20, "y": 0, "width": 8, "height": 8, "fill": "#0000ff", "radius": 4},
                {"type": "rect", "id": "alpha", "x": 30, "y": 0, "width": 8, "height": 8, "fill": "#00000080"},
                {"type": "image", "id": "img", "x": 0, "y": 10, "width": 8, "height": 8, "asset": "a.png"}
            ])),
            None,
        )
        .expect("render");
        assert_eq!(pixel(&png, 4, 4), [255, 0, 0, 255]);
        assert_eq!(pixel(&png, 14, 4), [0, 255, 0, 255]);
        assert_eq!(pixel(&png, 24, 4), [0, 0, 255, 255]);
        assert_eq!(
            pixel(&png, 20, 0),
            [255, 255, 255, 255],
            "rounded corner shows background"
        );
        let [r, g, b, a] = pixel(&png, 34, 4);
        assert_eq!(a, 255);
        assert!(
            r == g && g == b && (126..=128).contains(&r),
            "half black over white: {r}"
        );
        assert_eq!(pixel(&png, 4, 14), [0xd9, 0xd9, 0xd9, 255]);
    }

    #[test]
    fn render_png_maps_negative_artboards_onto_the_pixmap() {
        let design = doc(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "x": -50, "y": -30,
            "width": 20, "height": 10, "fill": "#ffffff",
            "children": [{"type": "rect", "id": "r", "x": 10, "y": 0, "width": 10, "height": 10, "fill": "#ff0000"}]}]}),
        );
        let png = render_png(&design, None).expect("render");
        assert_eq!(
            validate_png_asset(&png).expect("valid"),
            PngInfo {
                width: 20,
                height: 10
            }
        );
        assert_eq!(pixel(&png, 5, 5), [255, 255, 255, 255]);
        assert_eq!(pixel(&png, 15, 5), [255, 0, 0, 255]);
    }

    #[test]
    fn render_png_is_byte_identical_across_runs() {
        let design = board(json!([
            {"type": "rect", "id": "r", "x": 1.5, "y": 2.25, "width": 7.3, "height": 5, "fill": "#12345678", "radius": 2},
            {"type": "text", "id": "t", "x": 2, "y": 2, "text": "hello", "font_size": 8}
        ]));
        let first = render_png(&design, None).expect("render");
        for _ in 0..5 {
            assert_eq!(render_png(&design, None).expect("render"), first);
        }
    }

    #[test]
    fn render_png_enforces_dimension_and_pixel_budgets_before_allocating() {
        let one_over = f64::from(MAX_RENDER_DIMENSION) + 0.5;
        let wide = doc(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": one_over, "height": 1}]}),
        );
        assert_eq!(
            render_png(&wide, None),
            Err(DesignError::Limit {
                what: "render_dimension",
                limit: MAX_RENDER_DIMENSION as usize
            })
        );
        let huge = doc(&json!({"schema_version": 1,
            "artboards": [{"id": "b", "width": 1_000_000, "height": 1_000_000}]}));
        assert!(matches!(
            render_png(&huge, None),
            Err(DesignError::Limit {
                what: "render_dimension",
                ..
            })
        ));
        let area = doc(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 4096, "height": 1025}]}),
        );
        assert_eq!(
            render_png(&area, None),
            Err(DesignError::Limit {
                what: "render_pixels",
                limit: MAX_RENDER_PIXELS as usize
            })
        );
        let edge = doc(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 4096, "height": 1024}]}),
        );
        let png = render_png(&edge, None).expect("exactly at budget");
        assert_eq!(
            validate_png_asset(&png).expect("valid"),
            PngInfo {
                width: 4096,
                height: 1024
            }
        );
        let spread = doc(&json!({"schema_version": 1, "artboards": [
            {"id": "a", "x": 0, "y": 0, "width": 1, "height": 1},
            {"id": "c", "x": 5000, "y": 0, "width": 1, "height": 1}
        ]}));
        assert!(matches!(
            render_png(&spread, None),
            Err(DesignError::Limit {
                what: "render_dimension",
                ..
            })
        ));
        assert!(render_png(&spread, Some("c")).is_ok());
    }

    fn header(width: u32, height: u32) -> Vec<u8> {
        let mut png = MAGIC.to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        png
    }

    #[test]
    fn truncated_headers_are_rejected_and_full_ihdr_is_accepted() {
        let full = header(2, 3);
        assert_eq!(full.len(), 33);
        for len in [0, 20, 24, 32] {
            assert!(
                matches!(
                    validate_png_asset(&full[..len]),
                    Err(DesignError::Invalid { .. })
                ),
                "{len} bytes must be rejected"
            );
        }
        assert_eq!(
            validate_png_asset(&full).expect("33-byte header"),
            PngInfo {
                width: 2,
                height: 3
            }
        );
    }

    fn size(png: &[u8]) -> (u32, u32) {
        let info = validate_png_asset(png).expect("valid");
        (info.width, info.height)
    }

    #[test]
    fn render_png_draws_text_with_its_fill_in_painter_order() {
        let blank = render_png(&board(json!([])), None).expect("render");
        let text = board(json!([
            {"type": "text", "id": "t", "x": 0, "y": 0, "text": "-", "font_size": 20, "fill": "#ff0000"}
        ]));
        let png = render_png(&text, None).expect("render");
        assert_ne!(png, blank);
        assert_eq!(pixel(&png, 2, 11), [255, 0, 0, 255], "inside the bar");
        assert_eq!(pixel(&png, 2, 5), [255, 255, 255, 255], "above the bar");
        let translucent = render_png(
            &board(json!([
                {"type": "text", "id": "t", "text": "-", "font_size": 20, "fill": "$brand"},
                {"type": "text", "id": "u", "x": 20, "text": "-", "font_size": 20, "fill": "#00000080"}
            ])),
            None,
        )
        .expect("render");
        assert_eq!(pixel(&translucent, 2, 12), [0, 255, 0, 255]);
        let [r, g, b, a] = pixel(&translucent, 22, 11);
        assert!(
            a == 255 && r == g && g == b && (126..=128).contains(&r),
            "{r}"
        );
        let covered = render_png(
            &board(json!([
                {"type": "text", "id": "t", "text": "-", "font_size": 20, "fill": "#ff0000"},
                {"type": "rect", "id": "cover", "width": 40, "height": 20, "fill": "#0000ff"}
            ])),
            None,
        )
        .expect("render");
        assert_eq!(pixel(&covered, 2, 11), [0, 0, 255, 255]);
    }

    #[test]
    fn render_png_draws_non_ascii_text_as_tofu() {
        let png = render_png(
            &board(json!([{"type": "text", "id": "t", "text": "漢", "font_size": 20, "fill": "#000000"}])),
            None,
        )
        .expect("render");
        assert_eq!(pixel(&png, 4, 5), [0, 0, 0, 255], "top edge");
        assert_eq!(pixel(&png, 0, 9), [0, 0, 0, 255], "left edge");
        assert_eq!(pixel(&png, 4, 9), [255, 255, 255, 255], "hollow middle");
        assert_eq!(pixel(&png, 4, 17), [0, 0, 0, 255], "bottom edge");
    }

    #[test]
    fn render_png_draws_common_non_ascii_text_as_readable_distinct_glyphs() {
        let render = |text: &str| {
            render_png(
                &board(json!([{"type": "text", "id": "t", "text": text, "font_size": 20, "fill": "#000000"}])),
                None,
            )
            .expect("render")
        };
        for text in [
            "Café — €12",
            "Türkçe: ğüşöçıİ",
            "naïve résumé",
            "“quote” · • …",
            "→ ✓ × ± °",
            "Привет",
            "Ωπ",
        ] {
            let png = render(text);
            assert_eq!(png, render(text), "{text:?} is deterministic");
            let tofu: String = std::iter::repeat_n('\u{FFFD}', text.chars().count()).collect();
            assert_ne!(png, render(&tofu), "{text:?} must not render as tofu");
        }
        let blank = render("");
        for whitespace in [" ", "\u{00A0}", "\u{2003}"] {
            assert_eq!(render(whitespace), blank, "{whitespace:?} is invisible");
        }
    }

    #[test]
    fn render_png_rejects_overdraw_past_the_paint_budget() {
        let side = 2048;
        let layers = |n: usize| -> Value {
            (0..n)
                .map(|i| json!({"type": "rect", "id": format!("r{i}"), "width": side, "height": side, "fill": "#ff000008"}))
                .collect()
        };
        let over = doc(&json!({"schema_version": 1,
            "artboards": [{"id": "b", "width": side, "height": side, "children": layers(100)}]}));
        assert_eq!(
            render_png(&over, None),
            Err(DesignError::Limit {
                what: "render_paint_pixels",
                limit: MAX_RENDER_PAINT_PIXELS as usize
            })
        );
        let at_limit = doc(&json!({"schema_version": 1,
            "artboards": [{"id": "b", "width": side, "height": side, "children": layers(4)}]}));
        assert_eq!(
            size(&render_png(&at_limit, None).expect("at budget")),
            (2048, 2048)
        );
        let filled = doc(&json!({"schema_version": 1,
            "artboards": [{"id": "b", "width": side, "height": side, "fill": "#fff", "children": layers(4)}]}));
        assert!(matches!(
            render_png(&filled, None),
            Err(DesignError::Limit {
                what: "render_paint_pixels",
                ..
            })
        ));
    }

    #[test]
    fn fractional_canvases_do_not_paint_past_the_authored_edge() {
        let design = doc(
            &json!({"schema_version": 1, "artboards": [{"id": "b", "width": 1.1, "height": 1,
            "children": [{"type": "rect", "id": "r", "x": 1.25, "width": 5, "height": 1, "fill": "#ff0000"}]}]}),
        );
        let png = render_png(&design, None).expect("render");
        assert_eq!(size(&png), (2, 1));
        assert_eq!(pixel(&png, 1, 0)[3], 0);
    }

    #[test]
    fn png_output_over_the_asset_cap_is_rejected() {
        assert_eq!(
            within_png_cap(vec![0; MAX_PNG_BYTES + 1]),
            Err(DesignError::TooLarge {
                bytes: MAX_PNG_BYTES + 1,
                limit: MAX_PNG_BYTES
            })
        );
        assert_eq!(
            within_png_cap(vec![7; MAX_PNG_BYTES]).map(|b| b.len()),
            Ok(MAX_PNG_BYTES)
        );
    }

    #[test]
    fn render_png_rejects_invalid_documents() {
        let mut design = board(json!([{"type": "text", "id": "t", "text": "ok", "font_size": 10}]));
        let Layer::Text(t) = &mut design.artboards[0].children[0] else {
            panic!("text layer");
        };
        t.text = "\u{FFFE}".to_owned();
        assert!(matches!(
            render_png(&design, None),
            Err(DesignError::Invalid { .. })
        ));
        design.artboards[0].children = (0..=crate::design::engine::MAX_LAYERS)
            .map(|i| {
                Layer::Rect(crate::design::engine::Rect {
                    id: format!("r{i}"),
                    x: None,
                    y: None,
                    width: 1.0,
                    height: 1.0,
                    fill: None,
                    radius: None,
                })
            })
            .collect();
        assert!(matches!(
            render_png(&design, None),
            Err(DesignError::Limit { what: "layers", .. })
        ));
    }

    #[test]
    fn coincident_far_boards_render_at_the_full_budget() {
        let design = doc(&json!({"schema_version": 1, "artboards": [
            {"id": "a", "x": 2048.1, "width": 2048, "height": 2048},
            {"id": "c", "x": 2048.1, "width": 2048, "height": 2048}
        ]}));
        assert_eq!(
            size(&render_png(&design, None).expect("render")),
            (2048, 2048)
        );
    }
}
