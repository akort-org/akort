use akort_design::ir::{
    AutoLayout, BlendMode, Effect, EffectKind, LayoutBox, PageMeta, Paint, PaintKind, TextData,
    Transform2D,
};

use super::*;

/// A document and the view the engine would resolve for it, built by hand.
#[derive(Default)]
struct Fixture {
    doc: AkDesignDocument,
    view: ResolvedView,
}

impl Fixture {
    fn page(mut self, id: &str, roots: &[&str]) -> Self {
        self.doc.pages.push(PageMeta {
            id: NodeId::from(id),
            root_children: roots.iter().map(|id| NodeId::from(*id)).collect(),
            ..PageMeta::default()
        });
        self
    }

    fn node(mut self, node: NodeRecord, place: Transform2D, size: [f32; 2]) -> Self {
        let occurrence = OccurrenceId::new(node.id.as_str());
        self.view.world_transforms.insert(occurrence.clone(), place);
        self.view.layout.insert(
            occurrence,
            LayoutBox {
                width: size[0],
                height: size[1],
                ..LayoutBox::default()
            },
        );
        self.doc.nodes.insert(node.id.clone(), node);
        self
    }

    fn scene(&self) -> DesignScene {
        DesignScene::from_view(&self.doc, &self.view)
    }
}

fn node(id: &str, kind: NodeKind, children: &[&str]) -> NodeRecord {
    NodeRecord {
        id: NodeId::from(id),
        name: format!("Name of {id}"),
        kind,
        children: children.iter().map(|id| NodeId::from(*id)).collect(),
        ..NodeRecord::default()
    }
}

fn at(x: f32, y: f32) -> Transform2D {
    Transform2D {
        m02: x,
        m12: y,
        ..Transform2D::identity()
    }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> PageRect {
    PageRect {
        x,
        y,
        width,
        height,
    }
}

fn ids(board: &Artboard) -> Vec<&str> {
    board.layers.iter().map(|layer| layer.id.as_str()).collect()
}

fn solid(color: ColorRgba, token: Option<&str>) -> Paint {
    Paint {
        kind: PaintKind::Solid {
            color,
            token_ref: token.map(str::to_owned),
        },
        ..Paint::default()
    }
}

#[test]
fn only_an_external_reference_is_a_linked_figma_file() {
    use v1::design_artifact::Source;
    let artifact = |source| v1::DesignArtifact {
        source,
        ..Default::default()
    };
    let fig = artifact(Some(Source::Path("ui/map.fig".to_owned())));
    let native = ArtifactSource::of(&fig).unwrap();
    assert_eq!(native, ArtifactSource::Native { path: "ui/map.fig" });
    assert_eq!(native.figma_url(), None);

    let link = artifact(Some(Source::ExternalRef(
        "https://www.figma.com/design/abc".to_owned(),
    )));
    let linked = ArtifactSource::of(&link).unwrap();
    assert!(matches!(linked, ArtifactSource::LinkedFigma { .. }));
    assert_eq!(linked.figma_url(), Some("https://www.figma.com/design/abc"));

    let key = artifact(Some(Source::ExternalRef("figma:abc".to_owned())));
    assert_eq!(ArtifactSource::of(&key).unwrap().figma_url(), None);
    assert_eq!(ArtifactSource::of(&artifact(None)), None);
}

#[test]
fn layers_are_flattened_in_paint_order_with_page_space_boxes() {
    let quarter_turn = Transform2D {
        m00: 0.0,
        m01: -1.0,
        m02: 60.25,
        m10: 1.0,
        m11: 0.0,
        m12: 20.5,
    };
    let mut label = node("label", NodeKind::Text, &[]);
    label.text = Some(TextData {
        content: "Hello".to_owned(),
        ..TextData::default()
    });
    let scene = Fixture::default()
        .page("p", &["board"])
        .node(
            node("board", NodeKind::Frame, &["group", "top"]),
            at(10.25, 20.5),
            [200.0, 100.0],
        )
        .node(
            node("group", NodeKind::Group, &["label"]),
            at(10.25, 20.5),
            [50.0, 50.0],
        )
        .node(label, quarter_turn, [30.0, 10.0])
        .node(node("top", NodeKind::Icon, &[]), at(40.0, 30.0), [8.0, 8.0])
        .scene();

    let board = scene.artboard("board").unwrap();
    assert_eq!(board.name, "Name of board");
    assert_eq!(ids(board), ["board", "group", "label", "top"]);
    let shape: Vec<_> = board.layers.iter().map(|l| (l.kind, l.depth)).collect();
    assert_eq!(
        shape,
        [
            (LayerKind::Artboard, 0),
            (LayerKind::Frame, 1),
            (LayerKind::Text, 2),
            (LayerKind::Icon, 1),
        ]
    );
    assert_eq!(
        board.layers[0].bounds,
        Some(rect(10.25, 20.5, 200.0, 100.0))
    );
    let label = board.layer("label").unwrap();
    assert_eq!(label.bounds, Some(rect(50.25, 20.5, 10.0, 30.0)));
    assert_eq!(label.text.as_deref(), Some("Hello"));
}

#[test]
fn sections_are_opened_and_internal_or_hidden_roots_are_left_out() {
    let mut off = node("off", NodeKind::Frame, &[]);
    off.visible = false;
    let size = [10.0, 10.0];
    let scene = Fixture::default()
        .page("p", &["section", "off", "last"])
        .page(INTERNAL_COMPONENTS_PAGE_ID, &["master"])
        .node(
            node("section", NodeKind::Section, &["a", "cut", "b"]),
            at(0.0, 0.0),
            size,
        )
        .node(node("a", NodeKind::Frame, &[]), at(0.0, 0.0), size)
        .node(node("cut", NodeKind::Slice, &[]), at(0.0, 0.0), size)
        .node(node("b", NodeKind::Frame, &[]), at(0.0, 0.0), size)
        .node(off, at(0.0, 0.0), size)
        .node(node("last", NodeKind::Frame, &[]), at(0.0, 0.0), size)
        .node(node("master", NodeKind::Component, &[]), at(0.0, 0.0), size)
        .scene();
    let boards: Vec<_> = scene.artboards.iter().map(|b| b.id.as_str()).collect();
    assert_eq!(boards, ["a", "b", "last"]);
}

#[test]
fn clipping_ancestors_limit_what_can_be_hit_but_not_the_box() {
    let mut board = node("board", NodeKind::Frame, &["partly", "outside"]);
    board.clips_content = true;
    let scene = Fixture::default()
        .page("p", &["board"])
        .node(board, at(0.0, 0.0), [100.0, 100.0])
        .node(
            node("partly", NodeKind::Rectangle, &[]),
            at(90.0, 0.0),
            [20.0, 20.0],
        )
        .node(
            node("outside", NodeKind::Rectangle, &[]),
            at(200.0, 0.0),
            [20.0, 20.0],
        )
        .scene();
    let board = &scene.artboards[0];
    let partly = board.layer("partly").unwrap();
    assert_eq!(partly.bounds, Some(rect(90.0, 0.0, 20.0, 20.0)));
    assert_eq!(partly.visible_middle(), Some([95.0, 10.0]));
    assert!(partly.is_at([95.0, 10.0]) && !partly.is_at([105.0, 10.0]));
    let outside = board.layer("outside").unwrap();
    assert_eq!(outside.bounds, Some(rect(200.0, 0.0, 20.0, 20.0)));
    assert_eq!(outside.visible_middle(), None);
    assert!(!outside.is_at([210.0, 10.0]));
}

#[test]
fn hidden_layers_are_counted_and_unplaced_ones_have_no_box() {
    let mut off = node("off", NodeKind::Rectangle, &["below"]);
    off.visible = false;
    let mut clear = node("clear", NodeKind::Rectangle, &[]);
    clear.opacity = 0.0;
    let size = [10.0, 10.0];
    let mut fixture = Fixture::default()
        .page("p", &["board"])
        .node(
            node("board", NodeKind::Frame, &["off", "clear", "lost"]),
            at(0.0, 0.0),
            size,
        )
        .node(off, at(0.0, 0.0), size)
        .node(node("below", NodeKind::Rectangle, &[]), at(0.0, 0.0), size)
        .node(clear, at(0.0, 0.0), size)
        .node(node("lost", NodeKind::Rectangle, &[]), at(0.0, 0.0), size);
    fixture
        .view
        .world_transforms
        .remove(&OccurrenceId::new("lost"));
    let scene = fixture.scene();
    let board = &scene.artboards[0];
    assert_eq!(ids(board), ["board", "lost"]);
    assert_eq!(board.hidden, 2);
    assert_eq!(board.layers[1].bounds, None);
}

#[test]
fn a_reversed_stack_is_listed_the_way_it_is_painted() {
    let mut board = node("board", NodeKind::Frame, &["first", "second"]);
    board.auto_layout = Some(AutoLayout {
        reverse_z_index: true,
        ..AutoLayout::default()
    });
    let size = [10.0, 10.0];
    let scene = Fixture::default()
        .page("p", &["board"])
        .node(board, at(0.0, 0.0), size)
        .node(node("first", NodeKind::Rectangle, &[]), at(0.0, 0.0), size)
        .node(node("second", NodeKind::Rectangle, &[]), at(0.0, 0.0), size)
        .scene();
    assert_eq!(ids(&scene.artboards[0]), ["board", "second", "first"]);
}

#[test]
fn a_fill_is_the_topmost_visible_paint_and_names_its_token() {
    let red = ColorRgba::new(1.0, 0.0, 0.0, 1.0);
    let blue = ColorRgba::new(0.0, 0.0, 1.0, 1.0);
    let hidden = Paint {
        visible: false,
        ..solid(blue, None)
    };
    let mut shape = node("shape", NodeKind::Rectangle, &[]);
    assert_eq!(layer_fill(&shape), None);

    shape.fills = vec![solid(blue, None), solid(red, None), hidden];
    let fill = layer_fill(&shape).unwrap();
    assert_eq!((fill.label.as_str(), fill.color), ("#ff0000", Some(red)));

    shape.fills = vec![solid(red, Some("tok.brand"))];
    let fill = layer_fill(&shape).unwrap();
    assert_eq!((fill.label.as_str(), fill.color), ("$tok.brand", Some(red)));

    let text = node("text", NodeKind::Text, &[]);
    assert_eq!(layer_fill(&text).unwrap().label, "#000000");
}

#[test]
fn tokens_keep_their_type_and_order() {
    let mut fixture = Fixture::default();
    let red = ColorRgba::new(1.0, 0.0, 0.0, 1.0);
    let values = &mut fixture.view.tokens.values;
    values.insert("tok.space".to_owned(), VariableValue::Float(8.0));
    values.insert("tok.brand".to_owned(), VariableValue::Color(red));
    values.insert("tok.on".to_owned(), VariableValue::Boolean(true));
    let tokens = fixture.scene().tokens;
    let found: Vec<_> = tokens.iter().map(|t| (t.name.as_str(), &t.value)).collect();
    assert_eq!(
        found,
        [
            ("tok.brand", &TokenValue::Color(red)),
            ("tok.on", &TokenValue::Switch(true)),
            ("tok.space", &TokenValue::Number(8.0)),
        ]
    );
}

#[test]
fn collapsing_a_layer_hides_everything_below_it() {
    let row = |id: &str, depth| LayerRow {
        id: id.to_owned(),
        name: id.to_owned(),
        kind: LayerKind::Frame,
        depth,
        bounds: None,
        shape: None,
        clip: None,
        is_mask: false,
        fill: None,
        text: None,
    };
    let board = Artboard {
        id: "a".to_owned(),
        name: "a".to_owned(),
        layers: vec![
            row("a", 0),
            row("b", 1),
            row("c", 2),
            row("d", 3),
            row("e", 1),
        ],
        hidden: 0,
    };
    let collapsed = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
    assert_eq!(board.uncollapsed(&collapsed(&[])), [0, 1, 2, 3, 4]);
    assert_eq!(board.uncollapsed(&collapsed(&["b", "c"])), [0, 1, 4]);
    assert_eq!(board.uncollapsed(&collapsed(&["a"])), [0]);
    assert!(board.has_children(1));
    assert!(!board.has_children(3));
    assert!(!board.has_children(4));
}

/// Turned by 45 degrees around its upper left corner.
fn turned(x: f32, y: f32) -> Transform2D {
    let half = std::f32::consts::FRAC_1_SQRT_2;
    Transform2D {
        m00: half,
        m01: -half,
        m02: x,
        m10: half,
        m11: half,
        m12: y,
    }
}

#[test]
fn a_turned_layer_is_hit_in_its_rectangle_and_not_in_the_corners_of_its_box() {
    let mut window = node("window", NodeKind::Frame, &["wide"]);
    window.clips_content = true;
    let scene = Fixture::default()
        .page("p", &["board"])
        .node(
            node("board", NodeKind::Frame, &["window"]),
            at(0.0, 0.0),
            [100.0, 100.0],
        )
        .node(window, turned(50.0, 0.0), [40.0, 40.0])
        .node(
            node("wide", NodeKind::Rectangle, &[]),
            at(0.0, 0.0),
            [50.0, 100.0],
        )
        .scene();
    let board = &scene.artboards[0];
    let window = board.layer("window").unwrap();
    let place = window.bounds.unwrap();
    let corner = [place.x + 2.0, place.y + 2.0];
    assert!(place.x < 25.0 && !window.is_at(corner));
    assert!(window.is_at([50.0, 28.0]));

    // An upright layer in it is cut along the turned edges.
    let wide = board.layer("wide").unwrap();
    assert!(!wide.is_at(corner) && wide.is_at([45.0, 28.0]));
    let [x, y] = wide.visible_middle().unwrap();
    assert!(wide.is_at([x, y]));
    assert!((y - 28.28).abs() < 0.1 && x > 35.0 && x < 45.0, "{x} {y}");
}

#[test]
fn a_mask_cuts_the_siblings_after_it_and_is_never_hit() {
    let size = [100.0, 100.0];
    let small = [20.0, 20.0];
    let mask = |effects: Vec<Effect>| {
        let mut mask = node("mask", NodeKind::Rectangle, &[]);
        mask.is_mask = true;
        mask.effects = effects;
        mask
    };
    let scene = |mask: NodeRecord| {
        Fixture::default()
            .page("p", &["board"])
            .node(
                node("board", NodeKind::Frame, &["before", "mask", "after"]),
                at(0.0, 0.0),
                size,
            )
            .node(node("before", NodeKind::Rectangle, &[]), at(0.0, 0.0), size)
            .node(mask, at(10.0, 10.0), small)
            .node(node("after", NodeKind::Rectangle, &[]), at(0.0, 0.0), size)
            .scene()
    };
    let (inside, beside) = ([15.0, 15.0], [50.0, 50.0]);
    let cut = scene(mask(Vec::new()));
    let layer = |id| cut.artboards[0].layer(id).unwrap();
    assert!(layer("before").is_at(beside));
    assert!(layer("after").is_at(inside) && !layer("after").is_at(beside));
    assert_eq!(layer("after").visible_middle(), Some([20.0, 20.0]));
    assert!(!layer("mask").is_at(inside));

    // A blur or shadow can let something through beside the box, so nothing is excluded.
    let soft = scene(mask(vec![Effect {
        visible: true,
        blend_mode: BlendMode::Normal,
        kind: EffectKind::LayerBlur { radius: 4.0 },
    }]));
    assert!(soft.artboards[0].layer("after").unwrap().is_at(beside));
}

#[test]
fn an_ellipse_mask_lets_nothing_through_in_the_corners_of_its_box() {
    let mut mask = node("mask", NodeKind::Ellipse, &[]);
    mask.is_mask = true;
    // Squeezed, turned and moved, so that only its own coordinates tell its corners.
    let scene = Fixture::default()
        .page("p", &["board"])
        .node(
            node("board", NodeKind::Frame, &["mask", "photo", "corner"]),
            at(0.0, 0.0),
            [200.0, 200.0],
        )
        .node(mask, turned(100.0, 0.0), [80.0, 40.0])
        .node(
            node("photo", NodeKind::Rectangle, &[]),
            at(0.0, 0.0),
            [200.0, 200.0],
        )
        // Around the first corner of the mask's rectangle, which the ellipse leaves empty.
        .node(
            node("corner", NodeKind::Rectangle, &[]),
            at(98.0, 0.0),
            [4.0, 4.0],
        )
        .scene();
    let half = f64::from(std::f32::consts::FRAC_1_SQRT_2);
    let on_page = |x: f64, y: f64| [100.0 + half * (x - y), half * (x + y)];
    let board = &scene.artboards[0];
    let photo = board.layer("photo").unwrap();
    assert!(photo.is_at(on_page(40.0, 20.0)) && photo.is_at(on_page(2.0, 20.0)));
    for (x, y) in [(3.0, 3.0), (77.0, 3.0), (77.0, 37.0), (3.0, 37.0)] {
        assert!(!photo.is_at(on_page(x, y)), "{x} {y}");
    }
    let middle = photo.visible_middle().unwrap();
    let expected = on_page(40.0, 20.0);
    assert!((0..2).all(|axis| (middle[axis] - expected[axis]).abs() < 1e-3));
    assert_eq!(board.layer("corner").unwrap().visible_middle(), None);
}
