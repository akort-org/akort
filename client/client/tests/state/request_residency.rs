//! Owner requests nobody answered stay in the store whatever their number; only resolved ones are evicted.

use std::cell::RefCell;

use akort_client::v1::event::Change;
use akort_client::{MAX_REQUESTS_RESIDENCY as CAP, StoreSnapshot, v1};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::{DefaultGuard, NoSubscriber};
use tracing::{Dispatch, Event, Level, Metadata, Subscriber};

const OVER_CAP: &str = "unanswered owner requests exceed the residency cap; all are kept";
const EVICTED: &str = "resolved owner request evicted at the residency cap";
const NO_ID: &str = "owner request without an id dropped";

thread_local! {
    static LOG: RefCell<Vec<(Level, String)>> = const { RefCell::new(Vec::new()) };
}

/// Records every event on the thread that emitted it, so parallel tests never see each other's.
struct ThreadLog;

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for ThreadLog {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        LOG.with_borrow_mut(|log| log.push((*event.metadata().level(), message.0)));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// Keeps the thread-local subscriber active until dropped.
struct Recording {
    _default: DefaultGuard,
    _second: Dispatch,
}

/// An empty store on a thread whose diagnostics are recorded until the guard drops.
fn store() -> (StoreSnapshot, Recording) {
    LOG.with_borrow_mut(Vec::clear);
    let recording = Recording {
        _default: tracing::subscriber::set_default(ThreadLog),
        // While only one dispatcher exists, a parallel test's thread without it would mute these callsites for all.
        _second: Dispatch::new(NoSubscriber::default()),
    };
    (StoreSnapshot::default(), recording)
}

fn logged(level: Level, message: &str) -> usize {
    LOG.with_borrow(|log| {
        log.iter()
            .filter(|(at, text)| *at == level && text == message)
            .count()
    })
}

fn put(view: &mut StoreSnapshot, id: &str, revision: u64, resolved: bool) {
    view.apply_change(Change::OwnerRequest(v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            kind: "owner_request".into(),
            id: id.into(),
            revision,
            environment_id: String::new(),
        }),
        resolution: resolved.then(Default::default),
        ..Default::default()
    }));
}

fn key(index: usize) -> String {
    format!("r{index:05}")
}

fn filled(rows: usize, resolved: impl Fn(usize) -> bool) -> (StoreSnapshot, Recording) {
    let (mut view, recording) = store();
    for i in 0..rows {
        put(&mut view, &key(i), 1, resolved(i));
    }
    (view, recording)
}

#[test]
fn unanswered_requests_above_the_cap_are_all_kept_with_one_warning() {
    let (view, _log) = filled(CAP + 500, |_| false);
    assert_eq!(view.requests.len(), CAP + 500);
    assert!((0..CAP + 500).all(|i| view.requests.contains_key(&key(i))));
    assert_eq!(view.open_requests().len(), CAP + 500);
    assert_eq!(logged(Level::WARN, OVER_CAP), 1);
    assert_eq!(logged(Level::DEBUG, EVICTED), 0);
}

#[test]
fn only_resolved_requests_are_evicted_lowest_key_first() {
    let (mut view, _log) = filled(CAP, |i| i % 2 == 1);
    for i in CAP..CAP + 100 {
        put(&mut view, &key(i), 1, false);
    }
    assert_eq!(view.requests.len(), CAP);
    assert_eq!(view.open_requests().len(), CAP / 2 + 100);
    let evicted: Vec<usize> = (0..CAP + 100)
        .filter(|i| !view.requests.contains_key(&key(*i)))
        .collect();
    let lowest_resolved: Vec<usize> = (0..100).map(|n| 2 * n + 1).collect();
    assert_eq!(evicted, lowest_resolved);
    assert_eq!(logged(Level::DEBUG, EVICTED), 100);
    assert_eq!(logged(Level::WARN, OVER_CAP), 0);
}

#[test]
fn late_answers_shrink_the_store_back_to_the_cap() {
    let (mut view, _log) = filled(CAP + 500, |_| false);
    put(&mut view, &key(700), 2, true);
    assert!(
        view.requests[&key(700)].resolution.is_some(),
        "the answer just written stays readable"
    );
    assert_eq!(view.requests.len(), CAP + 500);
    put(&mut view, &key(3), 2, true);
    assert!(!view.requests.contains_key(&key(700)));
    assert_eq!(view.requests.len(), CAP + 499);
    for i in 800..CAP + 500 {
        put(&mut view, &key(i), 2, true);
    }
    assert_eq!(view.requests.len(), CAP);
    assert_eq!(view.open_requests().len(), 798);
    assert_eq!(logged(Level::DEBUG, EVICTED), 500);
}

#[test]
fn a_resolved_row_written_when_all_others_are_unanswered_waits_for_the_next_write() {
    let (mut view, _log) = filled(CAP, |_| false);
    put(&mut view, "a", 1, true);
    assert_eq!(view.requests.len(), CAP + 1);
    assert!(view.requests.contains_key("a"));
    assert_eq!(logged(Level::WARN, OVER_CAP), 0);
    put(&mut view, "z", 1, false);
    assert!(!view.requests.contains_key("a"));
    assert_eq!(view.open_requests().len(), CAP + 1);
    assert_eq!(logged(Level::WARN, OVER_CAP), 1);
}

#[test]
fn a_reopened_request_is_protected_again() {
    let (mut view, _log) = filled(CAP, |i| i < 2);
    put(&mut view, &key(0), 2, false);
    for i in CAP..CAP + 10 {
        put(&mut view, &key(i), 1, false);
    }
    assert!(view.requests[&key(0)].resolution.is_none());
    assert!(!view.requests.contains_key(&key(1)));
    assert_eq!(view.open_requests().len(), CAP + 9);
}

#[test]
fn every_upward_crossing_warns_once() {
    let (mut view, _log) = filled(CAP + 1, |_| false);
    assert_eq!(logged(Level::WARN, OVER_CAP), 1);
    put(&mut view, &key(5), 2, true);
    put(&mut view, &key(6), 2, true);
    assert_eq!(logged(Level::WARN, OVER_CAP), 1);
    put(&mut view, &key(6), 3, false);
    assert_eq!(logged(Level::WARN, OVER_CAP), 1, "back at the cap");
    put(&mut view, "z0", 1, false);
    put(&mut view, "z1", 1, false);
    put(&mut view, "z1", 1, false);
    assert_eq!(logged(Level::WARN, OVER_CAP), 2);
}

#[test]
fn a_request_without_an_id_is_refused_loudly() {
    let (mut view, _log) = store();
    put(&mut view, "", 1, false);
    assert!(view.requests.is_empty());
    assert_eq!(logged(Level::WARN, NO_ID), 1);
}
