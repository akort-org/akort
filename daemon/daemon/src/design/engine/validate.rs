// SPDX-License-Identifier: AGPL-3.0-only
//! Semantic validation and limits for a parsed design document.

use std::collections::HashSet;

use super::model::{Design, FigRef, Layer, Tokens};
use super::{
    DesignError, MAX_ARTBOARDS, MAX_COORD, MAX_DEPTH, MAX_LAYERS, MAX_TEXT_BYTES,
    MAX_TOKENS_PER_GROUP,
};

const MAX_FONT_SIZE: f64 = 1000.0;
const MAX_ID_BYTES: usize = 64;
const MAX_NAME_CHARS: usize = 128;
const MAX_ASSET_BYTES: usize = 256;
const MAX_FIG_URL_BYTES: usize = 512;

fn invalid(at: &str, reason: impl Into<String>) -> DesignError {
    DesignError::Invalid {
        at: at.to_owned(),
        reason: reason.into(),
    }
}

fn is_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID_BYTES
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn is_forbidden_xml_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}')
}

fn is_hex_color(s: &str) -> bool {
    let b = s.as_bytes();
    b.first() == Some(&b'#')
        && matches!(b.len(), 4 | 7 | 9)
        && b[1..].iter().all(u8::is_ascii_hexdigit)
}

fn range(at: &str, field: &str, v: f64, lo: f64, hi: f64) -> Result<(), DesignError> {
    if v.is_finite() && (lo..=hi).contains(&v) {
        Ok(())
    } else {
        Err(invalid(at, format!("{field} out of range")))
    }
}

fn coord(at: &str, field: &str, v: f64) -> Result<(), DesignError> {
    range(at, field, v, -MAX_COORD, MAX_COORD)
}

fn extent(at: &str, field: &str, v: f64) -> Result<(), DesignError> {
    range(at, field, v, 0.0, MAX_COORD)
}

fn positive(at: &str, field: &str, v: f64, hi: f64) -> Result<(), DesignError> {
    if v > 0.0 {
        range(at, field, v, 0.0, hi)
    } else {
        Err(invalid(at, format!("{field} must be positive")))
    }
}

fn asset_path(at: &str, asset: &str) -> Result<(), DesignError> {
    let ok = asset.len() <= MAX_ASSET_BYTES
        && asset.ends_with(".png")
        && asset.split('/').all(|seg| {
            !matches!(seg, "" | "." | "..")
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        });
    if ok {
        Ok(())
    } else {
        Err(invalid(at, "asset must be a relative .png path"))
    }
}

fn fig_ref(fig: &FigRef) -> Result<(), DesignError> {
    let at = "fig";
    let key_ok = !fig.file_key.is_empty()
        && fig.file_key.len() <= MAX_ID_BYTES
        && fig
            .file_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !key_ok {
        return Err(invalid(at, "file_key must be 1-64 of [A-Za-z0-9_-]"));
    }
    if let Some(node) = &fig.node_id {
        let ok = !node.is_empty()
            && node.len() <= 32
            && node
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b';' | b'_' | b'-'));
        if !ok {
            return Err(invalid(at, "node_id must be 1-32 of [A-Za-z0-9:;_-]"));
        }
    }
    if let Some(url) = &fig.url {
        let host_ok =
            url.starts_with("https://www.figma.com/") || url.starts_with("https://figma.com/");
        let chars_ok = url.len() <= MAX_FIG_URL_BYTES
            && url
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'<' | b'>' | b'\\' | b'@'));
        if !(host_ok && chars_ok) {
            return Err(invalid(
                at,
                "url must be an https://figma.com/ or https://www.figma.com/ link",
            ));
        }
    }
    Ok(())
}

fn tokens(tokens: &Tokens) -> Result<(), DesignError> {
    let groups = [
        tokens.colors.len(),
        tokens.spacing.len(),
        tokens.font_sizes.len(),
    ];
    if groups.iter().any(|n| *n > MAX_TOKENS_PER_GROUP) {
        return Err(DesignError::Limit {
            what: "tokens",
            limit: MAX_TOKENS_PER_GROUP,
        });
    }
    for (key, value) in &tokens.colors {
        let at = format!("tokens.colors.{key}");
        if !is_id(key) || !is_hex_color(value) {
            return Err(invalid(
                &at,
                "token needs an id key and a #rgb, #rrggbb or #rrggbbaa value",
            ));
        }
    }
    for (key, value) in &tokens.spacing {
        let at = format!("tokens.spacing.{key}");
        if !is_id(key) {
            return Err(invalid(&at, "bad token key"));
        }
        extent(&at, "value", *value)?;
    }
    for (key, value) in &tokens.font_sizes {
        let at = format!("tokens.font_sizes.{key}");
        if !is_id(key) {
            return Err(invalid(&at, "bad token key"));
        }
        positive(&at, "value", *value, MAX_FONT_SIZE)?;
    }
    Ok(())
}

struct Validator<'a> {
    tokens: &'a Tokens,
    ids: HashSet<&'a str>,
    layers: usize,
}

impl<'a> Validator<'a> {
    fn id(&mut self, id: &'a str) -> Result<(), DesignError> {
        if !is_id(id) {
            return Err(invalid(id, "id must be 1-64 of [A-Za-z0-9_.-]"));
        }
        if self.ids.insert(id) {
            Ok(())
        } else {
            Err(invalid(id, "duplicate id"))
        }
    }

    fn fill(&self, at: &str, fill: Option<&str>) -> Result<(), DesignError> {
        match fill {
            None => Ok(()),
            Some(value) => match value.strip_prefix('$') {
                Some(name) if self.tokens.colors.contains_key(name) => Ok(()),
                Some(_) => Err(invalid(at, "unknown color token")),
                None if is_hex_color(value) => Ok(()),
                None => Err(invalid(
                    at,
                    "fill must be #rgb, #rrggbb, #rrggbbaa or $token",
                )),
            },
        }
    }

    fn position(
        &self,
        at: &str,
        stacked: bool,
        x: Option<f64>,
        y: Option<f64>,
    ) -> Result<(), DesignError> {
        if stacked && (x.is_some() || y.is_some()) {
            return Err(invalid(
                at,
                "a child of a row or column stack must not set x or y",
            ));
        }
        for (name, v) in [("x", x), ("y", y)] {
            if let Some(v) = v {
                coord(at, name, v)?;
            }
        }
        Ok(())
    }

    fn stack(&self, at: &str, gap: f64, padding: f64) -> Result<(), DesignError> {
        extent(at, "gap", gap)?;
        extent(at, "padding", padding)
    }

    fn children(
        &mut self,
        children: &'a [Layer],
        stacked: bool,
        depth: usize,
    ) -> Result<(), DesignError> {
        for layer in children {
            if depth > MAX_DEPTH {
                return Err(DesignError::Limit {
                    what: "depth",
                    limit: MAX_DEPTH,
                });
            }
            self.layers += 1;
            if self.layers > MAX_LAYERS {
                return Err(DesignError::Limit {
                    what: "layers",
                    limit: MAX_LAYERS,
                });
            }
            match layer {
                Layer::Frame(f) => {
                    self.id(&f.id)?;
                    self.position(&f.id, stacked, f.x, f.y)?;
                    extent(&f.id, "width", f.width)?;
                    extent(&f.id, "height", f.height)?;
                    self.fill(&f.id, f.fill.as_deref())?;
                    if let Some(r) = f.radius {
                        extent(&f.id, "radius", r)?;
                    }
                    self.stack(&f.id, f.gap, f.padding)?;
                    self.children(&f.children, f.layout.is_some(), depth + 1)?;
                }
                Layer::Rect(r) => {
                    self.id(&r.id)?;
                    self.position(&r.id, stacked, r.x, r.y)?;
                    extent(&r.id, "width", r.width)?;
                    extent(&r.id, "height", r.height)?;
                    self.fill(&r.id, r.fill.as_deref())?;
                    if let Some(radius) = r.radius {
                        extent(&r.id, "radius", radius)?;
                    }
                }
                Layer::Text(t) => {
                    self.id(&t.id)?;
                    self.position(&t.id, stacked, t.x, t.y)?;
                    if t.text.len() > MAX_TEXT_BYTES {
                        return Err(DesignError::Limit {
                            what: "text_bytes",
                            limit: MAX_TEXT_BYTES,
                        });
                    }
                    if t.text.chars().any(is_forbidden_xml_char) {
                        return Err(invalid(
                            &t.id,
                            "text must not contain control or noncharacter characters",
                        ));
                    }
                    positive(&t.id, "font_size", t.font_size, MAX_FONT_SIZE)?;
                    self.fill(&t.id, t.fill.as_deref())?;
                }
                Layer::Image(i) => {
                    self.id(&i.id)?;
                    self.position(&i.id, stacked, i.x, i.y)?;
                    extent(&i.id, "width", i.width)?;
                    extent(&i.id, "height", i.height)?;
                    asset_path(&i.id, &i.asset)?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn validate(doc: &Design) -> Result<(), DesignError> {
    if doc.schema_version != super::SCHEMA_VERSION {
        return Err(DesignError::UnsupportedSchema(doc.schema_version));
    }
    if let Some(name) = &doc.name
        && (name.chars().count() > MAX_NAME_CHARS || name.chars().any(is_forbidden_xml_char))
    {
        return Err(invalid("name", "name must be short single-line text"));
    }
    tokens(&doc.tokens)?;
    if doc.artboards.len() > MAX_ARTBOARDS {
        return Err(DesignError::Limit {
            what: "artboards",
            limit: MAX_ARTBOARDS,
        });
    }
    if doc.artboards.is_empty() {
        return Err(invalid("artboards", "at least one artboard is required"));
    }
    let mut v = Validator {
        tokens: &doc.tokens,
        ids: HashSet::new(),
        layers: 0,
    };
    for board in &doc.artboards {
        v.id(&board.id)?;
        if let Some(name) = &board.name
            && (name.chars().count() > MAX_NAME_CHARS || name.chars().any(is_forbidden_xml_char))
        {
            return Err(invalid(&board.id, "name must be short single-line text"));
        }
        coord(&board.id, "x", board.x)?;
        coord(&board.id, "y", board.y)?;
        positive(&board.id, "width", board.width, MAX_COORD)?;
        positive(&board.id, "height", board.height, MAX_COORD)?;
        v.fill(&board.id, board.fill.as_deref())?;
        v.stack(&board.id, board.gap, board.padding)?;
        v.children(&board.children, board.layout.is_some(), 1)?;
    }
    if let Some(fig) = &doc.fig {
        fig_ref(fig)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::engine::model::{Artboard, Text};

    fn design_with(text: &str, doc_name: Option<&str>, board_name: Option<&str>) -> Design {
        Design {
            schema_version: 1,
            name: doc_name.map(str::to_owned),
            tokens: Tokens::default(),
            artboards: vec![Artboard {
                id: "board".to_owned(),
                name: board_name.map(str::to_owned),
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
                fill: None,
                layout: None,
                gap: 0.0,
                padding: 0.0,
                children: vec![Layer::Text(Text {
                    id: "t".to_owned(),
                    x: None,
                    y: None,
                    text: text.to_owned(),
                    font_size: 12.0,
                    fill: None,
                })],
            }],
            fig: None,
        }
    }

    #[test]
    fn forbidden_xml_characters_are_rejected_in_every_text_field() {
        for forbidden in ['\u{FFFE}', '\u{FFFF}'] {
            let value = format!("a{forbidden}b");
            for (where_, expected_at, doc) in [
                ("text", "t", design_with(&value, None, None)),
                ("doc name", "name", design_with("ok", Some(&value), None)),
                ("board name", "board", design_with("ok", None, Some(&value))),
            ] {
                let err = validate(&doc).expect_err(where_);
                assert!(
                    matches!(&err, DesignError::Invalid { at, .. } if at == expected_at),
                    "{where_}: {err:?}"
                );
            }
        }
    }

    #[test]
    fn xml_safe_unicode_is_accepted() {
        for value in ["replacement \u{FFFD}", "emoji 🚀", "Café naïve — 日本語"] {
            assert!(
                validate(&design_with(value, Some(value), Some(value))).is_ok(),
                "{value}"
            );
        }
    }
}
