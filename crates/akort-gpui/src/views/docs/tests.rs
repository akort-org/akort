mod client;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect,
};
use parking_lot::Mutex;

use super::model::{build_docs_view_model_from_snapshot, path_query};
use super::*;
use client::{LiveDocsTestClient, LiveDocsTestState};

#[test]
fn docs_view_model_reports_unsupported_without_override() {
    let snapshot = akort_client::StoreSnapshot::default();
    let model = build_docs_view_model_from_snapshot(&snapshot, None);
    assert!(matches!(
        model.service_status,
        DocsServiceStatus::Unsupported { .. }
    ));
    assert!(model.subsystems.is_empty());
    assert_eq!(model.stale_subsystem_count, 0);
}

#[test]
fn docs_view_model_projects_override_and_stale_subsystems() {
    let snapshot = akort_client::StoreSnapshot::default();
    let docs = [
        v1::DocMeta {
            id: "doc-1".to_owned(),
            kind: Some(v1::DocKind::Invariant as i32),
            title: "Pure reducer".to_owned(),
            summary: "Store stays pure".to_owned(),
            rel_path: ".akort/docs/invariants/store.md".to_owned(),
            owns_paths: vec!["crates/akort-client".to_owned()],
            stale: true,
            stale_files: vec!["crates/akort-client/src/store.rs".to_owned()],
            last_verified_commit: "abc1234".to_owned(),
            token_estimate: 420,
            ..Default::default()
        },
        v1::DocMeta {
            id: "doc-2".to_owned(),
            kind: Some(v1::DocKind::Overview as i32),
            title: "Overview".to_owned(),
            rel_path: ".akort/docs/overview.md".to_owned(),
            stale: false,
            ..Default::default()
        },
    ];
    let model = build_docs_view_model_from_snapshot(&snapshot, Some(&docs));
    assert_eq!(model.service_status, DocsServiceStatus::Ready);
    assert_eq!(model.subsystems.len(), 2);
    assert_eq!(model.stale_subsystem_count, 1);
    assert_eq!(model.subsystems[0].kind, v1::DocKind::Invariant);
    assert_eq!(model.subsystems[0].stale_files.len(), 1);
    assert_eq!(doc_kind_label(v1::DocKind::Invariant), "Invariant");
    assert_eq!(doc_kind_label(v1::DocKind::Runbook), "Runbook");
}

#[test]
fn docs_view_model_projects_pr_guides_with_stale_and_witness_flags() {
    let snapshot = akort_client::StoreSnapshot {
        prs: Arc::new(BTreeMap::from([(
            "pr-248".to_owned(),
            v1::PullRequest {
                number: 248,
                branch: "feat/map".to_owned(),
                head_sha: "deadbeef".to_owned(),
                ..Default::default()
            },
        )])),
        pr_guides: Arc::new(BTreeMap::from([
            (
                "g1".to_owned(),
                v1::GuideEntry {
                    pr_id: "pr-248".to_owned(),
                    ordinal: 0,
                    title: "Marker".to_owned(),
                    red_before_green: Some(v1::RedBeforeGreen {
                        test_command: "cargo test".to_owned(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "g2".to_owned(),
                v1::GuideEntry {
                    pr_id: "pr-248".to_owned(),
                    ordinal: 1,
                    title: "Replay".to_owned(),
                    ..Default::default()
                },
            ),
        ])),
        stale_pr_guides: Arc::new(BTreeSet::from(["pr-248".to_owned()])),
        ..Default::default()
    };
    let model = build_docs_view_model_from_snapshot(&snapshot, None);
    assert_eq!(model.pr_guides.len(), 1);
    let row = &model.pr_guides[0];
    assert_eq!(row.pr_id, "pr-248");
    assert_eq!(row.pr_label, "#248 feat/map");
    assert_eq!(row.head_sha, "deadbeef");
    assert_eq!(row.entry_count, 2);
    assert!(row.stale);
    assert!(row.has_witness);
    assert_eq!(model.stale_pr_guide_count, 1);
}

#[test]
fn docs_production_source_contains_no_fixture_names_or_plumbing_banner() {
    let sources = [
        include_str!("../docs.rs"),
        include_str!("data.rs"),
        include_str!("guides.rs"),
        include_str!("list.rs"),
        include_str!("markdown.rs"),
        include_str!("model.rs"),
        include_str!("reader.rs"),
    ];
    for src in sources {
        for forbidden in [
            "Not wired in client",
            "Atlas",
            "Codex-North",
            "NODE_LOCATION_STREAM",
            "MILESTONE_01",
            "ENV_STUDIO",
        ] {
            assert!(
                !src.contains(forbidden),
                "docs must not contain {forbidden}"
            );
        }
    }
}

#[test]
fn search_box_recognises_file_paths() {
    assert_eq!(
        path_query("src/lib.rs, Cargo.toml"),
        Some(vec!["src/lib.rs".to_owned(), "Cargo.toml".to_owned()])
    );
    assert_eq!(path_query("retry policy"), None);
    assert_eq!(path_query("retry src/lib.rs"), None);
    assert_eq!(path_query("  "), None);
}

#[gpui::test]
fn docs_wires_all_live_docs_service_rpcs_and_has_zero_atlas_fixtures_on_empty_store(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::AppContext as _;

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let state = Arc::new(Mutex::new(LiveDocsTestState {
        docs: vec![
            v1::DocMeta {
                id: "doc-core".to_owned(),
                kind: Some(v1::DocKind::Domain as i32),
                title: "Core Engine".to_owned(),
                summary: "Live scheduler domain".to_owned(),
                rel_path: ".akort/docs/domain/core.md".to_owned(),
                owns_paths: vec!["crates/engine".to_owned()],
                stale: true,
                stale_files: vec!["crates/engine/src/lib.rs".to_owned()],
                last_verified_commit: "1122334".to_owned(),
                token_estimate: 512,
                ..Default::default()
            },
            v1::DocMeta {
                id: "doc-overview".to_owned(),
                kind: Some(v1::DocKind::Overview as i32),
                title: "Workspace Overview".to_owned(),
                rel_path: ".akort/docs/overview.md".to_owned(),
                stale: false,
                last_verified_commit: "5566778".to_owned(),
                token_estimate: 256,
                ..Default::default()
            },
        ],
        body_by_id: HashMap::from([(
            "doc-core".to_owned(),
            "# Core Engine\nLive markdown body".to_owned(),
        )]),
        toc_by_id: HashMap::from([(
            "doc-core".to_owned(),
            vec![v1::DocTocEntry {
                heading: "Core Engine".to_owned(),
                level: 1,
                token_estimate: 512,
            }],
        )]),
        hits: vec![v1::DocSectionHit {
            doc_id: "doc-core".to_owned(),
            rel_path: ".akort/docs/domain/core.md".to_owned(),
            heading: "Core Engine".to_owned(),
            snippet: "Live scheduler invariants".to_owned(),
            score: 0.98,
            section_slug: "core-engine".to_owned(),
            token_estimate: 120,
        }],
        upserts: Vec::new(),
        verified: Vec::new(),
        rebuilt: 0,
        repo_bindings: Vec::new(),
        index_calls: 0,
        index_gate: None,
    }));
    let (store, shadow) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client: Arc<dyn AkortClient> = Arc::new(LiveDocsTestClient {
            inner: connected.client,
            state: state.clone(),
        });
        let scope = DeviceScope {
            environment_id: "env-docs-live".to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-test".to_owned(),
        };
        let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
        (store, connected.shadow)
    });

    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx));

    // Empty store with no mission has no active project and zero Atlas fallbacks.
    session.read_with(cx, |s, _| {
        assert_eq!(active_docs_project_id(s), None);
        let empty_model = build_docs_view_model(s, None);
        assert!(empty_model.subsystems.is_empty());
        assert!(empty_model.pr_guides.is_empty());
    });

    // Bind a non-Atlas project via live mission snapshot.
    session.update(cx, |s, _| {
        let mut snap = (*s.snapshot).clone();
        snap.environment_id = "env-docs-live".to_owned();
        snap.missions = Arc::new(BTreeMap::from([(
            "mission-engine".to_owned(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "mission".to_owned(),
                    id: "mission-engine".to_owned(),
                    revision: 1,
                    environment_id: "env-docs-live".to_owned(),
                }),
                project_id: "proj-engine".to_owned(),
                title: "Engine work".to_owned(),
                ..Default::default()
            },
        )]));
        s.snapshot = Arc::new(snap);
        s.active_mission_id = "mission-engine".to_owned();
    });

    // Exercise all live read RPCs through DesktopSession helpers.
    session.update(cx, |s, cx| {
        fetch_docs_index(s, "proj-engine", true, cx);
        fetch_docs_stale(s, "proj-engine", true, cx);
        run_docs_search(s, "proj-engine", "scheduler", cx);
        run_docs_for_files(
            s,
            "proj-engine",
            vec!["crates/engine/src/lib.rs".to_owned()],
            cx,
        );
        run_docs_read(s, "proj-engine", "doc-core", false, None, cx);
    });

    for _ in 0..20 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
    }

    session.read_with(cx, |s, _| {
        let model = build_docs_view_model(s, None);
        assert_eq!(model.service_status, DocsServiceStatus::Ready);
        assert_eq!(model.subsystems.len(), 2);
        assert_eq!(model.stale_subsystem_count, 1);
        assert_eq!(model.subsystems[0].title, "Core Engine");
        for entry in &model.subsystems {
            assert!(!entry.title.contains("Atlas"));
        }

        let key = cache_key(s, "proj-engine");
        let guard = docs_ui_state().lock();
        let cache = guard.caches.get(&key).expect("project docs cache");
        assert!(matches!(
            &cache.stale_state,
            DocsLoadState::Ready(rows) if rows.len() == 1 && rows[0].id == "doc-core"
        ));
        assert!(matches!(
            &cache.search_state,
            DocsLoadState::Ready(hits) if hits.len() == 1 && hits[0].doc_id == "doc-core"
        ));
        assert!(matches!(
            &cache.files_state,
            DocsLoadState::Ready(docs) if docs.len() == 1 && docs[0].id == "doc-core"
        ));
        assert!(matches!(
            &cache.read_state,
            DocsLoadState::Ready(resp)
                if matches!(&resp.content, Some(v1::docs_read_response::Content::Body(b)) if b.contains("Live markdown body"))
        ));
    });

    // Exercise TOC read mode as well as all 4 write mutations.
    session.update(cx, |s, cx| {
        run_docs_read(s, "proj-engine", "doc-core", true, None, cx);
        s.docs_upsert("proj-engine", "overview.md", b"# Live".to_vec(), 0, cx);
        s.docs_mark_verified("proj-engine", "doc-core", "abcdef1", cx);
        s.docs_rebuild_index("proj-engine", cx);
        s.set_project_repo("proj-engine", "/tmp/engine-repo", cx);
    });

    for _ in 0..20 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
    }

    session.read_with(cx, |s, _| {
        let key = cache_key(s, "proj-engine");
        let guard = docs_ui_state().lock();
        let cache = guard.caches.get(&key).expect("project docs cache");
        assert!(matches!(
            &cache.read_state,
            DocsLoadState::Ready(resp)
                if matches!(&resp.content, Some(v1::docs_read_response::Content::Toc(t)) if t.entries.len() == 1)
        ));
    });

    let recorded = state.lock();
    assert_eq!(recorded.upserts.len(), 1);
    assert_eq!(recorded.upserts[0].0, "overview.md");
    assert_eq!(recorded.verified.len(), 1);
    assert_eq!(
        recorded.verified[0],
        ("doc-core".to_owned(), "abcdef1".to_owned())
    );
    assert_eq!(recorded.rebuilt, 1);
    assert_eq!(
        recorded.repo_bindings,
        vec![("proj-engine".to_owned(), "/tmp/engine-repo".to_owned())]
    );
}

#[gpui::test]
fn docs_index_single_flight_applies_first_reply_even_while_snapshot_revision_advances(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::AppContext as _;

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let gate = Arc::new(tokio::sync::Notify::new());
    let state = Arc::new(Mutex::new(LiveDocsTestState {
        docs: vec![v1::DocMeta {
            id: "doc-stream".to_owned(),
            kind: Some(v1::DocKind::Overview as i32),
            title: "Streaming Docs".to_owned(),
            rel_path: ".akort/docs/overview.md".to_owned(),
            ..Default::default()
        }],
        index_gate: Some(gate.clone()),
        ..Default::default()
    }));
    let (store, shadow) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client: Arc<dyn AkortClient> = Arc::new(LiveDocsTestClient {
            inner: connected.client,
            state: state.clone(),
        });
        let scope = DeviceScope {
            environment_id: "env-docs-f928".to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-test".to_owned(),
        };
        let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
        (store, connected.shadow)
    });
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx));

    // First fetch starts at rev 1 and blocks on gate; two newer snapshot revisions
    // arrive while it is still in flight (F928).
    session.update(cx, |s, cx| {
        let mut snap = (*s.snapshot).clone();
        snap.environment_id = "env-docs-f928".to_owned();
        snap.revision = 1;
        s.snapshot = Arc::new(snap);
        fetch_docs_index(s, "proj-f928", false, cx);

        let mut snap2 = (*s.snapshot).clone();
        snap2.revision = 2;
        s.snapshot = Arc::new(snap2);
        fetch_docs_index(s, "proj-f928", false, cx);

        let mut snap3 = (*s.snapshot).clone();
        snap3.revision = 3;
        s.snapshot = Arc::new(snap3);
        fetch_docs_index(s, "proj-f928", false, cx);
    });

    for _ in 0..5 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
    }
    // Single-flight: only 1 RPC was dispatched while in flight, not 3.
    assert_eq!(state.lock().index_calls, 1);

    // Release first reply: it MUST apply immediately (not starved on Loading)
    // and trigger exactly one dirty follow-up fetch for rev 3.
    gate.notify_one();
    for _ in 0..20 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
    }

    session.read_with(cx, |s, _| {
        let key = cache_key(s, "proj-f928");
        let guard = docs_ui_state().lock();
        let cache = guard.caches.get(&key).expect("project docs cache");
        assert!(matches!(
            &cache.index_state,
            DocsLoadState::Ready(rows) if rows.len() == 1 && rows[0].id == "doc-stream"
        ));
        assert!(!cache.index_in_flight);
        assert!(!cache.index_dirty);
    });
    assert_eq!(state.lock().index_calls, 2);
}
