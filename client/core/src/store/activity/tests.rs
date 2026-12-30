//! The feed equals the host's table, whatever the host does while the journal loads.

mod host;

use std::sync::Arc;

use host::{Host, LIMIT, Moment, event, open, quiet, settle};

use super::ACTIVITY_KIND;
use crate::store::{AkortStore, StoreSnapshot};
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

fn deleted(id: &str) -> Change {
    Change::Deleted(v1::Ref {
        kind: ACTIVITY_KIND.into(),
        id: id.into(),
        ..Default::default()
    })
}

#[test]
fn a_deletion_of_a_lost_row_keeps_the_new_row_at_its_cursor() {
    let mut snapshot = StoreSnapshot::default();
    let kept = event(105, 2, 0);
    snapshot.apply_change(Change::Activity(kept.clone()));
    let lost = event(105, 1, 0).r#ref.unwrap().id;
    snapshot.apply_change(deleted(&lost));
    assert_eq!(snapshot.activity.rows.values().collect::<Vec<_>>(), [&kept]);
    snapshot.apply_change(deleted(&kept.r#ref.unwrap().id));
    assert!(snapshot.activity.rows.is_empty());
    assert!(snapshot.stale.is_empty());
}

#[test]
fn malformed_rows_are_refused_and_counted() {
    let spoil: [fn(&mut v1::ActivityEvent); 8] = [
        |row| row.kind = None,
        |row| row.kind = Some(999),
        |row| row.severity = None,
        |row| row.severity = Some(999),
        |row| row.audience = Some(999),
        |row| row.detail = "x".repeat(akort_proto::MAX_ACTIVITY_ROW_BYTES),
        |row| row.r#ref.as_mut().unwrap().id = "9-short".into(),
        |row| row.evicted_through = u64::MAX,
    ];
    let sound = event(1, 1, 0);
    let mut journal = v1::ActivityJournal {
        rows: vec![sound.clone()],
        ..Default::default()
    };
    let mut live = StoreSnapshot::default();
    live.apply_change(Change::Activity(sound.clone()));
    for (at, spoil) in spoil.into_iter().enumerate() {
        let mut row = event(at as u64 + 2, 1, 0);
        spoil(&mut row);
        journal.rows.push(row.clone());
        assert!(
            live.try_apply_change(Change::Activity(row)).is_err(),
            "{at}"
        );
    }
    let mut loaded = StoreSnapshot::default();
    loaded.install_activity(journal, 20);
    for snapshot in [&live, &loaded] {
        assert_eq!(
            snapshot.activity.rows.values().collect::<Vec<_>>(),
            [&sound]
        );
        assert_eq!(snapshot.activity.refused, 8);
        assert_eq!(snapshot.rejected_malformed_events, 8);
    }
    loaded.install_activity(v1::ActivityJournal::default(), 20);
    assert_eq!(loaded.activity.refused, 0, "counted since the last load");
}

#[test]
fn an_event_without_an_audience_is_kept() {
    let mut row = event(1, 1, 0);
    row.audience = None;
    let mut snapshot = StoreSnapshot::default();
    assert!(snapshot.try_apply_change(Change::Activity(row)).is_ok());
    assert_eq!(snapshot.activity.rows.len(), 1);
}

#[test]
fn the_feed_is_copied_once_per_publish_and_never_grows_past_its_limit() {
    let mut view = StoreSnapshot::default();
    view.apply_change(Change::Activity(event(1, 1, 0)));
    let published = view.clone();
    view.apply_change(Change::Activity(event(2, 1, 0)));
    let copy = Arc::as_ptr(&view.activity);
    assert_ne!(copy, Arc::as_ptr(&published.activity));
    for cursor in 3..=akort_proto::MAX_ACTIVITY_ROWS as u64 + 5 {
        view.apply_change(Change::Activity(event(cursor, 1, 0)));
    }
    view.apply_change(deleted("unknown"));
    assert_eq!(copy, Arc::as_ptr(&view.activity));
    assert_eq!(published.activity.rows.len(), 1);
    assert_eq!(view.activity.rows.len(), akort_proto::MAX_ACTIVITY_ROWS);
}

#[test]
fn each_signal_about_the_update_status_is_counted() {
    let mut snapshot = StoreSnapshot::default();
    for _ in 0..2 {
        snapshot.apply_change(Change::Invalidated(v1::Ref {
            kind: "update_status".into(),
            ..Default::default()
        }));
    }
    assert_eq!(snapshot.update_status_invalidations, 2);
    assert!(snapshot.stale.is_empty());
}
