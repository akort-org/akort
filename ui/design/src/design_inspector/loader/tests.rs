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
async fn document_notes_name_what_a_picture_is_silent_about() {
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

    let notes = design.document_notes().await.unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(is_lost(&notes[0]) && notes[0].node_id.as_deref() == Some("a.box"));
}
