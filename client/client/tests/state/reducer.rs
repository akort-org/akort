use std::collections::BTreeMap;
use std::sync::Arc;

use prost::Message;

use akort_client::mesh::{ChannelBinding, DeviceKeys};
use akort_client::v1::client_frame::Frame as Out;
use akort_client::v1::server_frame::Frame as In;
use akort_client::{
    Collection, DeviceSigner, InterestPhase, InterestSpec, InterestTable, SyncAction,
    subscribe_request_digest, subscribe_scope_digest, v1,
};
use akort_mesh::canon::{self, DestinationBinding};

const ENV: &str = "env-local";

fn spec(id: &str) -> InterestSpec {
    InterestSpec {
        interest_id: id.to_owned(),
        collection: Collection::All,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    }
}

fn ready(id: &str, generation: u64, cut: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::Ready(v1::SubscribeReady {
            interest_id: id.into(),
            generation,
            snapshot_cursor: cut,
        })),
    }
}

fn delta(id: &str, generation: u64, cursor: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::Delta(v1::DeltaFrame {
            cursor,
            interest_id: id.into(),
            generation,
            event: Some(v1::Event {
                event_id: format!("evt-{cursor}"),
                client_request_id: None,
                change: None,
            }),
        })),
    }
}

fn caught_up(id: &str, generation: u64, cursor: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::CaughtUp(v1::CaughtUpFrame {
            interest_id: id.into(),
            generation,
            cursor,
        })),
    }
}

fn gap(id: &str, generation: u64, from: u64, to: u64) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(In::Gap(v1::GapFrame {
            interest_id: id.into(),
            generation,
            from_cursor: from,
            to_cursor: to,
            reason: "expired".into(),
        })),
    }
}

fn subscribe(frame: &v1::ClientFrame) -> &v1::SubscribeRequest {
    match &frame.frame {
        Some(Out::Subscribe(s)) => s,
        other => panic!("expected subscribe, got {other:?}"),
    }
}

fn ack(frame: Option<v1::ClientFrame>) -> v1::AckFrame {
    match frame.and_then(|f| f.frame) {
        Some(Out::Ack(a)) => a,
        other => panic!("expected ack, got {other:?}"),
    }
}

/// Applies every `Apply` action and returns the acknowledgments the store would send.
fn apply(table: &mut InterestTable, actions: Vec<SyncAction>) -> Vec<v1::AckFrame> {
    actions
        .into_iter()
        .filter_map(|action| match action {
            SyncAction::Apply {
                interest_id,
                generation,
                cursor,
                ..
            } => {
                table.applied(&interest_id, generation, cursor);
                table.committed(&interest_id, generation, cursor)
            }
            _ => None,
        })
        .map(|f| ack(Some(f)))
        .collect()
}

fn phase(table: &InterestTable, id: &str) -> InterestPhase {
    table
        .statuses()
        .into_iter()
        .find(|s| s.interest_id == id)
        .unwrap()
        .phase
}

#[test]
fn overlapping_interests_survive_delayed_snapshot_reconnect_and_retired_frames() {
    let mut t = InterestTable::new(ENV);
    let a1 = t.subscribe(spec("A"));
    let b1 = t.subscribe(spec("B"));
    assert_eq!(
        (subscribe(&a1).generation, subscribe(&b1).generation),
        (1, 1)
    );
    assert_eq!(subscribe(&a1).after_cursor, None);

    assert!(matches!(
        t.on_frame(ready("A", 1, 10)).as_slice(),
        [SyncAction::LoadSnapshot { cut: 10, .. }]
    ));
    assert!(matches!(
        t.on_frame(ready("B", 1, 10)).as_slice(),
        [SyncAction::LoadSnapshot { cut: 10, .. }]
    ));

    let installed = t.snapshot_installed("A", 1).unwrap();
    assert_eq!(
        apply(&mut t, vec![installed])
            .iter()
            .map(|a| a.cursor)
            .collect::<Vec<_>>(),
        [10]
    );

    let shared_a = t.on_frame(delta("A", 1, 11));
    assert_eq!(
        apply(&mut t, shared_a)[0].cursor,
        11,
        "A applies and acknowledges while B loads"
    );
    assert!(
        t.on_frame(delta("B", 1, 11)).is_empty(),
        "B buffers without acknowledging"
    );
    assert!(
        t.committed("B", 1, 11).is_none(),
        "never acknowledge a loading interest"
    );
    assert_eq!(phase(&t, "B"), InterestPhase::Loading);

    let frames = t.reconnect();
    let a2 = frames
        .iter()
        .map(subscribe)
        .find(|s| s.interest_id == "A")
        .unwrap()
        .clone();
    let b2 = frames
        .iter()
        .map(subscribe)
        .find(|s| s.interest_id == "B")
        .unwrap()
        .clone();
    assert_eq!(
        (a2.generation, a2.after_cursor),
        (2, Some(11)),
        "A resumes from its own cursor"
    );
    assert_eq!(
        (b2.generation, b2.after_cursor),
        (2, None),
        "B restarts at a fresh cut"
    );

    let dropped = t.dropped_retired();
    assert!(
        t.snapshot_installed("B", 1).is_none(),
        "retired snapshot is discarded"
    );
    assert!(t.on_frame(delta("B", 1, 12)).is_empty());
    assert!(t.on_frame(ready("B", 1, 12)).is_empty());
    assert!(
        t.committed("A", 1, 12).is_none(),
        "retired acknowledgment dropped"
    );
    assert!(t.dropped_retired() >= dropped + 3);

    assert!(
        t.on_frame(ready("A", 2, 11)).is_empty(),
        "echoed cut needs no snapshot"
    );
    assert_eq!(phase(&t, "A"), InterestPhase::Live);
    let a_next = t.on_frame(delta("A", 2, 12));
    assert_eq!(
        apply(&mut t, a_next)[0].cursor,
        12,
        "A keeps advancing before B is released"
    );

    assert!(matches!(
        t.on_frame(ready("B", 2, 12)).as_slice(),
        [SyncAction::LoadSnapshot {
            cut: 12,
            generation: 2,
            ..
        }]
    ));
    assert!(t.on_frame(delta("B", 2, 12)).is_empty());
    assert!(t.on_frame(delta("B", 2, 13)).is_empty());
    assert!(t.on_frame(delta("B", 2, 13)).is_empty());
    assert!(t.on_frame(caught_up("B", 2, 14)).is_empty());
    let drained = t.snapshot_installed("B", 2).unwrap();
    let SyncAction::Apply { cursor, events, .. } = &drained else {
        panic!("apply")
    };
    assert_eq!(
        (*cursor, events.len()),
        (14, 1),
        "only new-generation deltas after the cut, deduplicated"
    );
    assert_eq!(
        apply(&mut t, vec![drained])[0],
        v1::AckFrame {
            cursor: 14,
            interest_id: "B".into(),
            generation: 2
        }
    );
}

#[test]
fn live_deltas_dedupe_and_caught_up_certifies_progress() {
    let mut t = InterestTable::new(ENV);
    t.subscribe(spec("A"));
    t.on_frame(ready("A", 1, 5));
    let installed = t.snapshot_installed("A", 1).unwrap();
    apply(&mut t, vec![installed]);
    let first = t.on_frame(delta("A", 1, 9));
    assert_eq!(apply(&mut t, first).len(), 1);
    assert!(t.on_frame(delta("A", 1, 9)).is_empty(), "duplicate cursor");
    assert!(t.on_frame(delta("A", 1, 7)).is_empty(), "older cursor");
    let certify = t.on_frame(caught_up("A", 1, 20));
    assert_eq!(
        apply(&mut t, certify)[0].cursor,
        20,
        "sparse filtered positions are valid"
    );
    assert!(t.on_frame(caught_up("A", 1, 20)).is_empty());
    let metrics = v1::ServerFrame {
        frame: Some(In::Metrics(v1::MetricBatch::default())),
    };
    assert!(
        t.on_frame(metrics).is_empty(),
        "metrics never certify progress"
    );
}

#[test]
fn gap_rebases_only_that_interest() {
    let mut t = InterestTable::new(ENV);
    t.subscribe(spec("A"));
    t.subscribe(spec("B"));
    for id in ["A", "B"] {
        t.on_frame(ready(id, 1, 3));
        let installed = t.snapshot_installed(id, 1).unwrap();
        apply(&mut t, vec![installed]);
    }
    let actions = t.on_frame(gap("A", 1, 3, 40));
    let [SyncAction::Send(frame)] = actions.as_slice() else {
        panic!("resubscribe")
    };
    let s = subscribe(frame);
    assert_eq!(
        (s.interest_id.as_str(), s.generation, s.after_cursor),
        ("A", 2, None)
    );
    assert!(t.on_frame(delta("A", 1, 41)).is_empty());
    let b = t.on_frame(delta("B", 1, 41));
    assert_eq!(apply(&mut t, b)[0].cursor, 41, "B is unaffected");
}

#[test]
fn buffer_overflow_resumes_after_the_load_and_epoch_change_forces_fresh_cuts() {
    let mut t = InterestTable::new(ENV).with_buffer_budget(64);
    t.subscribe(spec("A"));
    t.on_frame(ready("A", 1, 1));
    for cursor in 2..20 {
        assert!(
            t.on_frame(delta("A", 1, cursor)).is_empty(),
            "an overflow never restarts the load"
        );
    }
    let installed = t.snapshot_installed("A", 1).unwrap();
    let kept = apply(&mut t, vec![installed])[0].cursor;
    assert!((1..19).contains(&kept), "per-interest byte budget enforced");
    let resume = t.resume_after_overflow("A", 1).unwrap();
    assert_eq!(
        (
            subscribe(&resume).generation,
            subscribe(&resume).after_cursor
        ),
        (2, Some(kept))
    );

    let mut t = InterestTable::new(ENV);
    t.observe_epoch("epoch-1");
    t.subscribe(spec("A"));
    t.on_frame(ready("A", 1, 4));
    let installed = t.snapshot_installed("A", 1).unwrap();
    apply(&mut t, vec![installed]);
    let resume = t.reconnect();
    assert_eq!(
        subscribe(&resume[0]).stream_epoch.as_deref(),
        Some("epoch-1")
    );
    t.on_frame(ready("A", 2, 4));
    t.observe_epoch("epoch-2");
    let fresh = t.reconnect();
    assert_eq!(
        subscribe(&fresh[0]).after_cursor,
        None,
        "replaced history restarts at a fresh cut"
    );
}

#[test]
fn close_retires_the_interest() {
    let mut t = InterestTable::new(ENV);
    t.subscribe(spec("A"));
    let close = t.close("A").unwrap();
    assert!(matches!(
        close.frame,
        Some(Out::Close(v1::Close { generation: 1, .. }))
    ));
    assert!(t.on_frame(ready("A", 1, 1)).is_empty());
    assert!(t.statuses().is_empty());
}

fn r(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: ENV.to_owned(),
    })
}

fn route(harness: &str, model: &str, pool: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ENV.to_owned(),
        harness_key: harness.to_owned(),
        model_key: model.to_owned(),
        pool_key: pool.to_owned(),
        effort_key: None,
        execution_mode: None,
    }
}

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

fn remote_spec(id: &str) -> InterestSpec {
    InterestSpec {
        target: v1::Target {
            environment_id: "env-peer".into(),
            ..Default::default()
        },
        ..spec(id)
    }
}

fn challenge(nonce: u8) -> v1::ReadChallenge {
    v1::ReadChallenge {
        nonce: vec![nonce; 32],
        device_id: "phone".into(),
        destination_env_id: "env-peer".into(),
        expires_at: canon::timestamp_from_ms(now_ms() + 120_000).ok(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn proof_verifies(proof: &v1::DeviceReadProof, keys: &DeviceKeys) -> bool {
    let digest = |bytes: &[u8]| <[u8; 32]>::try_from(bytes).unwrap();
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &proof.device_id,
        principal_id: &proof.principal_id,
        destination_env_id: &proof.destination_env_id,
        method: &proof.method,
        request_sha256: &digest(&proof.request_sha256),
        subscription_id: proof.subscription_id.as_deref(),
        interest_scope_digest: &digest(&proof.interest_scope_digest),
        channel_binding_hash: &digest(&proof.channel_binding_hash),
        read_nonce: &proof.read_nonce,
        issued_at_ms: canon::timestamp_ms(proof.issued_at.as_ref().unwrap()).unwrap(),
        expires_at_ms: canon::timestamp_ms(proof.expires_at.as_ref().unwrap()).unwrap(),
    });
    canon::verify(&keys.ed25519_public(), &message, &proof.device_ed25519_sig).is_ok()
}

#[test]
fn remote_resubscribes_need_fresh_proofs_bound_to_the_new_request_and_connection() {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = DeviceSigner::new(keys.clone(), "phone", "owner", ENV);
    let mut table = InterestTable::new(ENV);
    let first_frame = table.subscribe(remote_spec("peer"));
    let mut first = subscribe(&first_frame).clone();
    assert!(signer.remote_destination(&first).is_some());
    signer
        .prove_subscribe(
            &mut first,
            &challenge(1),
            ChannelBinding::TlsExporter([1; 32]),
            now_ms(),
        )
        .unwrap();
    let (dest, gateway) = (
        first.read_proof.clone().unwrap(),
        first.gateway_read_proof.clone().unwrap(),
    );
    assert!(proof_verifies(&dest, &keys) && proof_verifies(&gateway, &keys));
    assert_eq!(dest.request_sha256, subscribe_request_digest(&first));
    assert_eq!(dest.interest_scope_digest, subscribe_scope_digest(&first));
    assert_eq!(
        dest.channel_binding_hash,
        canon::h_cd(DestinationBinding::DestChallenge(&[1; 32]))
    );

    let frames = table.reconnect();
    let mut again = subscribe(&frames[0]).clone();
    assert_eq!(again.generation, first.generation + 1);
    assert!(again.read_proof.is_none() && again.gateway_read_proof.is_none());
    let stale = (dest.clone(), gateway.clone());
    assert_ne!(stale.0.request_sha256, subscribe_request_digest(&again));
    signer
        .prove_subscribe(
            &mut again,
            &challenge(2),
            ChannelBinding::TlsExporter([2; 32]),
            now_ms(),
        )
        .unwrap();
    let (dest2, gateway2) = (again.read_proof.unwrap(), again.gateway_read_proof.unwrap());
    assert!(proof_verifies(&dest2, &keys) && proof_verifies(&gateway2, &keys));
    assert_ne!(gateway2.channel_binding_hash, stale.1.channel_binding_hash);
    assert_ne!(dest2.read_nonce, stale.0.read_nonce);
    assert_eq!(dest2.request_sha256, gateway2.request_sha256);
}

#[test]
fn local_interests_stay_proofless() {
    let signer = DeviceSigner::new(
        Arc::new(DeviceKeys::generate().unwrap()),
        "phone",
        "owner",
        ENV,
    );
    let mut table = InterestTable::new(ENV);
    let frame = table.subscribe(spec("home"));
    let request = subscribe(&frame);
    assert!(signer.remote_destination(request).is_none());
    assert!(request.read_proof.is_none() && request.gateway_read_proof.is_none());
    for frame in table.reconnect() {
        assert!(subscribe(&frame).read_proof.is_none());
    }
}

struct Kept(Vec<(&'static str, usize, Arc<dyn std::any::Any + Send + Sync>)>);

impl Kept {
    fn ptrs(&self) -> Vec<(&'static str, usize)> {
        self.0.iter().map(|(name, ptr, _)| (*name, *ptr)).collect()
    }
}

fn arc_fingerprint(s: &akort_client::StoreSnapshot) -> Kept {
    fn keep<T: std::any::Any + Send + Sync>(
        items: &mut Vec<(&'static str, usize, Arc<dyn std::any::Any + Send + Sync>)>,
        name: &'static str,
        arc: &Arc<T>,
    ) {
        let clone: Arc<T> = arc.clone();
        let ptr = Arc::as_ptr(&clone) as *const () as usize;
        let clone: Arc<dyn std::any::Any + Send + Sync> = clone;
        items.push((name, ptr, clone));
    }
    let mut items = Vec::new();
    keep(&mut items, "interests", &s.interests);
    keep(&mut items, "projects", &s.projects);
    keep(&mut items, "missions", &s.missions);
    keep(&mut items, "agents", &s.agents);
    keep(&mut items, "waves", &s.waves);
    keep(&mut items, "queue", &s.queue);
    keep(&mut items, "transcript", &s.transcript);
    keep(&mut items, "requests", &s.requests);
    keep(&mut items, "plan_nodes", &s.plan_nodes);
    keep(&mut items, "plan_edges", &s.plan_edges);
    keep(&mut items, "findings", &s.findings);
    keep(&mut items, "lane_gates", &s.lane_gates);
    keep(&mut items, "roi_summaries", &s.roi_summaries);
    keep(&mut items, "file_locks", &s.file_locks);
    keep(&mut items, "prs", &s.prs);
    keep(&mut items, "pins", &s.pins);
    keep(&mut items, "accounts", &s.accounts);
    keep(&mut items, "quotas", &s.quotas);
    keep(&mut items, "harnesses", &s.harnesses);
    keep(&mut items, "models", &s.models);
    keep(&mut items, "pools", &s.pools);
    keep(&mut items, "route_events", &s.route_events);
    keep(&mut items, "policies", &s.policies);
    keep(&mut items, "usage_samples", &s.usage_samples);
    keep(&mut items, "environments", &s.environments);
    keep(&mut items, "connection_routes", &s.connection_routes);
    keep(&mut items, "recovery_batches", &s.recovery_batches);
    keep(&mut items, "recovery_leads", &s.recovery_leads);
    keep(&mut items, "recovery_outcomes", &s.recovery_outcomes);
    keep(&mut items, "dismissed_recoveries", &s.dismissed_recoveries);
    keep(&mut items, "receipts", &s.receipts);
    keep(&mut items, "pending", &s.pending);
    keep(&mut items, "drafts", &s.drafts);
    keep(&mut items, "stale", &s.stale);
    keep(&mut items, "account_sources", &s.account_sources);
    keep(
        &mut items,
        "model_approval_policies",
        &s.model_approval_policies,
    );
    keep(&mut items, "tab_bindings", &s.tab_bindings);
    keep(&mut items, "thread_read_grants", &s.thread_read_grants);
    keep(&mut items, "plan_adoptions", &s.plan_adoptions);
    keep(&mut items, "design_gates", &s.design_gates);
    keep(&mut items, "design_artifacts", &s.design_artifacts);
    if let Some(update) = s.update_status.as_ref() {
        keep(&mut items, "update_status", update);
    }
    keep(&mut items, "import_manifests", &s.import_manifests);
    keep(&mut items, "import_items", &s.import_items);
    keep(&mut items, "pr_guides", &s.pr_guides);
    Kept(items)
}

fn assert_untouched(before: &Kept, after: &Kept, expected_changed: &[&str]) {
    let (before, after) = (before.ptrs(), after.ptrs());
    assert_eq!(before.len(), after.len());
    for ((b_name, b_ptr), (a_name, a_ptr)) in before.iter().zip(&after) {
        assert_eq!(b_name, a_name);
        if expected_changed.contains(b_name) {
            assert_ne!(b_ptr, a_ptr, "{b_name} should be a fresh Arc");
        } else {
            assert_eq!(b_ptr, a_ptr, "{b_name} should stay Arc::ptr_eq");
        }
    }
}

fn deleted(kind: &str, id: &str) -> akort_client::v1::event::Change {
    use akort_client::v1::event::Change;
    Change::Deleted(r(kind, id, 0).unwrap())
}

fn account_source(id: &str, harness: &str, generation: u64, priority: u32) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: r("account_source", id, generation),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        harness_key: harness.into(),
        label: format!("source-{id}"),
        priority,
        enabled: true,
        base_url: Some("https://api.example.com".into()),
        secret_ref: None,
        upstream_identity: format!("upstream-{id}"),
        home_path: None,
        generation,
    }
}

fn model_policy(role: &str, model: &str, revision: u64) -> v1::ModelApprovalPolicy {
    v1::ModelApprovalPolicy {
        role_key: role.into(),
        model_key: model.into(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(10),
        policy_revision: revision,
    }
}

fn tab_binding(id: &str, mission: &str, actor: &str) -> v1::BrowserTabBinding {
    v1::BrowserTabBinding {
        r#ref: r("tab_binding", id, 1),
        actor_id: actor.into(),
        mission_id: mission.into(),
        origin: "https://example.test".into(),
        attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
        external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
        ..Default::default()
    }
}

fn read_grant(id: &str, thread: &str, grantee: &str, revision: u64) -> v1::ThreadReadGrant {
    v1::ThreadReadGrant {
        r#ref: r("thread_read_grant", id, revision),
        thread_id: thread.into(),
        grantee_id: grantee.into(),
        granted_by: "owner".into(),
        mission_id: "m-1".into(),
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        ..Default::default()
    }
}

fn plan_adoption(node: &str, agent: &str) -> v1::PlanAdoption {
    v1::PlanAdoption {
        node_id: node.into(),
        agent_id: agent.into(),
        adopted_at_sha: "a".repeat(40),
        ..Default::default()
    }
}

fn design_artifact(id: &str, node: &str, revision: u64) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: r("design_artifact", id, revision),
        plan_id: "plan-1".into(),
        node_id: node.into(),
        source: Some(v1::design_artifact::Source::Path(
            "ui/flow.akort.design.json".into(),
        )),
        content_digest: "b".repeat(64),
        revision,
    }
}

fn design_gate(node: &str, artifact: Option<v1::DesignArtifact>) -> v1::DesignGate {
    v1::DesignGate {
        target: Some(v1::Target {
            environment_id: ENV.into(),
            node_id: Some(node.into()),
            entity_id: Some(node.into()),
            ..Default::default()
        }),
        state: Some(v1::DesignGateState::Pending as i32),
        artifact,
        ..Default::default()
    }
}

fn attachment(id: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.into(),
        media_type: "image/png".into(),
        byte_size: 12,
        sha256: "a".repeat(64),
        name: "shot.png".into(),
        width: Some(10),
        height: Some(20),
        artifact: r("artifact", &format!("artifact-{id}"), 1),
    }
}

fn max_shape_attachment() -> v1::Attachment {
    let mut attachment = v1::Attachment {
        id: "att-max".into(),
        media_type: "image/png".into(),
        byte_size: 12,
        sha256: "a".repeat(64),
        name: String::new(),
        width: Some(10),
        height: Some(20),
        artifact: r("artifact", "artifact-max", 1),
    };
    let base = attachment.encoded_len();
    attachment.name = "n".repeat(akort_client::MAX_ATTACHMENT_METADATA_BYTES - base - 3);
    while attachment.encoded_len() < akort_client::MAX_ATTACHMENT_METADATA_BYTES {
        attachment.name.push('n');
    }
    assert_eq!(
        attachment.encoded_len(),
        akort_client::MAX_ATTACHMENT_METADATA_BYTES
    );
    attachment
}

fn transcript_item(
    id: &str,
    revision: u64,
    attachments: Vec<v1::Attachment>,
) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: r("transcript_item", id, revision),
        thread_id: "th-1".into(),
        ordinal: 1,
        attachments,
        ..Default::default()
    }
}

fn max_witness() -> v1::RedBeforeGreen {
    v1::RedBeforeGreen {
        test_command: "c".repeat(akort_proto::MAX_TEST_COMMAND_BYTES),
        test_ids: vec!["t".repeat(akort_proto::MAX_TEST_IDS_JSON_BYTES - 4)],
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        red_excerpt: "r".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d".repeat(64),
        green_excerpt: "g".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
    }
}

fn guide_entry(id: &str, pr_id: &str, ordinal: u64) -> v1::GuideEntry {
    v1::GuideEntry {
        r#ref: r("guide_entry", id, 1),
        pr_id: pr_id.into(),
        ordinal,
        title: "Witness".into(),
        summary: "Review entry".into(),
        ..Default::default()
    }
}

fn update_status() -> v1::UpdateStatus {
    v1::UpdateStatus {
        current_version: "1.0.0".into(),
        current_source_sha: "a".repeat(40),
        phase: Some(v1::UpdatePhase::Available as i32),
        policy: Some(v1::UpdatePolicy {
            auto_check: true,
            auto_stage: false,
            channel: Some(v1::UpdateChannel::Stable as i32),
            drain_grace_secs: 30,
            manifest_url: None,
        }),
        available: Some(v1::UpdateCandidate {
            version: "1.1.0".into(),
            source_sha: "b".repeat(40),
            min_schema_version: 1,
            target: "desktop".into(),
            sha256: "d".repeat(64),
            size_bytes: 10,
            changelog: "notes".into(),
            url: "https://updates.example.com/1.1.0".into(),
        }),
        staged: None,
        progress: None,
        last_error: None,
        last_checked_at: None,
        active_update_id: None,
        pending_target: None,
    }
}

fn import_manifest(id: &str) -> v1::ImportManifest {
    v1::ImportManifest {
        r#ref: r("import_manifest", id, 1),
        source_ref: r("import_source", &format!("src-{id}"), 1),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 1,
        duplicate_count: 0,
        created_at: None,
    }
}

fn import_item(id: &str, manifest_id: &str) -> v1::ImportItem {
    v1::ImportItem {
        r#ref: r("import_item", id, 1),
        manifest_id: manifest_id.into(),
        source_path: format!("docs/{id}.md"),
        disposition: Some(v1::ImportItemDisposition::New as i32),
        copy_ref: None,
        ..Default::default()
    }
}

#[test]
fn wave4_account_sources_order_status_and_quota_windows() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", "claude", 1, 1))
        .unwrap();
    view.apply_account_source(account_source("b", "claude", 1, 1))
        .unwrap();
    view.apply_account_source(account_source("c", "claude", 1, 0))
        .unwrap();
    view.apply_account_source(account_source("z", "codex", 1, 0))
        .unwrap();
    let ids = |view: &StoreSnapshot, harness: &str| -> Vec<String> {
        view.account_sources_for_harness(harness)
            .iter()
            .map(|s| s.r#ref.as_ref().unwrap().id.clone())
            .collect()
    };
    assert_eq!(ids(&view, "claude"), ["c", "a", "b"]);
    assert_eq!(ids(&view, "codex"), ["z"]);

    let before = arc_fingerprint(&view);
    view.apply_account_source_order(
        "claude",
        &["a".into(), "b".into(), "c".into(), "missing".into()],
    );
    let after = arc_fingerprint(&view);
    assert_untouched(&before, &after, &["account_sources"]);
    assert_eq!(ids(&view, "claude"), ["a", "b", "c"]);
    assert_eq!(ids(&view, "codex"), ["z"], "other harness untouched");
    assert_eq!(view.account_sources["a"].priority, 0);
    assert_eq!(view.account_sources["b"].priority, 1);
    assert_eq!(view.account_sources["c"].priority, 2);
    assert_eq!(view.account_sources["z"].priority, 0);

    let before = arc_fingerprint(&view);
    view.apply_account_source_order("claude", &["a".into(), "b".into(), "c".into()]);
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    view.apply_account_source_order("claude", &["z".into()]);
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    let before = arc_fingerprint(&view);
    view.apply_account_source(view.account_sources["a"].clone())
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    let mut bumped = view.account_sources["a"].clone();
    bumped.r#ref.as_mut().unwrap().revision = 2;
    bumped.generation = 2;
    view.apply_account_source(bumped).unwrap();
    assert_untouched(&before, &arc_fingerprint(&view), &["account_sources"]);

    let mut status = StoreSnapshot::default();
    status
        .apply_account_source(account_source("s", "claude", 1, 0))
        .unwrap();
    assert!(status.account_source_status("missing").is_none());
    let none = status.account_source_status("s").unwrap();
    assert!(none.account.is_none());
    assert_eq!(
        none.in_cooldown, None,
        "unmatched source has unknown cooldown"
    );
    assert!(none.quotas.is_empty());

    for (window_key, five, seven) in [
        ("5h", true, false),
        ("five_hour", true, false),
        ("5_hour", true, false),
        ("FIVE_HOUR", true, false),
        ("7d", false, true),
        ("seven_day", false, true),
        ("7_day", false, true),
        ("weekly", false, true),
        ("Weekly", false, true),
        ("daily", false, false),
    ] {
        let mut view = StoreSnapshot::default();
        view.apply_account_source(account_source("s", "claude", 1, 0))
            .unwrap();
        view.apply_change(Change::Account(v1::Account {
            r#ref: r("account", "claude:upstream-s", 1),
            harness_key: "claude".into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            ..Default::default()
        }));
        view.apply_change(Change::QuotaWindow(v1::QuotaWindow {
            r#ref: r("quota", "q-win", 1),
            account_key: "claude:upstream-s".into(),
            window_key: window_key.into(),
            ..Default::default()
        }));
        view.apply_change(Change::QuotaWindow(v1::QuotaWindow {
            r#ref: r("quota", "q-extra", 1),
            account_key: "claude:upstream-s".into(),
            window_key: "other".into(),
            ..Default::default()
        }));
        let status = view.account_source_status("s").unwrap();
        assert!(status.account.is_some());
        assert_eq!(status.in_cooldown, Some(false));
        assert_eq!(status.quotas.len(), 2);
        assert_eq!(
            status
                .window_5h
                .map(|q| q.r#ref.as_ref().unwrap().id.as_str()),
            five.then_some("q-win")
        );
        assert_eq!(
            status
                .window_7d
                .map(|q| q.r#ref.as_ref().unwrap().id.as_str()),
            seven.then_some("q-win")
        );
    }

    let mut cooldown = StoreSnapshot::default();
    cooldown
        .apply_account_source(account_source("s", "claude", 1, 0))
        .unwrap();
    cooldown.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-s", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        pending_status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    assert_eq!(
        cooldown.account_source_status("s").unwrap().in_cooldown,
        Some(true)
    );
    cooldown.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-s", 2),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        pending_status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    }));
    assert_eq!(
        cooldown.account_source_status("s").unwrap().in_cooldown,
        Some(true)
    );

    let mut by_id = StoreSnapshot::default();
    by_id
        .apply_account_source(account_source("s", "claude", 1, 0))
        .unwrap();
    by_id.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "s", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    by_id.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-s", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    }));
    by_id.apply_change(Change::QuotaWindow(v1::QuotaWindow {
        r#ref: r("quota", "q-id", 1),
        account_key: "s".into(),
        window_key: "5h".into(),
        ..Default::default()
    }));
    let resolved = by_id.account_source_status("s").unwrap();
    assert_eq!(
        resolved.account.unwrap().r#ref.as_ref().unwrap().id,
        "s",
        "source_id key wins over the scoped account key"
    );
    assert_eq!(resolved.in_cooldown, Some(true));
    assert_eq!(
        resolved.window_5h.unwrap().r#ref.as_ref().unwrap().id,
        "q-id"
    );
}

#[test]
fn wave4_needs_you_approvals_and_model_policy_revisions() {
    use akort_client::v1::event::Change;
    use akort_client::{NeedsYouKind, StoreSnapshot};

    fn binding() -> v1::ModelApprovalBinding {
        v1::ModelApprovalBinding {
            route_spec: "claude/opus".into(),
            selected_model: "opus".into(),
            reasoning_effort: "high".into(),
            account_id: "acct".into(),
            account_generation: 1,
            policy_revision: 1,
            role_key: "role".into(),
        }
    }
    fn model_body() -> v1::owner_request::Body {
        v1::owner_request::Body::ModelApproval(v1::ModelApprovalBody {
            role_key: "role".into(),
            primary_model: "opus".into(),
            binding: Some(binding()),
        })
    }
    fn browser_body() -> v1::owner_request::Body {
        v1::owner_request::Body::BrowserOrigin(v1::BrowserOriginApprovalBody {
            binding: Some(tab_binding("tb", "m", "actor")),
            tool: Some(v1::BrowserTool::Navigate as i32),
            target_origin: "https://example.com".into(),
            summary: "open docs".into(),
        })
    }
    let body_kinds = [
        (model_body(), NeedsYouKind::ModelApproval),
        (browser_body(), NeedsYouKind::BrowserOrigin),
        (
            v1::owner_request::Body::ActionPrompt(Default::default()),
            NeedsYouKind::ActionPrompt,
        ),
        (
            v1::owner_request::Body::Decision(Default::default()),
            NeedsYouKind::Decision,
        ),
        (
            v1::owner_request::Body::Approval(Default::default()),
            NeedsYouKind::Approval,
        ),
        (
            v1::owner_request::Body::Escalation(Default::default()),
            NeedsYouKind::Escalation,
        ),
        (
            v1::owner_request::Body::Grant(Default::default()),
            NeedsYouKind::Grant,
        ),
        (
            v1::owner_request::Body::FailedCi(Default::default()),
            NeedsYouKind::FailedCi,
        ),
    ];
    let mut view = StoreSnapshot::default();
    assert_eq!(
        StoreSnapshot::needs_you_kind(&v1::OwnerRequest::default()),
        NeedsYouKind::Other
    );
    for (index, (body, kind)) in body_kinds.into_iter().enumerate() {
        let request = v1::OwnerRequest {
            r#ref: r("owner_request", &format!("req-{index}"), 1),
            source_id: format!("src-{index}"),
            body: Some(body),
            ..Default::default()
        };
        assert_eq!(StoreSnapshot::needs_you_kind(&request), kind);
        view.apply_change(Change::OwnerRequest(request));
    }
    view.apply_change(Change::OwnerRequest(v1::OwnerRequest {
        r#ref: r("owner_request", "req-other", 1),
        source_id: "src-other".into(),
        body: None,
        ..Default::default()
    }));
    view.apply_change(Change::OwnerRequest(v1::OwnerRequest {
        r#ref: r("owner_request", "req-resolved", 1),
        source_id: "src-resolved".into(),
        body: Some(model_body()),
        resolution: Some(v1::RequestResolution {
            actor_id: "owner".into(),
            ..Default::default()
        }),
        ..Default::default()
    }));
    let models = view.open_model_approvals();
    assert_eq!(models.len(), 1);
    assert_eq!(
        models[0].0.r#ref.as_ref().unwrap().id,
        "req-0",
        "resolved model approval excluded"
    );
    let browsers = view.open_browser_origin_approvals();
    assert_eq!(browsers.len(), 1);
    assert_eq!(browsers[0].0.r#ref.as_ref().unwrap().id, "req-1");
    assert_eq!(view.open_requests().len(), 8, "resolved excluded");

    let mut policies = StoreSnapshot::default();
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 2))
        .unwrap();
    assert_eq!(
        policies.model_approval_policies[&("worker".to_owned(), "sonnet".to_owned())]
            .policy_revision,
        2
    );
    let before = arc_fingerprint(&policies);
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 1))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&policies), &[]);
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 2))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&policies), &[]);
    let mut updated = model_policy("worker", "sonnet", 3);
    updated.require_owner_approval = false;
    policies.apply_model_approval_policy(updated).unwrap();
    assert_untouched(
        &before,
        &arc_fingerprint(&policies),
        &["model_approval_policies"],
    );
    assert!(
        !policies.model_approval_policies[&("worker".to_owned(), "sonnet".to_owned())]
            .require_owner_approval
    );

    let mut invalid = model_policy("", "sonnet", 1);
    assert!(matches!(
        policies.apply_model_approval_policy(invalid.clone()),
        Err(akort_client::ClientError::InvalidArgument(_))
    ));
    invalid = model_policy("worker", "", 1);
    assert!(policies.apply_model_approval_policy(invalid).is_err());
    assert!(
        policies
            .apply_model_approval_policy(model_policy("worker", "other", 0))
            .is_err()
    );
    let mut over_pct = model_policy("worker", "other", 1);
    over_pct.min_remaining_quota_pct = Some(101);
    assert!(policies.apply_model_approval_policy(over_pct).is_err());
    let before = arc_fingerprint(&policies);
    policies
        .apply_model_approval_policy(
            policies.model_approval_policies[&("worker".to_owned(), "sonnet".to_owned())].clone(),
        )
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&policies), &[]);

    policies.apply_change(deleted("model_approval_policy", "worker:sonnet"));
    assert!(policies.model_approval_policies.is_empty());
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 1))
        .unwrap();
    policies.apply_change(deleted("model_approval_policies", "worker/sonnet"));
    assert!(policies.model_approval_policies.is_empty());
}

#[test]
fn wave4_thread_read_grants_and_tab_bindings() {
    use akort_client::{ClientError, StoreSnapshot};

    let mut grants = StoreSnapshot::default();
    let mut revoked = read_grant("g-revoked", "th-1", "agent-a", 1);
    revoked.revoked_at = Some(prost_types::Timestamp::default());
    grants
        .apply_thread_read_grant(read_grant("g-active", "th-1", "agent-a", 1))
        .unwrap();
    grants.apply_thread_read_grant(revoked).unwrap();
    grants
        .apply_thread_read_grant(read_grant("g-other", "th-1", "agent-b", 1))
        .unwrap();
    assert_eq!(grants.active_thread_read_grants("th-1").len(), 2);
    assert_eq!(grants.active_thread_read_grants("missing").len(), 0);
    assert_eq!(grants.thread_read_grants_for_grantee("agent-a").len(), 2);
    assert_eq!(grants.thread_read_grants_for_grantee("agent-b").len(), 1);

    let before = arc_fingerprint(&grants);
    grants
        .apply_thread_read_grant(read_grant("g-active", "th-1", "agent-a", 0))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&grants), &[]);
    assert!(matches!(
        grants.apply_thread_read_grant(read_grant("g-bad", "", "agent-a", 1)),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        grants.apply_thread_read_grant(read_grant("g-bad", "th-1", "", 1)),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&grants), &[]);

    grants
        .apply_thread_read_grant(read_grant("g-revoked", "th-1", "agent-a", 2))
        .unwrap();
    let live = grants.active_thread_read_grants("th-1");
    assert_eq!(live.len(), 3);

    let before = arc_fingerprint(&grants);
    grants
        .replace_thread_read_grants(vec![read_grant("g-other", "th-1", "agent-b", 1)])
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&grants), &["thread_read_grants"]);
    assert_eq!(grants.thread_read_grants.len(), 1);
    assert!(matches!(
        grants.replace_thread_read_grants(vec![read_grant("g-x", "", "a", 1)]),
        Err(ClientError::InvalidArgument(_))
    ));
    grants.apply_change(deleted("thread_read_grant", "g-other"));
    assert!(grants.thread_read_grants.is_empty());

    let mut tabs = StoreSnapshot::default();
    tabs.apply_tab_binding(tab_binding("tab-1", "m-1", "actor-a"))
        .unwrap();
    tabs.apply_tab_binding(tab_binding("tab-2", "m-1", "actor-b"))
        .unwrap();
    tabs.apply_tab_binding(tab_binding("tab-3", "m-2", "actor-a"))
        .unwrap();
    assert_eq!(tabs.tab_bindings_for_mission("m-1").len(), 2);
    assert_eq!(tabs.tab_bindings_for_actor("actor-a").len(), 2);
    assert_eq!(tabs.tab_bindings_for_mission("missing").len(), 0);

    let before = arc_fingerprint(&tabs);
    tabs.apply_tab_binding(tab_binding("tab-1", "m-1", "actor-a"))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&tabs), &[]);
    let mut none_attachment = tab_binding("tab-bad", "m-1", "actor-a");
    none_attachment.attachment = None;
    assert!(matches!(
        tabs.apply_tab_binding(none_attachment),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut bad_enum = tab_binding("tab-bad", "m-1", "actor-a");
    bad_enum.external_origin_approval = Some(99);
    assert!(tabs.apply_tab_binding(bad_enum).is_err());
    assert_untouched(&before, &arc_fingerprint(&tabs), &[]);

    let mut updated = tab_binding("tab-2", "m-1", "actor-b");
    updated.origin = "https://example.com".into();
    updated.r#ref.as_mut().unwrap().revision = 2;
    tabs.apply_tab_binding(updated.clone()).unwrap();
    assert_eq!(tabs.tab_bindings["tab-2"].origin, "https://example.com");
    let before = arc_fingerprint(&tabs);
    let mut stale = updated.clone();
    stale.origin = "https://stale.example.com".into();
    stale.r#ref.as_mut().unwrap().revision = 1;
    tabs.apply_tab_binding(stale).unwrap();
    assert_untouched(&before, &arc_fingerprint(&tabs), &[]);
    tabs.apply_change(deleted("tab_binding", "tab-1"));
    assert!(!tabs.tab_bindings.contains_key("tab-1"));
    tabs.apply_change(deleted("tab_bindings", "tab-2"));
    assert!(!tabs.tab_bindings.contains_key("tab-2"));
    tabs.apply_change(deleted("browser_tab_binding", "tab-3"));
    assert!(tabs.tab_bindings.is_empty());
}

#[test]
fn wave4_plan_adoption_design_gate_and_artifact_cleanup() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut adoptions = StoreSnapshot::default();
    adoptions
        .apply_plan_adoption(plan_adoption("n-1", "agent-a"))
        .unwrap();
    adoptions
        .apply_plan_adoption(plan_adoption("n-2", "agent-a"))
        .unwrap();
    adoptions
        .apply_plan_adoption(plan_adoption("n-3", "agent-b"))
        .unwrap();
    assert_eq!(adoptions.plan_adoption("n-1").unwrap().agent_id, "agent-a");
    assert_eq!(adoptions.adoptions_for_agent("agent-a").len(), 2);
    assert_eq!(adoptions.adoptions_for_agent("agent-b").len(), 1);
    assert!(adoptions.plan_adoption("missing").is_none());

    let before = arc_fingerprint(&adoptions);
    assert!(matches!(
        adoptions.apply_plan_adoption(v1::PlanAdoption {
            node_id: String::new(),
            agent_id: "agent-a".into(),
            ..Default::default()
        }),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        adoptions.apply_plan_adoption(v1::PlanAdoption {
            node_id: "n-bad".into(),
            agent_id: "agent-a".into(),
            adopted_at_sha: "not-a-sha".into(),
            ..Default::default()
        }),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&adoptions), &[]);
    adoptions
        .apply_plan_adoption(plan_adoption("n-1", "agent-c"))
        .unwrap();
    assert_eq!(adoptions.plan_adoption("n-1").unwrap().agent_id, "agent-c");
    adoptions.apply_change(deleted("plan_adoption", "n-3"));
    assert!(adoptions.plan_adoption("n-3").is_none());

    let mut designs = StoreSnapshot::default();
    let artifact = design_artifact("n-1@1", "n-1", 1);
    let gate = design_gate("n-1", Some(artifact.clone()));
    designs.apply_design_gate(gate.clone()).unwrap();
    assert_eq!(designs.design_gate("n-1"), Some(&gate));
    assert_eq!(designs.design_artifact("n-1@1"), Some(&artifact));
    assert_eq!(designs.design_artifacts_for_node("n-1"), vec![&artifact]);
    assert!(matches!(
        artifact.source,
        Some(v1::design_artifact::Source::Path(_))
    ));
    assert!(
        akort_client::estimate_design_artifact_row_bytes(&artifact)
            <= akort_client::MAX_DESIGN_ARTIFACT_ROW_BYTES
    );

    let rev2 = design_artifact("n-1@2", "n-1", 2);
    let rev1b = design_artifact("n-1@1b", "n-1", 1);
    designs.apply_design_artifact(rev2.clone()).unwrap();
    designs.apply_design_artifact(rev1b.clone()).unwrap();
    let ordered: Vec<&str> = designs
        .design_artifacts_for_node("n-1")
        .iter()
        .map(|a| a.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(ordered, ["n-1@1", "n-1@1b", "n-1@2"]);

    let before = arc_fingerprint(&designs);
    let mut bad_suffix = artifact.clone();
    bad_suffix.r#ref = r("design_artifact", "bad-suffix", 1);
    bad_suffix.node_id = "bad".into();
    bad_suffix.source = Some(v1::design_artifact::Source::Path(
        "ui/flow.akort.json".into(),
    ));
    assert!(matches!(
        designs.apply_design_gate(design_gate("bad", Some(bad_suffix))),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut bad_digest = artifact.clone();
    bad_digest.content_digest = "zz".into();
    bad_digest.node_id = "bad".into();
    assert!(matches!(
        designs.apply_design_gate(design_gate("bad", Some(bad_digest))),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut bad_reason = design_gate("bad", None);
    bad_reason.reason = Some("r".repeat(akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES + 1));
    assert!(matches!(
        designs.apply_design_gate(bad_reason),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut oversized_gate = design_gate("bad", Some(artifact.clone()));
    oversized_gate.target.as_mut().unwrap().node_id = Some("x".repeat(4_096));
    assert!(matches!(
        designs.apply_design_gate(oversized_gate),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&designs), &[]);

    let before = arc_fingerprint(&designs);
    designs.apply_design_gate(gate.clone()).unwrap();
    assert_untouched(&before, &arc_fingerprint(&designs), &[]);

    let mut waived = gate.clone();
    waived.state = Some(v1::DesignGateState::Waived as i32);
    waived.decided_by = Some("owner".into());
    waived.reason = Some("ok".into());
    designs.apply_design_gate(waived.clone()).unwrap();
    assert_eq!(designs.design_gate("n-1"), Some(&waived));

    let mut gate_by_artifact = design_gate("ignored", Some(design_artifact("n-2@1", "n-2", 1)));
    gate_by_artifact.target = None;
    designs.apply_design_gate(gate_by_artifact.clone()).unwrap();
    assert_eq!(designs.design_gate("n-2"), Some(&gate_by_artifact));

    let before = arc_fingerprint(&designs);
    designs
        .apply_design_artifact(design_artifact("n-1@2", "n-1", 1))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&designs), &[]);
    designs
        .apply_design_artifact(design_artifact("n-1@2", "n-1", 3))
        .unwrap();
    assert_eq!(
        designs.design_artifact("n-1@2").unwrap().revision,
        3,
        "artifact revision advances"
    );

    let mut combined = StoreSnapshot::default();
    combined.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n-1".into(),
        revision: 1,
        ..Default::default()
    }));
    Arc::make_mut(&mut combined.lane_gates).insert(
        "n-1".into(),
        v1::LaneGate {
            eligible: true,
            ..Default::default()
        },
    );
    combined
        .apply_plan_adoption(plan_adoption("n-1", "agent-a"))
        .unwrap();
    combined
        .apply_design_gate(design_gate("n-1", Some(design_artifact("n-1@1", "n-1", 1))))
        .unwrap();
    combined
        .apply_design_artifact(design_artifact("n-1@2", "n-1", 2))
        .unwrap();
    let artifacts_before = combined.design_artifacts.clone();
    combined.apply_change(deleted("plan_node", "n-1"));
    assert!(combined.plan_nodes.is_empty());
    assert!(combined.lane_gates.is_empty());
    assert!(combined.plan_adoptions.is_empty());
    assert!(combined.design_gates.is_empty());
    assert!(
        Arc::ptr_eq(&artifacts_before, &combined.design_artifacts),
        "artifact rows are keyed independently and stay untouched by plan_node delete"
    );
    assert_eq!(combined.design_artifacts.len(), 2);
    combined.apply_change(deleted("design_artifact", "n-1@1"));
    assert_eq!(combined.design_artifacts.len(), 1);
    combined.apply_change(deleted("design_artifacts", "n-1@2"));
    assert!(combined.design_artifacts.is_empty());
    assert!(combined.stale.is_empty());
}

#[test]
fn wave4_transcript_attachment_strict_caps_and_rejection_isolation() {
    use akort_client::v1::event::Change;
    use akort_client::{
        MAX_ATTACHMENT_METADATA_BYTES, MAX_ATTACHMENT_ROW_BYTES, MAX_ATTACHMENTS_PER_ITEM,
        MAX_TRANSCRIPT_ATTACHMENTS_BYTES, StoreSnapshot, decode_attachment_proto,
        decode_transcript_attachments, estimate_attachment_bytes, validate_transcript_attachments,
    };

    assert_eq!(MAX_ATTACHMENTS_PER_ITEM, 16);
    assert_eq!(MAX_ATTACHMENT_METADATA_BYTES, 1_024);
    assert_eq!(MAX_ATTACHMENT_ROW_BYTES, 1_536);
    assert_eq!(MAX_TRANSCRIPT_ATTACHMENTS_BYTES, 16_384);

    let max_attachments: Vec<v1::Attachment> = (0..MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| attachment(&format!("att-{i}")))
        .collect();
    assert!(validate_transcript_attachments(&max_attachments).is_ok());
    let valid_item = transcript_item("ti-max", 1, max_attachments.clone());
    assert_eq!(
        decode_transcript_attachments(&valid_item).unwrap().len(),
        MAX_ATTACHMENTS_PER_ITEM
    );

    let max_spec = max_shape_attachment();
    assert_eq!(max_spec.encoded_len(), MAX_ATTACHMENT_METADATA_BYTES);
    assert!(estimate_attachment_bytes(&max_spec) <= MAX_ATTACHMENT_ROW_BYTES);
    assert!(validate_transcript_attachments(std::slice::from_ref(&max_spec)).is_ok());
    let encoded = max_spec.encode_to_vec();
    assert_eq!(decode_attachment_proto(&encoded).unwrap(), max_spec);
    assert!(matches!(
        decode_attachment_proto(&vec![0u8; MAX_ATTACHMENT_METADATA_BYTES + 1]),
        Err(akort_client::ClientError::InvalidArgument(message)) if message.contains("1025")
    ));
    assert!(matches!(
        decode_attachment_proto(&[0xff]),
        Err(akort_client::ClientError::InvalidArgument(message)) if message.contains("invalid attachment metadata")
    ));

    let mut view = StoreSnapshot::default();
    view.try_apply_change(Change::TranscriptItem(valid_item.clone()))
        .unwrap();
    assert_eq!(view.thread_transcript("th-1").len(), 1);

    let mut rejected = 0u64;
    let mut check_rejected = |view: &mut StoreSnapshot, item: v1::TranscriptItem| {
        let before = view.transcript.clone();
        assert!(matches!(
            view.try_apply_change(Change::TranscriptItem(item)),
            Err(akort_client::ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.transcript));
        rejected += 1;
        assert_eq!(view.rejected_malformed_events, rejected);
        assert!(view.stale.contains("transcript"));
    };

    let mut too_many = max_attachments.clone();
    too_many.push(attachment("att-extra"));
    check_rejected(&mut view, transcript_item("ti-1", 1, too_many));

    let mut oversized_metadata = attachment("big-meta");
    oversized_metadata.name = "n".repeat(MAX_ATTACHMENT_METADATA_BYTES + 40);
    assert!(oversized_metadata.encoded_len() > MAX_ATTACHMENT_METADATA_BYTES);
    check_rejected(
        &mut view,
        transcript_item("ti-2", 1, vec![oversized_metadata]),
    );

    let mut oversized_row = attachment("big-row");
    oversized_row.name = "n".repeat(1_400);
    assert!(estimate_attachment_bytes(&oversized_row) > MAX_ATTACHMENT_ROW_BYTES);
    check_rejected(&mut view, transcript_item("ti-3", 1, vec![oversized_row]));

    let mut bad_sha = attachment("bad-sha");
    bad_sha.sha256 = "not-hex".into();
    check_rejected(&mut view, transcript_item("ti-4", 1, vec![bad_sha]));

    check_rejected(
        &mut view,
        transcript_item("ti-5", 1, vec![attachment("dup"), attachment("dup")]),
    );

    let stale_after_first = view.stale.clone();
    check_rejected(
        &mut view,
        transcript_item("ti-6", 1, vec![attachment("dup2"), attachment("dup2")]),
    );
    assert!(Arc::ptr_eq(&stale_after_first, &view.stale));
    assert_eq!(view.thread_transcript("th-1").len(), 1);
    view.try_apply_change(Change::TranscriptItem(transcript_item(
        "ti-ok",
        1,
        vec![max_spec],
    )))
    .unwrap();
    assert_eq!(view.thread_transcript("th-1").len(), 2);
}

#[test]
fn wave4_update_status_import_pipeline_and_pr_guides() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut updates = StoreSnapshot::default();
    assert!(updates.update_status().is_none());
    assert!(updates.update_phase().is_none());
    assert!(!updates.has_available_update());
    assert!(!updates.has_staged_update());
    let mut status = update_status();
    updates.apply_update_status(status.clone()).unwrap();
    let before = arc_fingerprint(&updates);
    updates.apply_update_status(status.clone()).unwrap();
    assert_untouched(&before, &arc_fingerprint(&updates), &[]);
    assert_eq!(updates.update_status(), Some(&status));
    assert_eq!(updates.update_phase(), Some(v1::UpdatePhase::Available));
    assert!(updates.has_available_update());
    assert!(!updates.has_staged_update());

    status.phase = Some(v1::UpdatePhase::Staged as i32);
    status.available.as_mut().unwrap().version.clear();
    status.staged = Some(v1::UpdateCandidate {
        version: "1.2.0".into(),
        ..Default::default()
    });
    updates.apply_update_status(status.clone()).unwrap();
    assert_ne!(
        before
            .0
            .iter()
            .find(|(n, _, _)| *n == "update_status")
            .map(|(_, p, _)| *p),
        arc_fingerprint(&updates)
            .0
            .iter()
            .find(|(n, _, _)| *n == "update_status")
            .map(|(_, p, _)| *p)
    );
    assert_eq!(updates.update_phase(), Some(v1::UpdatePhase::Staged));
    assert!(!updates.has_available_update());
    assert!(updates.has_staged_update());
    updates.apply_change(deleted("update_status", ""));
    assert!(updates.update_status().is_none());
    assert!(updates.update_phase().is_none());
    assert!(!updates.has_staged_update());

    let mut imports = StoreSnapshot::default();
    imports
        .apply_import_manifest(import_manifest("im-1"))
        .unwrap();
    imports
        .apply_import_manifest(import_manifest("im-2"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-1", "im-1"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-2", "im-1"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-3", "im-2"))
        .unwrap();
    assert_eq!(imports.import_items_for_manifest("im-1").len(), 2);
    assert_eq!(imports.import_items_for_manifest("im-2").len(), 1);
    assert!(matches!(
        imports.replace_import_items_for_manifest("", vec![]),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        imports.replace_import_items_for_manifest("im-1", vec![import_item("ii-x", "im-2")]),
        Err(ClientError::InvalidArgument(_))
    ));
    let before = arc_fingerprint(&imports);
    imports
        .replace_import_items_for_manifest("im-1", vec![import_item("ii-2", "im-1")])
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&imports), &["import_items"]);
    assert_eq!(imports.import_items_for_manifest("im-1").len(), 1);
    assert_eq!(imports.import_items_for_manifest("im-2").len(), 1);
    imports.apply_change(deleted("import_manifest", "im-1"));
    assert!(!imports.import_manifests.contains_key("im-1"));
    assert!(
        imports.import_items_for_manifest("im-1").is_empty(),
        "manifest delete cascades to its own indexed child items"
    );
    assert!(!imports.import_items.contains_key("ii-2"));
    assert_eq!(imports.import_items_for_manifest("im-2").len(), 1);
    assert!(imports.import_items.contains_key("ii-3"));
    assert_eq!(imports.import_items.len(), 1);

    let mut guides = StoreSnapshot::default();
    assert!(guides.pr_guide("pr-1").is_empty());
    for (id, pr_id, ordinal) in [
        ("g-3", "pr-1", 3),
        ("g-1", "pr-1", 1),
        ("g-2", "pr-1", 2),
        ("g-other", "pr-2", 0),
    ] {
        guides
            .apply_pr_guide_entry(guide_entry(id, pr_id, ordinal))
            .unwrap();
    }
    let ordered: Vec<&str> = guides
        .pr_guide("pr-1")
        .iter()
        .map(|g| g.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(ordered, ["g-1", "g-2", "g-3"]);

    let witness = max_witness();
    let mut full = v1::GuideEntry {
        r#ref: r("guide_entry", "g-full", 1),
        pr_id: "pr-full".into(),
        ordinal: 1,
        title: "t".repeat(512),
        summary: "s".repeat(2_048),
        red_before_green: Some(witness),
        ..Default::default()
    };
    assert!(
        akort_client::estimate_pr_guide_entry_row_bytes(&full)
            <= akort_client::MAX_PR_GUIDE_ENTRY_ROW_BYTES
    );
    guides.apply_pr_guide_entry(full.clone()).unwrap();
    assert_eq!(guides.pr_guide("pr-full").len(), 1);

    let mut bad_witness = full.clone();
    bad_witness.r#ref = r("guide_entry", "g-bad", 1);
    bad_witness.pr_id = "pr-bad".into();
    bad_witness.red_before_green.as_mut().unwrap().red_exit_code = 0;
    let before = arc_fingerprint(&guides);
    assert!(matches!(
        guides.apply_pr_guide_entry(bad_witness),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&guides), &[]);

    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            ..Default::default()
        }))
        .unwrap();
    assert!(guides.stale.contains("guides"));
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(guides.is_pr_guide_stale("pr-2"));
    assert!(matches!(
        guides.replace_pr_guide("pr-1", vec![guide_entry("g-wrong", "pr-2", 1)]),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(guides.stale.contains("guides"));
    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g-1", "pr-1", 1)])
        .unwrap();
    assert!(
        guides.stale.contains("guides"),
        "refreshing one PR never clears global guides staleness"
    );
    assert_eq!(guides.pr_guide("pr-1").len(), 1);
    assert_eq!(guides.pr_guide("pr-2").len(), 1);
    assert_eq!(guides.pr_guide("pr-full").len(), 1);
    full.title = "t".repeat(90 * 1_024);
    full.r#ref = r("guide_entry", "g-over", 1);
    full.pr_id = "pr-over".into();
    assert!(
        akort_client::estimate_pr_guide_entry_row_bytes(&full)
            > akort_client::MAX_PR_GUIDE_ENTRY_ROW_BYTES
    );
    assert!(matches!(
        guides.apply_pr_guide_entry(full),
        Err(ClientError::InvalidArgument(_))
    ));
    let before = arc_fingerprint(&guides);
    guides
        .apply_pr_guide_entry(guide_entry("g-1", "pr-1", 1))
        .ok();
    assert_untouched(&before, &arc_fingerprint(&guides), &[]);
}

#[test]
fn wave4_delta_isolation_and_noop_mutations_preserve_arcs() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut view = StoreSnapshot::default();
    view.apply_change(Change::Agent(v1::Agent {
        r#ref: r("agent", "a1", 2),
        ..Default::default()
    }));
    view.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n1".into(),
        revision: 1,
        ..Default::default()
    }));
    view.apply_change(Change::Mission(v1::Mission {
        r#ref: r("mission", "m1", 1),
        ..Default::default()
    }));

    let before = arc_fingerprint(&view);
    view.apply_change(deleted("agent", "missing"));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    view.apply_change(deleted("plan_node", "missing"));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    view.apply_change(deleted("pull_request", "missing"));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    view.try_apply_change(Change::Invalidated(v1::Ref {
        kind: "agents".into(),
        ..Default::default()
    }))
    .unwrap();
    let after_invalidated = arc_fingerprint(&view);
    assert!(
        after_invalidated
            .ptrs()
            .iter()
            .find(|(n, _)| *n == "stale")
            .unwrap()
            .1
            != before.ptrs().iter().find(|(n, _)| *n == "stale").unwrap().1
    );
    view.try_apply_change(Change::Invalidated(v1::Ref {
        kind: "agents".into(),
        ..Default::default()
    }))
    .unwrap();
    assert_untouched(&after_invalidated, &arc_fingerprint(&view), &[]);

    let before = arc_fingerprint(&view);
    view.apply_change(Change::Agent(v1::Agent {
        r#ref: r("agent", "a1", 1),
        title: "stale".into(),
        ..Default::default()
    }));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    assert_eq!(view.agents["a1"].r#ref.as_ref().unwrap().revision, 2);

    let before = arc_fingerprint(&view);
    view.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n2".into(),
        revision: 1,
        ..Default::default()
    }));
    assert_untouched(&before, &arc_fingerprint(&view), &["plan_nodes"]);

    let before = arc_fingerprint(&view);
    view.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n1".into(),
        revision: 0,
        ..Default::default()
    }));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    let before = arc_fingerprint(&view);
    view.try_apply_change(Change::Invalidated(v1::Ref {
        kind: "lane_gates".into(),
        ..Default::default()
    }))
    .unwrap();
    assert!(
        view.lane_gates.is_empty(),
        "empty lane_gates is not cloned on invalidation"
    );
    assert_eq!(
        before
            .ptrs()
            .iter()
            .find(|(n, _)| *n == "lane_gates")
            .unwrap()
            .1,
        arc_fingerprint(&view)
            .ptrs()
            .iter()
            .find(|(n, _)| *n == "lane_gates")
            .unwrap()
            .1
    );

    let mut oversized = account_source("big", "claude", 1, 0);
    oversized.label = "x".repeat(akort_client::MAX_ACCOUNT_SOURCE_ROW_BYTES);
    let before = arc_fingerprint(&view);
    assert!(matches!(
        view.apply_account_source(oversized),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    for n in [200usize, 5_000] {
        let mut populated = StoreSnapshot::default();
        let mut missions = BTreeMap::new();
        let mut agents = BTreeMap::new();
        let mut accounts = BTreeMap::new();
        let mut quotas = BTreeMap::new();
        let mut requests = BTreeMap::new();
        for i in 0..n {
            let id = format!("id-{i:05}");
            missions.insert(
                id.clone(),
                v1::Mission {
                    r#ref: r("mission", &id, 1),
                    ..Default::default()
                },
            );
            agents.insert(
                id.clone(),
                v1::Agent {
                    r#ref: r("agent", &id, 1),
                    ..Default::default()
                },
            );
            accounts.insert(
                id.clone(),
                v1::Account {
                    r#ref: r("account", &id, 1),
                    ..Default::default()
                },
            );
            quotas.insert(
                id.clone(),
                v1::QuotaWindow {
                    r#ref: r("quota", &id, 1),
                    ..Default::default()
                },
            );
            requests.insert(
                id.clone(),
                v1::OwnerRequest {
                    r#ref: r("owner_request", &id, 1),
                    ..Default::default()
                },
            );
        }
        populated.missions = Arc::new(missions);
        populated.agents = Arc::new(agents);
        populated.accounts = Arc::new(accounts);
        populated.quotas = Arc::new(quotas);
        populated.requests = Arc::new(requests);
        let before = arc_fingerprint(&populated);
        populated.apply_change(Change::OwnerRequest(v1::OwnerRequest {
            r#ref: r("owner_request", "new-request", 1),
            ..Default::default()
        }));
        assert_untouched(&before, &arc_fingerprint(&populated), &["requests"]);
        assert_eq!(populated.requests.len(), n + 1);
        assert!(populated.requests.contains_key("new-request"));
        let before = arc_fingerprint(&populated);
        populated.apply_change(Change::Agent(v1::Agent {
            r#ref: r("agent", "new-agent", 1),
            ..Default::default()
        }));
        assert_untouched(&before, &arc_fingerprint(&populated), &["agents"]);
        assert_eq!(populated.agents.len(), n + 1);
        let before = arc_fingerprint(&populated);
        populated.apply_change(Change::Mission(v1::Mission {
            r#ref: r("mission", "id-00000", 2),
            title: "updated".into(),
            ..Default::default()
        }));
        assert_untouched(&before, &arc_fingerprint(&populated), &["missions"]);
        assert_eq!(populated.missions.len(), n);
    }
}

#[test]
fn wave4_every_row_budget_and_residency_cap_is_enforced() {
    use akort_client::v1::event::Change;
    use akort_client::*;

    let mut source = v1::AccountSource {
        r#ref: r("account_source", "max", 1),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        harness_key: "claude".into(),
        label: String::new(),
        priority: 0,
        enabled: true,
        base_url: Some(format!(
            "https://a.example.com/{}",
            "a".repeat(akort_proto::MAX_ACCOUNT_BASE_URL_BYTES - "https://a.example.com/".len())
        )),
        secret_ref: Some(format!(
            "vault:{}",
            "k".repeat(akort_proto::MAX_SECRET_REF_BYTES - 6)
        )),
        upstream_identity: "u".repeat(akort_proto::MAX_PROVIDER_ACCOUNT_ID_BYTES),
        home_path: None,
        generation: 1,
    };
    let base = estimate_account_source_row_bytes(&source);
    source.label = "l".repeat(MAX_ACCOUNT_SOURCE_ROW_BYTES - base);
    assert_eq!(
        estimate_account_source_row_bytes(&source),
        MAX_ACCOUNT_SOURCE_ROW_BYTES
    );

    let mut policy = v1::ModelApprovalPolicy {
        role_key: "r".into(),
        model_key: "m".into(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(akort_proto::MAX_QUOTA_PCT),
        policy_revision: 1,
    };
    let base = estimate_model_approval_policy_row_bytes(&policy);
    policy.role_key = "r".repeat(MAX_MODEL_APPROVAL_POLICY_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_model_approval_policy_row_bytes(&policy),
        MAX_MODEL_APPROVAL_POLICY_ROW_BYTES
    );

    let max_origin = format!(
        "https://{}.{}.{}.{}.test",
        "a".repeat(60),
        "a".repeat(60),
        "a".repeat(60),
        "a".repeat(60)
    );
    let mut binding = v1::BrowserTabBinding {
        r#ref: r("tab_binding", "max", 1),
        actor_id: "a".into(),
        mission_id: "m".into(),
        profile_id: "p".into(),
        tab_id: "t".into(),
        frame_id: "f".into(),
        document_id: "d".into(),
        origin: max_origin,
        attachment: Some(v1::BrowserTabAttachment::UserAttached as i32),
        external_origin_approval: Some(v1::ExternalOriginApproval::Pending as i32),
    };
    let base = estimate_tab_binding_row_bytes(&binding);
    binding.actor_id = format!("a{}", "a".repeat(MAX_TAB_BINDING_ROW_BYTES - base));
    assert_eq!(
        estimate_tab_binding_row_bytes(&binding),
        MAX_TAB_BINDING_ROW_BYTES
    );

    let mut grant = v1::ThreadReadGrant {
        r#ref: r("thread_read_grant", "max", 1),
        thread_id: "t".into(),
        grantee_id: "g".into(),
        granted_by: "owner".into(),
        created_at: None,
        revoked_at: None,
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        mission_id: "m".into(),
        revoked_by: None,
    };
    let base = estimate_thread_read_grant_row_bytes(&grant);
    grant.thread_id = "t".repeat(MAX_THREAD_READ_GRANT_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_thread_read_grant_row_bytes(&grant),
        MAX_THREAD_READ_GRANT_ROW_BYTES
    );

    let mut adoption = v1::PlanAdoption {
        node_id: "n".into(),
        agent_id: "a".into(),
        adopted_at_sha: String::new(),
        dirty_snapshot_ref: None,
        adopted_at: None,
    };
    let base = estimate_plan_adoption_row_bytes(&adoption);
    adoption.agent_id = "a".repeat(MAX_PLAN_ADOPTION_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_plan_adoption_row_bytes(&adoption),
        MAX_PLAN_ADOPTION_ROW_BYTES
    );

    let mut artifact = v1::DesignArtifact {
        r#ref: r("design_artifact", "max", 1),
        plan_id: "plan".into(),
        node_id: "node".into(),
        source: Some(v1::design_artifact::Source::Path(
            "ui/x.akort.design.json".into(),
        )),
        content_digest: "b".repeat(64),
        revision: 1,
    };
    let base = estimate_design_artifact_row_bytes(&artifact);
    artifact.source = Some(v1::design_artifact::Source::Path(format!(
        "ui/{}{}",
        "x".repeat(MAX_DESIGN_ARTIFACT_ROW_BYTES - base + 1),
        akort_proto::DESIGN_FILE_SUFFIX
    )));
    assert_eq!(
        estimate_design_artifact_row_bytes(&artifact),
        MAX_DESIGN_ARTIFACT_ROW_BYTES
    );

    let mut gate = design_gate("max-gate", Some(artifact.clone()));
    gate.reason = Some("r".repeat(akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES));
    gate.decided_by = Some(String::new());
    let base = estimate_design_gate_row_bytes(&gate);
    gate.decided_by = Some("d".repeat(MAX_DESIGN_GATE_ROW_BYTES - base));
    assert_eq!(
        estimate_design_gate_row_bytes(&gate),
        MAX_DESIGN_GATE_ROW_BYTES
    );

    let mut status = update_status();
    status.available.as_mut().unwrap().changelog = String::new();
    let base = estimate_update_status_row_bytes(&status);
    status.available.as_mut().unwrap().changelog = "c".repeat(MAX_UPDATE_STATUS_ROW_BYTES - base);
    assert_eq!(
        estimate_update_status_row_bytes(&status),
        MAX_UPDATE_STATUS_ROW_BYTES
    );

    let mut manifest = v1::ImportManifest {
        r#ref: r("import_manifest", "max", 1),
        source_ref: r("import_source", "s", 1),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 1,
        duplicate_count: 0,
        created_at: None,
    };
    let base = estimate_import_manifest_row_bytes(&manifest);
    manifest.source_ref.as_mut().unwrap().id = "s".repeat(MAX_IMPORT_MANIFEST_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_import_manifest_row_bytes(&manifest),
        MAX_IMPORT_MANIFEST_ROW_BYTES
    );

    let mut item = import_item("max", "manifest");
    item.source_path = String::new();
    let base = estimate_import_item_row_bytes(&item);
    item.source_path = "p".repeat(MAX_IMPORT_ITEM_ROW_BYTES - base);
    assert_eq!(
        estimate_import_item_row_bytes(&item),
        MAX_IMPORT_ITEM_ROW_BYTES
    );

    let witness = max_witness();
    akort_proto::validate_red_before_green(&witness).unwrap();
    let mut entry = v1::GuideEntry {
        r#ref: r("guide_entry", "max", 1),
        pr_id: "pr".into(),
        ordinal: 1,
        title: String::new(),
        summary: "s".repeat(2_048),
        quote: None,
        red_before_green: Some(witness),
    };
    let base = estimate_pr_guide_entry_row_bytes(&entry);
    entry.title = "t".repeat(MAX_PR_GUIDE_ENTRY_ROW_BYTES - base);
    assert_eq!(
        estimate_pr_guide_entry_row_bytes(&entry),
        MAX_PR_GUIDE_ENTRY_ROW_BYTES
    );
    let mut view = StoreSnapshot::default();
    view.apply_account_source(source.clone()).unwrap();
    view.apply_model_approval_policy(policy.clone()).unwrap();
    view.apply_tab_binding(binding.clone()).unwrap();
    view.apply_thread_read_grant(grant.clone()).unwrap();
    view.apply_plan_adoption(adoption.clone()).unwrap();
    view.apply_design_gate(gate.clone()).unwrap();
    view.apply_design_artifact(artifact.clone()).unwrap();
    view.apply_update_status(status.clone()).unwrap();
    view.apply_import_manifest(manifest.clone()).unwrap();
    view.apply_import_item(item.clone()).unwrap();
    view.apply_pr_guide_entry(entry.clone()).unwrap();
    assert_eq!(view.account_sources.len(), 1);
    assert_eq!(view.model_approval_policies.len(), 1);
    assert_eq!(view.tab_bindings.len(), 1);
    assert_eq!(view.thread_read_grants.len(), 1);
    assert_eq!(view.plan_adoptions.len(), 1);
    assert_eq!(view.design_gates.len(), 1);
    assert_eq!(view.design_artifacts.len(), 1);
    assert!(view.update_status().is_some());
    assert_eq!(view.import_manifests.len(), 1);
    assert_eq!(view.import_items.len(), 1);
    assert_eq!(view.pr_guides.len(), 1);

    let mut oversized = Vec::new();
    {
        let mut row = source.clone();
        row.r#ref = r("account_source", "over", 1);
        row.label.push('x');
        assert!(estimate_account_source_row_bytes(&row) > MAX_ACCOUNT_SOURCE_ROW_BYTES);
        let before = view.account_sources.clone();
        assert!(matches!(
            view.apply_account_source(row.clone()),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.account_sources));
        oversized.push("account_source");
    }
    {
        let mut row = policy.clone();
        row.role_key.push('x');
        assert!(
            estimate_model_approval_policy_row_bytes(&row) > MAX_MODEL_APPROVAL_POLICY_ROW_BYTES
        );
        let before = view.model_approval_policies.clone();
        assert!(matches!(
            view.apply_model_approval_policy(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.model_approval_policies));
        oversized.push("model_approval_policy");
    }
    {
        let mut row = binding.clone();
        row.r#ref = r("tab_binding", "over", 1);
        row.origin.push('x');
        assert!(estimate_tab_binding_row_bytes(&row) > MAX_TAB_BINDING_ROW_BYTES);
        let before = view.tab_bindings.clone();
        assert!(matches!(
            view.apply_tab_binding(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.tab_bindings));
        oversized.push("tab_binding");
    }
    {
        let mut row = grant.clone();
        row.r#ref = r("thread_read_grant", "over", 1);
        row.thread_id.push('x');
        assert!(estimate_thread_read_grant_row_bytes(&row) > MAX_THREAD_READ_GRANT_ROW_BYTES);
        let before = view.thread_read_grants.clone();
        assert!(matches!(
            view.apply_thread_read_grant(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.thread_read_grants));
        oversized.push("thread_read_grant");
    }
    {
        let mut row = adoption.clone();
        row.node_id = "over".into();
        row.agent_id.push('x');
        assert!(estimate_plan_adoption_row_bytes(&row) > MAX_PLAN_ADOPTION_ROW_BYTES);
        let before = view.plan_adoptions.clone();
        assert!(matches!(
            view.apply_plan_adoption(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.plan_adoptions));
        oversized.push("plan_adoption");
    }
    {
        let mut row = artifact.clone();
        row.r#ref = r("design_artifact", "over", 1);
        if let Some(v1::design_artifact::Source::Path(path)) = row.source.as_mut() {
            let suffix = akort_proto::DESIGN_FILE_SUFFIX;
            let stem = path.strip_suffix(suffix).unwrap().to_owned();
            *path = format!("{stem}xx{suffix}");
        }
        assert!(estimate_design_artifact_row_bytes(&row) > MAX_DESIGN_ARTIFACT_ROW_BYTES);
        let before = view.design_artifacts.clone();
        let gates_before = view.design_gates.clone();
        assert!(matches!(
            view.apply_design_artifact(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.design_artifacts));
        assert!(Arc::ptr_eq(&gates_before, &view.design_gates));
        oversized.push("design_artifact");
    }
    {
        let mut row = gate.clone();
        row.decided_by.as_mut().unwrap().push('x');
        assert!(estimate_design_gate_row_bytes(&row) > MAX_DESIGN_GATE_ROW_BYTES);
        let before = view.design_gates.clone();
        let artifacts_before = view.design_artifacts.clone();
        assert!(matches!(
            view.apply_design_gate(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.design_gates));
        assert!(Arc::ptr_eq(&artifacts_before, &view.design_artifacts));
        oversized.push("design_gate");
    }
    {
        let mut row = status.clone();
        row.available.as_mut().unwrap().changelog.push('x');
        assert!(estimate_update_status_row_bytes(&row) > MAX_UPDATE_STATUS_ROW_BYTES);
        let before = view.update_status.clone();
        assert!(matches!(
            view.apply_update_status(row),
            Err(ClientError::InvalidArgument(_))
        ));
        let after = view.update_status.clone().unwrap();
        assert!(Arc::ptr_eq(&before.unwrap(), &after));
        oversized.push("update_status");
    }
    {
        let mut row = manifest.clone();
        row.r#ref = r("import_manifest", "over", 1);
        row.source_ref.as_mut().unwrap().id.push('x');
        assert!(estimate_import_manifest_row_bytes(&row) > MAX_IMPORT_MANIFEST_ROW_BYTES);
        let before = view.import_manifests.clone();
        assert!(matches!(
            view.apply_import_manifest(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.import_manifests));
        oversized.push("import_manifest");
    }
    {
        let mut row = item.clone();
        row.r#ref = r("import_item", "over", 1);
        row.source_path.push('x');
        assert!(estimate_import_item_row_bytes(&row) > MAX_IMPORT_ITEM_ROW_BYTES);
        let before = view.import_items.clone();
        assert!(matches!(
            view.apply_import_item(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.import_items));
        oversized.push("import_item");
    }
    {
        let mut row = entry.clone();
        row.r#ref = r("guide_entry", "over", 1);
        row.title.push('x');
        assert!(estimate_pr_guide_entry_row_bytes(&row) > MAX_PR_GUIDE_ENTRY_ROW_BYTES);
        let before = view.pr_guides.clone();
        assert!(matches!(
            view.apply_pr_guide_entry(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.pr_guides));
        oversized.push("guide_entry");
    }
    assert_eq!(oversized.len(), 11);

    let mut caps = StoreSnapshot::default();
    for i in 0..MAX_ACCOUNT_SOURCES {
        caps.apply_account_source(account_source(&format!("s{i:04}"), "claude", 1, i as u32))
            .unwrap();
    }
    assert_eq!(caps.account_sources.len(), MAX_ACCOUNT_SOURCES);
    caps.apply_account_source(account_source("s-new", "claude", 1, 0))
        .unwrap();
    assert_eq!(caps.account_sources.len(), MAX_ACCOUNT_SOURCES);
    assert!(!caps.account_sources.contains_key("s0000"));

    for i in 0..MAX_MODEL_APPROVAL_POLICIES {
        caps.apply_model_approval_policy(model_policy("role", &format!("m{i:04}"), 1))
            .unwrap();
    }
    assert_eq!(
        caps.model_approval_policies.len(),
        MAX_MODEL_APPROVAL_POLICIES
    );
    caps.apply_model_approval_policy(model_policy("role", "m-new", 1))
        .unwrap();
    assert_eq!(
        caps.model_approval_policies.len(),
        MAX_MODEL_APPROVAL_POLICIES
    );

    for i in 0..MAX_TAB_BINDINGS {
        caps.apply_tab_binding(tab_binding(&format!("b{i:04}"), "m", "a"))
            .unwrap();
    }
    assert_eq!(caps.tab_bindings.len(), MAX_TAB_BINDINGS);
    caps.apply_tab_binding(tab_binding("b-new", "m", "a"))
        .unwrap();
    assert_eq!(caps.tab_bindings.len(), MAX_TAB_BINDINGS);

    for i in 0..MAX_THREAD_READ_GRANTS {
        caps.apply_thread_read_grant(read_grant(&format!("g{i:04}"), "th", "a", 1))
            .unwrap();
    }
    assert_eq!(caps.thread_read_grants.len(), MAX_THREAD_READ_GRANTS);
    caps.apply_thread_read_grant(read_grant("g-new", "th", "a", 1))
        .unwrap();
    assert_eq!(caps.thread_read_grants.len(), MAX_THREAD_READ_GRANTS);

    for i in 0..MAX_PLAN_ADOPTIONS {
        caps.apply_plan_adoption(plan_adoption(&format!("n{i:04}"), "a"))
            .unwrap();
    }
    assert_eq!(caps.plan_adoptions.len(), MAX_PLAN_ADOPTIONS);
    caps.apply_plan_adoption(plan_adoption("n-new", "a"))
        .unwrap();
    assert_eq!(caps.plan_adoptions.len(), MAX_PLAN_ADOPTIONS);

    for i in 0..MAX_DESIGN_GATES {
        caps.apply_design_gate(design_gate(&format!("n{i:04}"), None))
            .unwrap();
    }
    assert_eq!(caps.design_gates.len(), MAX_DESIGN_GATES);
    caps.apply_design_gate(design_gate("n-new", None)).unwrap();
    assert_eq!(caps.design_gates.len(), MAX_DESIGN_GATES);

    for i in 0..MAX_DESIGN_ARTIFACTS {
        caps.apply_design_artifact(design_artifact(&format!("a{i:04}"), "n", 1))
            .unwrap();
    }
    assert_eq!(caps.design_artifacts.len(), MAX_DESIGN_ARTIFACTS);
    caps.apply_design_artifact(design_artifact("a-new", "n", 1))
        .unwrap();
    assert_eq!(caps.design_artifacts.len(), MAX_DESIGN_ARTIFACTS);

    for i in 0..MAX_IMPORT_MANIFESTS {
        caps.apply_import_manifest(v1::ImportManifest {
            r#ref: r("import_manifest", &format!("im{i:04}"), 1),
            ..Default::default()
        })
        .unwrap();
    }
    assert_eq!(caps.import_manifests.len(), MAX_IMPORT_MANIFESTS);
    caps.apply_import_manifest(v1::ImportManifest {
        r#ref: r("import_manifest", "im-new", 1),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(caps.import_manifests.len(), MAX_IMPORT_MANIFESTS);

    for i in 0..MAX_IMPORT_ITEMS {
        caps.apply_import_item(import_item(&format!("ii{i:04}"), "m"))
            .unwrap();
    }
    assert_eq!(caps.import_items.len(), MAX_IMPORT_ITEMS);
    caps.apply_import_item(import_item("ii-new", "m")).unwrap();
    assert_eq!(caps.import_items.len(), MAX_IMPORT_ITEMS);

    for i in 0..MAX_PR_GUIDE_ENTRIES {
        caps.apply_pr_guide_entry(guide_entry(&format!("g{i:04}"), "pr", i as u64))
            .unwrap();
    }
    assert_eq!(caps.pr_guides.len(), MAX_PR_GUIDE_ENTRIES);
    caps.apply_pr_guide_entry(guide_entry("g-new", "pr", 0))
        .unwrap();
    assert_eq!(caps.pr_guides.len(), MAX_PR_GUIDE_ENTRIES);
    assert!(caps.stale.is_empty());
    let _ = Change::Deleted(r("agent", "x", 0).unwrap());
}

#[test]
fn wave4_receipt_completed_settles_sql_only_pending_commands() {
    use akort_client::v1::event::Change;
    use akort_client::{PendingCommand, PendingPhase, PendingPreview, StoreSnapshot};

    let sql_only_results = [
        "account_source",
        "account_sources",
        "model_approval_policy",
        "tab_binding",
        "thread_read_grant",
        "plan_adoption",
        "design_gate",
        "design_artifact",
        "update_status",
        "import_manifest",
        "import_item",
        "guide_entry",
    ];
    let mut view = StoreSnapshot::default();
    let mut ids = Vec::new();
    for (index, _kind) in sql_only_results.iter().enumerate() {
        let id = format!("sql-req-{index}");
        ids.push(id.clone());
        Arc::make_mut(&mut view.pending).insert(
            id.clone(),
            PendingCommand {
                client_request_id: id.clone(),
                method: "sql_only_command",
                target: None,
                phase: PendingPhase::Accepted,
                preview: PendingPreview::None,
            },
        );
    }
    for (index, (kind, id)) in sql_only_results.iter().zip(&ids).enumerate() {
        let receipt = v1::Receipt {
            client_request_id: id.clone(),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            result: Some(v1::Ref {
                kind: (*kind).into(),
                id: format!("entity-{index}"),
                revision: 1,
                environment_id: ENV.into(),
            }),
            ..Default::default()
        };
        view.try_apply_change(Change::Receipt(receipt)).unwrap();
        assert!(
            !view.pending.contains_key(id),
            "{kind} must settle on Completed without a streamed entity"
        );
        assert_eq!(
            view.receipts[id].phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );
    }
    assert!(view.pending.is_empty());
    assert_eq!(view.receipts.len(), sql_only_results.len());

    let tracked = "tracked-req";
    Arc::make_mut(&mut view.pending).insert(
        tracked.into(),
        PendingCommand {
            client_request_id: tracked.into(),
            method: "create_thread",
            target: None,
            phase: PendingPhase::Sending,
            preview: PendingPreview::None,
        },
    );
    view.try_apply_change(Change::Receipt(v1::Receipt {
        client_request_id: tracked.into(),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result: Some(v1::Ref {
            kind: "agent".into(),
            id: "a-missing".into(),
            revision: 5,
            environment_id: ENV.into(),
        }),
        ..Default::default()
    }))
    .unwrap();
    assert!(
        view.pending.contains_key(tracked),
        "tracked Completed waits for the confirmed entity"
    );
    view.try_apply_change(Change::Agent(v1::Agent {
        r#ref: r("agent", "a-missing", 5),
        ..Default::default()
    }))
    .unwrap();
    view.try_apply_change(Change::Receipt(v1::Receipt {
        client_request_id: tracked.into(),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result: Some(v1::Ref {
            kind: "agent".into(),
            id: "a-missing".into(),
            revision: 5,
            environment_id: ENV.into(),
        }),
        ..Default::default()
    }))
    .unwrap();
    assert!(view.pending.is_empty());

    Arc::make_mut(&mut view.pending).insert(
        "rejected-req".into(),
        PendingCommand {
            client_request_id: "rejected-req".into(),
            method: "remove_account_source",
            target: None,
            phase: PendingPhase::Accepted,
            preview: PendingPreview::None,
        },
    );
    view.try_apply_change(Change::Receipt(v1::Receipt {
        client_request_id: "rejected-req".into(),
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        ..Default::default()
    }))
    .unwrap();
    assert!(view.pending.is_empty());
}

#[test]
fn fix_f713_replace_never_regresses_a_newer_cached_row() {
    use akort_client::StoreSnapshot;

    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", "claude", 5, 0))
        .unwrap();
    view.replace_account_sources(vec![
        account_source("a", "claude", 2, 7),
        account_source("b", "claude", 1, 0),
    ])
    .unwrap();
    assert_eq!(
        view.account_sources["a"].generation, 5,
        "older listing ignored"
    );
    assert_eq!(view.account_sources.len(), 2);

    view.apply_tab_binding(tab_binding("t", "m", "actor"))
        .unwrap();
    let mut newer_tab = tab_binding("t", "m", "actor");
    newer_tab.r#ref.as_mut().unwrap().revision = 5;
    view.apply_tab_binding(newer_tab).unwrap();
    view.replace_tab_bindings(vec![tab_binding("t", "m", "actor")])
        .unwrap();
    assert_eq!(view.tab_bindings["t"].r#ref.as_ref().unwrap().revision, 5);

    view.apply_thread_read_grant(read_grant("g", "th", "agent", 5))
        .unwrap();
    let mut newer_grant = read_grant("g", "th", "agent", 5);
    newer_grant.granted_by = "newer".into();
    view.apply_thread_read_grant(newer_grant.clone()).unwrap();
    view.replace_thread_read_grants(vec![read_grant("g", "th", "agent", 1)])
        .unwrap();
    assert_eq!(view.thread_read_grants["g"].granted_by, "newer");

    view.apply_import_manifest(import_manifest("im")).unwrap();
    let mut newer_manifest = import_manifest("im");
    newer_manifest.r#ref.as_mut().unwrap().revision = 5;
    newer_manifest.item_count = 9;
    view.apply_import_manifest(newer_manifest).unwrap();
    view.replace_import_manifests(vec![import_manifest("im")])
        .unwrap();
    assert_eq!(view.import_manifests["im"].item_count, 9);

    view.apply_pr_guide_entry(guide_entry("ge", "pr", 0))
        .unwrap();
    let mut newer_guide = guide_entry("ge", "pr", 0);
    newer_guide.r#ref.as_mut().unwrap().revision = 5;
    newer_guide.title = "newer".into();
    view.apply_pr_guide_entry(newer_guide).unwrap();
    view.replace_pr_guide("pr", vec![guide_entry("ge", "pr", 0)])
        .unwrap();
    assert_eq!(view.pr_guides["ge"].title, "newer");

    let mut import_view = StoreSnapshot::default();
    import_view
        .apply_import_item(import_item("ii", "im"))
        .unwrap();
    let mut newer_item = import_item("ii", "im");
    newer_item.r#ref.as_mut().unwrap().revision = 5;
    newer_item.source_path = "docs/newer.md".into();
    import_view.apply_import_item(newer_item).unwrap();
    import_view
        .replace_import_items_for_manifest("im", vec![import_item("ii", "im")])
        .unwrap();
    assert_eq!(import_view.import_items["ii"].source_path, "docs/newer.md");
}

#[test]
fn fix_f716_entry_row_bytes_counts_test_id_vec_headers() {
    use akort_client::{
        ClientError, MAX_PR_GUIDE_ENTRY_ROW_BYTES, StoreSnapshot, estimate_pr_guide_entry_row_bytes,
    };

    let witness = v1::RedBeforeGreen {
        test_command: "c".into(),
        test_ids: vec!["t".into(); 5_000],
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        red_excerpt: String::new(),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d".repeat(64),
        green_excerpt: String::new(),
    };
    let json_len =
        2 + witness.test_ids.iter().map(|t| t.len() + 2).sum::<usize>() + witness.test_ids.len()
            - 1;
    assert!(
        json_len < akort_proto::MAX_TEST_IDS_JSON_BYTES,
        "raw JSON fits under the wire cap"
    );
    akort_proto::validate_red_before_green(&witness).unwrap();
    let headers = witness.test_ids.len() * std::mem::size_of::<String>();
    assert!(
        headers > MAX_PR_GUIDE_ENTRY_ROW_BYTES,
        "Vec<String> headers alone exceed the row budget (headers={headers})"
    );
    let entry = v1::GuideEntry {
        r#ref: r("guide_entry", "e", 1),
        pr_id: "pr".into(),
        title: "Witness".into(),
        red_before_green: Some(witness),
        ..Default::default()
    };
    assert!(
        estimate_pr_guide_entry_row_bytes(&entry) > MAX_PR_GUIDE_ENTRY_ROW_BYTES,
        "high-cardinality test_ids push the estimate over the row budget"
    );
    let mut view = StoreSnapshot::default();
    assert!(matches!(
        view.apply_pr_guide_entry(entry.clone()),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(view.pr_guides.is_empty());

    let mut fit = entry;
    fit.r#ref = r("guide_entry", "fit", 1);
    fit.red_before_green.as_mut().unwrap().test_ids = vec!["t".into(); 3];
    assert!(estimate_pr_guide_entry_row_bytes(&fit) <= MAX_PR_GUIDE_ENTRY_ROW_BYTES);
    view.apply_pr_guide_entry(fit).unwrap();
}

#[test]
fn fix_f716_approval_requests_validated_budgeted_and_capped() {
    use akort_client::v1::event::Change;
    use akort_client::{
        ClientError, MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES,
        MAX_REQUESTS_RESIDENCY, StoreSnapshot, estimate_owner_request_row_bytes,
    };

    let binding = || v1::ModelApprovalBinding {
        route_spec: "claude/opus".into(),
        selected_model: "opus".into(),
        reasoning_effort: "high".into(),
        account_id: "acct".into(),
        account_generation: 1,
        policy_revision: 1,
        role_key: "role".into(),
    };
    let model_request = |id: &str| v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: "role".into(),
                primary_model: "opus".into(),
                binding: Some(binding()),
            },
        )),
        ..Default::default()
    };
    let browser_request = |id: &str| v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        body: Some(v1::owner_request::Body::BrowserOrigin(
            v1::BrowserOriginApprovalBody {
                binding: Some(tab_binding("tb", "m", "actor")),
                tool: Some(v1::BrowserTool::Navigate as i32),
                target_origin: "https://example.com".into(),
                summary: "open docs".into(),
            },
        )),
        ..Default::default()
    };
    assert!(
        estimate_owner_request_row_bytes(&model_request("ok"))
            <= MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES
    );
    assert!(
        estimate_owner_request_row_bytes(&browser_request("ok"))
            <= MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES
    );

    let mut oversized_model = model_request("big-m");
    if let Some(v1::owner_request::Body::ModelApproval(body)) = oversized_model.body.as_mut() {
        body.role_key = "r".repeat(MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES);
    }
    let mut oversized_browser = browser_request("big-b");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = oversized_browser.body.as_mut() {
        body.summary = "s".repeat(MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES);
    }
    let mut unbound = model_request("unbound");
    if let Some(v1::owner_request::Body::ModelApproval(body)) = unbound.body.as_mut() {
        body.binding = None;
    }
    let mut bad_tool = browser_request("bad-tool");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = bad_tool.body.as_mut() {
        body.tool = Some(999);
    }
    let mut bad_enum = browser_request("bad-enum");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = bad_enum.body.as_mut() {
        let mut tab = tab_binding("tb", "m", "actor");
        tab.attachment = Some(999);
        body.binding = Some(tab);
    }
    let mut bad_origin = browser_request("bad-origin");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = bad_origin.body.as_mut() {
        body.target_origin.clear();
    }

    let mut view = StoreSnapshot::default();
    let before = view.requests.clone();
    for (n, request) in [
        oversized_model,
        oversized_browser,
        unbound,
        bad_tool,
        bad_enum,
        bad_origin,
    ]
    .into_iter()
    .enumerate()
    {
        assert!(matches!(
            view.try_apply_change(Change::OwnerRequest(request)),
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(view.rejected_malformed_events, n as u64 + 1);
        assert!(view.stale.contains("requests"));
    }
    assert!(Arc::ptr_eq(&before, &view.requests));

    view.apply_change(Change::OwnerRequest(model_request("ok-m")));
    view.apply_change(Change::OwnerRequest(browser_request("ok-b")));
    assert_eq!(view.open_model_approvals().len(), 1);
    assert_eq!(view.open_browser_origin_approvals().len(), 1);

    let mut capped = StoreSnapshot::default();
    for i in 0..MAX_REQUESTS_RESIDENCY {
        let mut request = v1::OwnerRequest {
            r#ref: r("owner_request", &format!("r{i:05}"), 1),
            ..Default::default()
        };
        if i == 10 {
            request.resolution = Some(Default::default());
        }
        capped.apply_change(Change::OwnerRequest(request));
    }
    capped.apply_change(Change::OwnerRequest(model_request("z")));
    assert_eq!(capped.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(
        !capped.requests.contains_key("r00010"),
        "resolved request is evicted before open ones"
    );
    assert!(capped.requests.contains_key("r00000"));
    capped.apply_change(Change::OwnerRequest(model_request("zz")));
    assert_eq!(capped.requests.len(), MAX_REQUESTS_RESIDENCY + 1);
    assert!(capped.requests.contains_key("r00000"));
    assert!(capped.requests.contains_key("z"));
    assert!(capped.requests.contains_key("zz"));
}

fn sample_action_prompt_request(id: &str, source_id: &str) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        source_id: source_id.into(),
        blocking: true,
        body: Some(v1::owner_request::Body::ActionPrompt(
            v1::ActionPromptBody {
                dedup_key: format!("browser.origin:{id}"),
                category: "browser.origin".into(),
                severity: Some(v1::PromptSeverity::ActionRequired as i32),
                surface: Some(v1::PromptSurface::NeedsYou as i32),
                title: "Browser setup".into(),
                body: "Open settings or dismiss.".into(),
                details: vec![v1::PromptDetail {
                    label: "Origin".into(),
                    value: "https://example.test".into(),
                    monospace: true,
                }],
                actions: vec![
                    v1::PromptAction {
                        action_id: "dismiss".into(),
                        label: "Dismiss".into(),
                        style: Some(v1::PromptActionStyle::Secondary as i32),
                        behavior: Some(v1::prompt_action::Behavior::Resolve(true)),
                        keeps_open: false,
                    },
                    v1::PromptAction {
                        action_id: "open_settings".into(),
                        label: "Open settings".into(),
                        style: Some(v1::PromptActionStyle::Primary as i32),
                        behavior: Some(v1::prompt_action::Behavior::NavigateRoute(
                            "settings:tools#browser".into(),
                        )),
                        keeps_open: true,
                    },
                    v1::PromptAction {
                        action_id: "docs".into(),
                        label: "Docs".into(),
                        style: Some(v1::PromptActionStyle::Ghost as i32),
                        behavior: Some(v1::prompt_action::Behavior::OpenDocUrl(
                            "https://akort.dev/docs/browser".into(),
                        )),
                        keeps_open: true,
                    },
                ],
            },
        )),
        ..Default::default()
    }
}

#[test]
fn action_prompt_request_validated_budgeted_in_reducer() {
    use akort_client::v1::event::Change;
    use akort_client::{
        ClientError, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES, StoreSnapshot,
        estimate_owner_request_row_bytes,
    };

    let valid = sample_action_prompt_request("ap-ok", "agent-1");
    assert!(estimate_owner_request_row_bytes(&valid) <= MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);

    let mut bad_url = sample_action_prompt_request("ap-bad-url", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = bad_url.body.as_mut() {
        body.actions[2].behavior = Some(v1::prompt_action::Behavior::OpenDocUrl(
            "http://akort.dev/docs/browser".into(),
        ));
    }
    let mut bad_route = sample_action_prompt_request("ap-bad-route", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = bad_route.body.as_mut() {
        body.actions[1].behavior = Some(v1::prompt_action::Behavior::NavigateRoute(
            "not:a-valid-route".into(),
        ));
    }
    let mut bad_resolve = sample_action_prompt_request("ap-bad-resolve", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = bad_resolve.body.as_mut() {
        body.actions[0].keeps_open = true;
    }
    let mut oversized = sample_action_prompt_request("ap-oversized", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = oversized.body.as_mut() {
        body.body = "b".repeat(akort_proto::MAX_ACTION_PROMPT_BODY_BYTES);
        body.details = (0..akort_proto::MAX_ACTION_PROMPT_DETAILS)
            .map(|i| v1::PromptDetail {
                label: format!("l{i}").repeat(20),
                value: "v".repeat(akort_proto::MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES),
                monospace: false,
            })
            .collect();
        body.actions[2].behavior = Some(v1::prompt_action::Behavior::OpenDocUrl(format!(
            "https://akort.dev/{}",
            "a".repeat(akort_proto::MAX_ACTION_PROMPT_DOC_URL_BYTES - 20)
        )));
        akort_proto::validate_action_prompt_body(body).expect("fits per-field limits");
    }
    assert!(estimate_owner_request_row_bytes(&oversized) > MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);

    let mut view = StoreSnapshot::default();
    let before = view.requests.clone();
    for (n, request) in [bad_url, bad_route, bad_resolve, oversized]
        .into_iter()
        .enumerate()
    {
        assert!(matches!(
            view.try_apply_change(Change::OwnerRequest(request)),
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(view.rejected_malformed_events, n as u64 + 1);
        assert!(view.stale.contains("requests"));
    }
    assert!(Arc::ptr_eq(&before, &view.requests));

    view.try_apply_change(Change::OwnerRequest(valid))
        .expect("valid action prompt admitted");
    assert_eq!(view.open_action_prompts().len(), 1);
}

#[tokio::test]
async fn shadow_seed_action_prompt_validates_answers() {
    use akort_client::{AkortClient, ScenarioInput, ShadowBackend};

    let (client, controls) = ShadowBackend::atlas();
    let req_id = "req-action-prompt-test";
    let mut seq = 0u64;
    let mut answer = |ans: v1::request_answer::Answer| {
        seq += 1;
        let client = client.clone();
        let meta = v1::CommandMeta {
            client_request_id: format!("0195f2c0-0000-7000-8000-{seq:012}"),
            device_id: "desktop-local".into(),
            target: Some(v1::Target {
                environment_id: "env-local".into(),
                entity_id: Some(req_id.into()),
                ..Default::default()
            }),
            expected_revision: 1,
        };
        async move {
            client
                .answer_request(v1::AnswerRequestRequest {
                    meta: Some(meta),
                    request_id: req_id.into(),
                    answer: Some(v1::RequestAnswer { answer: Some(ans) }),
                })
                .await
                .unwrap()
        }
    };

    controls
        .inject(ScenarioInput::SeedActionPrompt(Box::new(
            sample_action_prompt_request(req_id, "agent-location-stream"),
        )))
        .await
        .expect("seed valid action prompt");

    let bad_key = answer(v1::request_answer::Answer::OptionKey("unknown".into())).await;
    assert_eq!(
        bad_key.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );
    let nav_key = answer(v1::request_answer::Answer::OptionKey(
        "open_settings".into(),
    ))
    .await;
    assert_eq!(
        nav_key.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );
    let approval = answer(v1::request_answer::Answer::Approval(
        v1::ApprovalDecision::AllowOnce as i32,
    ))
    .await;
    assert_eq!(
        approval.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );
    let ok = answer(v1::request_answer::Answer::OptionKey("dismiss".into())).await;
    assert_eq!(ok.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[tokio::test]
async fn shadow_answer_request_rejects_oversized_action_prompt_resolution() {
    use akort_client::{AkortClient, ScenarioInput, ShadowBackend};

    let (client, controls) = ShadowBackend::atlas();
    let req_id = "req-action-prompt-oversized-res";
    controls
        .inject(ScenarioInput::SeedActionPrompt(Box::new(
            sample_action_prompt_request(req_id, "agent-location-stream"),
        )))
        .await
        .expect("seed valid action prompt");

    let oversized_device = "d".repeat(akort_proto::MAX_ACTION_PROMPT_RESOLUTION_BYTES);
    let oversized_client = client.clone().with_device_id(oversized_device.clone());
    let rejected = oversized_client
        .answer_request(v1::AnswerRequestRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "0195f2c0-0000-7000-8000-000000000101".into(),
                device_id: oversized_device,
                target: Some(v1::Target {
                    environment_id: "env-local".into(),
                    entity_id: Some(req_id.into()),
                    ..Default::default()
                }),
                expected_revision: 1,
            }),
            request_id: req_id.into(),
            answer: Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::OptionKey("dismiss".into())),
            }),
        })
        .await
        .unwrap();
    assert_eq!(
        rejected.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    // Prompt remains open at revision 1 and can still be resolved by a normal-sized device.
    let ok = client
        .answer_request(v1::AnswerRequestRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "0195f2c0-0000-7000-8000-000000000102".into(),
                device_id: "desktop-local".into(),
                target: Some(v1::Target {
                    environment_id: "env-local".into(),
                    entity_id: Some(req_id.into()),
                    ..Default::default()
                }),
                expected_revision: 1,
            }),
            request_id: req_id.into(),
            answer: Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::OptionKey("dismiss".into())),
            }),
        })
        .await
        .unwrap();
    assert_eq!(ok.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[tokio::test]
async fn shadow_open_non_blocking_prompt_does_not_keep_the_agent_parked() {
    use crate::common::{agent, meta, phase, shadow, state, target};
    use akort_client::ScenarioInput;
    use akort_client::shadow::atlas::{AGENT_LOCATION_STREAM, REQUEST_REFRESH};

    let (client, controls) = shadow();
    for (id, blocking) in [("ap-passive", false), ("ap-blocking", true)] {
        let mut request = sample_action_prompt_request(id, AGENT_LOCATION_STREAM);
        request.blocking = blocking;
        controls
            .inject(ScenarioInput::SeedActionPrompt(Box::new(request)))
            .await
            .expect("seed action prompt");
    }

    for (request_id, key, expected) in [
        (REQUEST_REFRESH, "every-5s", v1::AgentState::NeedsYou),
        ("ap-blocking", "dismiss", v1::AgentState::Running),
    ] {
        let receipt = client
            .answer_request(v1::AnswerRequestRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(request_id.into()),
                        ..target()
                    },
                    1,
                ),
                request_id: request_id.into(),
                answer: Some(v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey(key.into())),
                }),
            })
            .await
            .unwrap();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
        assert_eq!(
            state(&agent(&client, AGENT_LOCATION_STREAM).await),
            expected,
            "after answering {request_id}"
        );
    }
}

#[test]
fn fix_f717_keyless_missing_enums_refused_without_touching_arcs() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut view = StoreSnapshot::default();
    let baseline = arc_fingerprint(&view);

    let mut keyless = tab_binding("x", "m", "actor");
    keyless.r#ref = None;
    assert!(matches!(
        view.apply_tab_binding(keyless.clone()),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&baseline, &arc_fingerprint(&view), &[]);
    assert!(matches!(
        view.replace_tab_bindings(vec![keyless]),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&baseline, &arc_fingerprint(&view), &[]);
    let mut empty_id = tab_binding("x", "m", "actor");
    empty_id.r#ref.as_mut().unwrap().id.clear();
    assert!(matches!(
        view.apply_tab_binding(empty_id),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&baseline, &arc_fingerprint(&view), &[]);

    let mut empty_version = update_status();
    empty_version.current_version.clear();
    assert!(matches!(
        view.apply_update_status(empty_version),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut empty_title = guide_entry("g", "pr", 0);
    empty_title.title.clear();
    assert!(matches!(
        view.apply_pr_guide_entry(empty_title),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut empty_path = import_item("ii", "im");
    empty_path.source_path.clear();
    assert!(matches!(
        view.apply_import_item(empty_path),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut missing_role = v1::OwnerRequest {
        r#ref: r("owner_request", "req", 1),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: String::new(),
                primary_model: "opus".into(),
                binding: Some(v1::ModelApprovalBinding {
                    route_spec: "claude/opus".into(),
                    selected_model: "opus".into(),
                    reasoning_effort: "high".into(),
                    account_id: "acct".into(),
                    account_generation: 1,
                    policy_revision: 1,
                    role_key: "role".into(),
                }),
            },
        )),
        ..Default::default()
    };
    assert!(matches!(
        view.try_apply_change(Change::OwnerRequest(missing_role.clone())),
        Err(ClientError::InvalidArgument(_))
    ));
    missing_role.body = Some(v1::owner_request::Body::BrowserOrigin(
        v1::BrowserOriginApprovalBody {
            binding: Some(tab_binding("tb", "m", "actor")),
            tool: Some(999),
            target_origin: "https://example.com".into(),
            summary: String::new(),
        },
    ));
    assert!(matches!(
        view.try_apply_change(Change::OwnerRequest(missing_role)),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_eq!(view.rejected_malformed_events, 2);
    assert_untouched(&baseline, &arc_fingerprint(&view), &["stale"]);

    let mut bad_tab = tab_binding("t", "m", "actor");
    bad_tab.external_origin_approval = Some(999);
    let mut bad_grant = read_grant("g", "th", "agent", 1);
    bad_grant.grantee_kind = Some(999);
    let mut bad_manifest = import_manifest("im");
    bad_manifest.status = Some(999);
    let mut bad_item = import_item("ii", "im");
    bad_item.disposition = Some(999);
    let mut bad_gate = design_gate("n", None);
    bad_gate.state = Some(999);
    let mut bad_phase = update_status();
    bad_phase.phase = Some(999);
    let mut bad_channel = update_status();
    if let Some(policy) = bad_channel.policy.as_mut() {
        policy.channel = Some(999);
    }
    let mut bad_target = update_status();
    bad_target.pending_target = Some(999);
    let before = arc_fingerprint(&view);
    for result in [
        view.apply_tab_binding(bad_tab).map(|_| ()),
        view.apply_thread_read_grant(bad_grant).map(|_| ()),
        view.apply_import_manifest(bad_manifest).map(|_| ()),
        view.apply_import_item(bad_item).map(|_| ()),
        view.apply_design_gate(bad_gate).map(|_| ()),
        view.apply_update_status(bad_phase).map(|_| ()),
        view.apply_update_status(bad_channel).map(|_| ()),
        view.apply_update_status(bad_target).map(|_| ()),
    ] {
        assert!(matches!(result, Err(ClientError::InvalidArgument(_))));
    }
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
}

#[test]
fn fix_f718_identical_deltas_and_stale_rows_leave_arcs_and_lane_gates() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut view = StoreSnapshot::default();
    let item = v1::TranscriptItem {
        r#ref: r("transcript_item", "ti", 1),
        thread_id: "th".into(),
        ..Default::default()
    };
    view.apply_change(Change::TranscriptItem(item.clone()));
    let before = arc_fingerprint(&view);
    view.apply_change(Change::TranscriptItem(item));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    let node = v1::PlanNode {
        id: "n".into(),
        revision: 2,
        ..Default::default()
    };
    view.apply_change(Change::PlanNode(node.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let (nodes, gates) = (view.plan_nodes.clone(), view.lane_gates.clone());
    view.apply_change(Change::PlanNode(node.clone()));
    view.apply_change(Change::PlanNode(v1::PlanNode {
        revision: 1,
        title: Some("stale".into()),
        ..node.clone()
    }));
    assert!(Arc::ptr_eq(&nodes, &view.plan_nodes));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));
    assert!(view.lane_gates.contains_key("n"));

    let finding = v1::Finding {
        r#ref: r("finding", "f", 1),
        lane_id: "n".into(),
        ..Default::default()
    };
    view.apply_change(Change::Finding(finding.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let gates = view.lane_gates.clone();
    let findings = view.findings.clone();
    view.apply_change(Change::Finding(finding.clone()));
    view.apply_change(Change::Finding(v1::Finding {
        r#ref: r("finding", "f", 0),
        lane_id: "n".into(),
        ..finding
    }));
    assert!(Arc::ptr_eq(&findings, &view.findings));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));
    assert!(view.lane_gates.contains_key("n"));

    let pr = v1::PullRequest {
        r#ref: r("pull_request", "p", 1),
        lane_id: "n".into(),
        ..Default::default()
    };
    view.apply_change(Change::PullRequest(pr.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let gates = view.lane_gates.clone();
    let prs = view.prs.clone();
    view.apply_change(Change::PullRequest(pr.clone()));
    view.apply_change(Change::PullRequest(v1::PullRequest {
        r#ref: r("pull_request", "p", 0),
        lane_id: "n".into(),
        ..pr
    }));
    assert!(Arc::ptr_eq(&prs, &view.prs));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));

    let mut imports = StoreSnapshot::default();
    imports
        .apply_import_manifest(import_manifest("im-1"))
        .unwrap();
    imports
        .apply_import_manifest(import_manifest("im-2"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-1", "im-1"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-2", "im-2"))
        .unwrap();
    let items = imports.import_items.clone();
    imports.apply_change(deleted("import_manifest", "im-1"));
    assert!(!Arc::ptr_eq(&items, &imports.import_items));
    assert!(imports.import_manifests.contains_key("im-2"));
    assert!(!imports.import_manifests.contains_key("im-1"));
    assert!(imports.import_items.contains_key("ii-2"));
    assert!(!imports.import_items.contains_key("ii-1"));
    assert_eq!(imports.import_items.len(), 1);
}

#[test]
fn fix_f722_per_pr_and_global_guide_staleness() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut guides = StoreSnapshot::default();
    guides
        .apply_pr_guide_entry(guide_entry("g1", "pr-1", 0))
        .unwrap();
    guides
        .apply_pr_guide_entry(guide_entry("g2", "pr-2", 0))
        .unwrap();
    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: "guide-pr-1-0000".into(),
            ..Default::default()
        }))
        .unwrap();
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(!guides.is_pr_guide_stale("pr-2"));
    assert!(!guides.stale.contains("guides"));

    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g1", "pr-1", 0)])
        .unwrap();
    assert!(!guides.is_pr_guide_stale("pr-1"));
    assert!(!guides.is_pr_guide_stale("pr-2"), "other PRs stay unstale");
    assert!(!guides.stale.contains("guides"));

    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: "guide-pr-2-0000".into(),
            ..Default::default()
        }))
        .unwrap();
    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g1", "pr-1", 0)])
        .unwrap();
    assert!(
        guides.is_pr_guide_stale("pr-2"),
        "pr-2 staleness survives pr-1 refresh"
    );

    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: String::new(),
            ..Default::default()
        }))
        .unwrap();
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(guides.is_pr_guide_stale("pr-2"));
    assert!(guides.stale.contains("guides"));
    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g1", "pr-1", 0)])
        .unwrap();
    assert!(guides.stale.contains("guides"));
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(guides.is_pr_guide_stale("pr-2"));
}

#[test]
fn fix_f723_account_source_status_joins_only_exact_harness_and_id() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", "claude", 1, 0))
        .unwrap();
    assert_eq!(view.account_source_status("a").unwrap().in_cooldown, None);

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "upstream-a", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = view.account_source_status("a").unwrap();
    assert!(
        status.account.is_none(),
        "unqualified upstream identity does not join"
    );
    assert_eq!(status.in_cooldown, None);

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "a", 1),
        harness_key: "codex".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = view.account_source_status("a").unwrap();
    assert!(
        status.account.is_none(),
        "mismatched harness_key does not join"
    );
    assert_eq!(status.in_cooldown, None);

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "a", 2),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    }));
    assert_eq!(
        view.account_source_status("a").unwrap().in_cooldown,
        Some(false)
    );

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-a", 1),
        harness_key: "claude".into(),
        pending_status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = view.account_source_status("a").unwrap();
    assert_eq!(
        status.account.unwrap().r#ref.as_ref().unwrap().id,
        "a",
        "exact source_id beats scoped account key"
    );
    assert_eq!(status.in_cooldown, Some(false));

    let mut scoped = StoreSnapshot::default();
    scoped
        .apply_account_source(account_source("b", "claude", 1, 0))
        .unwrap();
    scoped.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-b", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = scoped.account_source_status("b").unwrap();
    assert!(status.account.is_some());
    assert_eq!(status.in_cooldown, Some(true));
}

#[test]
fn fix_f727_decision_only_design_artifact_is_admitted_with_gate_revision() {
    use akort_client::{ClientError, StoreSnapshot};

    for state in [v1::DesignGateState::Waived, v1::DesignGateState::Revise] {
        let mut view = StoreSnapshot::default();
        let carrier = v1::DesignArtifact {
            r#ref: r("design_artifact", "n@3", 3),
            node_id: "n".into(),
            source: None,
            content_digest: String::new(),
            revision: 3,
            ..Default::default()
        };
        let mut gate = design_gate("n", Some(carrier.clone()));
        gate.state = Some(state as i32);
        view.apply_design_gate(gate.clone()).unwrap();
        let stored = view.design_gate("n").expect("gate admitted");
        assert_eq!(stored, &gate);
        assert_eq!(stored.artifact.as_ref().unwrap().revision, 3);
        assert!(
            view.design_artifacts.is_empty(),
            "sourceless carrier never caches as a design artifact"
        );
        assert!(matches!(
            view.apply_design_artifact(carrier),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(view.design_artifacts.is_empty());
    }

    let mut pending = StoreSnapshot::default();
    let pending_carrier = v1::DesignArtifact {
        r#ref: r("design_artifact", "n@3", 3),
        node_id: "n".into(),
        source: None,
        content_digest: String::new(),
        revision: 3,
        ..Default::default()
    };
    assert!(matches!(
        pending.apply_design_gate(design_gate("n", Some(pending_carrier))),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(pending.design_gates.is_empty() && pending.design_artifacts.is_empty());
}

#[test]
fn fix_f728_model_approval_without_primary_model_is_admitted_and_opened() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let valid = v1::ModelApprovalBinding {
        route_spec: "claude/opus".into(),
        selected_model: "opus".into(),
        reasoning_effort: "high".into(),
        account_id: "acct".into(),
        account_generation: 1,
        policy_revision: 1,
        role_key: "implementer".into(),
    };
    let request = v1::OwnerRequest {
        r#ref: r("owner_request", "req-model", 1),
        source_id: "src-impl".into(),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: "implementer".into(),
                primary_model: String::new(),
                binding: Some(valid),
            },
        )),
        ..Default::default()
    };
    let mut view = StoreSnapshot::default();
    view.try_apply_change(Change::OwnerRequest(request))
        .unwrap();
    let open = view.open_model_approvals();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].0.r#ref.as_ref().unwrap().id, "req-model");
    assert_eq!(open[0].1.role_key, "implementer");
    assert!(open[0].1.primary_model.is_empty());
    assert_eq!(view.rejected_malformed_events, 0);
}

#[test]
fn fix_f716_reserved_test_id_capacity_is_budgeted_and_rejected() {
    use akort_client::{
        ClientError, MAX_PR_GUIDE_ENTRY_ROW_BYTES, StoreSnapshot, estimate_pr_guide_entry_row_bytes,
    };

    let witness = |ids: Vec<String>| v1::RedBeforeGreen {
        test_command: "cargo test".into(),
        test_ids: ids,
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        red_excerpt: String::new(),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d".repeat(64),
        green_excerpt: String::new(),
    };
    for ids in [Vec::with_capacity(5_000), {
        let mut ids = Vec::with_capacity(5_000);
        ids.push("t".into());
        ids
    }] {
        let entry = v1::GuideEntry {
            r#ref: r("guide_entry", "e", 1),
            pr_id: "pr".into(),
            title: "Witness".into(),
            red_before_green: Some(witness(ids)),
            ..Default::default()
        };
        assert!(
            estimate_pr_guide_entry_row_bytes(&entry) > MAX_PR_GUIDE_ENTRY_ROW_BYTES,
            "reserved Vec<String> capacity alone exceeds the row budget"
        );
        let mut view = StoreSnapshot::default();
        assert!(matches!(
            view.apply_pr_guide_entry(entry),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(view.pr_guides.is_empty());
    }
}

#[test]
fn fix_f717_missing_grantee_kind_is_refused_without_touching_grants() {
    use akort_client::{ClientError, StoreSnapshot};

    let mut view = StoreSnapshot::default();
    view.apply_thread_read_grant(read_grant("g-ok", "th", "agent", 1))
        .unwrap();
    let before = arc_fingerprint(&view);
    let mut missing = read_grant("g-missing", "th", "agent", 1);
    missing.grantee_kind = None;
    assert!(matches!(
        view.apply_thread_read_grant(missing),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    assert_eq!(view.thread_read_grants.len(), 1);
    assert!(view.thread_read_grants.contains_key("g-ok"));
}

#[test]
fn fix_f718_manifest_cascade_and_request_eviction_keep_siblings_and_resolved_order() {
    use akort_client::v1::event::Change;
    use akort_client::{MAX_REQUESTS_RESIDENCY, StoreSnapshot};

    let mut imports = StoreSnapshot::default();
    for manifest in ["m1", "m2"] {
        imports
            .apply_import_manifest(import_manifest(manifest))
            .unwrap();
    }
    for (item, manifest) in [
        ("m1-a", "m1"),
        ("m1-b", "m1"),
        ("m2-a", "m2"),
        ("m2-b", "m2"),
    ] {
        imports
            .apply_import_item(import_item(item, manifest))
            .unwrap();
    }
    let manifests = imports.import_manifests.clone();
    let m2_before = imports
        .import_items_for_manifest("m2")
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    imports.apply_change(deleted("import_manifest", "m1"));
    assert!(!Arc::ptr_eq(&manifests, &imports.import_manifests));
    assert!(imports.import_manifests.contains_key("m2"));
    assert!(!imports.import_manifests.contains_key("m1"));
    assert_eq!(
        imports.import_items_for_manifest("m1").len(),
        0,
        "m1's indexed children are removed"
    );
    let m2_after = imports
        .import_items_for_manifest("m2")
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(m2_after, m2_before, "m2's items survive intact");
    assert_eq!(imports.import_items.len(), 2);
    assert!(imports.import_items.contains_key("m2-a"));
    assert!(imports.import_items.contains_key("m2-b"));
    assert!(!imports.import_items.contains_key("m1-a"));
    assert!(!imports.import_items.contains_key("m1-b"));

    let mut requests = StoreSnapshot::default();
    let request = |id: &str, resolved: bool| v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        resolution: resolved.then(Default::default),
        ..Default::default()
    };
    for i in 0..MAX_REQUESTS_RESIDENCY {
        requests.apply_change(Change::OwnerRequest(request(
            &format!("r{i:05}"),
            i % 100 == 50,
        )));
    }
    requests.apply_change(Change::OwnerRequest(request("z0", true)));
    assert_eq!(requests.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(
        !requests.requests.contains_key("r00050"),
        "lowest resolved request is evicted before open ones"
    );
    assert!(requests.requests.contains_key("r00000"));
    assert!(requests.requests.contains_key("z0"));
    requests.apply_change(Change::OwnerRequest(request("z1", false)));
    assert_eq!(requests.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(!requests.requests.contains_key("r00150"));
    assert!(requests.requests.contains_key("z0"));
    assert!(requests.requests.contains_key("z1"));
}
