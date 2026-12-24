// SPDX-License-Identifier: AGPL-3.0-only
//! The parsed `.akort.design.json` document model. Every struct rejects unknown fields.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A parsed design document.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Design {
    pub schema_version: u32,
    pub name: Option<String>,
    #[serde(default)]
    pub tokens: Tokens,
    pub artboards: Vec<Artboard>,
    pub fig: Option<FigRef>,
}

/// Named design tokens. A layer `fill` may reference a color as `$name`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    #[serde(default)]
    pub colors: BTreeMap<String, String>,
    #[serde(default)]
    pub spacing: BTreeMap<String, f64>,
    #[serde(default)]
    pub font_sizes: BTreeMap<String, f64>,
}

/// Reference to an external `.fig` source. Metadata only; it is validated and never fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigRef {
    pub file_key: String,
    pub node_id: Option<String>,
    pub url: Option<String>,
}

/// Child placement: `Row` and `Column` stack children in order, no stack means absolute offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stack {
    Row,
    Column,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artboard {
    pub id: String,
    pub name: Option<String>,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub fill: Option<String>,
    pub layout: Option<Stack>,
    #[serde(default)]
    pub gap: f64,
    #[serde(default)]
    pub padding: f64,
    #[serde(default)]
    pub children: Vec<Layer>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Layer {
    Frame(Frame),
    Rect(Rect),
    Text(Text),
    Image(Image),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub id: String,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
    pub fill: Option<String>,
    pub radius: Option<f64>,
    pub layout: Option<Stack>,
    #[serde(default)]
    pub gap: f64,
    #[serde(default)]
    pub padding: f64,
    #[serde(default)]
    pub children: Vec<Layer>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rect {
    pub id: String,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
    pub fill: Option<String>,
    pub radius: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub id: String,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub text: String,
    pub font_size: f64,
    pub fill: Option<String>,
}

/// An image layer. `asset` is a relative `.png` path; it is rendered as a placeholder, never inlined.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    pub id: String,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
    pub asset: String,
}
