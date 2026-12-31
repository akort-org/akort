use super::*;

/// SHA-256 of no bytes, which are no valid bundle either.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn bundle(source: &str) -> (Vec<u8>, String) {
    let bundle = DesignBundle::inline(source).expect("a small source fits");
    (bundle.encode(), bundle.digest())
}

#[tokio::test]
async fn the_digest_is_checked_before_the_content() {
    let wrong = "0".repeat(64);
    let error = load_design(Vec::new(), wrong, None).await.unwrap_err();
    assert_eq!(error.code(), "DIGEST_MISMATCH");

    let error = load_design(Vec::new(), EMPTY_SHA256.to_owned(), None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "INVALID_BUNDLE");
}

#[tokio::test]
async fn a_valid_bundle_under_another_digest_is_refused() {
    let (bytes, _) = bundle("artboard \"A\" id=\"a\" w=10 h=10 {}\n");
    let (_, other) = bundle("artboard \"B\" id=\"b\" w=10 h=10 {}\n");
    let error = load_design(bytes, other, None).await.unwrap_err();
    assert_eq!(error.code(), "DIGEST_MISMATCH");
}

#[test]
fn an_unsupported_platform_is_its_own_state_and_other_errors_keep_their_code() {
    let engine = |code| {
        DesignLoadError::from(DesignHostError::Engine {
            code,
            message: "why".to_owned(),
        })
    };
    let unsupported = engine(ErrorCode::UnsupportedPlatformJail);
    assert!(matches!(
        unsupported,
        DesignLoadError::UnsupportedPlatform { .. }
    ));
    assert_eq!(unsupported.code(), "UNSUPPORTED_PLATFORM_JAIL");
    assert_eq!(unsupported.to_string(), "why");

    assert_eq!(engine(ErrorCode::LimitExceeded).code(), "LIMIT_EXCEEDED");
    let busy = DesignLoadError::from(DesignHostError::Busy);
    assert_eq!(busy, DesignLoadError::Failed(DesignHostError::Busy));
    assert_eq!(busy.code(), "BUSY");
}

/// Runs the real engine, so it needs the finished stage of `core/design`.
#[cfg(unix)]
#[tokio::test]
async fn a_bundle_becomes_a_scene_and_pictures() {
    let source = concat!(
        "design \"D\" version=1 {\n",
        "artboard \"A\" id=\"a\" x=100.25 y=50.5 w=40 h=30 layout=none fill=#ffffff {\n",
        "rect \"Box\" id=\"a.box\" x=10 y=5 w=20 h=10 fill=#ff0000\n}\n",
        "artboard \"B\" id=\"b\" x=300 y=0 w=20 h=20 layout=none fill=#ffffff {\n",
        "rect \"Dot\" id=\"b.dot\" x=5 y=5 w=5 h=5 fill=#ff0000\n}\n}\n",
    );
    let (bytes, sha256) = bundle(source);
    let design = load_design(bytes, sha256.clone(), Some("b".to_owned()))
        .await
        .expect("the design loads");
    assert_eq!(design.sha256(), sha256);
    let boards: Vec<_> = design.scene.artboards.iter().map(|b| &b.id).collect();
    assert_eq!(boards, ["a", "b"]);
    assert_eq!(design.first.as_ref().unwrap().artboard, "b");

    let small = design.draw("a", PictureStep::X1).await.unwrap();
    let sharp = design.draw("a", PictureStep::X2).await.unwrap();
    assert_eq!(small.size, [40, 30]);
    assert_eq!(sharp.size, [80, 60]);
    assert_eq!(small.origin, sharp.origin);

    let board = &design.scene.artboards[0];
    let place = board.layers[0].bounds.unwrap();
    let origin = sharp.origin.expect("a plain artboard has an origin");
    assert_eq!([place.x, place.y], [100.25, 50.5]);
    assert_eq!([place.x, place.y], origin.map(f64::from));
    let layer = &board.layers[1];
    let place = layer.bounds.unwrap();
    assert_eq!([place.x, place.y], [110.25, 55.5]);
    assert_eq!([place.width, place.height], [20.0, 10.0]);
    assert_eq!(layer.fill.as_ref().unwrap().label, "#ff0000");

    let error = design.draw("missing", PictureStep::X1).await.unwrap_err();
    assert_eq!(error.code(), "NOT_FOUND");
}

/// `1:2` is the id of a record in a `.fig` file, which may name library parts that it lacks.
#[cfg(unix)]
#[tokio::test]
async fn the_report_names_what_a_picture_is_silent_about() {
    let source = concat!(
        "design \"D\" version=1 {\n",
        "artboard \"A\" id=\"a\" x=0 y=0 w=40 h=30 layout=none fill=#ffffff {\n",
        "instance \"Box\" id=\"a.box\" component=\"1:2\" x=10 y=5 w=20 h=10\n}\n}\n",
    );
    let (bytes, sha256) = bundle(source);
    let design = load_design(bytes, sha256, None).await.unwrap();
    let drawn = design.first.as_ref().unwrap().result.as_ref().unwrap();
    let is_lost = |note: &CapabilityDiagnostic| note.code == "ComponentNotInFile";
    assert!(!drawn.diagnostics.iter().any(is_lost));

    let notes = design.document_report().await.unwrap().notes.unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(is_lost(&notes[0]) && notes[0].node_id.as_deref() == Some("a.box"));
}

#[cfg(unix)]
#[tokio::test]
async fn hidden_artboards_still_have_a_report() {
    let source = concat!(
        "design \"D\" version=1 {\n",
        "artboard \"A\" id=\"a\" w=40 h=30 visible=false {\n",
        "instance \"Box\" id=\"a.box\" component=\"1:2\" x=10 y=5 w=20 h=10\n}\n}\n",
    );
    let (bytes, sha256) = bundle(source);
    let design = load_design(bytes, sha256, None).await.unwrap();
    assert!(design.scene.artboards.is_empty() && design.first.is_none());
    let notes = design.document_report().await.unwrap().notes.unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].code, "ComponentNotInFile");
}

#[cfg(unix)]
#[tokio::test]
async fn the_report_holds_what_the_checks_found() {
    let source = concat!(
        "design \"D\" version=1 {\n",
        "artboard \"Home\" id=\"a\" w=200 h=100 layout=none fill=#ffffff {\n",
        "text \"Too faint\" id=\"faint\" x=8 y=8 w=120 h=24 size=16 color=#eeeeee\n}\n}\n",
    );
    let (bytes, sha256) = bundle(source);
    let design = load_design(bytes, sha256, None).await.unwrap();
    let report = design.document_report().await.unwrap();
    assert!(report.is_whole());
    let checks = report.checks.unwrap();
    let is_error = |item: &CheckItem| item.severity == akort_design::ir::LintSeverity::Error;
    assert!(checks.iter().any(is_error), "{checks:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn artboards_over_the_limits_are_drawn_smaller() {
    // The second is small itself, but what it holds makes its picture long; the third has too many pixels.
    let source = concat!(
        "design \"D\" version=1 {\n",
        "artboard \"Long\" id=\"long\" x=10.5 y=0 w=9000 h=100 fill=#ffffff {}\n",
        "artboard \"Over\" id=\"over\" x=0 y=500 w=100 h=100 layout=none clip=false fill=#ffffff {\n",
        "rect \"Bar\" id=\"bar\" x=0 y=10 w=20000 h=10 fill=#ff0000\n}\n",
        "artboard \"Large\" id=\"large\" x=0 y=1000 w=4000 h=4000 fill=#ffffff {}\n}\n",
    );
    let (bytes, sha256) = bundle(source);
    let design = load_design(bytes, sha256, None).await.unwrap();
    let limits = PictureLimits::of_viewer();
    let (stage, document) = (&design.staged.stage, &design.staged.document);
    let extent = stage.picture_extent(document, &"over".into()).unwrap();
    assert!(
        (extent[0] - 20_000.0).abs() < 1.0,
        "known before drawing: {extent:?}"
    );
    for (id, width) in [("long", 9_000.0), ("over", 20_000.0), ("large", 4_000.0)] {
        let picture = design.draw(id, PictureStep::X1).await.unwrap();
        let [w, h] = picture.size;
        let is_within = w.max(h) <= limits.edge && u64::from(w) * u64::from(h) <= limits.pixels;
        assert!(is_within, "{id}: {w} x {h}");
        assert!(picture.scale < 1.0 && picture.origin.is_some(), "{id}");
        let shown = f64::from(picture.size[0]) / f64::from(picture.scale);
        assert!((shown - width).abs() < width * 0.02, "{id} shows {shown}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_picture_fits_the_tighter_limits_of_its_project() {
    let source =
        "design \"D\" version=1 {\nartboard \"A\" id=\"a\" w=101 h=10 fill=#ffffff {}\n}\n";
    let manifest = "name = \"p\"\n\n[limits]\nmax_render_edge = 100\n";
    let files = [("screens/a.akd", source), ("akdesign.toml", manifest)]
        .map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec()));
    let bundle = DesignBundle::new("screens/a.akd", files.into()).unwrap();
    let design = load_design(bundle.encode(), bundle.digest(), None)
        .await
        .unwrap();
    assert_eq!(design.picture_limits().edge, 100);
    let picture = design.first.as_ref().unwrap().result.as_ref().unwrap();
    assert_eq!(picture.size, [100, 10]);
    assert!(picture.scale < 1.0 && picture.origin.is_some());
}

/// Compares every point that is not within a pixel of an edge with what the engine finds there.
#[cfg(unix)]
#[tokio::test]
async fn hits_and_outlines_agree_with_the_engine() {
    use super::super::picture_canvas::hit_test;
    use akort_design::RenderBackend;
    use akort_design::engine::RenderRequest;
    use akort_design::engine::inspect::InspectRequest;

    let source = concat!(
        "design \"D\" version=1 {\n",
        "artboard \"A\" id=\"a\" x=100.25 y=50.5 w=200 h=120 layout=none fill=#ffffff {\n",
        "rect \"Below\" id=\"below\" x=20 y=20 w=80 h=80 fill=#0000ff\n",
        "rect \"Turned\" id=\"turned\" x=30 y=50 w=60 h=20 rotation=45 fill=#ff0000\n",
        "frame \"Window\" id=\"window\" x=130 y=30 w=40 h=40 rotation=30 clips=true layout=none fill=#eeeeee {\n",
        "rect \"Inner\" id=\"inner\" x=20 y=20 w=60 h=60 fill=#00ff00\n}\n}\n}\n",
    );
    let (bytes, sha256) = bundle(source);
    let design = load_design(bytes, sha256, None).await.unwrap();
    let picture = design.first.as_ref().unwrap().result.as_ref().unwrap();
    let origin = picture.origin.unwrap().map(f64::from);
    let layers = design.scene.artboards[0].layers.clone();
    let find = |[x, y]: [f64; 2]| hit_test(&layers, [origin[0] + x, origin[1] + y]);

    let mut points = Vec::new();
    for column in 0..12 {
        for row in 0..7 {
            let at = [8.5 + 16.0 * f64::from(column), 8.5 + 16.0 * f64::from(row)];
            let near = [[-1.0, 0.0], [1.0, 0.0], [0.0, -1.0], [0.0, 1.0]];
            let is_clear = near.iter().all(|[dx, dy]| {
                let beside = find([at[0] + dx, at[1] + dy]);
                beside.map(|layer| &layer.id) == find(at).map(|layer| &layer.id)
            });
            if is_clear {
                points.push(at);
            }
        }
    }
    // In the box of the turned layer and in that of the turned window, but beside both.
    points.extend([[36.5, 36.5], [134.5, 34.5]]);
    let staged = Arc::clone(&design.staged);
    let asked = points.clone();
    let job = move || {
        let render = RenderRequest {
            backend: RenderBackend::Cpu,
            ..RenderRequest::default()
        };
        let engine = staged.stage.engine();
        let mut found = Vec::new();
        for [x, y] in asked {
            let request = InspectRequest {
                x: x as f32,
                y: y as f32,
                render: render.clone(),
                ..InspectRequest::default()
            };
            let report = engine.inspect_at(staged.stage.entry(), Some("a"), &request)?;
            let hit = report.hits.into_iter().next();
            found.push(hit.map(|hit| (hit.occurrence_id.as_str().to_owned(), hit.world_bounds)));
        }
        Ok(found)
    };
    let found = JOBS.run("inspect".to_owned(), job).await.unwrap();

    let mut seen = std::collections::BTreeSet::new();
    for (at, engine) in points.into_iter().zip(found) {
        let ours = find(at);
        let ids = (
            ours.map(|layer| layer.id.as_str()),
            engine.as_ref().map(|(id, _)| id.as_str()),
        );
        assert_eq!(ids.0, ids.1, "at {at:?}");
        let (Some(layer), Some((id, [x0, y0, x1, y1]))) = (ours, engine) else {
            continue;
        };
        let place = layer.bounds.unwrap();
        let box_of = [
            place.x,
            place.y,
            place.x + place.width,
            place.y + place.height,
        ];
        for (ours, engine) in box_of.into_iter().zip([x0, y0, x1, y1]) {
            assert!(
                (ours - f64::from(engine)).abs() < 0.01,
                "{id}: {ours} {engine}"
            );
        }
        seen.insert(id);
    }
    assert_eq!(seen.len(), 5, "not every layer was compared: {seen:?}");
}
