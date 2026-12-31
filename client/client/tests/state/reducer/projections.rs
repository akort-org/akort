use super::*;

#[test]
fn deleted_handles_both_singular_and_plural_kinds() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut snap = StoreSnapshot::default();
    snap.apply_change(Change::Agent(v1::Agent {
        r#ref: r("agent", "a1", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::Agent(v1::Agent {
        r#ref: r("agents", "a2", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::Mission(v1::Mission {
        r#ref: r("mission", "m1", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::Mission(v1::Mission {
        r#ref: r("missions", "m2", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::QueueItem(v1::QueueItem {
        r#ref: r("queue_item", "q1", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::QueueItem(v1::QueueItem {
        r#ref: r("queue", "q2", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::Edge(v1::Edge {
        r#ref: r("edge", "e1", 1),
        prerequisite_id: "n1".into(),
        dependent_id: "n2".into(),
        required_output: String::new(),
    }));
    snap.apply_change(Change::Edge(v1::Edge {
        r#ref: r("edges", "e2", 1),
        prerequisite_id: "n2".into(),
        dependent_id: "n3".into(),
        required_output: String::new(),
    }));
    snap.apply_change(Change::QuotaWindow(v1::QuotaWindow {
        r#ref: r("quota_window", "qw1", 1),
        account_key: "acct-1".into(),
        window_key: "5h".into(),
        ..Default::default()
    }));
    snap.apply_change(Change::QuotaWindow(v1::QuotaWindow {
        r#ref: r("quotas", "qw2", 1),
        account_key: "acct-1".into(),
        window_key: "7d".into(),
        ..Default::default()
    }));
    snap.apply_change(Change::ConnectionRoute(v1::ConnectionRoute {
        r#ref: r("connection_route", "cr1", 1),
        environment_id: ENV.into(),
        ..Default::default()
    }));
    snap.apply_change(Change::ConnectionRoute(v1::ConnectionRoute {
        r#ref: r("routes", "cr2", 1),
        environment_id: ENV.into(),
        ..Default::default()
    }));
    snap.apply_change(Change::PullRequest(v1::PullRequest {
        r#ref: r("pull_request", "pr1", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::PullRequest(v1::PullRequest {
        r#ref: r("prs", "pr2", 1),
        ..Default::default()
    }));
    snap.apply_change(Change::Pin(v1::Pin {
        r#ref: r("pin", "pin-a1", 2),
        agent_id: "a1".into(),
        generation: 2,
        ..Default::default()
    }));
    snap.apply_change(Change::Pin(v1::Pin {
        r#ref: r("pins", "a2", 3),
        agent_id: "a2".into(),
        generation: 3,
        ..Default::default()
    }));

    for del in [
        r("agent", "a1", 0),
        r("agents", "a2", 0),
        r("mission", "m1", 0),
        r("missions", "m2", 0),
        r("queue_item", "q1", 0),
        r("queue", "q2", 0),
        r("edge", "e1", 0),
        r("edges", "e2", 0),
        r("quota_window", "qw1", 0),
        r("quotas", "qw2", 0),
        r("connection_route", "cr1", 0),
        r("routes", "cr2", 0),
        r("pull_request", "pr1", 0),
        r("prs", "pr2", 0),
    ] {
        snap.apply_change(Change::Deleted(del.unwrap()));
    }
    assert!(snap.agents.is_empty());
    assert!(snap.missions.is_empty());
    assert!(snap.queue.is_empty());
    assert!(snap.plan_edges.is_empty());
    assert!(snap.quotas.is_empty());
    assert!(snap.connection_routes.is_empty());
    assert!(snap.prs.is_empty());

    snap.apply_change(Change::Deleted(r("pin", "pin-a1", 2).unwrap()));
    assert!(snap.pins.contains_key("a1"), "stale pin delete ignored");
    snap.apply_change(Change::Deleted(r("pin", "pin-a1", 3).unwrap()));
    assert!(!snap.pins.contains_key("a1"));
    snap.apply_change(Change::Deleted(r("pins", "a2", 0).unwrap()));
    assert!(!snap.pins.contains_key("a2"));
}

#[test]
fn queue_view_preserves_text_preview_and_applies_optimistic_edits() {
    use akort_client::{PendingCommand, PendingPhase, PendingPreview, StoreSnapshot};
    use std::sync::Arc;

    let mut snap = StoreSnapshot::default();
    let q = Arc::make_mut(&mut snap.queue);
    q.insert(
        "q1".into(),
        v1::QueueItem {
            r#ref: r("queue_item", "q1", 1),
            thread_id: "t1".into(),
            order_key: "001".into(),
            text_preview: "first prompt".into(),
            ..Default::default()
        },
    );
    q.insert(
        "q2".into(),
        v1::QueueItem {
            r#ref: r("queue_item", "q2", 1),
            thread_id: "t1".into(),
            order_key: "002".into(),
            text_preview: "second prompt".into(),
            ..Default::default()
        },
    );
    q.insert(
        "q3".into(),
        v1::QueueItem {
            r#ref: r("queue_item", "q3", 1),
            thread_id: "t1".into(),
            order_key: "003".into(),
            text_preview: String::new(),
            ..Default::default()
        },
    );

    let baseline = snap.queue_view("t1");
    assert_eq!(baseline.len(), 3);
    assert_eq!(baseline[0].text.as_deref(), Some("first prompt"));
    assert_eq!(baseline[1].text.as_deref(), Some("second prompt"));
    assert_eq!(baseline[2].text, None);

    let pending = Arc::make_mut(&mut snap.pending);
    pending.insert(
        "req-1".into(),
        PendingCommand {
            client_request_id: "req-1".into(),
            method: "edit_queue",
            target: None,
            phase: PendingPhase::Sending,
            preview: PendingPreview::QueueEdit {
                item_id: "q2".into(),
                held: None,
                removed: false,
                text: Some("edited second".into()),
                before_id: None,
            },
        },
    );
    pending.insert(
        "req-2".into(),
        PendingCommand {
            client_request_id: "req-2".into(),
            method: "edit_queue",
            target: None,
            phase: PendingPhase::Sending,
            preview: PendingPreview::QueueEdit {
                item_id: "q3".into(),
                held: None,
                removed: false,
                text: None,
                before_id: Some(Some("q1".into())),
            },
        },
    );
    pending.insert(
        "req-3".into(),
        PendingCommand {
            client_request_id: "req-3".into(),
            method: "edit_queue",
            target: None,
            phase: PendingPhase::Sending,
            preview: PendingPreview::QueueEdit {
                item_id: "q1".into(),
                held: None,
                removed: false,
                text: None,
                before_id: Some(None),
            },
        },
    );

    let optimistic = snap.queue_view("t1");
    let ids: Vec<&str> = optimistic.iter().map(|e| e.item_id.as_str()).collect();
    assert_eq!(ids, vec!["q3", "q2", "q1"]);
    assert_eq!(optimistic[1].text.as_deref(), Some("edited second"));
}

#[test]
fn thread_transcript_sorts_and_latest_handoff_selects_newest() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::transcript_item::Body;
    use std::sync::Arc;

    let mut snap = StoreSnapshot::default();
    let t = Arc::make_mut(&mut snap.transcript);
    t.insert(
        "ti-2".into(),
        v1::TranscriptItem {
            r#ref: r("transcript_item", "ti-2", 1),
            thread_id: "t1".into(),
            ordinal: 2,
            body: Some(Body::Handoff(v1::HandoffNotice {
                from_account_key: "acct-a".into(),
                to_account_key: "acct-b".into(),
                pin_generation: 2,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    t.insert(
        "ti-1".into(),
        v1::TranscriptItem {
            r#ref: r("transcript_item", "ti-1", 1),
            thread_id: "t1".into(),
            ordinal: 1,
            body: Some(Body::Text(v1::TextSegment {
                text: "hello".into(),
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    t.insert(
        "ti-3".into(),
        v1::TranscriptItem {
            r#ref: r("transcript_item", "ti-3", 1),
            thread_id: "t1".into(),
            ordinal: 5,
            body: Some(Body::Handoff(v1::HandoffNotice {
                from_account_key: "acct-b".into(),
                to_account_key: "acct-c".into(),
                pin_generation: 3,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    t.insert(
        "ti-other".into(),
        v1::TranscriptItem {
            r#ref: r("transcript_item", "ti-other", 1),
            thread_id: "t2".into(),
            ordinal: 9,
            body: Some(Body::Handoff(v1::HandoffNotice {
                pin_generation: 99,
                ..Default::default()
            })),
            ..Default::default()
        },
    );

    let items = snap.thread_transcript("t1");
    let ordinals: Vec<u64> = items.iter().map(|i| i.ordinal).collect();
    assert_eq!(ordinals, vec![1, 2, 5]);
    let handoff = snap.latest_handoff("t1").expect("handoff");
    assert_eq!(handoff.pin_generation, 3);
    assert_eq!(handoff.to_account_key, "acct-c");
    assert!(snap.latest_handoff("missing").is_none());
}

#[test]
fn agent_route_state_and_needs_you_source_and_env_routes() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::fallback_policy::Scope;
    use std::sync::Arc;

    let mut snap = StoreSnapshot::default();
    Arc::make_mut(&mut snap.missions).insert(
        "m1".into(),
        v1::Mission {
            r#ref: r("mission", "m1", 1),
            root_id: "root-1".into(),
            title: "Ship Wave 2".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.agents).insert(
        "root-1".into(),
        v1::Agent {
            r#ref: r("agent", "root-1", 1),
            thread_id: "th-root".into(),
            title: "Coordinator".into(),
            role_key: "coordinator".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.agents).insert(
        "child-1".into(),
        v1::Agent {
            r#ref: r("agent", "child-1", 1),
            parent_id: Some("root-1".into()),
            thread_id: "th-child".into(),
            title: "Lane A1".into(),
            role_key: "worker".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.accounts).insert(
        "acct-backup".into(),
        v1::Account {
            r#ref: r("account", "acct-backup", 1),
            label: "Backup".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.quotas).insert(
        "q-5h".into(),
        v1::QuotaWindow {
            r#ref: r("quota_window", "q-5h", 1),
            account_key: "acct-backup".into(),
            window_key: "5h".into(),
            used_fraction: 0.25,
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.policies).insert(
        "pol-role".into(),
        v1::FallbackPolicy {
            r#ref: r("policy", "pol-role", 1),
            scope: Some(Scope::RoleKey("worker".into())),
            primary: Some(route("claude", "sonnet", "pool-a")),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.policies).insert(
        "pol-mission".into(),
        v1::FallbackPolicy {
            r#ref: r("policy", "pol-mission", 1),
            scope: Some(Scope::MissionId("m1".into())),
            primary: Some(route("codex", "gpt-5", "pool-primary")),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.pins).insert(
        "child-1".into(),
        v1::Pin {
            r#ref: r("pin", "pin-child-1", 2),
            agent_id: "child-1".into(),
            route: Some(route("claude", "sonnet", "pool-backup")),
            account_key: "acct-backup".into(),
            generation: 2,
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.route_events).insert(
        "re-1".into(),
        v1::RouteEvent {
            r#ref: r("route_event", "re-1", 1),
            agent_id: "child-1".into(),
            pin_generation: 2,
            kind: Some(v1::RouteEventKind::Rollover as i32),
            ..Default::default()
        },
    );

    let rs = snap.agent_route_state("child-1");
    assert_eq!(rs.pin.unwrap().generation, 2);
    assert_eq!(rs.account.unwrap().label, "Backup");
    assert_eq!(rs.quotas.len(), 1);
    assert_eq!(
        rs.effective_policy.unwrap().r#ref.as_ref().unwrap().id,
        "pol-mission",
        "mission policy takes precedence over role policy"
    );
    assert!(rs.can_failback);

    let req_fallback = v1::OwnerRequest {
        r#ref: r("owner_request", "or-1", 1),
        source_id: "child-1".into(),
        ..Default::default()
    };
    let src = snap.needs_you_source(&req_fallback);
    assert_eq!(src.mission_id, Some("m1"));
    assert_eq!(src.mission_title, Some("Ship Wave 2"));
    assert_eq!(src.agent_title, Some("Lane A1"));
    assert_eq!(src.agent_role, Some("worker"));

    let req_wire = v1::OwnerRequest {
        r#ref: r("owner_request", "or-2", 1),
        source_id: "child-1".into(),
        source_mission_id: Some("wire-m".into()),
        source_mission_title: Some("Wire Mission".into()),
        source_agent_title: Some("Wire Agent".into()),
        source_agent_role: Some("reviewer".into()),
        ..Default::default()
    };
    let wire_src = snap.needs_you_source(&req_wire);
    assert_eq!(wire_src.mission_id, Some("wire-m"));
    assert_eq!(wire_src.mission_title, Some("Wire Mission"));
    assert_eq!(wire_src.agent_title, Some("Wire Agent"));
    assert_eq!(wire_src.agent_role, Some("reviewer"));

    Arc::make_mut(&mut snap.connection_routes).insert(
        "r-lan".into(),
        v1::ConnectionRoute {
            r#ref: r("connection_route", "r-lan", 1),
            environment_id: ENV.into(),
            preferred: false,
            address: "10.0.0.2:7000".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.connection_routes).insert(
        "r-ts".into(),
        v1::ConnectionRoute {
            r#ref: r("connection_route", "r-ts", 1),
            environment_id: ENV.into(),
            preferred: true,
            address: "100.64.0.2:7000".into(),
            ..Default::default()
        },
    );
    assert_eq!(snap.environment_routes(ENV).len(), 2);
    assert_eq!(
        snap.preferred_route(ENV).unwrap().address,
        "100.64.0.2:7000"
    );
}
