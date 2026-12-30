//! What a loaded design holds: its artboards, their layers in page space and its tokens.

use std::collections::BTreeSet;

use akort_design::NodeId;
use akort_design::ir::{
    AkDesignDocument, BindingField, ColorRgba, INTERNAL_COMPONENTS_PAGE_ID, NodeKind, NodeRecord,
    OccurrenceId, Paint, PaintKind, ResolvedView, TextPaintSource, VariableValue,
    effective_binding, node_text_paint_source,
};
use akort_design::layout::{resolve_occurrence, resolve_root_occurrence, transformed_rect_aabb};
use akort_design_host::StagedDocument;

use crate::v1;

#[cfg(test)]
mod tests;

/// Where an attached design comes from; only an `ExternalRef` is a linked Figma file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactSource<'a> {
    Native { path: &'a str },
    LinkedFigma { reference: &'a str },
}

impl<'a> ArtifactSource<'a> {
    pub fn of(artifact: &'a v1::DesignArtifact) -> Option<Self> {
        use v1::design_artifact::Source;
        Some(match artifact.source.as_ref()? {
            Source::Path(path) => Self::Native { path },
            Source::ExternalRef(reference) => Self::LinkedFigma { reference },
        })
    }

    /// The page to open for a linked file, if the reference is one.
    pub fn figma_url(self) -> Option<&'a str> {
        let Self::LinkedFigma { reference } = self else {
            return None;
        };
        ["https://figma.com/", "https://www.figma.com/"]
            .iter()
            .any(|host| reference.starts_with(host))
            .then_some(reference)
    }
}

/// A rectangle in page units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl PageRect {
    fn from_corners(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }

    pub fn right(self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    /// The right and bottom edges belong to the neighbour.
    pub fn contains(self, [x, y]: [f64; 2]) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let cut = Self::from_corners(
            self.x.max(other.x),
            self.y.max(other.y),
            self.right().min(other.right()),
            self.bottom().min(other.bottom()),
        );
        (cut.width > 0.0 && cut.height > 0.0).then_some(cut)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerKind {
    Artboard,
    Frame,
    Component,
    Shape,
    Icon,
    Text,
    Image,
}

impl LayerKind {
    fn of(node: &NodeRecord) -> Self {
        match node.kind {
            NodeKind::Document
            | NodeKind::Canvas
            | NodeKind::Section
            | NodeKind::Frame
            | NodeKind::Group => Self::Frame,
            NodeKind::Component | NodeKind::ComponentSet | NodeKind::Instance => Self::Component,
            NodeKind::Rectangle
            | NodeKind::RoundedRectangle
            | NodeKind::Ellipse
            | NodeKind::Line
            | NodeKind::Polygon
            | NodeKind::Star
            | NodeKind::Vector
            | NodeKind::BooleanOperation
            | NodeKind::Slice => Self::Shape,
            NodeKind::Icon => Self::Icon,
            NodeKind::Text | NodeKind::TextPath => Self::Text,
            NodeKind::Image => Self::Image,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Artboard => "Artboard",
            Self::Frame => "Frame",
            Self::Component => "Component",
            Self::Shape => "Shape",
            Self::Icon => "Icon",
            Self::Text => "Text",
            Self::Image => "Image",
        }
    }

    pub const fn icon(self) -> &'static str {
        match self {
            Self::Artboard => "drafting-compass",
            Self::Frame => "box",
            Self::Component => "layers",
            Self::Shape | Self::Icon => "square",
            Self::Text => "file-text",
            Self::Image => "film",
        }
    }
}

/// The topmost visible paint of a layer.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerFill {
    /// `$token`, a hex colour or the kind of paint.
    pub label: String,
    /// `None` for paints without one colour.
    pub color: Option<ColorRgba>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LayerRow {
    /// The occurrence, so that layers inside two instances of a component differ.
    pub id: String,
    pub name: String,
    pub kind: LayerKind,
    /// 0 for the artboard itself.
    pub depth: usize,
    /// The page-space box; `None` when the engine placed no box for this layer.
    pub bounds: Option<PageRect>,
    /// The part of `bounds` that no clipping ancestor cuts off.
    pub reach: Option<PageRect>,
    pub fill: Option<LayerFill>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Artboard {
    pub id: String,
    pub name: String,
    /// In paint order, parents first; the first row is the artboard itself.
    pub layers: Vec<LayerRow>,
    /// Layers left out because they are switched off or fully transparent.
    pub hidden: usize,
}

impl Artboard {
    pub fn layer(&self, id: &str) -> Option<&LayerRow> {
        self.layers.iter().find(|layer| layer.id == id)
    }

    pub fn has_children(&self, index: usize) -> bool {
        match (self.layers.get(index), self.layers.get(index + 1)) {
            (Some(row), Some(next)) => next.depth > row.depth,
            _ => false,
        }
    }

    /// Indices into `layers` of the rows that no collapsed ancestor hides.
    pub fn uncollapsed(&self, collapsed: &BTreeSet<String>) -> Vec<usize> {
        let mut closed_at = None;
        let mut open = Vec::with_capacity(self.layers.len());
        for (index, row) in self.layers.iter().enumerate() {
            if closed_at.is_some_and(|depth| row.depth > depth) {
                continue;
            }
            closed_at = collapsed.contains(&row.id).then_some(row.depth);
            open.push(index);
        }
        open
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenValue {
    Color(ColorRgba),
    Number(f32),
    Text(String),
    Switch(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub struct DesignToken {
    /// `collection.name`, without a leading `$`.
    pub name: String,
    pub value: TokenValue,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DesignScene {
    pub artboards: Vec<Artboard>,
    /// Sorted by name.
    pub tokens: Vec<DesignToken>,
}

impl DesignScene {
    pub fn of(staged: &StagedDocument) -> Self {
        Self::from_view(&staged.linked.document, &staged.resolved)
    }

    fn from_view(doc: &AkDesignDocument, view: &ResolvedView) -> Self {
        let artboards = artboard_roots(doc, view)
            .into_iter()
            .map(|root| artboard(doc, view, root))
            .collect();
        let tokens = view
            .tokens
            .values
            .iter()
            .map(|(name, value)| DesignToken {
                name: name.clone(),
                value: match value {
                    VariableValue::Color(color) => TokenValue::Color(*color),
                    VariableValue::Float(number) => TokenValue::Number(*number),
                    VariableValue::String(text) => TokenValue::Text(text.clone()),
                    VariableValue::Boolean(on) => TokenValue::Switch(*on),
                    VariableValue::Alias { collection, name } => {
                        TokenValue::Text(format!("${collection}.{name}"))
                    }
                },
            })
            .collect();
        Self { artboards, tokens }
    }

    pub fn artboard(&self, id: &str) -> Option<&Artboard> {
        self.artboards.iter().find(|board| board.id == id)
    }
}

/// An occurrence and the node it shows.
type Placed = (OccurrenceId, NodeId);

/// Everything placed directly on a page or in one of its sections, in page order.
fn artboard_roots(doc: &AkDesignDocument, view: &ResolvedView) -> Vec<Placed> {
    let mut pending = Vec::new();
    for page in &doc.pages {
        if page.id.as_str() == INTERNAL_COMPONENTS_PAGE_ID {
            continue;
        }
        for id in &page.root_children {
            match resolve_root_occurrence(doc, view, id) {
                Some(found) => pending.push((found.occ_id, found.source_id)),
                None => tracing::warn!(node = %id, "design page lists a node that does not exist"),
            }
        }
    }
    pending.reverse();
    let mut roots = Vec::new();
    while let Some((occurrence, source)) = pending.pop() {
        let Some(found) = resolve_occurrence(doc, view, &occurrence, &source) else {
            tracing::warn!(node = %source, "design section lists a node that does not exist");
            continue;
        };
        if !is_drawn(&found.node) || found.node.kind == NodeKind::Slice {
            continue;
        }
        if found.node.kind == NodeKind::Section {
            pending.extend(found.children.into_iter().rev());
        } else {
            roots.push((occurrence, source));
        }
    }
    roots
}

fn is_drawn(node: &NodeRecord) -> bool {
    node.visible && node.opacity > 0.0
}

struct Pending {
    occurrence: OccurrenceId,
    source: NodeId,
    depth: usize,
    /// What the clipping ancestors leave; the outer `None` means nothing clips.
    clip: Option<Option<PageRect>>,
}

fn artboard(doc: &AkDesignDocument, view: &ResolvedView, (top, root): Placed) -> Artboard {
    let mut board = Artboard {
        id: root.as_str().to_owned(),
        name: String::new(),
        layers: Vec::new(),
        hidden: 0,
    };
    let mut unplaced = 0_usize;
    let mut stack = vec![Pending {
        occurrence: top,
        source: root,
        depth: 0,
        clip: None,
    }];
    while let Some(at) = stack.pop() {
        let Some(found) = resolve_occurrence(doc, view, &at.occurrence, &at.source) else {
            unplaced += 1;
            continue;
        };
        let node = found.node.as_ref();
        if !is_drawn(node) {
            board.hidden += 1;
            continue;
        }
        if node.kind == NodeKind::Slice {
            continue;
        }
        let bounds = page_box(view, &at.occurrence, node);
        unplaced += usize::from(bounds.is_none());
        let reach = match at.clip {
            None => bounds,
            Some(clip) => bounds
                .zip(clip)
                .and_then(|(bounds, clip)| bounds.intersection(clip)),
        };
        let clip = if node.clips_content {
            Some(reach)
        } else {
            at.clip
        };
        let mut children = found.children.clone();
        // The stack hands them out from the back, so the topmost child goes in first.
        if !node.auto_layout.as_ref().is_some_and(|l| l.reverse_z_index) {
            children.reverse();
        }
        stack.extend(children.into_iter().map(|(occurrence, source)| Pending {
            occurrence,
            source,
            depth: at.depth + 1,
            clip,
        }));
        let name = display_name(node);
        if at.depth == 0 {
            board.name.clone_from(&name);
        }
        board.layers.push(LayerRow {
            id: at.occurrence.as_str().to_owned(),
            name,
            kind: if at.depth == 0 {
                LayerKind::Artboard
            } else {
                LayerKind::of(node)
            },
            depth: at.depth,
            bounds,
            reach,
            fill: layer_fill(node),
            text: node.text.as_ref().map(|text| text.content.clone()),
        });
    }
    if unplaced > 0 {
        tracing::warn!(artboard = %board.id, unplaced, "design layers without a box cannot be outlined");
    }
    board
}

fn display_name(node: &NodeRecord) -> String {
    let name = node.name.trim();
    let name = if name.is_empty() {
        node.id.as_str()
    } else {
        name
    };
    name.to_owned()
}

fn page_box(view: &ResolvedView, id: &OccurrenceId, node: &NodeRecord) -> Option<PageRect> {
    let transform = *view.world_transforms.get(id)?;
    let (width, height) = view
        .layout
        .get(id)
        .map_or((node.width, node.height), |place| {
            (place.width, place.height)
        });
    let parts = [
        transform.m00,
        transform.m01,
        transform.m02,
        transform.m10,
        transform.m11,
        transform.m12,
        width,
        height,
    ];
    if parts.iter().any(|part| !part.is_finite()) {
        return None;
    }
    let (x0, y0, x1, y1) =
        transformed_rect_aabb(transform, 0.0, 0.0, width.max(0.0), height.max(0.0));
    Some(PageRect::from_corners(
        x0.into(),
        y0.into(),
        x1.into(),
        y1.into(),
    ))
}

fn layer_fill(node: &NodeRecord) -> Option<LayerFill> {
    if !matches!(node.kind, NodeKind::Text | NodeKind::TextPath) {
        return topmost_paint(node, &node.fills);
    }
    let token = |token: &str, color| LayerFill {
        label: token_label(token),
        color,
    };
    let plain = |color: ColorRgba| LayerFill {
        label: color.to_hex_string(),
        color: Some(color),
    };
    match node_text_paint_source(node) {
        TextPaintSource::Fills(paints) | TextPaintSource::FillStyle { paints, .. } => {
            topmost_paint(node, paints)
        }
        TextPaintSource::FillToken(name) | TextPaintSource::ColorToken(name) => {
            Some(token(name, None))
        }
        TextPaintSource::ColorWithToken { color, token: name } => Some(token(name, Some(color))),
        TextPaintSource::Color(color) => Some(plain(color)),
        TextPaintSource::DefaultBlack => Some(plain(ColorRgba::default())),
        TextPaintSource::StyleRef(name) => Some(LayerFill {
            label: name.to_owned(),
            color: None,
        }),
        TextPaintSource::NoFill => None,
    }
}

fn topmost_paint(node: &NodeRecord, paints: &[Paint]) -> Option<LayerFill> {
    let index = paints
        .iter()
        .rposition(|paint| paint.visible && paint.opacity > 0.0)?;
    let paint = &paints[index];
    let named = |label: &str| LayerFill {
        label: label.to_owned(),
        color: None,
    };
    Some(match &paint.kind {
        PaintKind::Solid { color, token_ref } => {
            let shown = ColorRgba {
                a: color.a * paint.opacity,
                ..*color
            };
            let bound = token_ref.as_deref().or_else(|| {
                effective_binding(&node.variable_bindings.fields, BindingField::Fill(index))
            });
            LayerFill {
                label: bound.map_or_else(|| shown.to_hex_string(), token_label),
                color: Some(shown),
            }
        }
        PaintKind::GradientLinear { .. } => named("Linear gradient"),
        PaintKind::GradientRadial { .. } => named("Radial gradient"),
        PaintKind::GradientAngular { .. } => named("Angular gradient"),
        PaintKind::GradientDiamond { .. } => named("Diamond gradient"),
        PaintKind::Image { .. } => named("Image"),
        PaintKind::Video { .. } => named("Video"),
        PaintKind::Pattern { .. } => named("Pattern"),
        PaintKind::Custom { kind, .. } => named(kind),
    })
}

fn token_label(name: &str) -> String {
    format!("${}", name.trim_start_matches('$'))
}
