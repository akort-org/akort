use super::*;
use gpui::AssetSource;

#[test]
fn grid_icons_exist_in_assets() {
    let assets = akort_ui_kit::assets::AkortAssets;
    for name in ["maximize-2", "external-link", "ellipsis", "ban"] {
        let path = components::icon_path(name);
        assert!(
            assets.load(&path).unwrap().is_some(),
            "missing grid icon: {path}"
        );
    }
}

#[test]
fn pinned_ids_filtered_strictly_by_thread() {
    let pinned = vec![
        "agent-a1".to_owned(),
        "agent-b1".to_owned(),
        "agent-a2".to_owned(),
        "agent-b2".to_owned(),
    ];
    let thread_a = filter_pinned_ids_for_thread(&pinned, "thread-a", |id| {
        if id.starts_with("agent-a") {
            "thread-a".to_owned()
        } else {
            "thread-b".to_owned()
        }
    });
    assert_eq!(thread_a, vec!["agent-a1", "agent-a2"]);
}

#[test]
fn steer_mode_labels_use_human_copy() {
    assert_eq!(steer_mode_label(AgentState::Running), "Live steer");
    assert_eq!(steer_mode_label(AgentState::NeedsYou), "Live steer");
    assert_eq!(steer_mode_label(AgentState::Queued), "Restart & steer");
    assert_eq!(steer_mode_label(AgentState::Done), "Restart & steer");
}

#[test]
fn grid_production_source_contains_no_atlas_or_codex_north_fixtures() {
    let src = include_str!("../grid.rs");
    let prod = [
        src.split("#[cfg(test)]").next().unwrap_or(src),
        include_str!("model.rs"),
        include_str!("pane.rs"),
        include_str!("composer.rs"),
    ]
    .concat();
    for forbidden in [
        "shadow::atlas",
        "Atlas",
        "atlas-api",
        "Codex · North",
        "Codex-North",
        "Claude · Team",
        "OpenCode · Lab",
        "Antigravity · Work",
        "AGENT_MAP_VIEW",
        "AGENT_EVENTS",
        "AGENT_REPLAY_TESTS",
        "b21a4dc",
    ] {
        assert!(
            !prod.contains(forbidden),
            "production grid.rs must not contain {forbidden}"
        );
    }
}

#[test]
fn blank_guard_rejects_empty_and_whitespace_drafts() {
    assert!(!can_submit_pane_draft(""));
    assert!(!can_submit_pane_draft("   \n\t  "));
    assert!(can_submit_pane_draft("check replay"));
}

#[gpui::test]
fn grid_receipt_draft_clearing_blank_guard_and_detached_isolation(cx: &mut gpui::TestAppContext) {
    use std::sync::Arc;

    use akort_client::shadow::atlas::{
        AGENT_CLIENT, AGENT_MAP_VIEW, ENV_LOCAL, MISSION_LIVE, THREAD_MAP_VIEW,
    };
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
    use gpui::AppContext as _;

    use akort_ui_session::session::bootstrap_store;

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
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store,
            shadow,
            "shadow",
            mission_id.clone(),
            false,
            cx,
        )
    });

    session.update(cx, |s, cx| {
        s.selected_agent_id = Some(AGENT_CLIENT.to_owned());
        let detached_input =
            ensure_pane_input(s, true, MISSION_LIVE, AGENT_MAP_VIEW, THREAD_MAP_VIEW, cx);

        // Blank drafts must be ignored by both Send and Steer.
        detached_input.update(cx, |ti, cx| ti.sync_external("   \n ", cx));
        send_pane_draft(s, true, MISSION_LIVE, AGENT_MAP_VIEW, &detached_input, cx);
        steer_pane_draft(s, true, MISSION_LIVE, AGENT_MAP_VIEW, &detached_input, cx);
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));

        // Detached send must NOT immediately clear TextInput and must NOT mutate main selected_agent_id.
        detached_input.update(cx, |ti, cx| ti.sync_external("Keep fallback marker", cx));
        send_pane_draft(s, true, MISSION_LIVE, AGENT_MAP_VIEW, &detached_input, cx);
        assert_eq!(
            detached_input.read(cx).text(),
            "Keep fallback marker",
            "draft must stay intact until receipt confirms"
        );
        assert_eq!(
            s.selected_agent_id.as_deref(),
            Some(AGENT_CLIENT),
            "detached Grid send must not mutate main-window selected_agent_id"
        );
    });

    for _ in 0..10 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
        let cleared = session.read_with(cx, |s, _| s.thread_draft(THREAD_MAP_VIEW).is_empty());
        if cleared {
            break;
        }
    }

    session.update(cx, |s, cx| {
        assert_eq!(
            s.thread_draft(THREAD_MAP_VIEW),
            "",
            "accepted receipt clears store draft via clear_thread_draft_if_unchanged"
        );
        let detached_input =
            ensure_pane_input(s, true, MISSION_LIVE, AGENT_MAP_VIEW, THREAD_MAP_VIEW, cx);
        assert_eq!(
            detached_input.read(cx).text(),
            "",
            "re-sync after accepted receipt clears TextInput"
        );
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));

        // Rejected steer (no active turn) must preserve the draft in TextInput and store.
        let idle_agent = s
            .snapshot
            .agents
            .values()
            .find(|a| !a.thread_id.is_empty() && s.current_turn(&a.thread_id).is_none())
            .map(|a| (a.r#ref.as_ref().unwrap().id.clone(), a.thread_id.clone()));
        let (steer_agent, steer_thread) =
            idle_agent.unwrap_or_else(|| (AGENT_MAP_VIEW.to_owned(), THREAD_MAP_VIEW.to_owned()));
        let steer_input = ensure_pane_input(s, true, MISSION_LIVE, &steer_agent, &steer_thread, cx);
        steer_input.update(cx, |ti, cx| ti.sync_external("Steer without turn", cx));
        steer_pane_draft(s, true, MISSION_LIVE, &steer_agent, &steer_input, cx);
        assert_eq!(steer_input.read(cx).text(), "Steer without turn");
        assert_eq!(s.thread_draft(&steer_thread), "Steer without turn");
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));
    });

    for _ in 0..4 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
    }

    session.update(cx, |s, cx| {
        let idle_agent = s
            .snapshot
            .agents
            .values()
            .find(|a| !a.thread_id.is_empty() && s.current_turn(&a.thread_id).is_none())
            .map(|a| (a.r#ref.as_ref().unwrap().id.clone(), a.thread_id.clone()));
        if let Some((steer_agent, steer_thread)) = idle_agent {
            let steer_input =
                ensure_pane_input(s, true, MISSION_LIVE, &steer_agent, &steer_thread, cx);
            assert_eq!(
                s.thread_draft(&steer_thread),
                "Steer without turn",
                "rejected steer must preserve store draft"
            );
            assert_eq!(
                steer_input.read(cx).text(),
                "Steer without turn",
                "rejected steer must preserve TextInput draft"
            );
        }
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_CLIENT));
    });
}

#[gpui::test]
fn grid_empty_and_live_store_never_emit_atlas_or_codex_north_fixtures(
    cx: &mut gpui::TestAppContext,
) {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
    use gpui::AppContext as _;

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: "env-live-test".to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-test".to_owned(),
        };
        let store = AkortStore::with_storage(
            connected.client.clone(),
            scope,
            Arc::new(MemoryDeviceStorage::new()),
        );
        (store, connected.shadow)
    });
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, shadow, "live", String::new(), false, cx));

    session.update(cx, |s, _| {
        let mut snap = (*s.snapshot).clone();
        snap.agents = Arc::new(BTreeMap::from([(
            "agent-worker-1".to_owned(),
            v1::Agent {
                r#ref: Some(v1::Ref {
                    kind: "agent".to_owned(),
                    id: "agent-worker-1".to_owned(),
                    revision: 1,
                    environment_id: "env-live-test".to_owned(),
                }),
                title: "Worker One".to_owned(),
                thread_id: "thread-worker-1".to_owned(),
                role_key: "worker".to_owned(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            },
        )]));
        snap.missions = Arc::new(BTreeMap::from([(
            "mission-live-1".to_owned(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "mission".to_owned(),
                    id: "mission-live-1".to_owned(),
                    revision: 1,
                    environment_id: "env-live-test".to_owned(),
                }),
                root_id: "agent-worker-1".to_owned(),
                title: "Real Mission".to_owned(),
                ..Default::default()
            },
        )]));
        s.snapshot = Arc::new(snap);
        s.active_mission_id = "mission-live-1".to_owned();
        s.pinned_grid_ids = vec!["agent-worker-1".to_owned()];
    });

    session.read_with(cx, |s, _| {
        let empty_panes = build_pane_models(s, "");
        assert!(empty_panes.is_empty());

        let panes = build_pane_models(s, "mission-live-1");
        assert_eq!(panes.len(), 1);
        let pane = &panes[0];
        assert_eq!(pane.harness_account, "Unassigned route");
        assert_eq!(pane.snippet, None);
        assert_eq!(pane.thoughts, None);
        assert_eq!(pane.command_chip, None);
        for forbidden in [
            "Codex · North",
            "Codex-North",
            "Claude · Team",
            "OpenCode · Lab",
            "Atlas",
            "atlas-api",
            "b21a4dc",
            "1 command ·",
        ] {
            assert!(!pane.harness_account.contains(forbidden));
            assert!(
                !pane
                    .snippet
                    .as_deref()
                    .unwrap_or_default()
                    .contains(forbidden)
            );
            assert!(
                !pane
                    .command_chip
                    .as_deref()
                    .unwrap_or_default()
                    .contains(forbidden)
            );
        }
    });

    // Adding real pin, account, transcript, tool call, and queue item projects live data.
    session.update(cx, |s, _| {
        let mut snap = (*s.snapshot).clone();
        snap.harnesses = Arc::default();
        snap.provider_listing = listing("claude", "Claude");
        snap.accounts = Arc::new(BTreeMap::from([(
            "acct-live".to_owned(),
            v1::Account {
                harness_key: "claude".to_owned(),
                label: "Work Primary".to_owned(),
                ..Default::default()
            },
        )]));
        snap.pins = Arc::new(BTreeMap::from([(
            "agent-worker-1".to_owned(),
            v1::Pin {
                agent_id: "agent-worker-1".to_owned(),
                account_key: "acct-live".to_owned(),
                ..Default::default()
            },
        )]));
        snap.transcript = Arc::new(akort_client::Transcripts::from_iter([
            (
                "t-1".to_owned(),
                v1::TranscriptItem {
                    thread_id: "thread-worker-1".to_owned(),
                    ordinal: 1,
                    body: Some(v1::transcript_item::Body::Tool(v1::ToolSummary {
                        tool_key: "cargo_test".to_owned(),
                        summary: "4 tests passed".to_owned(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            ),
            (
                "t-2".to_owned(),
                v1::TranscriptItem {
                    thread_id: "thread-worker-1".to_owned(),
                    ordinal: 2,
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        text: "Verified scheduler queue invariants.".to_owned(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            ),
        ]));
        snap.queue = Arc::new(BTreeMap::from([(
            "q-1".to_owned(),
            v1::QueueItem {
                thread_id: "thread-worker-1".to_owned(),
                text_preview: "Next check".to_owned(),
                ..Default::default()
            },
        )]));
        s.snapshot = Arc::new(snap);
    });

    session.read_with(cx, |s, _| {
        let panes = build_pane_models(s, "mission-live-1");
        assert_eq!(panes.len(), 1);
        let pane = &panes[0];
        assert_eq!(pane.harness_account, "Claude · Work Primary");
        assert_eq!(
            pane.snippet.as_deref(),
            Some("Verified scheduler queue invariants.")
        );
        assert_eq!(
            pane.thoughts.as_deref(),
            Some("cargo_test · 4 tests passed")
        );
        assert_eq!(pane.command_chip.as_deref(), Some("1 tool · 1 queued"));
    });
}

fn listing(key: &str, label: &str) -> akort_client::ProviderListing {
    akort_client::ProviderListing::Ready {
        providers: std::sync::Arc::new([v1::ProviderDescriptor {
            provider_key: key.to_owned(),
            harness_key: key.to_owned(),
            label: label.to_owned(),
            ..Default::default()
        }]),
        dropped: 0,
    }
}

#[test]
fn a_pane_names_its_harness_by_row_then_provider_then_raw_key() {
    let row = |label: &str| v1::Harness {
        label: label.to_owned(),
        ..Default::default()
    };
    let snapshot = akort_client::StoreSnapshot {
        provider_listing: listing("made-up", "Made Up"),
        harnesses: std::sync::Arc::new(
            [
                ("lab-runner".to_owned(), row("Lab runner")),
                ("made-up".to_owned(), row("")),
            ]
            .into(),
        ),
        ..Default::default()
    };
    for (harness, account, title) in [
        ("lab-runner", "acct", "Lab runner"),
        ("made-up", "acct", "Made Up"),
        ("claude", "acct", "claude"),
        ("", "acct", "acct"),
        ("", " ", "Unassigned"),
    ] {
        assert_eq!(model::harness_title(&snapshot, harness, account), title);
    }
}

#[test]
fn notes_come_from_the_end_of_the_window_within_a_bound() {
    let row = |ordinal: usize, body| v1::TranscriptItem {
        thread_id: "thread".to_owned(),
        ordinal: ordinal as u64,
        body: Some(body),
        ..Default::default()
    };
    let window = |texts_after_note: usize| {
        let marker = v1::MarkerNotice {
            label: "Checked the logs".to_owned(),
            ..Default::default()
        };
        let note = row(500, v1::transcript_item::Body::Marker(marker));
        let texts = (0..500).chain(501..=500 + texts_after_note).map(|ordinal| {
            let text = v1::transcript_item::Body::Text(Default::default());
            (format!("text-{ordinal}"), row(ordinal, text))
        });
        let rows = std::iter::once(("note".to_owned(), note)).chain(texts);
        let transcript = akort_client::Transcripts::from_iter(rows);
        transcript.thread("thread").expect("the thread").clone()
    };
    let read = |window: &akort_client::ThreadWindow| {
        akort_client::transcripts::measure(|| model::latest_thought_notes(window))
    };
    let (note, cost) = read(&window(3));
    assert_eq!(note.as_deref(), Some("Checked the logs"));
    assert_eq!(cost.rows_visited, 4);
    let (note, cost) = read(&window(model::THOUGHT_NOTE_ROWS));
    assert_eq!((note, cost.rows_visited), (None, model::THOUGHT_NOTE_ROWS));
}
