use std::collections::BTreeMap;

use super::*;

fn agent_with_state(state: Option<v1::AgentState>) -> v1::Agent {
    v1::Agent {
        role_key: "watcher".to_owned(),
        state: state.map(|s| s as i32),
        ..Default::default()
    }
}

#[test]
fn is_watcher_paused_detects_queued_and_stopped_states() {
    assert!(is_watcher_paused(&agent_with_state(Some(
        v1::AgentState::Queued
    ))));
    assert!(is_watcher_paused(&agent_with_state(Some(
        v1::AgentState::Stopped
    ))));
    for active in [
        Some(v1::AgentState::Running),
        Some(v1::AgentState::Waiting),
        Some(v1::AgentState::NeedsYou),
        Some(v1::AgentState::Done),
        Some(v1::AgentState::Failed),
        None,
    ] {
        assert!(!is_watcher_paused(&agent_with_state(active)));
    }
}

#[tokio::test]
async fn watcher_pause_and_resume_round_trips_against_shadow() {
    use akort_client::shadow::atlas::{AGENT_PR_WATCH, ENV_LOCAL, MISSION_LIVE};
    use akort_client::{BackendMode, DeviceScope, connect};

    let connected = connect(BackendMode::Shadow)
        .await
        .expect("shadow backend connects");
    let store = AkortStore::new(
        connected.client,
        DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        },
    );
    crate::session::bootstrap_store(&store)
        .await
        .expect("store bootstraps");
    let snap = store.snapshot();
    let watcher_agent = snap
        .agents
        .get(AGENT_PR_WATCH)
        .expect("PR watch agent exists");
    assert!(!is_watcher_paused(watcher_agent));

    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_PR_WATCH.to_owned(),
        thread_id: watcher_agent.thread_id.clone(),
    };

    let fetch_enabled = |store: AkortStore| async move {
        let resp = store
            .client()
            .list_watchers(v1::ListWatchersRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        environment_id: ENV_LOCAL.to_owned(),
                        mission_id: Some(MISSION_LIVE.to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })
            .await
            .expect("list_watchers succeeds");
        resp.rows
            .into_iter()
            .find(|w| w.root_id == AGENT_PR_WATCH)
            .expect("PR watcher row present")
            .enabled
    };

    assert!(fetch_enabled(store.clone()).await);

    let pause_receipt = set_watcher_enabled_rpc(&store, &target, false)
        .await
        .expect("set_watcher(false) returns receipt");
    assert_eq!(
        classify_receipt("pause watcher", &pause_receipt),
        ReceiptOutcome::Completed
    );
    assert!(!fetch_enabled(store.clone()).await);

    let resume_receipt = set_watcher_enabled_rpc(&store, &target, true)
        .await
        .expect("set_watcher(true) returns receipt");
    assert_eq!(
        classify_receipt("resume watcher", &resume_receipt),
        ReceiptOutcome::Completed
    );
    assert!(fetch_enabled(store.clone()).await);

    store.close();
}

#[test]
fn handoff_helpers_map_modes_and_timings() {
    assert_eq!(
        default_context_mode("claude", "claude"),
        HandoffContextMode::FullContext
    );
    assert_eq!(
        default_context_mode("claude", "codex"),
        HandoffContextMode::SmartSummary
    );
    assert_eq!(
        default_context_mode("", ""),
        HandoffContextMode::SmartSummary
    );
    assert_eq!(
        to_proto_context_policy(HandoffContextMode::FullContext),
        v1::ContextPolicy::Keep
    );
    assert_eq!(
        to_proto_context_policy(HandoffContextMode::SmartSummary),
        v1::ContextPolicy::Compact
    );
    assert_eq!(
        to_proto_context_policy(HandoffContextMode::FreshStart),
        v1::ContextPolicy::Fresh
    );
    assert_eq!(
        to_proto_apply_timing(HandoffTiming::AfterCurrentTurn),
        v1::RouteApplyTiming::NextTurn
    );
    assert_eq!(
        to_proto_apply_timing(HandoffTiming::Immediate),
        v1::RouteApplyTiming::Immediate
    );
}

#[tokio::test]
async fn resolve_agent_route_view_reads_real_store_state_without_fabricating_quota() {
    use akort_client::shadow::atlas::{ACCOUNT_NORTH, AGENT_MAP_VIEW, ENV_LOCAL};
    use akort_client::{BackendMode, DeviceScope, connect};

    let connected = connect(BackendMode::Shadow)
        .await
        .expect("shadow backend connects");
    let store = AkortStore::new(
        connected.client,
        DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        },
    );
    crate::session::bootstrap_store(&store)
        .await
        .expect("store bootstraps");
    let snap = store.snapshot();

    let map_view = resolve_agent_route_view(&snap, AGENT_MAP_VIEW);
    assert_eq!(map_view.account_key, ACCOUNT_NORTH);
    assert_eq!(map_view.pin_generation, 2);
    assert_eq!(map_view.display_pill, "GPT-5");
    assert_eq!(map_view.display_full, "GPT-5 · North");
    assert!(map_view.can_switch_back);
    assert!(map_view.latest_handoff.is_some());
    assert_eq!(map_view.quota_remaining_pct, Some(62));
    assert!(
        map_view
            .quota_reset_hint
            .as_deref()
            .is_some_and(|h| h.starts_with("Resets "))
    );

    let unpinned = resolve_agent_route_view(&snap, "agent-does-not-exist");
    assert_eq!(unpinned.quota_remaining_pct, None);
    assert_eq!(unpinned.quota_reset_hint, None);
    assert!(!unpinned.can_switch_back);
    store.close();
}

fn r(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        id: id.to_owned(),
        ..Default::default()
    })
}

fn map<V>(rows: impl IntoIterator<Item = (String, V)>) -> std::sync::Arc<BTreeMap<String, V>> {
    std::sync::Arc::new(rows.into_iter().collect())
}

#[test]
fn wave4_list_helpers_sort_deterministically_independent_of_map_keys() {
    let source = |id: &str, harness: &str, priority| v1::AccountSource {
        r#ref: r(id),
        harness_key: harness.to_owned(),
        priority,
        ..Default::default()
    };
    let policy = |role: &str, model: &str| v1::ModelApprovalPolicy {
        role_key: role.to_owned(),
        model_key: model.to_owned(),
        ..Default::default()
    };
    let grant = |id: &str, thread: &str| v1::ThreadReadGrant {
        r#ref: r(id),
        thread_id: thread.to_owned(),
        ..Default::default()
    };
    let snapshot = StoreSnapshot {
        account_sources: map([
            ("a".to_owned(), source("z-src", "codex", 0)),
            ("b".to_owned(), source("b-src", "claude", 2)),
            ("c".to_owned(), source("a-src", "claude", 2)),
            ("d".to_owned(), source("c-src", "claude", 1)),
        ]),
        model_approval_policies: std::sync::Arc::new(
            [
                (("k1".to_owned(), "k1".to_owned()), policy("lead", "opus")),
                (
                    ("k2".to_owned(), "k2".to_owned()),
                    policy("builder", "sonnet"),
                ),
                (
                    ("k3".to_owned(), "k3".to_owned()),
                    policy("builder", "haiku"),
                ),
            ]
            .into_iter()
            .collect(),
        ),
        thread_read_grants: map([
            ("1".to_owned(), grant("g-2", "thread-b")),
            ("2".to_owned(), grant("g-9", "thread-a")),
            ("3".to_owned(), grant("g-1", "thread-b")),
        ]),
        import_manifests: map([
            (
                "1".to_owned(),
                v1::ImportManifest {
                    r#ref: r("m-2"),
                    ..Default::default()
                },
            ),
            (
                "2".to_owned(),
                v1::ImportManifest {
                    r#ref: r("m-1"),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };

    let ids = |refs: Vec<&Option<v1::Ref>>| -> Vec<String> {
        refs.into_iter()
            .map(|r| ref_id(r).to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(sorted_account_sources(&snapshot)
            .into_iter()
            .map(|s| &s.r#ref)
            .collect()),
        ["c-src", "a-src", "b-src", "z-src"]
    );
    assert_eq!(
        sorted_model_approval_policies(&snapshot)
            .into_iter()
            .map(|p| (p.role_key.as_str(), p.model_key.as_str()))
            .collect::<Vec<_>>(),
        [
            ("builder", "haiku"),
            ("builder", "sonnet"),
            ("lead", "opus")
        ]
    );
    assert_eq!(
        ids(sorted_thread_read_grants(&snapshot)
            .into_iter()
            .map(|g| &g.r#ref)
            .collect()),
        ["g-9", "g-1", "g-2"]
    );
    assert_eq!(
        ids(sorted_import_manifests(&snapshot)
            .into_iter()
            .map(|m| &m.r#ref)
            .collect()),
        ["m-1", "m-2"]
    );
}

#[test]
fn transcript_attachments_follow_ordinal_order_and_skip_other_threads() {
    let attachment = |id: &str| v1::Attachment {
        id: id.to_owned(),
        ..Default::default()
    };
    let item = |id: &str, thread: &str, ordinal, attachments: Vec<v1::Attachment>| {
        (
            id.to_owned(),
            v1::TranscriptItem {
                r#ref: r(id),
                thread_id: thread.to_owned(),
                ordinal,
                attachments,
                ..Default::default()
            },
        )
    };
    let snapshot = StoreSnapshot {
        transcript: std::sync::Arc::new(akort_client::Transcripts::from_iter([
            item("t-a", "thread-1", 3, vec![attachment("late")]),
            item(
                "t-b",
                "thread-1",
                1,
                vec![attachment("first"), attachment("second")],
            ),
            item("t-c", "thread-1", 2, vec![]),
            item("t-d", "thread-2", 0, vec![attachment("other")]),
        ])),
        ..Default::default()
    };
    let pairs: Vec<(&str, &str)> = transcript_attachments_for_thread(&snapshot, "thread-1")
        .into_iter()
        .map(|(item, a)| (ref_id(&item.r#ref), a.id.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [("t-b", "first"), ("t-b", "second"), ("t-a", "late")]
    );
    assert!(transcript_attachments_for_thread(&snapshot, "thread-none").is_empty());
}

#[test]
fn design_artifact_target_resolves_mission_from_gate_lane_owner_artifact_then_fallback() {
    let target = |mission: &str| {
        Some(v1::Target {
            mission_id: Some(mission.to_owned()),
            ..Default::default()
        })
    };
    let snapshot = StoreSnapshot {
        design_gates: map([(
            "node-gate".to_owned(),
            v1::DesignGate {
                target: target("mission-gate"),
                ..Default::default()
            },
        )]),
        lane_gates: map([
            (
                "node-gate".to_owned(),
                v1::LaneGate {
                    target: target("mission-wrong"),
                    ..Default::default()
                },
            ),
            (
                "node-lane".to_owned(),
                v1::LaneGate {
                    target: target("mission-lane"),
                    ..Default::default()
                },
            ),
        ]),
        plan_nodes: map([(
            "node-owned".to_owned(),
            v1::PlanNode {
                id: "node-owned".to_owned(),
                owner: "agent-child".to_owned(),
                ..Default::default()
            },
        )]),
        agents: map([
            (
                "agent-root".to_owned(),
                v1::Agent {
                    r#ref: r("agent-root"),
                    ..Default::default()
                },
            ),
            (
                "agent-child".to_owned(),
                v1::Agent {
                    r#ref: r("agent-child"),
                    parent_id: Some("agent-root".to_owned()),
                    ..Default::default()
                },
            ),
        ]),
        missions: map([(
            "mission-owner".to_owned(),
            v1::Mission {
                r#ref: r("mission-owner"),
                root_id: "agent-root".to_owned(),
                ..Default::default()
            },
        )]),
        design_artifacts: map([(
            "art-1".to_owned(),
            v1::DesignArtifact {
                r#ref: r("art-1"),
                node_id: "node-art".to_owned(),
                plan_id: "mission-plan".to_owned(),
                revision: 1,
                ..Default::default()
            },
        )]),
        ..Default::default()
    };

    let resolve = |node: &str, fallback: &str| {
        build_design_artifact_target(&snapshot, "env-1", fallback, node)
    };
    for (node, mission) in [
        ("node-gate", "mission-gate"),
        ("node-lane", "mission-lane"),
        ("node-owned", "mission-owner"),
        ("node-art", "mission-plan"),
        ("node-unknown", "mission-active"),
    ] {
        let t = resolve(node, "mission-active");
        assert_eq!(t.environment_id, "env-1");
        assert_eq!(t.node_id.as_deref(), Some(node));
        assert_eq!(t.mission_id.as_deref(), Some(mission), "node {node}");
    }
    assert_eq!(resolve("node-unknown", "").mission_id, None);
}
