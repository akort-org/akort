use std::collections::BTreeSet;

use akort_client::shadow::atlas::{ENV_LOCAL, NODE_MAP_VIEW};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{AppContext as _, Entity, TestAppContext};

use super::super::fetch::ProblemKind;
use super::super::review::{approve_block, review_block, sync_displayed_design};
use super::super::scene::LayerRow;
use super::super::selection::{LayerClick, select_artboard, select_layer, toggle_layer_collapse};
use super::*;
use akort_ui_session::session::bootstrap_store;
use v1::design_artifact::Source;

type Runtime = Arc<tokio::runtime::Runtime>;

fn boot(cx: &mut TestAppContext) -> (Runtime, AkortStore, Entity<DesktopSession>) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client, scope);
        let mission_id = bootstrap_store(&store).await.expect("bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        let (rt, store) = (rt.clone(), store.clone());
        DesktopSession::new(rt, store, shadow, "Shadow", mission_id, false, cx)
    });
    (rt, store, session)
}

fn artifact(source: Source) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: Some(v1::Ref {
            kind: "design_artifacts".to_owned(),
            id: format!("{NODE_MAP_VIEW}@3"),
            revision: 3,
            ..Default::default()
        }),
        plan_id: "mission-live".to_owned(),
        node_id: NODE_MAP_VIEW.to_owned(),
        source: Some(source),
        content_digest: "sha256:abc123".to_owned(),
        revision: 3,
    }
}

fn native() -> v1::DesignArtifact {
    artifact(Source::Path("ui/map.akd".to_owned()))
}

fn layer(id: &str, kind: LayerKind, bounds: Option<PageRect>) -> LayerRow {
    LayerRow {
        id: id.to_owned(),
        name: id.to_owned(),
        kind,
        depth: usize::from(kind != LayerKind::Artboard),
        bounds,
        reach: bounds,
        fill: None,
        text: None,
    }
}

#[cfg(unix)]
fn load(rt: &Runtime, boards: &[&str]) -> Arc<LoadedDesign> {
    let boards: String = boards
        .iter()
        .map(|id| format!("artboard \"{id}\" id=\"{id}\" w=10 h=10 fill=#ffffff {{}}\n"))
        .collect();
    let source = format!("design \"D\" version=1 {{\n{boards}}}\n");
    let bundle = akort_design_host::DesignBundle::inline(&source).expect("a small source fits");
    let loading = super::super::loader::load_design(bundle.encode(), bundle.digest(), None);
    Arc::new(rt.block_on(loading).expect("the design loads"))
}

#[test]
fn canonical_expected_sha256_strips_only_the_prefix() {
    assert_eq!(canonical_expected_sha256("sha256:abcd"), "abcd");
    assert_eq!(canonical_expected_sha256("abcd"), "abcd");
    assert_eq!(canonical_expected_sha256("sha512:abcd"), "sha512:abcd");
}

#[test]
fn cache_key_prefers_ref_id_and_preserves_digest() {
    let mut artifact = native();
    let key = ArtifactCacheKey::new("node-1", &artifact);
    assert_eq!(key.artifact_id, format!("{NODE_MAP_VIEW}@3"));
    assert_eq!(key.revision, 3);
    assert_eq!(key.content_digest, "sha256:abc123");
    artifact.r#ref = None;
    let bare = ArtifactCacheKey::new("node-2", &artifact);
    assert_eq!(bare.artifact_id, "node-2@3");
}

#[gpui::test]
fn resolve_prefers_override_then_owned_node_then_gates(cx: &mut TestAppContext) {
    let (_rt, store, session) = boot(cx);
    session.update(cx, |s, _| {
        let overridden = resolve_inspector_node_id(s, Some(NODE_MAP_VIEW));
        assert_eq!(overridden.as_deref(), Some(NODE_MAP_VIEW));
        assert!(resolve_inspector_node_id(s, None).is_some());

        s.selected_agent_id = Some("agent-map-view".to_owned());
        let first = resolve_inspector_node_id(s, None);
        assert_eq!(first.as_deref(), Some(NODE_MAP_VIEW));
        assert_eq!(resolve_inspector_node_id(s, Some("missing-node")), first);

        let gate = v1::DesignGate {
            state: Some(v1::DesignGateState::Pending as i32),
            ..Default::default()
        };
        s.snapshot = Arc::new(StoreSnapshot {
            design_gates: Arc::new([("gate-node".to_owned(), gate)].into_iter().collect()),
            plan_nodes: Arc::new(Default::default()),
            ..(*s.snapshot).clone()
        });
        let gated = resolve_inspector_node_id(s, None);
        assert_eq!(gated.as_deref(), Some("gate-node"));
    });
    store.close();
}

#[gpui::test]
fn only_design_files_are_fetched(cx: &mut TestAppContext) {
    let (_rt, store, session) = boot(cx);
    session.update(cx, |s, cx| {
        let linked = artifact(Source::ExternalRef("figma:file/abc.fig".to_owned()));
        ensure_artifact_loaded(s, NODE_MAP_VIEW, &linked, cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert!(matches!(ui.fetch_state, ArtifactFetchState::Idle));

        for path in ["ui/map.akd", "ui/map.akdesign", "ui/map.fig"] {
            reset_ui_state(cx);
            let design = artifact(Source::Path(path.to_owned()));
            ensure_artifact_loaded(s, NODE_MAP_VIEW, &design, cx);
            let ui = cx.default_global::<DesignInspectorUiState>();
            let expected = ArtifactCacheKey::new(NODE_MAP_VIEW, &design);
            assert!(
                matches!(&ui.fetch_state, ArtifactFetchState::Loading { key } if *key == expected),
                "{path}: {:?}",
                ui.fetch_state
            );
        }
    });
    store.close();
}

#[test]
fn a_layer_click_only_counts_for_the_design_it_was_made_on() {
    let place = PageRect {
        x: 10.0,
        y: 20.0,
        width: 5.0,
        height: 4.0,
    };
    let title = layer("title", LayerKind::Text, Some(place));
    let click = LayerClick {
        artboard: "b",
        layer: &title,
        at: None,
    };
    let key = ArtifactCacheKey::new(NODE_MAP_VIEW, &native());
    let mut ui = DesignInspectorUiState {
        pin_mode: true,
        ..Default::default()
    };
    select_layer(&mut ui, click, Some(&key), true);
    assert_eq!((&ui.selected_layer_id, &ui.pending_pin), (&None, &None));

    select_layer(&mut ui, click, None, true);
    assert_eq!(ui.selected_layer_id.as_deref(), Some("title"));
    assert_eq!(ui.pending_pin, None, "a standalone preview takes no notes");
}

#[cfg(unix)]
#[gpui::test]
fn a_note_lies_where_the_owner_clicked_or_in_the_middle_of_the_layer(cx: &mut TestAppContext) {
    let (rt, store, _session) = boot(cx);
    let key = ArtifactCacheKey::new(NODE_MAP_VIEW, &native());
    let mut ui = DesignInspectorUiState {
        pin_mode: true,
        fetch_state: ArtifactFetchState::Loaded {
            key: key.clone(),
            design: load(&rt, &["b"]),
        },
        ..Default::default()
    };
    let place = PageRect {
        x: 10.0,
        y: 20.0,
        width: 6.0,
        height: 4.0,
    };
    let title = layer("title", LayerKind::Text, Some(place));
    let mut click = LayerClick {
        artboard: "b",
        layer: &title,
        at: None,
    };
    select_layer(&mut ui, click, Some(&key), true);
    let pin = ui.pending_pin.clone().expect("a note in the middle");
    assert_eq!((pin.x, pin.y), (13.0, 22.0));
    assert_eq!(pin.layer_id.as_deref(), Some("title"));

    click.at = Some([11.0, 21.5]);
    select_layer(&mut ui, click, Some(&key), true);
    let pin = ui.pending_pin.clone().expect("a note at the pointer");
    assert_eq!((pin.x, pin.y), (11.0, 21.5));

    let board = layer("b", LayerKind::Artboard, Some(place));
    click.layer = &board;
    select_layer(&mut ui, click, Some(&key), true);
    let on_board = ui.pending_pin.clone().expect("a note on the artboard");
    assert_eq!((&on_board.layer_id, &ui.selected_layer_id), (&None, &None));

    let lost = layer("lost", LayerKind::Text, None);
    let from_list = LayerClick {
        layer: &lost,
        at: None,
        ..click
    };
    select_layer(&mut ui, from_list, Some(&key), true);
    assert_eq!(ui.pending_pin, Some(on_board.clone()));
    assert!(ui.last_status.is_some(), "the refusal is not silent");
    select_layer(&mut ui, click, Some(&key), false);
    assert_eq!(ui.pending_pin, Some(on_board));
    assert!(ui.last_status.is_some(), "the refusal is not silent");
    store.close();
}

#[cfg(unix)]
#[gpui::test]
fn a_late_design_is_dropped_and_a_newer_one_keeps_the_artboard(cx: &mut TestAppContext) {
    let (rt, store, _session) = boot(cx);
    let key = ArtifactCacheKey::new(NODE_MAP_VIEW, &native());
    let (first, second) = (load(&rt, &["a", "b"]), load(&rt, &["b", "c"]));
    let third = load(&rt, &["c"]);
    cx.update(|cx| {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.fetch_generation = 5;
        ui.fetch_state = ArtifactFetchState::Loading { key: key.clone() };
        assert!(apply_fetch_outcome(4, key.clone(), Ok(first.clone()), cx).is_none());
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert!(matches!(ui.fetch_state, ArtifactFetchState::Loading { .. }));

        ui.selected_artboard_id = Some("b".to_owned());
        for (design, artboard) in [(first, "b"), (second, "b"), (third, "c")] {
            let shown = apply_fetch_outcome(5, key.clone(), Ok(design.clone()), cx);
            assert!(shown.is_some_and(|shown| Arc::ptr_eq(&shown, &design)));
            let ui = cx.default_global::<DesignInspectorUiState>();
            assert_eq!(ui.selected_artboard_id.as_deref(), Some(artboard));
        }
    });
    store.close();
}

/// Makes `artifact` the only design of the mission and opens its review.
fn put_on_screen(
    session: &mut DesktopSession,
    artifact: v1::DesignArtifact,
    cx: &mut Context<DesktopSession>,
) -> ArtifactCacheKey {
    session.snapshot = Arc::new(StoreSnapshot {
        design_gates: Arc::new(Default::default()),
        design_artifacts: Arc::new([("design".to_owned(), artifact)].into_iter().collect()),
        ..(*session.snapshot).clone()
    });
    let shown = sync_displayed_design(session, NODE_MAP_VIEW, cx);
    shown.expect("a design is attached").key
}

#[cfg(unix)]
#[gpui::test]
fn only_a_picture_of_the_design_under_review_allows_approval(cx: &mut TestAppContext) {
    use super::super::picture_canvas::show_design;

    let (rt, store, session) = boot(cx);
    let (earlier, reviewed) = (load(&rt, &["a"]), load(&rt, &["a", "b"]));
    let key = session.update(cx, |s, cx| {
        show_design(s, earlier.clone(), "a", cx);
        put_on_screen(s, native(), cx)
    });
    cx.run_until_parked();
    session.update(cx, |s, cx| {
        assert!(cx.global::<PictureCanvasState>().has_picture());
        assert!(approve_block(s, &key, cx).is_some(), "still loading");
        cx.default_global::<DesignInspectorUiState>().fetch_state = ArtifactFetchState::Loaded {
            key: key.clone(),
            design: reviewed.clone(),
        };
        assert_eq!(review_block(s, &key, cx), None);
        assert!(
            approve_block(s, &key, cx).is_some(),
            "the picture shows an earlier design"
        );
        show_design(s, reviewed.clone(), "a", cx);
        assert!(approve_block(s, &key, cx).is_some(), "nothing is drawn yet");
    });
    cx.run_until_parked();
    session.update(cx, |s, cx| {
        assert_eq!(approve_block(s, &key, cx), None);
        reset_view(cx);
        assert!(approve_block(s, &key, cx).is_some(), "the canvas is empty");
    });
    store.close();
}

#[gpui::test]
fn a_design_this_platform_cannot_draw_can_be_revised_but_not_approved(cx: &mut TestAppContext) {
    let (_rt, store, session) = boot(cx);
    session.update(cx, |s, cx| {
        let key = put_on_screen(s, native(), cx);
        let fail_with = |kind, cx: &mut Context<DesktopSession>| {
            let problem = DesignProblem {
                kind,
                code: "CODE",
                message: "why".to_owned(),
            };
            let key = key.clone();
            cx.default_global::<DesignInspectorUiState>().fetch_state =
                ArtifactFetchState::Error { key, problem };
        };
        fail_with(ProblemKind::Unsupported, cx);
        assert_eq!(review_block(s, &key, cx), None);
        assert!(approve_block(s, &key, cx).is_some());

        fail_with(ProblemKind::Failed, cx);
        assert!(review_block(s, &key, cx).is_some());
        assert!(approve_block(s, &key, cx).is_some());

        let linked = artifact(Source::ExternalRef("figma:file/abc".to_owned()));
        let key = put_on_screen(s, linked, cx);
        assert_eq!(approve_block(s, &key, cx), None, "a link has no picture");
    });
    store.close();
}

#[gpui::test]
fn leaving_a_node_clears_what_was_selected_on_it(cx: &mut TestAppContext) {
    let (_rt, store, session) = boot(cx);
    session.update(cx, |_, cx| {
        toggle_layer_collapse("frame", cx);
        select_artboard("b", cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert_eq!(ui.collapsed_layers, BTreeSet::from(["frame".to_owned()]));
        assert_eq!(ui.selected_artboard_id.as_deref(), Some("b"));

        select_node(Some(NODE_MAP_VIEW.to_owned()), cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert!(ui.collapsed_layers.is_empty());
        assert_eq!(ui.selected_artboard_id, None);
    });
    store.close();
}
