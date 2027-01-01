use std::sync::Arc;

use chrono::Utc;
use tokio::sync::Notify;

use super::test_support::agent;
use super::*;
use crate::state::DaemonState;
use crate::storage::{EventPage, OpenOptions, Store, read_events, run_detached};
use crate::test_support::TempDir;

#[test]
fn the_lowest_agent_wins_a_shared_thread_and_its_successor_follows() {
    let mut table = IndexedAgentTable::default();
    for id in ["m", "z", "a"] {
        table.insert(id.into(), agent(id, "shared"));
    }
    assert_eq!(table.on_thread("shared"), Some("a"));
    table.insert("a".into(), agent("a", ""));
    assert_eq!(table.on_thread("shared"), Some("m"));
    assert_eq!(table.on_thread(""), Some("a"));
    table.remove("m");
    assert_eq!(table.on_thread("shared"), Some("z"));
    table.remove("z");
    assert_eq!(table.on_thread("shared"), None);
    assert_eq!(table.by_thread.len(), 1, "no empty bucket stays");
}

#[test]
fn create_writes_run_fields_before_the_public_row() {
    let dir = TempDir::new("agent-create");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir.0,
            environment_id: Some("env-create"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |writer| {
            writer
                .internal(|tx| {
                    tx.put(v1::Mission {
                        r#ref: Some(tx.make_ref("missions", "mission-1", 1)),
                        project_id: "proj-1".into(),
                        root_id: "agent-1".into(),
                        ..Default::default()
                    });
                    create(
                        tx,
                        agent("agent-1", "thread-1"),
                        NewAgentRun {
                            mission_id: "mission-1".into(),
                            turn_id: "turn-agent-1-1".into(),
                            settled: true,
                            ..Default::default()
                        },
                    );
                    Ok::<(), crate::error::Rejection>(())
                })?
                .expect("accepted");
            Ok(())
        },
    )
    .expect("open store");

    let head = store.head();
    let page = store
        .read_sql_blocking(|sql| read_events(sql, &store.env, &store.epoch, 0, head, 16))
        .expect("read events");
    let EventPage::Events(events) = page else {
        panic!("expected events, not pruned");
    };
    let (_, _, scope) = events
        .iter()
        .find(|(_, event, _)| matches!(event.change, Some(v1::event::Change::Agent(_))))
        .expect("agent event");
    assert_eq!(scope.mission_id.as_deref(), Some("mission-1"));
    assert_eq!(scope.project_id.as_deref(), Some("proj-1"));
    store.shutdown();
}

#[test]
fn meta_maps_every_field() {
    let checkout = AgentCheckout {
        path: "/wt/a".into(),
        ..Default::default()
    };
    let spawn_route = SpawnRoute {
        pool_hint: Some("pool-a".into()),
    };
    let run = NewAgentRun {
        mission_id: "m-1".into(),
        turn_id: "turn-agent-1-1".into(),
        settled: true,
        ordinal: 7,
        policy_id: Some("pol-1".into()),
        route_ordinal: 3,
        owned_files: vec!["a.rs".into()],
        spawn_route: Some(spawn_route.clone()),
        checkout: Some(checkout.clone()),
        checkout_from: Some("agent-parent".into()),
    };
    let expected = AgentMeta {
        mission_id: "m-1".into(),
        turn_id: "turn-agent-1-1".into(),
        turn_settled: true,
        ordinal: 7,
        policy_id: Some("pol-1".into()),
        route_ordinal: 3,
        owned_files: vec!["a.rs".into()],
        spawn_route: Some(spawn_route),
        checkout: Some(checkout),
        checkout_from: Some("agent-parent".into()),
        ..Default::default()
    };

    let mut state = DaemonState::default();
    run_detached(&mut state, "env", Utc::now(), |tx| {
        create(tx, agent("agent-1", "thread-agent-1"), run);
        assert_eq!(tx.internal_ref().agents.get("agent-1"), Some(&expected));
        assert!(tx.get::<v1::Agent>("agent-1").is_some());
        Ok(())
    })
    .expect("no storage error")
    .expect("accepted");
}
