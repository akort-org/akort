//! The feed equals the host's table, whatever the host does while the journal loads.

pub(in crate::store) mod host;
mod rows;

use std::sync::Arc;

use host::{Host, LIMIT, Moment, event, open, quiet, settle};
use tokio::sync::oneshot;

use super::ACTIVITY_KIND;
use crate::store::{AkortStore, PendingCommand, PendingPhase, PendingPreview, StoreSnapshot};
use crate::sync::InterestPhase;
use crate::v1;
use crate::v1::event::Change;

const LOADING: [Moment; 3] = [Moment::BeforeRead, Moment::AfterRead, Moment::Installing];

fn assert_same(store: &AkortStore, host: &Host, case: &str) {
    let snapshot = store.snapshot();
    let feed = &snapshot.activity;
    let state = host.state();
    let shown: Vec<_> = feed.rows.values().collect();
    assert_eq!(shown, state.rows.values().collect::<Vec<_>>(), "{case}");
    assert_eq!(feed.evicted_through, state.floor, "{case}");
    assert!(!feed.load_failed, "{case}");
    assert_eq!(feed.refused, 0, "{case}");
}

fn phase(store: &AkortStore, interest: &str) -> InterestPhase {
    store.snapshot().interest(interest).unwrap().phase.clone()
}

#[tokio::test(start_paused = true)]
async fn a_load_equals_the_host_that_writes_and_evicts_meanwhile() {
    type Change = fn(&mut host::State);
    let changes: [(&str, Change); 4] = [
        ("write", |s| s.write(usize::MAX)),
        ("write and evict", |s| s.write(LIMIT)),
        ("evict several", |s| s.write(2)),
        ("remove the newest", |s| s.remove_newest()),
    ];
    for moment in LOADING {
        for (name, change) in changes {
            let host = Host::with_rows(LIMIT);
            host.at(moment, change);
            let store = open(&host);
            quiet().await;
            assert_same(&store, &host, &format!("{name} {moment:?}"));
            assert_eq!(store.snapshot().activity.loads, 1);
            host.state().write(LIMIT);
            settle().await;
            assert_same(&store, &host, &format!("{name} {moment:?}, then live"));
        }
    }
}

/// A small fixed generator, so that a failing order can be run again.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }

    fn act(&mut self, state: &mut host::State) {
        for _ in 0..self.roll(4) {
            match self.roll(5) {
                0 => state.write(usize::MAX),
                1 | 2 => state.write(LIMIT),
                3 => state.remove_newest(),
                _ => state.lag(),
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn random_orders_of_these_steps_end_in_the_state_of_the_host() {
    let mut dice = Dice(0x5EED);
    for round in 0..200 {
        let host = Host::with_rows(dice.roll(LIMIT as u64 + 1) as usize);
        for moment in LOADING {
            let mut own = Dice(dice.0 ^ (moment as u64 + 1));
            host.at(moment, move |state| own.act(state));
            dice.roll(2);
        }
        let store = open(&host);
        quiet().await;
        assert_same(&store, &host, &format!("round {round}, loaded"));
        for _ in 0..3 {
            dice.act(&mut host.state());
            settle().await;
        }
        quiet().await;
        assert_same(&store, &host, &format!("round {round}, live"));
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_from_before_the_cut_or_from_another_epoch_is_not_installed() {
    let stale: [fn(&mut v1::ActivityJournal); 2] = [
        |journal| {
            journal.rows.clear();
            journal.at.as_mut().unwrap().cursor -= 1;
        },
        |journal| {
            journal.rows.clear();
            journal.at.as_mut().unwrap().stream_epoch = "another".into();
        },
    ];
    for (case, tamper) in stale.into_iter().enumerate() {
        let host = Host::with_rows(3);
        let store = open(&host);
        quiet().await;
        host.state().tamper = Some(tamper);
        let asked = host.state().reads;
        store.reconnect_now();
        quiet().await;
        assert!(host.state().reads >= asked + 2, "case {case}: starts over");
        assert_eq!(store.snapshot().activity.loads, 2, "case {case}");
        assert_same(&store, &host, &format!("case {case}"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_epoch_of_the_host_is_taken_over() {
    let host = Host::with_rows(3);
    let store = open(&host);
    quiet().await;
    {
        let mut state = host.state();
        state.epoch = "epoch-2".into();
        state.disconnect();
    }
    quiet().await;
    assert_same(&store, &host, "new epoch");
    assert_eq!(phase(&store, ACTIVITY_KIND), InterestPhase::Live);
}

#[tokio::test(start_paused = true)]
async fn an_answer_without_a_cursor_fails_and_keeps_the_rows() {
    let host = Host::with_rows(3);
    let store = open(&host);
    quiet().await;
    let known = store.snapshot().activity.rows.clone();
    host.state().tamper = Some(|journal| journal.at = None);
    store.reconnect_now();
    quiet().await;
    let snapshot = store.snapshot();
    assert!(matches!(
        phase(&store, ACTIVITY_KIND),
        InterestPhase::Failed(_)
    ));
    assert!(snapshot.activity.load_failed);
    assert_eq!(snapshot.activity.rows, known);
    store.open_interest(host::journal_interest());
    quiet().await;
    assert_same(&store, &host, "opened again");
}

#[tokio::test(start_paused = true)]
async fn a_restored_host_whose_head_has_caught_up_is_loaded_again() {
    let host = Host::with_rows(3);
    host.state().head = 100;
    let backup = host.state().backup();
    for _ in 0..4 {
        host.state().skip_and_write(10);
    }
    let store = open(&host);
    quiet().await;
    assert_eq!(host.state().head, 140);
    assert_same(&store, &host, "before the restore");
    let lost: Vec<String> = host.state().rows.keys().skip(3).cloned().collect();
    {
        let mut state = host.state();
        state.restore(backup);
        for _ in 0..5 {
            state.skip_and_write(10);
        }
        assert_eq!(state.head, 150);
    }
    quiet().await;
    assert_same(&store, &host, "after the restore");
    let snapshot = store.snapshot();
    assert_eq!(lost.len(), 4);
    assert!(
        lost.iter()
            .all(|id| !snapshot.activity.rows.contains_key(id))
    );
    assert_eq!(host.state().subscribed_after.last(), Some(&None));
}

#[tokio::test(start_paused = true)]
async fn a_lag_within_one_connection_resumes_without_another_load() {
    let host = Host::with_rows(3);
    let store = open(&host);
    quiet().await;
    {
        let mut state = host.state();
        state.write(LIMIT);
        state.lag();
        state.write(LIMIT);
    }
    quiet().await;
    assert_same(&store, &host, "after the lag");
    assert_eq!(host.state().reads, 1);
    assert!(host.state().subscribed_after.last().unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_host_without_the_call_fails_only_this_interest() {
    let host = Host::with_rows(3);
    host.state().is_served = false;
    let store = open(&host);
    store.open_environment_interest();
    quiet().await;
    assert_eq!(phase(&store, "environment"), InterestPhase::Live);
    assert_eq!(store.snapshot().missions.len(), 1);
    assert!(matches!(
        phase(&store, ACTIVITY_KIND),
        InterestPhase::Failed(_)
    ));
    assert!(store.snapshot().activity.load_failed);
    let floor = store.inner.state.lock().project_prune_floor(u64::MAX);
    assert!(floor.is_some(), "project tombstones can still be dropped");
}

#[tokio::test(start_paused = true)]
async fn the_environment_interest_does_not_read_the_journal() {
    let host = Host::with_rows(3);
    let store = open(&host);
    store.close_interest(ACTIVITY_KIND);
    store.open_environment_interest();
    quiet().await;
    assert_eq!(phase(&store, "environment"), InterestPhase::Live);
    assert_eq!(host.state().reads, 0);
}

#[tokio::test(start_paused = true)]
async fn a_cold_load_refuses_an_answer_from_another_epoch_with_a_later_head() {
    let host = Host::with_rows(3);
    host.state().tamper = Some(|journal| {
        journal.rows.clear();
        let at = journal.at.as_mut().unwrap();
        at.stream_epoch = "another".into();
        at.cursor += 5;
    });
    let store = open(&host);
    quiet().await;
    assert_eq!(host.state().reads, 2, "starts over");
    assert_eq!(store.snapshot().activity.loads, 1);
    assert_same(&store, &host, "after the second answer");
}

#[tokio::test(start_paused = true)]
async fn a_refused_answer_changes_nothing_outside_the_journal() {
    let host = Host::with_rows(3);
    let store = open(&host);
    store.open_environment_interest();
    quiet().await;
    let before = store.snapshot().interest("environment").unwrap().clone();
    assert!(before.applied_cursor.is_some());
    host.state().tamper = Some(|journal| journal.at.as_mut().unwrap().stream_epoch = "x".into());
    store.open_interest(host::journal_interest());
    quiet().await;
    assert_eq!(host.state().reads, 3, "the second load starts over");
    assert_same(&store, &host, "loaded again");
    assert_eq!(store.snapshot().interest("environment"), Some(&before));
}

#[tokio::test(start_paused = true)]
async fn a_subscription_without_an_epoch_fails_the_load() {
    let host = Host::with_rows(3);
    host.state().names_epoch = false;
    let store = open(&host);
    quiet().await;
    let failed = phase(&store, ACTIVITY_KIND);
    assert!(matches!(failed, InterestPhase::Failed(_)), "{failed:?}");
    let feed = store.snapshot().activity.clone();
    assert_eq!((feed.loads, feed.rows.len()), (0, 0));
    assert!(feed.load_failed);
}

#[tokio::test(start_paused = true)]
async fn an_answer_held_across_a_reconnect_does_not_change_the_feed() {
    let host = Host::with_rows(3);
    let (release, held) = oneshot::channel();
    host.state().hold = Some(held);
    let store = open(&host);
    settle().await;
    settle().await;
    assert_eq!(host.state().reads, 1, "the old answer is on its way");
    host.state().write(2);
    store.reconnect_now();
    quiet().await;
    assert_same(&store, &host, "the new load");
    let installed = store.snapshot().activity.clone();
    assert_eq!(installed.loads, 1);
    release.send(()).unwrap();
    quiet().await;
    assert!(Arc::ptr_eq(&installed, &store.snapshot().activity));
    assert_eq!(phase(&store, ACTIVITY_KIND), InterestPhase::Live);
    assert_eq!(host.state().reads, 2);
}

/// A row whose id and floor would evict every real one.
fn forged() -> v1::ActivityEvent {
    event(u64::MAX, 1, u64::MAX - 1)
}

#[tokio::test(start_paused = true)]
async fn a_row_that_names_another_cursor_than_its_delta_evicts_nothing() {
    for moment in [Some(Moment::AfterRead), Some(Moment::Installing), None] {
        let host = Host::with_rows(3);
        let step = |state: &mut host::State| {
            state.send_forged(forged());
            state.write(usize::MAX);
        };
        if let Some(moment) = moment {
            host.at(moment, step);
        }
        let store = open(&host);
        quiet().await;
        if moment.is_none() {
            step(&mut host.state());
            quiet().await;
        }
        let snapshot = store.snapshot();
        let state = host.state();
        let shown: Vec<_> = snapshot.activity.rows.values().collect();
        assert_eq!(shown, state.rows.values().collect::<Vec<_>>(), "{moment:?}");
        assert_eq!(snapshot.activity.evicted_through, 0, "{moment:?}");
        assert_eq!(snapshot.activity.refused, 1, "{moment:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn journal_events_never_settle_a_command() {
    let store = open(&Host::with_rows(3));
    quiet().await;
    let mut state = store.inner.state.lock();
    let id = "request-1";
    let command = PendingCommand {
        client_request_id: id.into(),
        method: "send",
        target: None,
        phase: PendingPhase::Sending,
        preview: PendingPreview::None,
    };
    Arc::make_mut(&mut state.view.pending).insert(id.into(), command.clone());
    let row = |cursor| event(cursor, 9, 0);
    let known = row(100).r#ref.unwrap().id;
    for (case, at, change) in [
        ("accepted", 100, Change::Activity(row(100))),
        ("ignored", 1, Change::Activity(row(1))),
        ("refused", 101, Change::Activity(row(500))),
        ("deleted", 102, deleted(&known)),
    ] {
        let event = v1::Event {
            event_id: String::new(),
            client_request_id: Some(id.into()),
            change: Some(change),
        };
        state.apply_delta(event, at, at);
        assert_eq!(state.view.pending.get(id), Some(&command), "{case}");
        assert!(!state.seen.contains(id), "{case}");
        let has_row = state.view.activity.rows.contains_key(&known);
        assert_eq!(has_row, case != "deleted", "{case}");
    }
    assert_eq!(state.view.activity.refused, 1);
}

fn deleted(id: &str) -> Change {
    Change::Deleted(v1::Ref {
        kind: ACTIVITY_KIND.into(),
        id: id.into(),
        ..Default::default()
    })
}
