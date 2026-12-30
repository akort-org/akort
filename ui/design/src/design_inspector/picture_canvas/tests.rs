use super::*;
use crate::design_inspector::scene::{LayerKind, LayerShape};

fn picture(size: [u32; 2], scale: f32, origin: Option<[f32; 2]>) -> ArtboardPicture {
    ArtboardPicture {
        png: Vec::new(),
        size,
        scale,
        origin,
        diagnostics: Vec::new(),
    }
}

fn map(size: [u32; 2], scale: f32, origin: Option<[f32; 2]>) -> PictureMap {
    PictureMap::of(&picture(size, scale, origin)).expect("a usable picture")
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> PageRect {
    PageRect {
        x,
        y,
        width,
        height,
    }
}

fn layer(id: &str, depth: usize, place: Option<PageRect>) -> LayerRow {
    LayerRow {
        id: id.to_owned(),
        name: id.to_owned(),
        kind: LayerKind::Frame,
        depth,
        bounds: place,
        shape: place.and_then(LayerShape::upright),
        clip: None,
        is_mask: false,
        fill: None,
        text: None,
    }
}

fn close(left: [f64; 2], right: [f64; 2]) {
    for axis in 0..2 {
        let gap = (left[axis] - right[axis]).abs();
        assert!(gap < 1e-9, "{left:?} is not {right:?}");
    }
}

#[test]
fn pixels_follow_the_formula_with_a_fractional_origin() {
    let map = map([800, 400], 2.0, Some([100.25, -50.5]));
    assert_eq!(map.page_size(), [400.0, 200.0]);
    assert_eq!(map.page_to_pixel([100.25, -50.5]), Some([0.0, 0.0]));
    assert_eq!(map.page_to_pixel([110.75, -40.0]), Some([21.0, 21.0]));
    let point = [123.375, 7.125];
    close(
        map.pixel_to_page(map.page_to_pixel(point).unwrap())
            .unwrap(),
        point,
    );
}

#[test]
fn stage_points_round_trip_at_any_zoom_pan_and_sharpness() {
    let origin = Some([100.25, -50.5]);
    let point = [123.375, 7.125];
    for (zoom, pan) in [(None, [0.0, 0.0]), (Some(2.5), [31.0, -17.0])] {
        let mut places = Vec::new();
        for map in [map([400, 200], 1.0, origin), map([1600, 800], 4.0, origin)] {
            let view = StageView::new(map.page_size(), [300.0, 260.0], zoom, pan);
            let place = view.page_to_stage(&map, point).unwrap();
            close(view.stage_to_page(&map, place).unwrap(), point);
            close(view.pointer_to_page(&map, place).unwrap(), point);
            places.push(place);
        }
        close(places[0], places[1]);
    }
}

#[test]
fn an_outline_lies_on_its_pixels() {
    let map = map([200, 100], 2.0, Some([10.5, 20.25]));
    let view = StageView::new(map.page_size(), [432.0, 432.0], Some(3.0), [0.0, 0.0]);
    let [corner, size] = view
        .rect_to_stage(&map, rect(20.5, 30.25, 5.0, 4.0))
        .unwrap();
    close(corner, [view.offset[0] + 30.0, view.offset[1] + 30.0]);
    close(size, [15.0, 12.0]);
}

#[test]
fn the_view_fits_without_enlarging_and_clamps_the_pan() {
    let size = [400.0, 200.0];
    let fitted = StageView::new(size, [1000.0, 800.0], None, [50.0, 50.0]);
    assert_eq!(fitted.zoom, 1.0);
    assert_eq!(fitted.offset, [300.0, 300.0]);

    let small = StageView::new(size, [232.0, 232.0], None, [0.0, 0.0]);
    assert_eq!(small.zoom, 0.5);
    assert_eq!(small.offset, [16.0, 66.0]);

    let zoomed = StageView::new(size, [432.0, 432.0], Some(2.0), [9_999.0, 9_999.0]);
    assert_eq!(zoomed.offset, [16.0, 16.0]);
}

#[test]
fn zooming_out_never_enlarges_even_below_the_usual_minimum() {
    for fitted in [0.01, 0.05, 0.1, 0.5, 1.0] {
        let mut zoom = fitted;
        for _ in 0..40 {
            let next = stepped_zoom(zoom, 1.0 / ZOOM_STEP, fitted);
            assert!(next <= zoom, "{zoom} grew to {next} from fit {fitted}");
            zoom = next;
        }
        assert!(zoom < fitted, "fit {fitted} could not be zoomed out");
        assert!(stepped_zoom(zoom, ZOOM_STEP, fitted) > zoom);
    }
    assert_eq!(stepped_zoom(ZOOM_MAX, ZOOM_STEP, 1.0), ZOOM_MAX);
}

#[test]
fn a_hit_is_the_topmost_layer_and_the_deepest_in_it() {
    let layers = [
        layer("board", 0, Some(rect(0.0, 0.0, 100.0, 100.0))),
        layer("below", 1, Some(rect(0.0, 0.0, 50.0, 50.0))),
        layer("inside", 2, Some(rect(10.0, 10.0, 10.0, 10.0))),
        layer("above", 1, Some(rect(15.0, 15.0, 50.0, 50.0))),
        layer("cut off", 1, None),
    ];
    let hit = |x, y| hit_test(&layers, [x, y]).map(|layer| layer.id.as_str());
    assert_eq!(hit(12.0, 12.0), Some("inside"));
    assert_eq!(hit(5.0, 5.0), Some("below"));
    assert_eq!(hit(16.0, 16.0), Some("above"));
    assert_eq!(hit(90.0, 90.0), Some("board"));
    assert_eq!(hit(100.0, 100.0), None);
    assert_eq!(hit(-0.5, 5.0), None);
}

#[test]
fn without_an_origin_nothing_can_be_placed_but_the_picture_still_shows() {
    let map = map([200, 100], 1.0, None);
    assert!(!map.has_origin());
    let view = StageView::new(map.page_size(), [500.0, 500.0], None, [0.0, 0.0]);
    assert_eq!(view.offset, [150.0, 200.0]);
    assert_eq!(view.page_to_stage(&map, [1.0, 1.0]), None);
    assert_eq!(view.pointer_to_page(&map, [200.0, 220.0]), None);
    assert_eq!(view.rect_to_stage(&map, rect(0.0, 0.0, 5.0, 5.0)), None);
}

#[test]
fn the_pointer_only_counts_on_the_picture() {
    let map = map([200, 100], 1.0, Some([0.0, 0.0]));
    let view = StageView::new(map.page_size(), [500.0, 500.0], None, [0.0, 0.0]);
    assert_eq!(view.pointer_to_page(&map, [150.0, 200.0]), Some([0.0, 0.0]));
    assert_eq!(view.pointer_to_page(&map, [149.0, 200.0]), None);
    assert_eq!(view.pointer_to_page(&map, [350.0, 200.0]), None);
}

#[test]
fn a_picture_without_a_usable_size_or_scale_is_refused() {
    for broken in [
        picture([10, 10], 0.0, None),
        picture([10, 10], f32::NAN, None),
        picture([0, 10], 1.0, None),
    ] {
        let error = PictureMap::of(&broken).unwrap_err();
        assert_eq!(error.code(), "PICTURE_UNREADABLE");
    }
}

#[test]
fn the_step_follows_the_density_and_stays_within_the_limits() {
    use PictureStep::{X1, X2, X4};
    let limits = PictureLimits::of_viewer();
    assert_eq!(limits.pixels, 8_388_608);
    let screen = [1512.0, 960.0];
    let step = |shown, density, size| sharper_step(shown, density, size, limits, |_| false);
    assert_eq!(step(X1, 0.4, screen), None);
    assert_eq!(step(X1, 1.0, screen), None);
    assert_eq!(step(X1, 1.25, screen), Some(X2));
    assert_eq!(step(X2, 1.0, screen), None);
    assert_eq!(step(X1, 3.0, [400.0, 300.0]), Some(X4));
    assert_eq!(step(X1, 9.0, [400.0, 300.0]), Some(X4));
    // 4x of this screen would be 23 million pixels.
    assert_eq!(step(X1, 4.0, screen), Some(X2));
    assert_eq!(step(X2, 4.0, screen), None);

    let refused = sharper_step(X1, 4.0, [400.0, 300.0], limits, |step| step == X4);
    assert_eq!(refused, Some(X2));
}

#[test]
fn the_latest_request_wins_and_only_one_runs() {
    let key = |artboard: &str, step| PictureKey {
        design: 1,
        artboard: artboard.to_owned(),
        step,
    };
    let (first, second, third) = (
        key("a", PictureStep::X2),
        key("a", PictureStep::X4),
        key("b", PictureStep::X1),
    );
    let mut queue = PictureQueue::default();
    assert_eq!(queue.ask(first.clone()), Some(first.clone()));
    assert_eq!(queue.ask(first.clone()), None);
    assert!(queue.ends_with(&first));
    assert_eq!(queue.ask(second.clone()), None);
    assert_eq!(queue.ask(third.clone()), None);
    assert!(queue.ends_with(&third) && !queue.ends_with(&second));

    assert_eq!(queue.finish(), Some(third.clone()));
    assert_eq!(queue.ask(third.clone()), Some(third.clone()));

    // Going back to what is running drops the detour.
    assert_eq!(queue.ask(second), None);
    assert_eq!(queue.ask(third), None);
    assert_eq!(queue.finish(), None);
    assert!(!queue.is_busy());
}

#[test]
fn a_picture_below_full_size_keeps_outlines_and_pins_in_place() {
    // 9,000 x 100 page units, drawn at 4,096 / 9,000.
    let scale = 4_096.0_f32 / 9_000.0;
    let map = map([4_096, 46], scale, Some([100.25, -50.5]));
    let whole = map.page_size();
    assert!((whole[0] - 9_000.0).abs() < 0.01 && whole[1] >= 100.0);
    let point = [8_000.5, 20.25];
    for zoom in [None, Some(1.0), Some(4.0)] {
        let view = StageView::new(whole, [800.0, 600.0], zoom, [0.0, 0.0]);
        let on_stage = view.page_to_stage(&map, point).unwrap();
        close(view.stage_to_page(&map, on_stage).unwrap(), point);
        let [corner, size] = view
            .rect_to_stage(&map, rect(point[0], point[1], 30.0, 10.0))
            .unwrap();
        close(corner, on_stage);
        close(size, [30.0 * view.zoom, 10.0 * view.zoom]);
    }
}

#[test]
fn the_limits_shrink_what_is_too_long_or_too_large() {
    let limits = PictureLimits::of_viewer();
    assert_eq!(limits.edge, 4_096);
    assert_eq!(limits.fit([1_512.0, 960.0], 1.0), 1.0);
    let long = limits.fit([9_000.0, 100.0], 1.0);
    assert!((long * 9_000.0 - 4_096.0).abs() < 1e-6);
    let large = limits.fit([4_000.0, 4_000.0], 1.0);
    let side = (4_000.0 * large).ceil();
    assert!(large < 1.0 && side * side <= limits.pixels as f64);
    // 4,096 x 2,049 whole pixels are one row too many, though the area alone would fit.
    for page in [[4_095.25, 2_048.1], [2_896.4, 2_896.2], [0.5, 9_000.0]] {
        let scale = limits.fit(page, 1.0);
        let [w, h] = page.map(|side| (side.max(1.0) * scale).ceil());
        assert!(scale < 1.0 && w * h <= limits.pixels as f64, "{page:?}");
        assert!(w.max(h) <= f64::from(limits.edge), "{page:?}");
    }
    let one_pixel = PictureLimits {
        edge: 100,
        pixels: 1,
    };
    let scale = one_pixel.fit([300.0, 200.0], 1.0);
    assert!(scale > 0.0 && 300.0 * scale <= 1.0);
    assert!(!limits.allow([9_000.0, 100.0], PictureStep::X1));
    assert!(limits.allow([2_048.0, 100.0], PictureStep::X2));
}
