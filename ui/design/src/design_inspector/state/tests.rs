use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use akort_client::shadow::atlas::NODE_MAP_VIEW;
use akort_client::{DesignGateNeed, StoreSnapshot};
use gpui::TestAppContext;

use super::super::fetch::ProblemKind;
use super::super::review::{approve_block, review_block};
use super::super::scene::{LayerKind, PageRect};
use super::super::selection::{LayerClick, select_artboard, select_layer, toggle_layer_collapse};
use super::super::test_support::*;
use super::*;
use v1::design_artifact::Source;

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

fn need(mission_id: &str, block: Option<v1::DesignGateBlock>) -> DesignGateNeed {
    DesignGateNeed {
        mission_id: mission_id.to_owned(),
        required: true,
        block,
        unverified: false,
        ui_scopes: vec!["src/App.tsx".to_owned()],
        step_changed: false,
    }
}

#[gpui::test]
fn the_opened_step_comes_first_then_the_agents_then_a_blocked_one(cx: &mut TestAppContext) {
    let (_rt, store, session) = boot(cx);
    session.update(cx, |s, _| {
        assert_eq!(
            resolve_inspector_node_id(s, None),
            None,
            "no step of the plan needs a design"
        );
        let opened = resolve_inspector_node_id(s, Some(NODE_MAP_VIEW));
        assert_eq!(opened.as_deref(), Some(NODE_MAP_VIEW));

        let blocked = Some(v1::DesignGateBlock::NoDesign);
        let mission = s.active_mission_id.clone();
        let needs = [
            ("a-other-mission", need("elsewhere", blocked)),
            ("b-blocked", need(&mission, blocked)),
            (NODE_MAP_VIEW, need(&mission, None)),
        ];
        s.snapshot = Arc::new(StoreSnapshot {
            design_gate_needs: Arc::new(needs.map(|(id, need)| (id.to_owned(), need)).into()),
            ..(*s.snapshot).clone()
        });
        let first = resolve_inspector_node_id(s, None);
        assert_eq!(first.as_deref(), Some("b-blocked"));
        for foreign in ["a-other-mission", "missing"] {
            assert_eq!(resolve_inspector_node_id(s, Some(foreign)), first);
        }
        s.selected_agent_id = Some("agent-map-view".to_owned());
        let owned = resolve_inspector_node_id(s, None);
        assert_eq!(owned.as_deref(), Some(NODE_MAP_VIEW));
    });
    store.close();
}

#[gpui::test]
fn another_mission_starts_afresh_but_keeps_what_is_on_its_way(cx: &mut TestAppContext) {
    let (_rt, store, session) = boot(cx);
    session.update(cx, |s, cx| {
        select_node(Some(NODE_MAP_VIEW.to_owned()), cx);
        sync_mission(s, cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert_eq!(ui.selected_node_id.as_deref(), Some(NODE_MAP_VIEW));
        ui.feedback_mode = Some(GateFeedbackMode::Waive);
        ui.attach_to = Some(NODE_MAP_VIEW.to_owned());
        let generation = ui.fetch_generation;

        s.active_mission_id = "elsewhere".to_owned();
        sync_mission(s, cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert_eq!(ui.mission_id.as_deref(), Some("elsewhere"));
        assert_eq!((&ui.selected_node_id, &ui.attach_to), (&None, &None));
        assert_eq!(ui.feedback_mode, None);
        assert_ne!(ui.fetch_generation, generation, "late answers are dropped");
        assert!(!ui.is_showing(NODE_MAP_VIEW));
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

#[gpui::test]
fn trying_again_shows_that_it_loads_at_once(cx: &mut TestAppContext) {
    let (_rt, store, session) = boot(cx);
    session.update(cx, |s, cx| {
        let key = put_on_screen(s, native(), cx);
        let problem = DesignProblem::failed("FETCH_FAILED", "why");
        cx.default_global::<DesignInspectorUiState>().fetch_state =
            ArtifactFetchState::Error { key, problem };
    });
    let redrawn = Rc::new(Cell::new(false));
    let seen = Rc::clone(&redrawn);
    let watching = cx.update(|cx| cx.observe(&session, move |_, _| seen.set(true)));
    session.update(cx, |s, cx| {
        retry_artifact_fetch(s, NODE_MAP_VIEW, cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert!(matches!(ui.fetch_state, ArtifactFetchState::Loading { .. }));
    });
    assert!(redrawn.get(), "the old error stays on screen");
    drop(watching);
    store.close();
}

#[gpui::test]
fn opening_a_preview_stops_the_fetch_it_replaces(cx: &mut TestAppContext) {
    use super::super::akdesign::open_akdesign_source;

    let (_rt, store, session) = boot(cx);
    session.update(cx, |s, cx| {
        ensure_artifact_loaded(s, NODE_MAP_VIEW, &native(), cx);
        assert!(
            cx.default_global::<DesignInspectorUiState>()
                .fetching
                .is_some()
        );
        let source = AkDesignSource::WorkspaceFile {
            project_id: String::new(),
            rel_path: "ui/map.akd".to_owned(),
        };
        open_akdesign_source(s, source, cx);
        let ui = cx.default_global::<DesignInspectorUiState>();
        assert!(ui.fetching.is_none() && ui.previewing.is_some());
        assert!(matches!(ui.fetch_state, ArtifactFetchState::Idle));
    });
    store.close();
}
