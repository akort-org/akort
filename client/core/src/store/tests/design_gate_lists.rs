//! A list of design gates is published whole and current, or not at all.

use std::pin::pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};

use parking_lot::Mutex;
use prost::Message;

use super::design::decision_only_gate;
use super::helpers::{reference, seed};
use super::scripted::ScriptedClient;
use crate::client::Rpc;
use crate::outbox::DeviceScope;
use crate::store::{AkortStore, DesignGateNeed, DesignGatesRead, MAX_DESIGN_GATES};
use crate::v1::event::Change;
use crate::{ClientError, v1};

const MISSION: &str = "m";
const CURRENT: DesignGatesRead = DesignGatesRead {
    cut: false,
    stale: false,
};

pub(super) fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    }
}

pub(super) fn need(mission_id: &str, block: Option<v1::DesignGateBlock>) -> DesignGateNeed {
    DesignGateNeed {
        mission_id: mission_id.into(),
        required: true,
        block,
        unverified: false,
        ui_scopes: vec!["ui/".into()],
        step_changed: false,
    }
}

fn gate(node_id: &str, state: v1::DesignGateState) -> v1::DesignGate {
    let mut gate = decision_only_gate(state);
    gate.target = Some(v1::Target {
        mission_id: Some(MISSION.into()),
        node_id: Some(node_id.into()),
        entity_id: Some(node_id.into()),
        ..Default::default()
    });
    if let Some(artifact) = &mut gate.artifact {
        artifact.node_id = node_id.into();
    }
    gate
}

fn row(node_id: &str) -> v1::DesignGateRow {
    v1::DesignGateRow {
        gate: Some(gate(node_id, v1::DesignGateState::Revise)),
        required: true,
        block: Some(v1::DesignGateBlock::ChangesRequested as i32),
        ui_scopes: vec!["ui/".into()],
        ..Default::default()
    }
}

fn page(ids: &[&str], next: &str) -> v1::ListDesignGatesResponse {
    v1::ListDesignGatesResponse {
        rows: ids.iter().map(|id| row(id)).collect(),
        page: Some(v1::PageInfo {
            next_page_token: next.into(),
            has_more: !next.is_empty(),
            total_count_hint: None,
        }),
        ..Default::default()
    }
}

/// Answers page `token` of list call number `call`, and may change the store before it does.
type Answer = dyn Fn(&AkortStore, usize, &str) -> Result<v1::ListDesignGatesResponse, ClientError>
    + Send
    + Sync;

struct Host {
    store: AkortStore,
    /// The page token of every list call.
    tokens: Arc<Mutex<Vec<String>>>,
}

impl Host {
    fn new(answer: Box<Answer>) -> Self {
        let own = Arc::new(OnceLock::<AkortStore>::new());
        let tokens = Arc::new(Mutex::new(Vec::new()));
        let (asked, seen) = (own.clone(), tokens.clone());
        let client = ScriptedClient(move |method: &str, body: Vec<u8>| match method {
            "list_design_gates" => {
                let request = v1::ListDesignGatesRequest::decode(body.as_slice()).unwrap();
                let window = request.window.unwrap();
                assert_eq!(window.target.unwrap().mission_id.as_deref(), Some(MISSION));
                let token = window.page.unwrap().page_token;
                let call = {
                    let mut tokens = seen.lock();
                    tokens.push(token.clone());
                    tokens.len()
                };
                answer(asked.get().unwrap(), call, &token).map(|page| page.encode_to_vec())
            }
            "get_design_gate" => Ok(gate("a", v1::DesignGateState::Waived).encode_to_vec()),
            _ => Ok(Vec::new()),
        });
        let store = AkortStore::new(Arc::new(client), scope());
        assert!(own.set(store.clone()).is_ok());
        Self { store, tokens }
    }

    fn needs(&self) -> Vec<String> {
        let snapshot = self.store.snapshot();
        snapshot.design_gate_needs.keys().cloned().collect()
    }

    fn tokens(&self) -> Vec<String> {
        self.tokens.lock().clone()
    }
}

/// The scripted host answers at once, so one poll is the whole call.
fn finish<T>(call: Rpc<T>) -> Result<T, ClientError> {
    match pin!(call).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result,
        Poll::Pending => panic!("the scripted host answers at once"),
    }
}

fn change(store: &AkortStore, change: Change) {
    seed(store, |view| view.apply_change(change));
}

fn decide(store: &AkortStore) {
    let decision = reference("design_gate", "a", 0).unwrap();
    change(store, Change::Invalidated(decision));
}

fn keep_old_rows(store: &AkortStore) {
    seed(store, |view| {
        let needs = Arc::make_mut(&mut view.design_gate_needs);
        needs.insert("old".into(), need(MISSION, None));
        needs.insert("other".into(), need("m2", None));
    });
}

fn token_of_another_query() -> ClientError {
    ClientError::InvalidArgument("page_token belongs to another query".into())
}

#[test]
fn every_page_is_published_at_once_and_replaces_only_its_mission() {
    let host = Host::new(Box::new(|store, _, token| {
        assert!(!store.snapshot().design_gate_needs.contains_key("a"));
        Ok(match token {
            "" => page(&["a", "b"], "t"),
            _ => page(&["c"], ""),
        })
    }));
    keep_old_rows(&host.store);
    let before = host.store.snapshot().revision;
    assert_eq!(finish(host.store.design_gates(MISSION)), Ok(CURRENT));

    let snapshot = host.store.snapshot();
    assert_eq!(snapshot.revision, before + 1);
    assert_eq!(host.needs(), ["a", "b", "c", "other"]);
    let expected = need(MISSION, Some(v1::DesignGateBlock::ChangesRequested));
    assert_eq!(snapshot.design_gate_needs["a"], expected);
    assert!(snapshot.design_gate("c").is_some());
    assert_eq!(snapshot.design_gate_epoch, 0);
}

#[test]
fn a_refused_later_page_starts_the_read_over() {
    let host = Host::new(Box::new(|_, call, token| match (call, token) {
        (1, "") => Ok(page(&["a", "b"], "t1")),
        (2, "t1") => Err(token_of_another_query()),
        (3, "") => Ok(page(&["b"], "t2")),
        (4, "t2") => Ok(page(&["c"], "")),
        other => panic!("unexpected call {other:?}"),
    }));
    assert_eq!(finish(host.store.design_gates(MISSION)), Ok(CURRENT));
    assert_eq!(host.needs(), ["b", "c"]);
    assert_eq!(host.tokens(), ["", "t1", "", "t2"]);
}

#[test]
fn a_change_during_the_read_starts_it_over() {
    let host = Host::new(Box::new(|store, call, _| {
        if call == 1 {
            decide(store);
            return Ok(page(&["a"], ""));
        }
        Ok(page(&["b"], ""))
    }));
    assert_eq!(finish(host.store.design_gates(MISSION)), Ok(CURRENT));
    assert_eq!(host.needs(), ["b"]);
}

#[test]
fn a_change_during_every_attempt_keeps_the_old_rows() {
    let moved: Box<Answer> = Box::new(|store, _, _| {
        decide(store);
        Ok(page(&["a"], ""))
    });
    let refused: Box<Answer> = Box::new(|_, _, token| match token {
        "" => Ok(page(&["a"], "t")),
        _ => Err(token_of_another_query()),
    });
    for (answer, calls) in [(moved, 3), (refused, 6)] {
        let host = Host::new(answer);
        keep_old_rows(&host.store);
        let read = finish(host.store.design_gates(MISSION)).unwrap();
        assert!(read.stale);
        assert_eq!(host.needs(), ["old", "other"]);
        assert!(host.store.snapshot().design_gate("a").is_none());
        assert_eq!(host.tokens().len(), calls);
    }
}

#[test]
fn an_unrelated_event_does_not_start_the_read_over() {
    let host = Host::new(Box::new(|store, _, token| {
        let row = v1::TranscriptItem {
            r#ref: reference("transcript", "row", 1),
            thread_id: "t".into(),
            ..Default::default()
        };
        change(store, Change::TranscriptItem(row));
        Ok(page(&["a"], if token.is_empty() { "t" } else { "" }))
    }));
    assert_eq!(finish(host.store.design_gates(MISSION)), Ok(CURRENT));
    assert_eq!(host.tokens(), ["", "t"]);
}

#[test]
fn an_error_ends_the_read_and_keeps_the_old_rows() {
    let first: Box<Answer> = Box::new(|_, _, _| Err(token_of_another_query()));
    let later: Box<Answer> = Box::new(|_, _, token| match token {
        "" => Ok(page(&["a"], "t")),
        _ => Err(ClientError::Transport("down".into())),
    });
    for (answer, calls) in [(first, 1), (later, 2)] {
        let host = Host::new(answer);
        keep_old_rows(&host.store);
        assert!(finish(host.store.design_gates(MISSION)).is_err());
        assert_eq!(host.needs(), ["old", "other"]);
        assert_eq!(host.tokens().len(), calls);
    }
    let host = Host::new(Box::new(|_, _, _| panic!("not asked")));
    assert!(finish(host.store.design_gates("")).is_err());
}

#[test]
fn an_older_list_leaves_a_newer_single_read_alone() {
    let host = Host::new(Box::new(|store, _, _| {
        finish(store.design_gate("a")).unwrap();
        Ok(page(&["a", "b"], ""))
    }));
    assert_eq!(finish(host.store.design_gates(MISSION)), Ok(CURRENT));
    let snapshot = host.store.snapshot();
    let state = |id: &str| snapshot.design_gate(id).unwrap().state();
    assert_eq!(state("a"), v1::DesignGateState::Waived);
    assert_eq!(state("b"), v1::DesignGateState::Revise);
    assert_eq!(
        host.needs(),
        ["a", "b"],
        "a step never drops out of the list"
    );
}

#[test]
fn an_older_single_read_leaves_a_newer_list_alone() {
    let own = Arc::new(OnceLock::<AkortStore>::new());
    let asked = own.clone();
    let client = ScriptedClient(move |method: &str, _: Vec<u8>| match method {
        "get_design_gate" => {
            finish(asked.get().unwrap().design_gates(MISSION)).unwrap();
            Ok(gate("a", v1::DesignGateState::Waived).encode_to_vec())
        }
        _ => Ok(page(&["a"], "").encode_to_vec()),
    });
    let store = AkortStore::new(Arc::new(client), scope());
    assert!(own.set(store.clone()).is_ok());
    finish(store.design_gate("a")).unwrap();
    let snapshot = store.snapshot();
    let state = snapshot.design_gate("a").unwrap().state();
    assert_eq!(state, v1::DesignGateState::Revise);
}

#[test]
fn a_list_above_the_cap_or_with_a_malformed_row_is_reported_cut() {
    let ids: Vec<String> = (0..=MAX_DESIGN_GATES).map(|n| format!("n{n:04}")).collect();
    let host = Host::new(Box::new(move |_, _, _| {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        Ok(page(&ids, ""))
    }));
    seed(&host.store, |view| {
        view.apply_design_gate(gate("z", v1::DesignGateState::Waived))
            .unwrap();
    });
    let read = finish(host.store.design_gates(MISSION)).unwrap();
    assert!(read.cut && !read.stale);
    let snapshot = host.store.snapshot();
    assert_eq!(snapshot.design_gate_needs.len(), MAX_DESIGN_GATES);
    let has_gate = |id: &String| snapshot.design_gate(id).is_some();
    assert!(snapshot.design_gate_needs.keys().all(has_gate));

    let host = Host::new(Box::new(|_, _, _| {
        let mut listed = page(&["a", "b", "c"], "");
        listed.rows[0].block = Some(99);
        listed.rows[1].gate = None;
        Ok(listed)
    }));
    assert!(finish(host.store.design_gates(MISSION)).unwrap().cut);
    assert_eq!(host.needs(), ["c"]);
    assert_eq!(host.store.snapshot().rejected_malformed_events, 2);
}
