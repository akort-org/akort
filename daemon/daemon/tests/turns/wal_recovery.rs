use crate::common;
use akort_daemon::fixture::{ATLAS_AGENT_COUNT, ids};
use akort_daemon::v1;
use akort_daemon::{AkortDaemon, DaemonConfig, DaemonError};
use common::*;

const ENV: &str = "env-wal";

fn create_project(daemon_env: &str, request_id: &str) -> v1::CreateProjectRequest {
    v1::CreateProjectRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.to_owned(),
            target: Some(target(daemon_env)),
            expected_revision: 0,
            device_id: "desktop-local".into(),
        }),
        workspace_ref: Some(v1::Ref {
            kind: "workspaces".into(),
            id: "atlas".into(),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn receipts_events_and_projection_survive_restart() {
    let dir = TestDir::new("wal");
    let clock = clock();
    let daemon = open_plain(&dir, ENV, clock.clone());
    let epoch = daemon.stream_epoch().to_owned();
    let mode: String = rusqlite::Connection::open(daemon.database_path())
        .and_then(|c| c.query_row("PRAGMA journal_mode", [], |row| row.get(0)))
        .expect("journal mode");
    assert_eq!(mode.to_lowercase(), "wal");

    let project_rid = rid();
    let project = daemon
        .submit(&owner(), create_project(ENV, &project_rid))
        .await
        .expect("create project");
    assert_accepted(&project);
    let project_id = project.result.clone().expect("project ref").id;

    let mission_rid = rid();
    let mission_request = v1::CreateMissionRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: mission_rid.clone(),
            target: Some(v1::Target {
                project_id: Some(project_id.clone()),
                ..target(ENV)
            }),
            expected_revision: 0,
            device_id: "desktop-local".into(),
        }),
        title: Some("Live courier tracking".into()),
        stages_ref: None,
        runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
        interaction_mode: Some(v1::InteractionMode::Default as i32),
        worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
        ..Default::default()
    };
    let mission = daemon
        .submit(&owner(), mission_request)
        .await
        .expect("mission");
    assert_accepted(&mission);
    let mission_id = mission.result.clone().expect("mission ref").id;
    let root_id = daemon.read(|s| {
        s.get::<v1::Mission>(&mission_id)
            .map(|m| m.root_id.clone())
            .expect("mission")
    });

    let queue_rid = rid();
    let queue_request = v1::QueueRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: queue_rid.clone(),
            target: Some(v1::Target {
                entity_id: Some(root_id.clone()),
                ..target(ENV)
            }),
            expected_revision: 0,
            device_id: "desktop-local".into(),
        }),
        message_ref: Some(v1::Ref {
            kind: "messages".into(),
            id: "Check the offline state too.".into(),
            ..Default::default()
        }),
    };
    let queued = daemon
        .submit(&owner(), queue_request.clone())
        .await
        .expect("queue");
    assert_accepted(&queued);
    let head_before = daemon.head();
    assert_eq!(
        queued.committed_at.as_ref().map(|c| c.cursor),
        Some(head_before)
    );
    let events_before = count(&daemon, "SELECT COUNT(*) FROM event_log");
    let receipts_before = count(&daemon, "SELECT COUNT(*) FROM receipts");
    shutdown(daemon);

    let daemon = open_plain(&dir, ENV, clock.clone());
    assert_eq!(
        daemon.stream_epoch(),
        epoch,
        "restart preserves the stream epoch"
    );
    assert_eq!(
        daemon.head(),
        head_before,
        "restart preserves the cursor chain"
    );
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM event_log"),
        events_before
    );
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM receipts"),
        receipts_before
    );
    let queue_items = daemon.read(|s| s.tables.queue_items.len());
    assert_eq!(queue_items, 1);
    assert!(daemon.read(|s| s.get::<v1::Mission>(&mission_id).is_some()));

    // A lost reply: the identical request replays the durable receipt without a second effect.
    let replay = daemon
        .submit(&owner(), queue_request.clone())
        .await
        .expect("replay");
    assert_eq!(replay, queued);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), 1);
    assert_eq!(daemon.head(), head_before, "replay commits nothing");

    // Changed payload under the same request ID conflicts instead of applying.
    let mut changed = queue_request.clone();
    changed.message_ref.as_mut().expect("message").id = "different".into();
    let conflict = daemon.submit(&owner(), changed).await.expect("conflict");
    assert_rejected(&conflict, v1::IssueCode::IdempotencyConflict);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), 1);

    let lookup = daemon
        .get_receipt(
            &owner(),
            v1::ReceiptQuery {
                environment_id: ENV.into(),
                device_id: "desktop-local".into(),
                client_request_id: queue_rid.clone(),
            },
        )
        .await
        .expect("lookup");
    assert_eq!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(queued.clone()))
    );
    let absent = daemon
        .get_receipt(
            &owner(),
            v1::ReceiptQuery {
                environment_id: ENV.into(),
                device_id: "desktop-local".into(),
                client_request_id: rid(),
            },
        )
        .await
        .expect("absent lookup");
    assert!(matches!(
        absent.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));

    // Ordered event replay from the durable log, including the receipt event at its cursor.
    let env = ENV.to_owned();
    let epoch_copy = epoch.clone();
    let events = daemon
        .query_ledger(move |conn| {
            akort_daemon::storage::read_events(conn, &env, &epoch_copy, 0, u64::MAX >> 1, 10_000)
        })
        .await
        .expect("replay events");
    let akort_daemon::storage::EventPage::Events(events) = events else {
        panic!("nothing was pruned: {events:?}");
    };
    assert_eq!(events.len() as i64, events_before);
    assert!(
        events.windows(2).all(|pair| pair[0].0 + 1 == pair[1].0),
        "dense monotonic cursors"
    );
    assert!(
        events.iter().all(|(_, _, scope)| scope.is_some()),
        "every event persists its scope"
    );
    let (last_cursor, last, _) = events.last().expect("events");
    assert_eq!(*last_cursor, head_before);
    assert!(matches!(
        last.change,
        Some(v1::event::Change::Receipt(ref receipt)) if receipt.client_request_id == queue_rid
    ));

    // A new command after restart continues the same chain.
    let next = daemon
        .submit(&owner(), create_project(ENV, &rid()))
        .await
        .expect("next");
    assert!(next.committed_at.expect("cursor").cursor > head_before);
    shutdown(daemon);

    // Machine identity is bound to the state directory.
    let mismatch =
        AkortDaemon::open(DaemonConfig::new(dir.path()).with_environment("env-other", "Other"));
    assert!(matches!(
        mismatch,
        Err(DaemonError::IdentityMismatch { .. })
    ));
}

#[tokio::test]
async fn atlas_seed_is_durable_and_applied_once() {
    let dir = TestDir::new("seed");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());
    let counts = daemon.read(|s| s.agent_counts(ids::MISSION_LIVE));
    let total = counts.running
        + counts.waiting
        + counts.needs_you
        + counts.queued
        + counts.done
        + counts.failed
        + counts.stopped;
    assert_eq!(total as usize, ATLAS_AGENT_COUNT);
    assert_eq!(
        (
            counts.running,
            counts.waiting,
            counts.needs_you,
            counts.queued
        ),
        (18, 6, 1, 1)
    );
    let head = daemon.head();
    let archived = count(&daemon, "SELECT COUNT(*) FROM archived_plan_nodes");
    assert_eq!(archived, 18);
    shutdown(daemon);

    let daemon = open_seeded(&dir, clock);
    assert_eq!(daemon.head(), head, "second open does not reseed");
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM archived_plan_nodes"),
        18
    );
    let state = akort_daemon::fixture::seeded_atlas_state().expect("detached seed");
    let detached = state.agent_counts(ids::MISSION_LIVE);
    assert_eq!(detached, daemon.read(|s| s.agent_counts(ids::MISSION_LIVE)));
    assert_eq!(state.tables.harnesses.len(), 17);
    shutdown(daemon);
}
