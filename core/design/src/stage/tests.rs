use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use akort_design::engine::inspect::{InspectDepth, InspectReport, InspectRequest};
use akort_design::fs::WorkspaceFs as _;
use akort_design::ir::Transform2D;

use super::picture::{origin_of, picture_size};
use super::*;
use crate::job::DesignJobs;

const PATIENCE: Duration = Duration::from_secs(120);

/// A scratch folder that must be empty again at the end, apart from what the test put there.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("akort-stage-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn names(&self) -> Vec<String> {
        let entries = std::fs::read_dir(&self.0).unwrap();
        entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

/// Runs `job` on a design thread, because the default stack is too small for the engine.
async fn on_job<T: Send + 'static>(
    job: impl FnOnce(&Scratch) -> Result<T, DesignHostError> + Send + 'static,
) -> Result<T, DesignHostError> {
    DesignJobs::new(1, PATIENCE)
        .run("stage".to_owned(), move || {
            let scratch = Scratch::new();
            let result = job(&scratch);
            assert_eq!(scratch.names(), Vec::<String>::new());
            result
        })
        .await
}

fn bundle(entry: &str, files: &[(&str, &[u8])]) -> DesignBundle {
    let files: BTreeMap<_, _> = (files.iter())
        .map(|(path, data)| ((*path).to_owned(), data.to_vec()))
        .collect();
    DesignBundle::new(entry, files).unwrap()
}

/// One white artboard "Board" that holds a red rectangle "Probe".
fn board(artboard: &str, probe: &str) -> String {
    format!(
        "design \"D\" version=1 {{\n\
         artboard \"Board\" id=\"board\" {artboard} layout=none clip=false fill=#ffffff {{\n\
         rect \"Probe\" id=\"probe\" {probe} fill=#ff0000\n}}\n}}\n"
    )
}

fn plain_board() -> String {
    board("x=0 y=0 w=40 h=30", "x=6 y=4 w=12 h=10")
}

fn id_of(doc: &StagedDocument, name: &str) -> NodeId {
    let mut nodes = doc.linked.document.nodes.values();
    nodes.find(|node| node.name == name).unwrap().id.clone()
}

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The `.fig` that the engine itself builds from `source`.
fn fig(source: &str, scratch: &Scratch) -> Result<Vec<u8>, DesignHostError> {
    let stage = DesignStage::open(&DesignBundle::inline(source)?, StageMode::Raw, &scratch.0)?;
    let artifact = stage.engine().compile_to_fig(stage.entry(), None, None)?;
    Ok(stage.engine().fs().read_bytes(&artifact.path, 1 << 24)?)
}

#[tokio::test]
async fn the_folder_is_private_and_goes_with_the_stage() {
    on_job(|scratch| {
        let source = plain_board();
        let files = bundle("a/b/x.akd", &[("a/b/x.akd", source.as_bytes())]);
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        let names = scratch.names();
        assert_eq!(names.len(), 1);
        let root = scratch.0.join(&names[0]);
        for folder in ["", "a", "a/b"] {
            assert_eq!(mode_of(&root.join(folder)), 0o700, "{folder:?}");
        }
        assert_eq!(mode_of(&root.join("a/b/x.akd")), 0o600);
        assert_eq!(std::fs::read(root.join("a/b/x.akd"))?, source.as_bytes());

        let second = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        assert_eq!(scratch.names().len(), 2);
        drop(second);
        assert_eq!(scratch.names(), names);

        stage.check()?;
        stage.render(None, 1.0, None)?;
        assert_eq!(stage.notes(), []);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_open_leaves_no_folder_behind() {
    let failed = on_job(|scratch| {
        let broken = bundle("x.fig", &[("x.fig", b"not a fig")]);
        DesignStage::open(&broken, StageMode::Preview, &scratch.0).map(drop)
    });
    assert!(failed.await.is_err());

    let clash = on_job(|scratch| {
        let files = bundle("a.akd", &[("a.akd", b""), ("a.akd/b.akd", b"")]);
        DesignStage::open(&files, StageMode::Raw, &scratch.0).map(drop)
    });
    assert_eq!(clash.await.unwrap_err().code(), "IO_ERROR");
}

#[tokio::test]
async fn a_design_cannot_leave_the_stage() {
    on_job(|scratch| {
        let secret = scratch.0.join("secret.akd");
        std::fs::write(&secret, plain_board())?;
        for path in ["../secret.akd", "/secret.akd", "a/../../secret.akd"] {
            let files = BTreeMap::from([(path.to_owned(), Vec::new())]);
            assert!(DesignBundle::new(path, files).is_err(), "{path}");
        }

        let source = format!("use \"../secret.akd\" as secret\n{}", plain_board());
        let files = DesignBundle::inline(&source)?;
        let stage = DesignStage::open(&files, StageMode::Raw, &scratch.0)?;
        let outside = stage.engine().fs().read_bytes("../secret.akd", 1 << 20);
        let refused = DesignHostError::from(outside.unwrap_err());
        assert_eq!(refused.code(), "PATH_OUTSIDE_ROOT");
        for error in [
            stage.document().map(drop).unwrap_err(),
            stage.render(None, 1.0, None).map(drop).unwrap_err(),
            stage.check().map(drop).unwrap_err(),
        ] {
            assert!(error.to_string().contains("../secret.akd"), "{error}");
        }
        drop(stage);
        assert_eq!(std::fs::read_to_string(&secret)?, plain_board());
        Ok(std::fs::remove_file(&secret)?)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_preview_imports_a_fig_and_raw_keeps_it() {
    on_job(|scratch| {
        let data = fig(&plain_board(), scratch)?;
        // A name and a manifest that an import into the project itself would refuse.
        let files = bundle(
            "design/my..board.fig",
            &[
                ("design/my..board.fig", &data),
                ("akdesign.toml", b"name = \"p\"\n"),
            ],
        );

        let preview = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        assert_eq!(preview.entry(), "imported.akd");
        preview.check()?;
        let doc = preview.document()?;
        let artboard = id_of(&doc, "Board");
        let picture = preview.picture(&doc, &artboard, 2.0)?;
        assert_eq!((picture.size, picture.origin), ([80, 60], Some([0.0, 0.0])));
        let rendered = preview.render(Some(artboard.as_str()), 2.0, None)?.output;
        assert!(picture.png == rendered.png_bytes, "the pictures differ");

        let raw = DesignStage::open(&files, StageMode::Raw, &scratch.0)?;
        assert_eq!(raw.entry(), "design/my..board.fig");
        assert!(raw.document().is_err());
        let drawn = raw.render(None, 2.0, None)?.output;
        assert_eq!([drawn.image.width, drawn.image.height], [80, 60]);
        Ok(())
    })
    .await
    .unwrap();
}

/// Opens a project with `[limits]` and draws its only artboard, `w` by `h`.
async fn limited(limits: &str, w: u32, h: u32) -> Result<[u32; 2], DesignHostError> {
    let manifest = format!("name = \"p\"\n\n[limits]\n{limits}\n");
    let source = board(&format!("x=0 y=0 w={w} h={h}"), "x=1 y=1 w=2 h=2");
    on_job(move |scratch| {
        let files = bundle(
            "screens/x.akd",
            &[
                ("akdesign.toml", manifest.as_bytes()),
                ("screens/x.akd", source.as_bytes()),
            ],
        );
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        let doc = stage.document()?;
        let artboard = id_of(&doc, "Board");
        Ok(stage.picture(&doc, &artboard, 1.0)?.size)
    })
    .await
}

#[tokio::test]
async fn a_picture_over_a_limit_is_refused_before_it_is_drawn() {
    // Drawing 64 MiB of pixels in 16 MiB would fail with another limit.
    let tight = "max_peak_request_bytes = 16777216";
    for (limits, w, h, name) in [
        (tight, 4096, 4096, "MAX_RENDER_PIXELS: actual 16777216"),
        (tight, 20_000, 10, "MAX_RENDER_EDGE: actual 20000"),
        (
            "max_render_edge = 100",
            101,
            10,
            "MAX_RENDER_EDGE: actual 101",
        ),
        (
            "max_render_pixels = 999",
            100,
            10,
            "MAX_RENDER_PIXELS: actual 1000",
        ),
    ] {
        let error = limited(limits, w, h).await.unwrap_err();
        assert_eq!(error.code(), "LIMIT_EXCEEDED");
        assert!(error.to_string().contains(name), "{error}");
    }
    let fitting = limited("max_render_edge = 100", 100, 10).await;
    assert_eq!(fitting, Ok([100, 10]));
}

#[tokio::test]
async fn a_bad_scale_or_node_is_refused() {
    on_job(|scratch| {
        let files = DesignBundle::inline(&plain_board())?;
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        let doc = stage.document()?;
        let artboard = id_of(&doc, "Board");
        for scale in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let refused = stage.picture(&doc, &artboard, scale).unwrap_err();
            assert_eq!(refused.code(), "INVALID_PARAMS", "{scale}");
        }
        let missing = stage.picture(&doc, &NodeId::new("missing"), 1.0);
        assert_eq!(missing.unwrap_err().code(), "NOT_FOUND");
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ignored_manifest_limits_and_foreign_fonts_are_noted() {
    let codes = on_job(|scratch| {
        let allowed = crate::engine_config().limits.max_nodes;
        let manifest = format!("name = \"p\"\n\n[limits]\nmax_nodes = {}\n", allowed + 1);
        let source = plain_board();
        let files = bundle(
            "screens/x.akd",
            &[
                ("akdesign.toml", manifest.as_bytes()),
                ("screens/x.akd", source.as_bytes()),
            ],
        );
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        assert_eq!(stage.engine().limits().max_nodes, allowed);
        Ok((stage.notes().iter())
            .map(|note| note.code.clone())
            .collect::<Vec<_>>())
    });
    assert_eq!(codes.await.unwrap(), ["ManifestLimitsIgnored"]);

    let note = private::font_note("abc");
    assert_eq!(note.code, "FontsFromEnvironment");
    assert!(note.message.contains("abc"));
}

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

#[test]
fn an_origin_that_is_not_known_exactly_is_none() {
    let crop = [0.25, 0.5, 40.0, 30.0];
    assert_eq!(origin_of(Some([100.0, 50.0]), crop), Some([100.25, 50.5]));
    assert_eq!(origin_of(None, crop), None);
    assert_eq!(origin_of(Some([f32::INFINITY, 0.0]), crop), None);
    let endless = [0.0, 0.0, f32::NAN, 1.0];
    assert_eq!(origin_of(Some([0.0; 2]), endless), None);
}

#[test]
fn the_size_ignores_float_noise_and_is_at_least_one_pixel() {
    assert_eq!(picture_size([0.0, 0.0, 1100.002, 10.5], 1.0), [1100, 11]);
    assert_eq!(picture_size([0.0, 0.0, 0.0, 0.2], 0.5), [1, 1]);
}

#[test]
fn the_scratch_folder_must_lie_outside_the_workspace() {
    let root = Scratch::new();
    let (workspace, link) = (root.0.join("work"), root.0.join("link"));
    let (inside, beside) = (workspace.join("tmp"), root.0.join("work-tmp"));
    for folder in [&inside, &beside] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::os::unix::fs::symlink(&workspace, &link).unwrap();

    for (folder, workspace) in [
        (&inside, &workspace),
        (&workspace, &workspace),
        (&inside, &link),
        (&link, &workspace),
    ] {
        let refused = folder_outside(folder, Some(workspace)).unwrap_err();
        assert_eq!(refused.code(), "INVALID_PARAMS");
    }
    let found = folder_outside(&beside, Some(&workspace)).unwrap();
    assert_eq!(found, beside.canonicalize().unwrap());
    let missing = folder_outside(&beside, Some(&root.0.join("missing")));
    assert_eq!(missing.unwrap_err().code(), "IO_ERROR");

    let temp = std::env::temp_dir().canonicalize().unwrap();
    assert_eq!(scratch_outside(None).unwrap(), temp);
    assert!(scratch_outside(Some(Path::new("/"))).is_err());
}
