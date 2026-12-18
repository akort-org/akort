//! Pure design-document parsing, deterministic layout and bounded layer-tree flattening for the inspector.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{Map, Value};

use crate::v1;

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_INSPECTOR_ARTIFACT_BYTES: usize = 1024 * 1024;
pub const MAX_INSPECTOR_ARTBOARDS: usize = 64;
pub const MAX_INSPECTOR_LAYERS: usize = 5_000;
pub const MAX_INSPECTOR_DEPTH: usize = 16;

const MAX_COORD: f64 = 1_000_000.0;
const MAX_FONT_SIZE: f64 = 1_000.0;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_TOKENS_PER_GROUP: usize = 256;
const MAX_ID_BYTES: usize = 64;
const MAX_NAME_CHARS: usize = 128;
const MAX_ASSET_BYTES: usize = 256;
const MAX_FIG_URL_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Bounds {
    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    pub fn center_x(&self) -> f64 {
        self.x + self.width / 2.0
    }

    pub fn center_y(&self) -> f64 {
        self.y + self.height / 2.0
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    pub fn contains_bounds(&self, other: impl std::borrow::Borrow<Bounds>) -> bool {
        let other = other.borrow();
        self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayerKind {
    Artboard,
    Frame,
    Rect,
    Text,
    Image,
}

impl LayerKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Artboard => "Artboard",
            Self::Frame => "Frame",
            Self::Rect => "Rect",
            Self::Text => "Text",
            Self::Image => "Image",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stack {
    Row,
    Column,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tokens {
    pub colors: BTreeMap<String, String>,
    pub spacing: BTreeMap<String, f64>,
    pub font_sizes: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FigRef {
    pub file_key: String,
    pub node_id: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaidOutLayer {
    pub id: String,
    pub artboard_id: String,
    pub kind: LayerKind,
    pub label: String,
    pub depth: usize,
    pub bounds: Bounds,
    pub fill: Option<String>,
    pub resolved_fill: Option<String>,
    pub radius: Option<f64>,
    pub font_size: Option<f64>,
    pub text: Option<String>,
    pub asset: Option<String>,
    pub layout: Option<Stack>,
    pub gap: f64,
    pub padding: f64,
    pub children: Vec<LaidOutLayer>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DesignDocument {
    pub name: Option<String>,
    pub tokens: Tokens,
    pub artboards: Vec<LaidOutLayer>,
    pub fig: Option<FigRef>,
    pub total_layers_in_source: usize,
    pub truncated_layers: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlatLayerRow {
    pub id: String,
    pub artboard_id: String,
    pub parent_id: Option<String>,
    pub kind: LayerKind,
    pub label: String,
    pub depth: usize,
    pub has_children: bool,
    pub collapsed: bool,
    pub bounds: Bounds,
    pub fill: Option<String>,
    pub resolved_fill: Option<String>,
    pub radius: Option<f64>,
    pub font_size: Option<f64>,
    pub text: Option<String>,
    pub asset: Option<String>,
    pub layout: Option<Stack>,
    pub gap: f64,
    pub padding: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlatLayerList {
    pub rows: Vec<FlatLayerRow>,
    pub total_visible: usize,
    pub cap: usize,
    pub truncated: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFigMeta {
    pub source_ref: String,
    pub file_key: Option<String>,
    pub node_id: Option<String>,
    pub url: Option<String>,
    pub content_digest: String,
    pub revision: u64,
}

pub fn resolve_fill(fill: Option<&str>, tokens: &Tokens) -> Option<String> {
    let fill = fill?;
    match fill.strip_prefix('$') {
        Some(name) => tokens.colors.get(name).cloned(),
        None if is_hex_color(fill) => Some(fill.to_owned()),
        None => None,
    }
}

pub fn parse_hex_color(s: &str) -> Option<gpui::Hsla> {
    let hex = s.strip_prefix('#')?;
    let bytes = hex.as_bytes();
    let (r, g, b, a) = match bytes.len() {
        3 => {
            let r = hex_digit(bytes[0])? * 17;
            let g = hex_digit(bytes[1])? * 17;
            let b = hex_digit(bytes[2])? * 17;
            (r, g, b, 0xff)
        }
        6 => (
            hex_digit(bytes[0])? * 16 + hex_digit(bytes[1])?,
            hex_digit(bytes[2])? * 16 + hex_digit(bytes[3])?,
            hex_digit(bytes[4])? * 16 + hex_digit(bytes[5])?,
            0xff,
        ),
        8 => (
            hex_digit(bytes[0])? * 16 + hex_digit(bytes[1])?,
            hex_digit(bytes[2])? * 16 + hex_digit(bytes[3])?,
            hex_digit(bytes[4])? * 16 + hex_digit(bytes[5])?,
            hex_digit(bytes[6])? * 16 + hex_digit(bytes[7])?,
        ),
        _ => return None,
    };
    Some(gpui::rgba(u32::from_be_bytes([r, g, b, a])).into())
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_hex_color(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.first() == Some(&b'#')
        && matches!(bytes.len(), 4 | 7 | 9)
        && bytes[1..].iter().all(|b| hex_digit(*b).is_some())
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

fn valid_name(s: &str) -> bool {
    s.chars().count() <= MAX_NAME_CHARS && !s.chars().any(is_forbidden_xml_char)
}

fn asset_path(asset: &str) -> bool {
    asset.len() <= MAX_ASSET_BYTES
        && asset.ends_with(".png")
        && asset.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
}

fn text_size(text: &str, font_size: f64) -> (f64, f64) {
    (
        text.chars().count() as f64 * font_size * 6.0 / 10.0,
        font_size * 12.0 / 10.0,
    )
}

fn unsigned_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

fn json_u32(value: &Value) -> Option<u32> {
    if let Some(n) = value.as_u64() {
        return u32::try_from(n).ok();
    }
    let n = value.as_f64()?;
    if n.is_finite() && n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&n) {
        Some(n as u32)
    } else {
        None
    }
}

fn object<'a>(value: &'a Value, at: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("invalid design at {at}: expected an object"))
}

fn reject_unknown(obj: &Map<String, Value>, allowed: &[&str], at: &str) -> Result<(), String> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("invalid design at {at}: unknown field `{key}`"));
        }
    }
    Ok(())
}

fn required_string<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    at: &str,
) -> Result<&'a str, String> {
    match obj.get(key) {
        Some(value) => value
            .as_str()
            .ok_or_else(|| format!("invalid design at {at}: `{key}` must be a string")),
        None => Err(format!("invalid design at {at}: missing field `{key}`")),
    }
}

fn optional_string(
    obj: &Map<String, Value>,
    key: &str,
    at: &str,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| format!("invalid design at {at}: `{key}` must be a string")),
    }
}

fn check_range(v: f64, lo: f64, hi: f64, at: &str, field: &str) -> Result<f64, String> {
    if v.is_finite() && (lo..=hi).contains(&v) {
        Ok(v)
    } else {
        Err(format!("invalid design at {at}: {field} out of range"))
    }
}

fn required_number(obj: &Map<String, Value>, key: &str, at: &str) -> Result<f64, String> {
    let value = obj
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("invalid design at {at}: `{key}` must be a number"))?;
    if value.is_finite() {
        Ok(value)
    } else {
        Err(format!("invalid design at {at}: {key} out of range"))
    }
}

fn optional_number(
    obj: &Map<String, Value>,
    key: &str,
    at: &str,
    lo: f64,
    hi: f64,
) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let n = value
                .as_f64()
                .ok_or_else(|| format!("invalid design at {at}: `{key}` must be a number"))?;
            Ok(Some(check_range(n, lo, hi, at, key)?))
        }
    }
}

fn default_extent(obj: &Map<String, Value>, key: &str, at: &str) -> Result<f64, String> {
    Ok(optional_number(obj, key, at, 0.0, MAX_COORD)?.unwrap_or(0.0))
}

fn required_extent(obj: &Map<String, Value>, key: &str, at: &str) -> Result<f64, String> {
    check_range(required_number(obj, key, at)?, 0.0, MAX_COORD, at, key)
}

fn required_positive(
    obj: &Map<String, Value>,
    key: &str,
    hi: f64,
    at: &str,
) -> Result<f64, String> {
    let value = required_number(obj, key, at)?;
    if value > 0.0 {
        check_range(value, 0.0, hi, at, key)
    } else {
        Err(format!("invalid design at {at}: {key} must be positive"))
    }
}

fn default_coord(obj: &Map<String, Value>, key: &str, at: &str) -> Result<f64, String> {
    Ok(optional_number(obj, key, at, -MAX_COORD, MAX_COORD)?.unwrap_or(0.0))
}

fn optional_coord(obj: &Map<String, Value>, key: &str, at: &str) -> Result<Option<f64>, String> {
    optional_number(obj, key, at, -MAX_COORD, MAX_COORD)
}

fn parse_name(obj: &Map<String, Value>, at: &str) -> Result<Option<String>, String> {
    let name = optional_string(obj, "name", at)?;
    if let Some(name) = &name
        && !valid_name(name)
    {
        return Err(format!(
            "invalid design at {at}: name must be short single-line text"
        ));
    }
    Ok(name)
}

fn parse_fill(
    obj: &Map<String, Value>,
    tokens: &Tokens,
    at: &str,
) -> Result<Option<String>, String> {
    let Some(fill) = optional_string(obj, "fill", at)? else {
        return Ok(None);
    };
    let valid = match fill.strip_prefix('$') {
        Some(name) => tokens.colors.contains_key(name),
        None => is_hex_color(&fill),
    };
    if valid {
        Ok(Some(fill))
    } else {
        Err(format!(
            "invalid design at {at}: fill must be #rgb, #rrggbb, #rrggbbaa or $token"
        ))
    }
}

fn parse_stack(obj: &Map<String, Value>, at: &str) -> Result<Option<Stack>, String> {
    match obj.get("layout") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_str() {
            Some("row") => Ok(Some(Stack::Row)),
            Some("column") => Ok(Some(Stack::Column)),
            _ => Err(format!(
                "invalid design at {at}: layout must be \"row\" or \"column\""
            )),
        },
    }
}

fn parse_tokens(value: Option<&Value>) -> Result<Tokens, String> {
    let Some(value) = value else {
        return Ok(Tokens::default());
    };
    let obj = object(value, "tokens")?;
    reject_unknown(obj, &["colors", "spacing", "font_sizes"], "tokens")?;
    let group = |key: &str| -> Result<Option<&Map<String, Value>>, String> {
        match obj.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_object()
                .map(Some)
                .ok_or_else(|| format!("invalid design at tokens.{key}: expected an object")),
        }
    };
    let mut tokens = Tokens::default();
    if let Some(colors) = group("colors")? {
        if colors.len() > MAX_TOKENS_PER_GROUP {
            return Err(format!(
                "invalid design at tokens.colors: exceeds {MAX_TOKENS_PER_GROUP} tokens"
            ));
        }
        for (key, value) in colors {
            let value = value.as_str().ok_or_else(|| {
                format!("invalid design at tokens.colors.{key}: must be a string")
            })?;
            if !is_id(key) || !is_hex_color(value) {
                return Err(format!(
                    "invalid design at tokens.colors.{key}: token needs an id key and a #rgb, #rrggbb or #rrggbbaa value"
                ));
            }
            tokens.colors.insert(key.clone(), value.to_owned());
        }
    }
    if let Some(spacing) = group("spacing")? {
        if spacing.len() > MAX_TOKENS_PER_GROUP {
            return Err(format!(
                "invalid design at tokens.spacing: exceeds {MAX_TOKENS_PER_GROUP} tokens"
            ));
        }
        for (key, value) in spacing {
            if !is_id(key) {
                return Err(format!(
                    "invalid design at tokens.spacing.{key}: bad token key"
                ));
            }
            let value = value.as_f64().ok_or_else(|| {
                format!("invalid design at tokens.spacing.{key}: must be a number")
            })?;
            tokens.spacing.insert(
                key.clone(),
                check_range(
                    value,
                    0.0,
                    MAX_COORD,
                    &format!("tokens.spacing.{key}"),
                    "value",
                )?,
            );
        }
    }
    if let Some(font_sizes) = group("font_sizes")? {
        if font_sizes.len() > MAX_TOKENS_PER_GROUP {
            return Err(format!(
                "invalid design at tokens.font_sizes: exceeds {MAX_TOKENS_PER_GROUP} tokens"
            ));
        }
        for (key, value) in font_sizes {
            if !is_id(key) {
                return Err(format!(
                    "invalid design at tokens.font_sizes.{key}: bad token key"
                ));
            }
            let value = value.as_f64().ok_or_else(|| {
                format!("invalid design at tokens.font_sizes.{key}: must be a number")
            })?;
            if value <= 0.0 {
                return Err(format!(
                    "invalid design at tokens.font_sizes.{key}: value must be positive"
                ));
            }
            tokens.font_sizes.insert(
                key.clone(),
                check_range(
                    value,
                    0.0,
                    MAX_FONT_SIZE,
                    &format!("tokens.font_sizes.{key}"),
                    "value",
                )?,
            );
        }
    }
    Ok(tokens)
}

fn parse_fig(value: Option<&Value>) -> Result<Option<FigRef>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let obj = object(value, "fig")?;
    reject_unknown(obj, &["file_key", "node_id", "url"], "fig")?;
    let file_key = required_string(obj, "file_key", "fig")?.to_owned();
    let key_ok = !file_key.is_empty()
        && file_key.len() <= MAX_ID_BYTES
        && file_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !key_ok {
        return Err("invalid design at fig: file_key must be 1-64 of [A-Za-z0-9_-]".to_owned());
    }
    let node_id = optional_string(obj, "node_id", "fig")?;
    if let Some(node) = &node_id {
        let ok = !node.is_empty()
            && node.len() <= 32
            && node
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b';' | b'_' | b'-'));
        if !ok {
            return Err(
                "invalid design at fig: node_id must be 1-32 of [A-Za-z0-9:;_-]".to_owned(),
            );
        }
    }
    let url = optional_string(obj, "url", "fig")?;
    if let Some(url) = &url {
        let host_ok =
            url.starts_with("https://www.figma.com/") || url.starts_with("https://figma.com/");
        let chars_ok = url.len() <= MAX_FIG_URL_BYTES
            && url
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'<' | b'>' | b'\\' | b'@'));
        if !(host_ok && chars_ok) {
            return Err(
                "invalid design at fig: url must be an https://figma.com/ or https://www.figma.com/ link"
                    .to_owned(),
            );
        }
    }
    Ok(Some(FigRef {
        file_key,
        node_id,
        url,
    }))
}

struct RawDesign {
    name: Option<String>,
    tokens: Tokens,
    artboards: Vec<RawArtboard>,
    fig: Option<FigRef>,
    total_layers: usize,
}

struct RawArtboard {
    id: String,
    name: Option<String>,
    bounds: Bounds,
    fill: Option<String>,
    layout: Option<Stack>,
    gap: f64,
    padding: f64,
    children: Vec<RawLayer>,
}

struct RawLayer {
    id: String,
    kind: LayerKind,
    offset: (Option<f64>, Option<f64>),
    size: (f64, f64),
    fill: Option<String>,
    radius: Option<f64>,
    font_size: Option<f64>,
    text: Option<String>,
    asset: Option<String>,
    layout: Option<Stack>,
    gap: f64,
    padding: f64,
    children: Vec<RawLayer>,
}

fn parse_children(
    obj: &Map<String, Value>,
    tokens: &Tokens,
    stacked: bool,
    depth: usize,
    ids: &mut HashSet<String>,
    at: &str,
) -> Result<Vec<RawLayer>, String> {
    let Some(value) = obj.get("children") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value
        .as_array()
        .ok_or_else(|| format!("invalid design at {at}: children must be an array"))?;
    let mut children = Vec::new();
    for (index, item) in array.iter().enumerate() {
        if depth > MAX_INSPECTOR_DEPTH {
            return Err(format!(
                "invalid design at {at}: depth exceeds {MAX_INSPECTOR_DEPTH}"
            ));
        }
        let child_at = format!("{at}.children[{index}]");
        children.push(parse_layer(item, tokens, stacked, depth, ids, &child_at)?);
    }
    Ok(children)
}

fn parse_layer(
    value: &Value,
    tokens: &Tokens,
    stacked: bool,
    depth: usize,
    ids: &mut HashSet<String>,
    at: &str,
) -> Result<RawLayer, String> {
    let obj = object(value, at)?;
    let kind = match required_string(obj, "type", at)? {
        "frame" => LayerKind::Frame,
        "rect" => LayerKind::Rect,
        "text" => LayerKind::Text,
        "image" => LayerKind::Image,
        other => {
            return Err(format!(
                "invalid design at {at}: unknown layer type `{other}`"
            ));
        }
    };
    let id = required_string(obj, "id", at)?;
    if !is_id(id) {
        return Err(format!(
            "invalid design at {at}: id must be 1-64 of [A-Za-z0-9_.-]"
        ));
    }
    if !ids.insert(id.to_owned()) {
        return Err(format!("invalid design at {}: duplicate id", id));
    }
    let x = optional_coord(obj, "x", id)?;
    let y = optional_coord(obj, "y", id)?;
    if stacked && (x.is_some() || y.is_some()) {
        return Err(format!(
            "invalid design at {id}: a child of a row or column stack must not set x or y"
        ));
    }
    let offset = (x, y);

    let raw = match kind {
        LayerKind::Frame => {
            reject_unknown(
                obj,
                &[
                    "type", "id", "x", "y", "width", "height", "fill", "radius", "layout", "gap",
                    "padding", "children",
                ],
                id,
            )?;
            let width = required_extent(obj, "width", id)?;
            let height = required_extent(obj, "height", id)?;
            let fill = parse_fill(obj, tokens, id)?;
            let radius = optional_number(obj, "radius", id, 0.0, MAX_COORD)?;
            let layout = parse_stack(obj, id)?;
            let gap = default_extent(obj, "gap", id)?;
            let padding = default_extent(obj, "padding", id)?;
            let children = parse_children(obj, tokens, layout.is_some(), depth + 1, ids, id)?;
            RawLayer {
                id: id.to_owned(),
                kind,
                offset,
                size: (width, height),
                fill,
                radius,
                font_size: None,
                text: None,
                asset: None,
                layout,
                gap,
                padding,
                children,
            }
        }
        LayerKind::Rect => {
            reject_unknown(
                obj,
                &["type", "id", "x", "y", "width", "height", "fill", "radius"],
                id,
            )?;
            let width = required_extent(obj, "width", id)?;
            let height = required_extent(obj, "height", id)?;
            let fill = parse_fill(obj, tokens, id)?;
            let radius = optional_number(obj, "radius", id, 0.0, MAX_COORD)?;
            RawLayer {
                id: id.to_owned(),
                kind,
                offset,
                size: (width, height),
                fill,
                radius,
                font_size: None,
                text: None,
                asset: None,
                layout: None,
                gap: 0.0,
                padding: 0.0,
                children: Vec::new(),
            }
        }
        LayerKind::Text => {
            reject_unknown(
                obj,
                &["type", "id", "x", "y", "text", "font_size", "fill"],
                id,
            )?;
            let text = required_string(obj, "text", id)?;
            if text.len() > MAX_TEXT_BYTES {
                return Err(format!(
                    "invalid design at {id}: text exceeds {MAX_TEXT_BYTES} bytes"
                ));
            }
            if text.chars().any(is_forbidden_xml_char) {
                return Err(format!(
                    "invalid design at {id}: text must not contain control or noncharacter characters"
                ));
            }
            let font_size = required_positive(obj, "font_size", MAX_FONT_SIZE, id)?;
            let fill = parse_fill(obj, tokens, id)?;
            RawLayer {
                id: id.to_owned(),
                kind,
                offset,
                size: text_size(text, font_size),
                fill,
                radius: None,
                font_size: Some(font_size),
                text: Some(text.to_owned()),
                asset: None,
                layout: None,
                gap: 0.0,
                padding: 0.0,
                children: Vec::new(),
            }
        }
        LayerKind::Image => {
            reject_unknown(
                obj,
                &["type", "id", "x", "y", "width", "height", "asset"],
                id,
            )?;
            let width = required_extent(obj, "width", id)?;
            let height = required_extent(obj, "height", id)?;
            let asset = required_string(obj, "asset", id)?;
            if !asset_path(asset) {
                return Err(format!(
                    "invalid design at {id}: asset must be a relative .png path"
                ));
            }
            RawLayer {
                id: id.to_owned(),
                kind,
                offset,
                size: (width, height),
                fill: None,
                radius: None,
                font_size: None,
                text: None,
                asset: Some(asset.to_owned()),
                layout: None,
                gap: 0.0,
                padding: 0.0,
                children: Vec::new(),
            }
        }
        LayerKind::Artboard => unreachable!("artboards are parsed separately"),
    };
    Ok(raw)
}

fn parse_artboard(
    value: &Value,
    tokens: &Tokens,
    ids: &mut HashSet<String>,
    index: usize,
) -> Result<RawArtboard, String> {
    let at = format!("artboards[{index}]");
    let obj = object(value, &at)?;
    reject_unknown(
        obj,
        &[
            "id", "name", "x", "y", "width", "height", "fill", "layout", "gap", "padding",
            "children",
        ],
        &at,
    )?;
    let id = required_string(obj, "id", &at)?;
    if !is_id(id) {
        return Err(format!(
            "invalid design at {at}: id must be 1-64 of [A-Za-z0-9_.-]"
        ));
    }
    if !ids.insert(id.to_owned()) {
        return Err(format!("invalid design at {at}: duplicate id `{id}`"));
    }
    let name = parse_name(obj, &at)?;
    let x = default_coord(obj, "x", &at)?;
    let y = default_coord(obj, "y", &at)?;
    let width = required_positive(obj, "width", MAX_COORD, &at)?;
    let height = required_positive(obj, "height", MAX_COORD, &at)?;
    let fill = parse_fill(obj, tokens, &at)?;
    let layout = parse_stack(obj, &at)?;
    let gap = default_extent(obj, "gap", &at)?;
    let padding = default_extent(obj, "padding", &at)?;
    let children = parse_children(obj, tokens, layout.is_some(), 1, ids, &at)?;
    Ok(RawArtboard {
        id: id.to_owned(),
        name,
        bounds: Bounds {
            x: unsigned_zero(x),
            y: unsigned_zero(y),
            width,
            height,
        },
        fill,
        layout,
        gap,
        padding,
        children,
    })
}

fn count_layers(layers: &[RawLayer]) -> usize {
    layers
        .iter()
        .map(|layer| 1 + count_layers(&layer.children))
        .sum()
}

fn parse_raw(bytes: &[u8]) -> Result<RawDesign, String> {
    if bytes.len() > MAX_INSPECTOR_ARTIFACT_BYTES {
        return Err(format!(
            "design artifact is {} bytes; limit is {MAX_INSPECTOR_ARTIFACT_BYTES}",
            bytes.len()
        ));
    }
    let root: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("malformed design json: {error}"))?;
    let obj = object(&root, "root")?;
    reject_unknown(
        obj,
        &["schema_version", "name", "tokens", "artboards", "fig"],
        "root",
    )?;
    let schema_version = obj
        .get("schema_version")
        .and_then(json_u32)
        .ok_or_else(|| "invalid design at root: missing or invalid schema_version".to_owned())?;
    if schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported design schema version {schema_version}"
        ));
    }
    let name = parse_name(obj, "root")?;
    let tokens = parse_tokens(obj.get("tokens"))?;
    let artboards_value = obj
        .get("artboards")
        .ok_or_else(|| "invalid design at root: missing field `artboards`".to_owned())?;
    let artboards_array = artboards_value
        .as_array()
        .ok_or_else(|| "invalid design at root: `artboards` must be an array".to_owned())?;
    if artboards_array.is_empty() {
        return Err("invalid design at root: at least one artboard is required".to_owned());
    }
    if artboards_array.len() > MAX_INSPECTOR_ARTBOARDS {
        return Err(format!(
            "invalid design at artboards: exceeds {MAX_INSPECTOR_ARTBOARDS} artboards"
        ));
    }
    let mut ids = HashSet::new();
    let mut artboards = Vec::new();
    for (index, value) in artboards_array.iter().enumerate() {
        artboards.push(parse_artboard(value, &tokens, &mut ids, index)?);
    }
    let fig = parse_fig(obj.get("fig"))?;
    let total_layers = artboards
        .iter()
        .map(|board| count_layers(&board.children))
        .sum();
    Ok(RawDesign {
        name,
        tokens,
        artboards,
        fig,
        total_layers,
    })
}

struct Layouter<'a> {
    tokens: &'a Tokens,
    kept: &'a mut usize,
    artboard_id: &'a str,
}

impl Layouter<'_> {
    fn layout_children(
        &mut self,
        layers: Vec<RawLayer>,
        parent: Bounds,
        stack: Option<Stack>,
        gap: f64,
        padding: f64,
        depth: usize,
    ) -> Vec<LaidOutLayer> {
        let mut placed = Vec::new();
        let mut cursor = padding;
        for layer in layers {
            if *self.kept >= MAX_INSPECTOR_LAYERS {
                break;
            }
            let (dx, dy) = match stack {
                Some(Stack::Row) => {
                    let dx = cursor;
                    cursor += layer.size.0 + gap;
                    (dx, padding)
                }
                Some(Stack::Column) => {
                    let dy = cursor;
                    cursor += layer.size.1 + gap;
                    (padding, dy)
                }
                None => (layer.offset.0.unwrap_or(0.0), layer.offset.1.unwrap_or(0.0)),
            };
            *self.kept += 1;
            let bounds = Bounds {
                x: unsigned_zero(parent.x + dx),
                y: unsigned_zero(parent.y + dy),
                width: layer.size.0,
                height: layer.size.1,
            };
            let resolved_fill = resolve_fill(layer.fill.as_deref(), self.tokens);
            let label = match layer.kind {
                LayerKind::Text => layer
                    .text
                    .clone()
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| layer.id.clone()),
                _ => layer.id.clone(),
            };
            let children = self.layout_children(
                layer.children,
                bounds,
                layer.layout,
                layer.gap,
                layer.padding,
                depth + 1,
            );
            placed.push(LaidOutLayer {
                id: layer.id,
                artboard_id: self.artboard_id.to_owned(),
                kind: layer.kind,
                label,
                depth,
                bounds,
                fill: layer.fill,
                resolved_fill,
                radius: layer.radius,
                font_size: layer.font_size,
                text: layer.text,
                asset: layer.asset,
                layout: layer.layout,
                gap: layer.gap,
                padding: layer.padding,
                children,
            });
        }
        placed
    }
}

fn layout_artboard(board: RawArtboard, tokens: &Tokens, kept: &mut usize) -> LaidOutLayer {
    let RawArtboard {
        id,
        name,
        bounds,
        fill,
        layout,
        gap,
        padding,
        children,
    } = board;
    let resolved_fill = resolve_fill(fill.as_deref(), tokens);
    let laid_out_children = {
        let mut layouter = Layouter {
            tokens,
            kept,
            artboard_id: &id,
        };
        layouter.layout_children(children, bounds, layout, gap, padding, 1)
    };
    LaidOutLayer {
        artboard_id: id.clone(),
        label: name.unwrap_or_else(|| id.clone()),
        id,
        kind: LayerKind::Artboard,
        depth: 0,
        bounds,
        fill,
        resolved_fill,
        radius: None,
        font_size: None,
        text: None,
        asset: None,
        layout,
        gap,
        padding,
        children: laid_out_children,
    }
}

pub fn parse_design_document(bytes: &[u8]) -> Result<DesignDocument, String> {
    let raw = parse_raw(bytes)?;
    let RawDesign {
        name,
        tokens,
        artboards: raw_artboards,
        fig,
        total_layers,
    } = raw;
    let mut kept = 0usize;
    let artboards = raw_artboards
        .into_iter()
        .map(|board| layout_artboard(board, &tokens, &mut kept))
        .collect();
    let truncated_layers = total_layers.saturating_sub(kept);
    Ok(DesignDocument {
        name,
        tokens,
        artboards,
        fig,
        total_layers_in_source: total_layers,
        truncated_layers,
    })
}

pub fn flatten_layer_tree(
    doc: &DesignDocument,
    artboard_id: Option<&str>,
    collapsed: &BTreeSet<String>,
    cap: usize,
) -> FlatLayerList {
    let mut rows = Vec::new();
    let mut total_visible = 0usize;
    for artboard in &doc.artboards {
        if artboard_id.is_some_and(|id| id != artboard.id) {
            continue;
        }
        flatten_layer(
            artboard,
            None,
            collapsed,
            cap,
            &mut rows,
            &mut total_visible,
        );
    }
    let truncated = total_visible.saturating_sub(rows.len());
    FlatLayerList {
        rows,
        total_visible,
        cap,
        truncated,
    }
}

fn flatten_layer(
    layer: &LaidOutLayer,
    parent_id: Option<&str>,
    collapsed: &BTreeSet<String>,
    cap: usize,
    rows: &mut Vec<FlatLayerRow>,
    total_visible: &mut usize,
) {
    let has_children = !layer.children.is_empty();
    let is_collapsed = has_children && collapsed.contains(&layer.id);
    *total_visible += 1;
    if rows.len() < cap {
        rows.push(FlatLayerRow {
            id: layer.id.clone(),
            artboard_id: layer.artboard_id.clone(),
            parent_id: parent_id.map(str::to_owned),
            kind: layer.kind,
            label: layer.label.clone(),
            depth: layer.depth,
            has_children,
            collapsed: is_collapsed,
            bounds: layer.bounds,
            fill: layer.fill.clone(),
            resolved_fill: layer.resolved_fill.clone(),
            radius: layer.radius,
            font_size: layer.font_size,
            text: layer.text.clone(),
            asset: layer.asset.clone(),
            layout: layer.layout,
            gap: layer.gap,
            padding: layer.padding,
        });
    }
    if is_collapsed {
        return;
    }
    for child in &layer.children {
        flatten_layer(child, Some(&layer.id), collapsed, cap, rows, total_visible);
    }
}

pub fn is_external_fig_artifact(artifact: &v1::DesignArtifact) -> bool {
    match &artifact.source {
        Some(v1::design_artifact::Source::ExternalRef(_)) => true,
        Some(v1::design_artifact::Source::Path(path)) => {
            path.to_ascii_lowercase().ends_with(".fig")
        }
        None => false,
    }
}

pub fn is_native_design_artifact(artifact: &v1::DesignArtifact) -> bool {
    matches!(
        &artifact.source,
        Some(v1::design_artifact::Source::Path(path)) if path.ends_with(".akort.design.json")
    )
}

pub fn external_fig_metadata(
    artifact: &v1::DesignArtifact,
    doc_fig: Option<&FigRef>,
) -> Option<ExternalFigMeta> {
    let source_ref = match artifact.source.as_ref()? {
        v1::design_artifact::Source::ExternalRef(reference) => reference.clone(),
        v1::design_artifact::Source::Path(path) => path.clone(),
    };
    if !is_external_fig_artifact(artifact) && doc_fig.is_none() {
        return None;
    }
    let url = doc_fig.and_then(|fig| fig.url.clone()).or_else(|| {
        (source_ref.starts_with("https://figma.com/")
            || source_ref.starts_with("https://www.figma.com/"))
        .then(|| source_ref.clone())
    });
    Some(ExternalFigMeta {
        source_ref,
        file_key: doc_fig.map(|fig| fig.file_key.clone()),
        node_id: doc_fig.and_then(|fig| fig.node_id.clone()),
        url,
        content_digest: artifact.content_digest.clone(),
        revision: artifact.revision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Result<DesignDocument, String> {
        parse_design_document(&serde_json::to_vec(&value).expect("json"))
    }

    fn b(x: f64, y: f64, width: f64, height: f64) -> Bounds {
        Bounds {
            x,
            y,
            width,
            height,
        }
    }

    fn find<'a>(layers: &'a [LaidOutLayer], id: &str) -> &'a LaidOutLayer {
        fn go<'a>(layers: &'a [LaidOutLayer], id: &str) -> Option<&'a LaidOutLayer> {
            for layer in layers {
                if layer.id == id {
                    return Some(layer);
                }
                if let Some(found) = go(&layer.children, id) {
                    return Some(found);
                }
            }
            None
        }
        go(layers, id).unwrap_or_else(|| panic!("{id} missing"))
    }

    #[test]
    fn bounds_helpers_and_point_containment() {
        let outer = b(10.0, 20.0, 100.0, 50.0);
        assert_eq!(outer.right(), 110.0);
        assert_eq!(outer.bottom(), 70.0);
        assert_eq!(outer.center_x(), 60.0);
        assert_eq!(outer.center_y(), 45.0);
        assert!(outer.contains(10.0, 20.0));
        assert!(outer.contains(109.9, 69.9));
        assert!(!outer.contains(110.0, 20.0));
        assert!(!outer.contains(10.0, 70.0));
        let inner = b(20.0, 30.0, 30.0, 10.0);
        assert!(outer.contains_bounds(inner));
        assert!(!inner.contains_bounds(outer));
        assert!(outer.contains_bounds(outer));
    }

    #[test]
    fn parse_lays_out_nested_stacks_absolute_layers_and_tokens() {
        let doc = parse(json!({
            "schema_version": 1,
            "name": "Map view",
            "tokens": {"colors": {"brand": "#112233"}},
            "artboards": [{
                "id": "board",
                "name": "Screen",
                "x": 10,
                "y": 20,
                "width": 400,
                "height": 300,
                "fill": "$brand",
                "children": [
                    {"type": "rect", "id": "top", "x": 3, "y": 3, "width": 50, "height": 10, "fill": "$brand", "radius": 2},
                    {"type": "frame", "id": "row", "x": 13, "y": 37, "width": 100, "height": 30, "layout": "row", "gap": 2, "padding": 1,
                     "children": [
                         {"type": "rect", "id": "a", "width": 5, "height": 5},
                         {"type": "text", "id": "t", "text": "hello", "font_size": 10, "fill": "#abc"}
                     ]},
                    {"type": "image", "id": "pic", "x": 7, "y": 8, "width": 20, "height": 20, "asset": "img/pic.png"}
                ]
            }]
        }))
        .expect("valid design");
        assert_eq!(doc.name.as_deref(), Some("Map view"));
        assert_eq!(doc.total_layers_in_source, 5);
        assert_eq!(doc.truncated_layers, 0);
        let board = &doc.artboards[0];
        assert_eq!(board.label, "Screen");
        assert_eq!(board.bounds, b(10.0, 20.0, 400.0, 300.0));
        assert_eq!(board.fill.as_deref(), Some("$brand"));
        assert_eq!(board.resolved_fill.as_deref(), Some("#112233"));
        assert_eq!(
            find(&doc.artboards, "top").bounds,
            b(13.0, 23.0, 50.0, 10.0)
        );
        assert_eq!(find(&doc.artboards, "top").depth, 1);
        assert_eq!(find(&doc.artboards, "top").artboard_id, "board");
        let row = find(&doc.artboards, "row");
        assert_eq!(row.bounds, b(23.0, 57.0, 100.0, 30.0));
        assert_eq!(row.kind, LayerKind::Frame);
        assert_eq!(find(&doc.artboards, "a").bounds, b(24.0, 58.0, 5.0, 5.0));
        assert_eq!(find(&doc.artboards, "a").depth, 2);
        let text = find(&doc.artboards, "t");
        assert_eq!(text.bounds, b(31.0, 58.0, 30.0, 12.0));
        assert_eq!(text.label, "hello");
        assert_eq!(text.font_size, Some(10.0));
        assert_eq!(text.resolved_fill.as_deref(), Some("#abc"));
        let pic = find(&doc.artboards, "pic");
        assert_eq!(pic.bounds, b(17.0, 28.0, 20.0, 20.0));
        assert_eq!(pic.asset.as_deref(), Some("img/pic.png"));
        assert_eq!(pic.kind, LayerKind::Image);
    }

    #[test]
    fn parse_lays_out_column_stacks_top_to_bottom() {
        let doc = parse(json!({
            "schema_version": 1,
            "artboards": [{
                "id": "board", "width": 200, "height": 200,
                "layout": "column", "gap": 4, "padding": 3,
                "children": [
                    {"type": "rect", "id": "first", "width": 50, "height": 10},
                    {"type": "frame", "id": "row", "width": 100, "height": 30, "layout": "row", "gap": 2, "padding": 1,
                     "children": [
                         {"type": "rect", "id": "a", "width": 5, "height": 5},
                         {"type": "rect", "id": "c", "width": 7, "height": 9}
                     ]}
                ]
            }]
        }))
        .expect("valid design");
        assert_eq!(
            find(&doc.artboards, "first").bounds,
            b(3.0, 3.0, 50.0, 10.0)
        );
        assert_eq!(
            find(&doc.artboards, "row").bounds,
            b(3.0, 17.0, 100.0, 30.0)
        );
        assert_eq!(find(&doc.artboards, "a").bounds, b(4.0, 18.0, 5.0, 5.0));
        assert_eq!(find(&doc.artboards, "c").bounds, b(11.0, 18.0, 7.0, 9.0));
    }

    #[test]
    fn parse_matches_daemon_negative_origin_and_zero_normalization() {
        let doc = parse(json!({
            "schema_version": 1,
            "artboards": [{
                "id": "b", "x": -10, "y": -10, "width": 5, "height": 5,
                "children": [{"type": "rect", "id": "r", "x": -2, "y": 10, "width": 1, "height": 1}]
            }]
        }))
        .expect("valid");
        let r = find(&doc.artboards, "r").bounds;
        assert_eq!(r, b(-12.0, 0.0, 1.0, 1.0));
        assert!(r.y.is_sign_positive());
    }

    #[test]
    fn parse_rejects_oversize_unsupported_schema_and_bad_fig_url() {
        assert!(parse_design_document(&vec![b' '; MAX_INSPECTOR_ARTIFACT_BYTES + 1]).is_err());
        assert!(parse(json!({"schema_version": 2, "artboards": []})).is_err());
        assert!(parse(json!({"schema_version": 1, "artboards": []})).is_err());
        for bad in [
            "http://www.figma.com/design/AbC",
            "https://figma.com.evil.com/design/AbC",
            "https://www.figma.com@evil.com/design/AbC",
            "https://www.figma.com/design/AbC x",
        ] {
            let value = json!({
                "schema_version": 1,
                "artboards": [{"id": "b", "width": 10, "height": 10}],
                "fig": {"file_key": "AbC", "url": bad}
            });
            assert!(parse(value).is_err(), "{bad}");
        }
        let doc = parse(json!({
            "schema_version": 1,
            "artboards": [{"id": "b", "width": 10, "height": 10}],
            "fig": {"file_key": "AbC", "node_id": "1:2", "url": "https://www.figma.com/design/AbC/x"}
        }))
        .expect("valid fig ref");
        assert_eq!(doc.fig.expect("fig").node_id.as_deref(), Some("1:2"));
    }

    #[test]
    fn parse_rejects_invalid_coordinates_depth_and_artboard_cap() {
        let nan = json!({
            "schema_version": 1,
            "artboards": [{"id": "b", "width": 10, "height": 10,
                "children": [{"type": "rect", "id": "r", "x": 1e300, "width": 1, "height": 1}]}]
        });
        assert!(parse(nan).is_err());
        let mut nested = json!({"type": "rect", "id": "leaf", "width": 1, "height": 1});
        for depth in (1..MAX_INSPECTOR_DEPTH).rev() {
            nested = json!({"type": "frame", "id": format!("f{depth}"), "width": 1, "height": 1, "children": [nested]});
        }
        assert!(
            parse(json!({
                "schema_version": 1,
                "artboards": [{"id": "b", "width": 10, "height": 10, "children": [nested]}]
            }))
            .is_ok()
        );
        let too_deep =
            json!({"type": "frame", "id": "f0", "width": 1, "height": 1, "children": [nested]});
        assert!(
            parse(json!({
                "schema_version": 1,
                "artboards": [{"id": "b", "width": 10, "height": 10, "children": [too_deep]}]
            }))
            .is_err()
        );
        let boards: Vec<Value> = (0..=MAX_INSPECTOR_ARTBOARDS)
            .map(|i| json!({"id": format!("b{i}"), "width": 10, "height": 10}))
            .collect();
        assert!(parse(json!({"schema_version": 1, "artboards": boards})).is_err());
    }

    #[test]
    fn parse_truncates_layers_at_cap_and_records_totals() {
        let children: Vec<Value> = (0..MAX_INSPECTOR_LAYERS + 5)
            .map(|i| json!({"type": "rect", "id": format!("r{i}"), "width": 1, "height": 1}))
            .collect();
        let doc = parse(json!({
            "schema_version": 1,
            "artboards": [{"id": "b", "width": 10, "height": 10, "children": children}]
        }))
        .expect("valid truncated doc");
        assert_eq!(doc.total_layers_in_source, MAX_INSPECTOR_LAYERS + 5);
        assert_eq!(doc.truncated_layers, 5);
        assert_eq!(doc.artboards[0].children.len(), MAX_INSPECTOR_LAYERS);
        assert_eq!(
            doc.artboards[0].children.last().expect("last").id,
            format!("r{}", MAX_INSPECTOR_LAYERS - 1)
        );
    }

    #[test]
    fn flatten_layer_tree_respects_filter_collapse_and_cap() {
        let doc = parse(json!({
            "schema_version": 1,
            "artboards": [
                {"id": "b1", "width": 100, "height": 100, "children": [
                    {"type": "frame", "id": "f", "width": 50, "height": 50, "children": [
                        {"type": "rect", "id": "inner", "width": 10, "height": 10}
                    ]},
                    {"type": "rect", "id": "sibling", "width": 10, "height": 10}
                ]},
                {"id": "b2", "width": 100, "height": 100, "children": [
                    {"type": "rect", "id": "other", "width": 10, "height": 10}
                ]}
            ]
        }))
        .expect("valid");
        let all = flatten_layer_tree(&doc, None, &BTreeSet::new(), 100);
        assert_eq!(all.rows.len(), 6);
        assert_eq!(all.total_visible, 6);
        assert_eq!(all.truncated, 0);
        assert_eq!(all.rows[0].id, "b1");
        assert_eq!(all.rows[0].parent_id, None);
        assert_eq!(all.rows[1].id, "f");
        assert_eq!(all.rows[1].parent_id.as_deref(), Some("b1"));
        assert!(all.rows[1].has_children);
        assert_eq!(all.rows[2].parent_id.as_deref(), Some("f"));
        assert_eq!(all.rows[2].depth, 2);
        assert_eq!(all.rows[5].id, "other");

        let one = flatten_layer_tree(&doc, Some("b2"), &BTreeSet::new(), 100);
        assert_eq!(
            one.rows
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["b2", "other"]
        );

        let collapsed: BTreeSet<String> = ["f".to_owned()].into_iter().collect();
        let folded = flatten_layer_tree(&doc, Some("b1"), &collapsed, 100);
        assert_eq!(
            folded
                .rows
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["b1", "f", "sibling"]
        );
        assert!(folded.rows[1].collapsed);
        assert_eq!(folded.total_visible, 3);

        let capped = flatten_layer_tree(&doc, None, &BTreeSet::new(), 2);
        assert_eq!(capped.rows.len(), 2);
        assert_eq!(capped.cap, 2);
        assert_eq!(capped.total_visible, 6);
        assert_eq!(capped.truncated, 4);
    }

    #[test]
    fn external_fig_helpers_are_metadata_only() {
        let artifact = |source| v1::DesignArtifact {
            r#ref: Some(v1::Ref {
                kind: "design_artifacts".to_owned(),
                id: "art-1".to_owned(),
                ..Default::default()
            }),
            plan_id: "plan-1".to_owned(),
            node_id: "node-1".to_owned(),
            source: Some(source),
            content_digest: "digest".to_owned(),
            revision: 3,
        };
        let external = artifact(v1::design_artifact::Source::ExternalRef(
            "figma:file/abc.fig".to_owned(),
        ));
        let fig_path = artifact(v1::design_artifact::Source::Path(
            "designs/flow.fig".to_owned(),
        ));
        let native = artifact(v1::design_artifact::Source::Path(
            "ui/flow.akort.design.json".to_owned(),
        ));
        let missing = v1::DesignArtifact::default();

        assert!(is_external_fig_artifact(&external));
        assert!(is_external_fig_artifact(&fig_path));
        assert!(!is_external_fig_artifact(&native));
        assert!(!is_external_fig_artifact(&missing));
        assert!(is_native_design_artifact(&native));
        assert!(!is_native_design_artifact(&external));
        assert!(!is_native_design_artifact(&fig_path));

        let doc_fig = FigRef {
            file_key: "AbC".to_owned(),
            node_id: Some("1:2".to_owned()),
            url: Some("https://www.figma.com/design/AbC/x".to_owned()),
        };
        let meta = external_fig_metadata(&external, Some(&doc_fig)).expect("external metadata");
        assert_eq!(meta.source_ref, "figma:file/abc.fig");
        assert_eq!(meta.file_key.as_deref(), Some("AbC"));
        assert_eq!(meta.node_id.as_deref(), Some("1:2"));
        assert_eq!(meta.revision, 3);
        assert_eq!(meta.content_digest, "digest");
        let fig_meta = external_fig_metadata(&fig_path, None).expect("fig path metadata");
        assert_eq!(fig_meta.source_ref, "designs/flow.fig");
        assert_eq!(fig_meta.file_key, None);
        assert!(external_fig_metadata(&native, Some(&doc_fig)).is_some());
        assert!(external_fig_metadata(&native, None).is_none());
        assert!(external_fig_metadata(&missing, Some(&doc_fig)).is_none());
    }

    #[test]
    fn hex_colors_and_token_fills_parse() {
        let white: gpui::Hsla = gpui::rgba(0xffff_ffff).into();
        let short: gpui::Hsla = gpui::rgba(0x00ff_99ff).into();
        let alpha: gpui::Hsla = gpui::rgba(0x1122_3380).into();
        assert_eq!(parse_hex_color("#fff"), Some(white));
        assert_eq!(parse_hex_color("#0f9"), Some(short));
        assert_eq!(parse_hex_color("#11223380"), Some(alpha));
        assert_eq!(parse_hex_color("#12"), None);
        assert_eq!(parse_hex_color("112233"), None);
        assert_eq!(parse_hex_color("#gggggg"), None);
        assert_eq!(parse_hex_color("#12345"), None);

        let mut tokens = Tokens::default();
        tokens
            .colors
            .insert("brand".to_owned(), "#112233".to_owned());
        assert_eq!(
            resolve_fill(Some("$brand"), &tokens).as_deref(),
            Some("#112233")
        );
        assert_eq!(resolve_fill(Some("#abc"), &tokens).as_deref(), Some("#abc"));
        assert_eq!(resolve_fill(Some("$missing"), &tokens), None);
        assert_eq!(resolve_fill(None, &tokens), None);
    }
}
