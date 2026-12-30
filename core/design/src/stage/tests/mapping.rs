//! Compares where a picture says it lies with what `inspect_at` finds there.

use akort_design::engine::inspect::{InspectDepth, InspectReport, InspectRequest};
use akort_design::ir::Transform2D;

use super::*;

fn at(t: Transform2D, [x, y]: [f32; 2]) -> [f32; 2] {
    [t.m00 * x + t.m01 * y + t.m02, t.m10 * x + t.m11 * y + t.m12]
}

fn world_of(doc: &StagedDocument, id: &NodeId) -> Transform2D {
    let is_wanted = |occurrence: &str| occurrence.rsplit('/').next() == Some(id.as_str());
    let mut found = (doc.resolved.world_transforms.iter())
        .filter(|(occurrence, _)| is_wanted(occurrence.as_str()));
    let (_, world) = found.next().unwrap();
    assert!(found.next().is_none());
    *world
}

fn assert_near(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len());
    let is_near = |(a, b): (&f32, &f32)| (a - b).abs() < 0.01;
    assert!(
        actual.iter().zip(expected).all(is_near),
        "{actual:?} is not {expected:?}"
    );
}

fn inspect(
    stage: &DesignStage,
    [x, y]: [f32; 2],
    scale: f32,
) -> Result<InspectReport, DesignHostError> {
    let request = InspectRequest {
        x,
        y,
        depth: InspectDepth::All,
        render: RenderRequest {
            scale,
            list_cache: ListCacheMode::Off,
            ..RenderRequest::default()
        },
        ..InspectRequest::default()
    };
    let engine = stage.engine();
    Ok(engine.inspect_at(stage.entry(), Some("board"), &request)?)
}

/// Asks `inspect_at` just inside and just outside each edge of the probe, `w` by `h`, through the mapping of the picture.
async fn assert_mapping(artboard: &str, probe: &str, [w, h]: [f32; 2]) {
    const SCALE: f32 = 12.0;
    // More than the diagonal of a pixel, so that a whole pixel lies on one side of the edge.
    const STEP: f32 = 2.0 / SCALE;
    let source = board(artboard, &format!("{probe} w={w} h={h}"));
    on_job(move |scratch| {
        let files = DesignBundle::inline(&source)?;
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        let doc = stage.document()?;
        let picture = stage.picture(&doc, &id_of(&doc, "Board"), SCALE)?;
        let origin = picture.origin.unwrap();
        let world = world_of(&doc, &id_of(&doc, "Probe"));

        let edges = [
            ([0.0, h / 2.0], [1.0, 0.0]),
            ([w, h / 2.0], [-1.0, 0.0]),
            ([w / 2.0, 0.0], [0.0, 1.0]),
            ([w / 2.0, h], [0.0, -1.0]),
        ];
        for (edge, inwards) in edges {
            for step in [STEP, -STEP] {
                let local = [edge[0] + inwards[0] * step, edge[1] + inwards[1] * step];
                let page = at(world, local);
                let point = [page[0] - origin[0], page[1] - origin[1]];
                let is_in_picture = (point.iter().zip(picture.size))
                    .all(|(at, side)| (0.0..side as f32).contains(&(at * picture.scale)));
                if !is_in_picture {
                    assert!(step < 0.0, "{local:?} of the probe is not in the picture");
                    continue;
                }
                let report = inspect(&stage, point, SCALE)?;
                assert_eq!(report.picture_size, picture.size);
                assert_eq!(report.scale_applied, picture.scale);
                let hit = report.hits.iter().find(|hit| hit.details.name == "Probe");
                assert_eq!(hit.is_some(), step > 0.0, "{local:?} of the probe");
                if let Some(hit) = hit {
                    let t = hit.world_transform;
                    assert_near(
                        &[t.m00, t.m01, t.m02, t.m10, t.m11, t.m12],
                        &[
                            world.m00, world.m01, world.m02, world.m10, world.m11, world.m12,
                        ],
                    );
                    let (x0, y0, x1, y1) =
                        akort_design::layout::transformed_rect_aabb(world, 0.0, 0.0, w, h);
                    assert_near(&hit.world_bounds, &[x0, y0, x1, y1]);
                }
            }
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_mapping_holds_on_a_fractional_artboard() {
    assert_mapping("x=100.25 y=50.5 w=40 h=30", "x=6.5 y=4.25", [12.0, 10.0]).await;
}

#[tokio::test]
async fn the_mapping_holds_on_a_rotated_artboard() {
    assert_mapping(
        "x=100.25 y=50.5 w=40 h=30 rotation=30",
        "x=6.5 y=4.25",
        [12.0, 10.0],
    )
    .await;
}

#[tokio::test]
async fn the_mapping_holds_on_an_overflowing_artboard() {
    assert_mapping("x=-20.75 y=50.5 w=40 h=30", "x=-9.5 y=-3.25", [12.0, 10.0]).await;
}

#[tokio::test]
async fn the_mapping_holds_on_a_rotated_overflowing_artboard() {
    assert_mapping(
        "x=100.25 y=50.5 w=40 h=30 rotation=-20",
        "x=-9.5 y=-3.25 rotation=15",
        [12.0, 10.0],
    )
    .await;
}
