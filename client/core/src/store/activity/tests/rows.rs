//! Which rows the feed takes, and what it does with them.

use super::*;
use crate::store::activity::check_answer;

#[test]
fn listed_rows_outside_the_answer_are_refused_before_their_floor_counts() {
    let sound = [event(11, 1, 10), event(20, 1, 0)];
    let outside = [forged(), event(21, 1, 0), event(10, 1, 0), event(15, 1, 14)];
    let mut snapshot = StoreSnapshot::default();
    let journal = v1::ActivityJournal {
        rows: outside.iter().chain(&sound).cloned().collect(),
        evicted_through: 10,
        ..Default::default()
    };
    snapshot.install_activity(journal, 20);
    let feed = &snapshot.activity;
    assert_eq!(
        feed.rows.values().collect::<Vec<_>>(),
        [&sound[0], &sound[1]]
    );
    assert_eq!((feed.evicted_through, feed.refused), (10, 4));
}

#[test]
fn an_answer_whose_floor_lies_after_its_head_is_not_installed() {
    let journal = |evicted_through| v1::ActivityJournal {
        at: Some(v1::Cursor {
            stream_epoch: "one".into(),
            cursor: 20,
            ..Default::default()
        }),
        evicted_through,
        ..Default::default()
    };
    assert!(check_answer(&journal(20), Some("one"), 20).is_ok());
    assert!(check_answer(&journal(21), Some("one"), 20).is_err());
}

#[test]
fn a_deletion_of_a_lost_row_keeps_the_new_row_at_its_cursor() {
    let mut snapshot = StoreSnapshot::default();
    let kept = event(105, 2, 0);
    snapshot.apply_activity(kept.clone(), 105);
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
    live.apply_activity(sound.clone(), 1);
    for (at, spoil) in spoil.into_iter().enumerate() {
        let mut row = event(at as u64 + 2, 1, 0);
        spoil(&mut row);
        journal.rows.push(row.clone());
        live.apply_activity(row, at as u64 + 2);
        assert_eq!(live.activity.refused, at as u64 + 1);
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
    snapshot.apply_activity(row.clone(), 1);
    assert_eq!(snapshot.activity.rows.len(), 1);
    assert!(snapshot.try_apply_change(Change::Activity(row)).is_err());
    assert_eq!(snapshot.activity.refused, 1, "a row without its delta");
}

#[test]
fn the_feed_is_copied_once_per_publish_and_never_grows_past_its_limit() {
    let mut view = StoreSnapshot::default();
    view.apply_activity(event(1, 1, 0), 1);
    let published = view.clone();
    view.apply_activity(event(2, 1, 0), 2);
    let copy = Arc::as_ptr(&view.activity);
    assert_ne!(copy, Arc::as_ptr(&published.activity));
    for cursor in 3..=akort_proto::MAX_ACTIVITY_ROWS as u64 + 5 {
        view.apply_activity(event(cursor, 1, 0), cursor);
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
