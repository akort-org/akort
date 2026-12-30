use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use akort_design::fs::WorkspaceFs as _;

use super::picture::{origin_of, picture_size};
use super::*;
use crate::job::DesignJobs;

mod mapping;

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
async fn ignored_manifest_limits_are_noted() {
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
}

/// Runs itself again in a process of its own, because the engine reads the fonts from the environment.
#[tokio::test]
async fn fonts_from_the_environment_are_noted() {
    const NAME: &str = "stage::tests::fonts_from_the_environment_are_noted";
    const IS_CHILD: &str = "AKORT_STAGE_FONTS_CHILD";
    if std::env::var_os(IS_CHILD).is_none() {
        let fonts = Scratch::new();
        // One more byte makes it another font than the built-in one.
        let other = [akort_design::fixtures::INTER_FONT_TTF, &[0]].concat();
        std::fs::write(fonts.0.join("Other.ttf"), other).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env("OPENPENCIL_FONT_DIRS", &fonts.0)
            .env(IS_CHILD, "1")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&child.stdout);
        let errors = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "{output}\n{errors}");
        assert!(
            output.contains("1 passed"),
            "the child ran no test: {output}"
        );
        return;
    }

    on_job(|scratch| {
        let files = DesignBundle::inline(&plain_board())?;
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        let fingerprint = stage.engine().shaper().font_fingerprint().unwrap();
        let [note] = stage.notes() else {
            panic!("not one note: {:?}", stage.notes());
        };
        assert_eq!(note.code, "FontsFromEnvironment");
        assert!(note.message.contains(fingerprint), "{}", note.message);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_manifest_over_the_source_limit_is_refused_before_it_is_parsed() {
    let max = crate::engine_config().limits.max_source_bytes;
    // Not UTF-8, so that anything but the size check fails with another code.
    for (size, code) in [(max, "PARSE_ERROR"), (max + 1, "LIMIT_EXCEEDED")] {
        let refused = on_job(move |scratch| {
            let manifest = vec![0xff; size];
            let source = plain_board();
            let files = bundle(
                "screens/x.akd",
                &[
                    ("akdesign.toml", &manifest),
                    ("screens/x.akd", source.as_bytes()),
                ],
            );
            DesignStage::open(&files, StageMode::Raw, &scratch.0).map(drop)
        });
        let error = refused.await.unwrap_err();
        assert_eq!(error.code(), code, "{size}");
        assert_eq!(error.to_string().contains("MAX_SOURCE_BYTES"), size > max);
    }
}

#[tokio::test]
async fn a_document_and_its_pictures_share_one_budget() {
    on_job(|scratch| {
        let data = fig(&plain_board(), scratch)?;
        let files = bundle("x.fig", &[("x.fig", &data)]);
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        let doc = stage.document()?;
        let artboard = id_of(&doc, "Board");
        let reserved = doc.budget.current_bytes();
        assert!(reserved > 0, "the document reserved nothing");
        let max = stage.engine().limits().max_peak_request_bytes;
        assert_eq!(doc.budget.limit_bytes(), max);

        // Too little to record, and too little for the 307,200 bytes of the drawing.
        for left in [16, 200_000] {
            let held = doc.budget.try_reserve(max - reserved - left)?;
            let refused = stage.picture(&doc, &artboard, 8.0).unwrap_err();
            assert_eq!(refused.code(), "LIMIT_EXCEEDED");
            assert!(refused.to_string().contains("MAX_PEAK_REQUEST_BYTES"));
            assert_eq!(doc.budget.remaining_bytes(), left);
            drop(held);
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_open_document_can_be_drawn_again_and_again() {
    on_job(|scratch| {
        let files = DesignBundle::inline(&plain_board())?;
        let stage = DesignStage::open(&files, StageMode::Preview, &scratch.0)?;
        let doc = stage.document()?;
        let artboard = id_of(&doc, "Board");
        let reserved = doc.budget.current_bytes();
        let first = stage.picture(&doc, &artboard, 8.0)?;
        for _ in 0..3 {
            let too_large = stage.picture(&doc, &artboard, 1000.0).unwrap_err();
            assert!(too_large.to_string().contains("MAX_RENDER_EDGE"));
            assert_eq!(doc.budget.current_bytes(), reserved);
            assert!(stage.picture(&doc, &artboard, 8.0)? == first);
            assert_eq!(doc.budget.current_bytes(), reserved);
        }
        Ok(())
    })
    .await
    .unwrap();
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
