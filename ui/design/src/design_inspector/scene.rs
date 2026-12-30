//! What a loaded design holds: its artboards, their layers in page space and its tokens.

use std::collections::BTreeSet;
use std::sync::Arc;

use akort_design::NodeId;
use akort_design::ir::{
    AkDesignDocument, ColorRgba, INTERNAL_COMPONENTS_PAGE_ID, NodeKind, NodeRecord, OccurrenceId,
    ResolvedView, StrokeAlign, Transform2D, VariableValue,
};
use akort_design::layout::{
    ResolvedOccurrence, resolve_occurrence, resolve_root_occurrence, transformed_rect_aabb,
};
use akort_design_host::StagedDocument;

use crate::v1;

mod fill;
mod shape;
#[cfg(test)]
mod tests;

use fill::layer_fill;
pub use shape::{Clip, LayerShape, PageRect};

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
    /// The layer's own rectangle inside `bounds`; `None` without an area.
    pub shape: Option<LayerShape>,
    pub clip: Option<Arc<Clip>>,
    /// A mask, or a part of one, only cuts others and is never seen itself.
    pub is_mask: bool,
    pub fill: Option<LayerFill>,
    pub text: Option<String>,
}

impl LayerRow {
    /// Whether the layer lies under a page point; its unpainted parts and round corners count.
    pub fn is_at(&self, point: [f64; 2]) -> bool {
        let is_inside = |shape: &LayerShape| shape.contains(point);
        !self.is_mask
            && self.shape.as_ref().is_some_and(is_inside)
            && Clip::let_through(self.clip.as_ref(), point)
    }

    /// The middle of what clips and masks leave of the layer; `None` if nothing can be seen.
    pub fn visible_middle(&self) -> Option<[f64; 2]> {
        if let Some(shape) = &self.shape {
            return shape::visible_middle(shape, self.clip.as_ref());
        }
        // A line has no area, but it has a middle.
        let middle = self.bounds?.middle();
        Clip::let_through(self.clip.as_ref(), middle).then_some(middle)
    }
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
    /// The size of the artboard's own box in page units.
    pub fn size(&self) -> Option<[f64; 2]> {
        let place = self.layers.first()?.bounds?;
        Some([place.width, place.height])
    }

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

struct Pending<'a> {
    found: ResolvedOccurrence<'a>,
    depth: usize,
    clip: Option<Arc<Clip>>,
    is_mask: bool,
}

fn artboard(doc: &AkDesignDocument, view: &ResolvedView, (top, root): Placed) -> Artboard {
    let mut board = Artboard {
        id: root.as_str().to_owned(),
        name: String::new(),
        layers: Vec::new(),
        hidden: 0,
    };
    let mut unplaced = 0_usize;
    let mut stack = Vec::new();
    match resolve_occurrence(doc, view, &top, &root) {
        Some(found) => stack.push(Pending {
            found,
            depth: 0,
            clip: None,
            is_mask: false,
        }),
        None => unplaced += 1,
    }
    while let Some(at) = stack.pop() {
        let node = at.found.node.as_ref();
        if !is_drawn(node) {
            board.hidden += 1;
            continue;
        }
        if node.kind == NodeKind::Slice {
            continue;
        }
        let occurrence = &at.found.occ_id;
        let bounds = page_box(view, occurrence, node);
        unplaced += usize::from(bounds.is_none());
        let shape = shape_of(view, occurrence, node);
        let clip = if node.clips_content {
            Some(Arc::new(Clip {
                shape: shape.clone(),
                outer: at.clip.clone(),
            }))
        } else {
            at.clip.clone()
        };
        let mut children = at.found.children.clone();
        if node.auto_layout.as_ref().is_some_and(|l| l.reverse_z_index) {
            children.reverse();
        }
        let below = stack.len();
        // What masks the siblings painted after it, up to the next mask.
        let mut masked = clip.clone();
        for (occurrence, source) in &children {
            let Some(found) = resolve_occurrence(doc, view, occurrence, source) else {
                unplaced += 1;
                continue;
            };
            let is_mask = found.node.visible && found.node.is_mask;
            if is_mask {
                masked = mask_clip(view, &found, clip.as_ref());
            }
            stack.push(Pending {
                clip: if is_mask {
                    clip.clone()
                } else {
                    masked.clone()
                },
                found,
                depth: at.depth + 1,
                is_mask: at.is_mask || is_mask,
            });
        }
        // The stack hands them out from the back, so the first child must come last.
        stack[below..].reverse();
        let name = display_name(node);
        if at.depth == 0 {
            board.name.clone_from(&name);
        }
        board.layers.push(LayerRow {
            id: occurrence.as_str().to_owned(),
            name,
            kind: if at.depth == 0 {
                LayerKind::Artboard
            } else {
                LayerKind::of(node)
            },
            depth: at.depth,
            bounds,
            shape,
            clip: at.clip,
            is_mask: at.is_mask,
            fill: layer_fill(node),
            text: node.text.as_ref().map(|text| text.content.clone()),
        });
    }
    if unplaced > 0 {
        tracing::warn!(artboard = %board.id, unplaced, "design layers without a box cannot be outlined");
    }
    board
}

/// Cuts at the rectangle of a mask that cannot let anything through beside it; other masks do not cut here.
fn mask_clip(
    view: &ResolvedView,
    mask: &ResolvedOccurrence<'_>,
    outer: Option<&Arc<Clip>>,
) -> Option<Arc<Clip>> {
    let node = mask.node.as_ref();
    let is_box = matches!(
        node.kind,
        NodeKind::Rectangle | NodeKind::RoundedRectangle | NodeKind::Ellipse
    );
    let reaches_out = node.strokes.iter().any(|stroke| {
        stroke.paint.visible && stroke.weight > 0.0 && stroke.align != StrokeAlign::Inside
    });
    let has_effect = node.effects.iter().any(|effect| effect.visible);
    if !is_box || reaches_out || has_effect || !mask.children.is_empty() {
        return outer.cloned();
    }
    Some(Arc::new(Clip {
        shape: shape_of(view, &mask.occ_id, node),
        outer: outer.cloned(),
    }))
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

fn place_of(
    view: &ResolvedView,
    id: &OccurrenceId,
    node: &NodeRecord,
) -> Option<(Transform2D, f32, f32)> {
    let transform = *view.world_transforms.get(id)?;
    let place = view.layout.get(id);
    let (width, height) = place.map_or((node.width, node.height), |at| (at.width, at.height));
    Some((transform, width.max(0.0), height.max(0.0)))
}

fn shape_of(view: &ResolvedView, id: &OccurrenceId, node: &NodeRecord) -> Option<LayerShape> {
    let (transform, width, height) = place_of(view, id, node)?;
    LayerShape::new(transform, width, height)
}

fn page_box(view: &ResolvedView, id: &OccurrenceId, node: &NodeRecord) -> Option<PageRect> {
    let (transform, width, height) = place_of(view, id, node)?;
    let (x0, y0, x1, y1) = transformed_rect_aabb(transform, 0.0, 0.0, width, height);
    let corners = [x0, y0, x1, y1].map(f64::from);
    let [x0, y0, x1, y1] = corners;
    let is_finite = corners.iter().all(|corner| corner.is_finite());
    is_finite.then(|| PageRect::from_corners(x0, y0, x1, y1))
}
