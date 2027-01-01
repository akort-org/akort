//! What raises `design_gate_epoch`, on live changes and on snapshot loads.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use prost::Message;

use super::design_gate_lists::{need, scope};
use super::helpers::{reference, test_state};
use super::scripted::ScriptedClient;
use crate::store::{AkortStore, StoreSnapshot};
use crate::sync::{Collection, InterestPhase, InterestSpec};
use crate::v1;
use crate::v1::event::Change;

const PLAN: &str = "plan";

fn node(id: &str, revision: u64) -> v1::PlanNode {
    v1::PlanNode {
        id: id.into(),
        revision,
        structural_revision: 1,
        owner: "agent-1".into(),
        ..Default::default()
    }
}

fn project(revision: u64, name: &str) -> v1::Project {
    v1::Project {
        r#ref: reference("projects", "p", revision),
        name: name.into(),
        ..Default::default()
    }
}

fn agent(revision: u64, title: &str) -> v1::Agent {
    v1::Agent {
        r#ref: reference("agents", "agent-1", revision),
        title: title.into(),
        ..Default::default()
    }
}

fn lock(path: &str) -> v1::FileLock {
    v1::FileLock {
        r#ref: reference("file_locks", path, 1),
        repo_id: "repo".into(),
        canonical_path: path.into(),
        holder_lane_id: "n".into(),
        ..Default::default()
    }
}

fn named(kind: &str, id: &str) -> v1::Ref {
    reference(kind, id, 0).unwrap()
}

/// Whether `change` raises the epoch of `view`.
fn raises(view: &mut StoreSnapshot, change: Change) -> bool {
    let before = view.design_gate_epoch;
    view.apply_change(change);
    view.design_gate_epoch > before
}

#[test]
fn a_lock_event_raises_the_epoch_and_leaves_no_stale_mark() {
    let mut view = StoreSnapshot::default();
    Arc::make_mut(&mut view.file_locks).insert("ui/a.rs".into(), lock("ui/a.rs"));
    for kind in ["file_lock", "file_locks"] {
        assert!(raises(&mut view, Change::Invalidated(named(kind, "x"))));
        assert!(raises(&mut view, Change::Deleted(named(kind, "ui/a.rs"))));
    }
    assert!(view.file_locks.is_empty());
    assert!(view.stale.is_empty());
}

#[test]
fn a_lock_event_still_drops_the_lane_gates() {
    let mut view = StoreSnapshot::default();
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), v1::LaneGate::default());
    view.apply_change(Change::Invalidated(named("file_locks", "x")));
    assert!(view.lane_gates.is_empty());
}

#[test]
fn a_decision_raises_the_epoch_and_leaves_no_stale_mark() {
    let mut view = StoreSnapshot::default();
    let decision = Change::Invalidated(named("design_gate", "n"));
    assert!(raises(&mut view, decision));
    assert!(view.stale.is_empty());
}

#[test]
fn a_changed_or_deleted_step_raises_the_epoch_and_a_repeated_one_does_not() {
    let mut view = StoreSnapshot::default();
    assert!(raises(&mut view, Change::PlanNode(node("n", 1))));
    assert!(!raises(&mut view, Change::PlanNode(node("n", 1))));
    let changes: [fn(&mut v1::PlanNode); 4] = [
        |node| node.structural_revision = 2,
        |node| node.kind = Some(v1::PlanNodeKind::Hotfix as i32),
        |node| node.owner = "agent-2".into(),
        // All that a finished step shows.
        |_| {},
    ];
    let mut current = node("n", 1);
    for change in changes {
        current.revision += 1;
        change(&mut current);
        assert!(raises(&mut view, Change::PlanNode(current.clone())));
        assert!(!raises(&mut view, Change::PlanNode(current.clone())));
    }
    assert!(!raises(&mut view, Change::PlanNode(node("n", 1))), "older");

    Arc::make_mut(&mut view.design_gate_needs).insert("n".into(), need("m", None));
    assert!(raises(&mut view, Change::Deleted(named("plan_nodes", "n"))));
    assert!(view.design_gate_needs.is_empty());
}

#[test]
fn only_an_agent_seen_for_the_first_time_raises_the_epoch() {
    let mut view = StoreSnapshot::default();
    assert!(raises(&mut view, Change::Agent(agent(1, "one"))));
    assert!(!raises(&mut view, Change::Agent(agent(2, "two"))));
}

#[test]
fn a_changed_project_raises_the_epoch_by_every_way_in() {
    let mut view = StoreSnapshot::default();
    assert!(raises(&mut view, Change::Project(project(1, "a"))));
    assert!(!raises(&mut view, Change::Project(project(1, "a"))));
    assert!(raises(&mut view, Change::Project(project(2, "b"))));

    let before = view.design_gate_epoch;
    view.apply_project(project(2, "b")).unwrap();
    assert_eq!(view.design_gate_epoch, before);
    view.apply_project(project(3, "c")).unwrap();
    assert_eq!(view.design_gate_epoch, before + 1);

    assert!(raises(&mut view, Change::Deleted(named("projects", "p"))));
    assert!(!raises(&mut view, Change::Deleted(named("projects", "p"))));
}

#[test]
fn streamed_text_and_unrelated_events_leave_the_epoch_alone() {
    let mut state = test_state();
    for revision in 1..=20 {
        let row = v1::TranscriptItem {
            r#ref: reference("transcript", "row", revision),
            thread_id: "t".into(),
            ..Default::default()
        };
        state.apply_event(v1::Event {
            change: Some(Change::TranscriptItem(row)),
            ..Default::default()
        });
    }
    for change in [
        Change::Mission(v1::Mission {
            r#ref: reference("missions", "m", 1),
            ..Default::default()
        }),
        Change::Edge(v1::Edge {
            r#ref: reference("edges", "e", 1),
            ..Default::default()
        }),
        Change::Invalidated(named("todos", "x")),
    ] {
        assert!(!raises(&mut state.view, change));
    }
    assert_eq!(state.view.design_gate_epoch, 0);
}

fn interest(id: &str, collection: Collection) -> InterestSpec {
    InterestSpec {
        interest_id: id.into(),
        collection,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    }
}

/// Loads `collection` anew, as after a time offline that the host cannot replay.
async fn load_collection(
    store: &AkortStore,
    id: &str,
    collection: Collection,
) -> Arc<StoreSnapshot> {
    let known = store.snapshot();
    let generations = known.interests.iter().map(|interest| interest.generation);
    let before = generations.max().unwrap_or(0);
    store.open_interest(interest(id, collection));
    let loaded = store.wait_for(move |view| {
        view.interests
            .iter()
            .any(|interest| interest.generation > before && interest.phase == InterestPhase::Live)
    });
    let in_time = tokio::time::timeout(Duration::from_secs(5), loaded).await;
    in_time.expect("the collection loads in time").unwrap()
}

#[tokio::test]
async fn a_plan_reload_raises_the_epoch_even_when_locks_are_unchanged() {
    let held = Arc::new(Mutex::new(vec![lock("ui/a.rs"), lock("ui/b.rs")]));
    let listed = held.clone();
    let client = ScriptedClient(move |method: &str, _: Vec<u8>| {
        if method != "list_file_locks" {
            return Ok(Vec::new());
        }
        let page = v1::ListFileLocksResponse {
            rows: listed.lock().clone(),
            ..Default::default()
        };
        Ok(page.encode_to_vec())
    });
    let store = AkortStore::new(Arc::new(client), scope());
    store.start();
    let first = load_collection(&store, PLAN, Collection::Plan).await;
    assert_eq!(first.file_locks.len(), 2);
    assert_eq!(first.design_gate_epoch, 1);

    let same = load_collection(&store, PLAN, Collection::Plan).await;
    assert_eq!(same.design_gate_epoch, first.design_gate_epoch + 1);

    held.lock().pop();
    let released = load_collection(&store, PLAN, Collection::Plan).await;
    assert_eq!(released.design_gate_epoch, same.design_gate_epoch + 1);
    let ids: Vec<&String> = released.file_locks.keys().collect();
    assert_eq!(ids, ["ui/a.rs"]);
    store.close();
}

#[tokio::test]
async fn an_all_reload_raises_the_epoch_even_when_nothing_changed() {
    let client = ScriptedClient(|method: &str, _: Vec<u8>| {
        if method == "list_account_sources" {
            let page = v1::ListAccountSourcesResponse {
                providers: vec![v1::ProviderDescriptor::default()],
                ..Default::default()
            };
            return Ok(page.encode_to_vec());
        }
        Ok(Vec::new())
    });
    let store = AkortStore::new(Arc::new(client), scope());
    store.start();

    let first = load_collection(&store, "all", Collection::All).await;
    assert_eq!(first.design_gate_epoch, 1);

    let same = load_collection(&store, "all", Collection::All).await;
    assert_eq!(same.design_gate_epoch, first.design_gate_epoch + 1);
    store.close();
}
