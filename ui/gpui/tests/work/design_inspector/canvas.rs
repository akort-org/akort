//! Zoom, pan, hover and selection through window events, checked by what lies under the pointer.

use std::sync::Arc;

use akort_design_host::DesignBundle;
use akort_gpui::views::design_inspector::{ArtifactFetchState, approve_block};
use akort_gpui::views::details::open_design_inspector;
use gpui::{Modifiers, Pixels, Point, ScrollDelta, ScrollEvent, TestAppContext, point, px, size};

use super::bench::{
    Bench, CANVAS, PIN_INPUT, Surface, blank_design, first_design, key_of, version,
};

/// The page point at `offset` from the middle of the canvas, as a note placed there says.
fn page_at(bench: &mut Bench<'_>, offset: [f32; 2]) -> [f64; 2] {
    let center = bench.bounds(CANVAS).center();
    bench.click_at(point(center.x + px(offset[0]), center.y + px(offset[1])));
    let pin = bench.ui(|ui| ui.pending_pin.take()).expect("on the design");
    [pin.x, pin.y]
}

/// Window pixels for one page unit.
fn zoom(bench: &mut Bench<'_>) -> f64 {
    let [above, below] = [-40.0, 40.0].map(|y| page_at(bench, [0.0, y])[1]);
    80.0 / (below - above)
}

fn scroll(bench: &mut Bench<'_>, x: f32, y: f32) {
    let position = bench.bounds(CANVAS).center();
    bench.vcx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(x), px(y))),
        modifiers: Modifiers::none(),
        ..Default::default()
    });
    bench.draw();
}

fn assert_near(actual: f64, expected: f64) {
    let gap = (actual - expected).abs();
    assert!(gap < 0.5, "{actual} is not {expected}");
}

#[gpui::test]
fn the_zoom_buttons_zoom_around_the_middle(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.click("design-pin-mode");
    let fitted = zoom(&mut bench);
    assert!(
        (fitted - 1.0).abs() < 0.01,
        "a small design is not enlarged"
    );

    bench.click("design-zoom-in");
    let closer = zoom(&mut bench);
    assert!((closer - 1.25).abs() < 0.01, "{closer}");
    let [x, y] = page_at(&mut bench, [0.0, 0.0]);
    assert_near(x, 300.0);
    assert_near(y, 200.0);

    bench.click("design-zoom-out");
    bench.click("design-zoom-out");
    let farther = zoom(&mut bench);
    assert!((farther - 0.8).abs() < 0.01, "{farther}");
}

#[gpui::test]
fn zoom_out_shrinks_a_design_fitted_below_the_usual_minimum(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &blank_design(200, 8_000));
    bench.vcx.simulate_resize(size(px(1_300.0), px(700.0)));
    bench.draw();
    bench.click("design-pin-mode");
    let fitted = zoom(&mut bench);
    assert!(fitted < 0.1, "{fitted} is not below the usual minimum");
    bench.click("design-zoom-out");
    let first = zoom(&mut bench);
    assert!(first < fitted, "zoom out enlarged the design to {first}");
    bench.click("design-zoom-out");
    let second = zoom(&mut bench);
    assert!(second < first);
}

#[gpui::test]
fn scrolling_pans_a_zoomed_design_and_leaves_a_fitted_one(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &blank_design(1_600, 1_600));
    bench.click("design-pin-mode");
    let middle = page_at(&mut bench, [0.0, 0.0]);
    scroll(&mut bench, -60.0, -60.0);
    assert_eq!(page_at(&mut bench, [0.0, 0.0]), middle, "nothing to reveal");

    for _ in 0..3 {
        bench.click("design-zoom-in");
    }
    let zoom = zoom(&mut bench);
    let before = page_at(&mut bench, [0.0, 0.0]);
    scroll(&mut bench, 0.0, -60.0);
    let after = page_at(&mut bench, [0.0, 0.0]);
    assert_near(after[1], before[1] + 60.0 / zoom);
    assert_near(after[0], before[0]);

    // However far it is scrolled, the design stays in reach.
    scroll(&mut bench, 0.0, -100_000.0);
    let end = page_at(&mut bench, [0.0, 0.0]);
    assert!(end[1] > after[1] && end[1] < 1_600.0, "{end:?}");
}

fn click_layer(bench: &mut Bench<'_>, at: Point<Pixels>) -> Option<String> {
    bench.click_at(at);
    bench.ui(|ui| ui.selected_layer_id.clone())
}

#[gpui::test]
fn the_pointer_finds_the_layer_that_is_painted_there(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    let places = [
        ([140.0, 134.0], Some("home/card/chip")),
        ([135.0, 85.0], Some("home/card/title")),
        ([300.0, 180.0], Some("home/card")),
        ([450.0, 300.0], None),
    ];
    for (at, layer) in places {
        let at = bench.on_home(at);
        bench.vcx.simulate_mouse_move(at, None, Modifiers::none());
        bench.draw();
        let hovered = bench.ui(|ui| ui.hovered_layer_id.clone());
        assert_eq!(hovered.as_deref(), layer);
        assert_eq!(click_layer(&mut bench, at).as_deref(), layer);
        assert!(bench.has("design-selected-layer-card"));
    }
}

#[gpui::test]
fn the_empty_corners_around_a_rotated_layer_do_not_count(cx: &mut TestAppContext) {
    let source = concat!(
        "design \"Turned\" version=1 {\n",
        "artboard \"Home\" id=\"home\" x=100 y=50 w=400 h=300 layout=none fill=#ffffff {\n",
        "rect \"Turned\" id=\"turned\" x=200 y=100 w=100 h=100 rotation=45 fill=#ff0000\n}\n}\n",
    );
    let design = DesignBundle::inline(source).expect("a small design fits");
    let mut bench = Bench::reviewing(cx, &design);
    let loaded = bench.ui(|ui| ui.fetch_state.design().cloned());
    let loaded = loaded.expect("the design is loaded");
    let layer = loaded.scene.artboards[0]
        .layer("home/turned")
        .expect("listed");
    let around = layer.bounds.expect("placed");
    assert!(around.width > 140.0, "{around:?}");
    let (left, top) = (around.x as f32, around.y as f32);
    let half = around.width as f32 / 2.0;

    let middle = bench.on_home([left + half, top + half]);
    assert_eq!(
        click_layer(&mut bench, middle).as_deref(),
        Some("home/turned")
    );
    let corner = bench.on_home([left + 10.0, top + 10.0]);
    assert_eq!(click_layer(&mut bench, corner), None);
}

#[gpui::test]
fn collapsing_a_layer_hides_its_rows_but_nothing_on_the_canvas(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    assert!(bench.has("design-layer-home/card/title") && bench.has("design-layer-home/card/chip"));
    bench.click("design-toggle-home/card");
    assert!(bench.has("design-layer-home/card"));
    assert!(
        !bench.has("design-layer-home/card/title") && !bench.has("design-layer-home/card/chip")
    );

    let title = bench.on_home([135.0, 85.0]);
    assert_eq!(
        click_layer(&mut bench, title).as_deref(),
        Some("home/card/title")
    );

    bench.click("design-toggle-home/card");
    assert!(bench.has("design-layer-home/card/title") && bench.has("design-layer-home/card/chip"));
}

#[gpui::test]
fn a_picture_with_an_unknown_origin_shows_a_notice_and_takes_no_notes(cx: &mut TestAppContext) {
    // Shrunk to fit, so no sharper picture is drawn, which would bring its own origin.
    let design = blank_design(2_400, 2_400);
    let reviewed = version(1, &design);
    let key = key_of(&reviewed);
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(reviewed);
    let mut loaded = bench.load(&design);
    let first = loaded.first.as_mut().expect("a first artboard");
    first.result.as_mut().expect("a picture").origin = None;
    bench.set_fetch_state(ArtifactFetchState::Loaded {
        key: key.clone(),
        design: Arc::new(loaded),
    });
    bench.until_drawn();
    assert!(bench.has("design-canvas-notice"));

    bench.click("design-pin-mode");
    bench.click(CANVAS);
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
    bench.click("design-layer-blank");
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
    assert_eq!(bench.status(), "This picture cannot take notes");
    let blocked = bench.on_session(|s, cx| approve_block(s, &key, cx));
    assert_eq!(blocked, None, "the owner still sees the design");
}

#[gpui::test]
fn details_and_the_standalone_inspector_show_a_loaded_design(cx: &mut TestAppContext) {
    let design = first_design();
    let mut bench = Bench::start(cx, Surface::Details);
    bench.on_session(|s, cx| open_design_inspector(s, None, cx));
    bench.client.serve(&design);
    bench.arrive(version(1, &design));
    bench.until_drawn();
    assert!(bench.has("design-tab-Design"));
    for surface in [Surface::Details, Surface::Inspector] {
        bench.show(surface);
        bench.until_drawn();
        assert!(!bench.has("design-canvas-notice"));
        assert!(!bench.has("design-external-fig-card"));
        assert!(bench.has("design-approve") && !bench.has("design-revoke-waiver"));

        bench.click("design-pin-mode");
        bench.click(CANVAS);
        bench.write(PIN_INPUT, "Make this larger");
        assert!(bench.has("design-pin-send"));
        bench.click("design-layer-home/card/chip");
        assert!(bench.has(CANVAS) && bench.has("design-selected-layer-card"));
    }
}
