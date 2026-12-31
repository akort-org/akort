use std::sync::Arc;

use akort_client::v1;
use gpui::TestAppContext;

use super::{RecentFilter, RecentQuery, items, view};
use crate::command_center::{Action, EventClass, EventKey, Jump, Severity};
use crate::session::DeviceLogEntry;
use crate::test_support::test_session;

fn activity_row(
    cursor: u64,
    kind: v1::ActivityKind,
    severity: v1::ActivitySeverity,
    seconds: i64,
    mission_id: Option<&str>,
    mission_title: &str,
) -> (String, v1::ActivityEvent) {
    let id = format!("{cursor:020}-u{cursor}");
    let row = v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            kind: "activity".to_owned(),
            id: id.clone(),
            ..Default::default()
        }),
        kind: Some(kind as i32),
        severity: Some(severity as i32),
        occurred_at: Some(akort_proto::utc_to_timestamp(
            chrono::DateTime::from_timestamp(seconds, 0).expect("valid timestamp"),
        )),
        mission_id: mission_id.map(str::to_owned),
        mission_title: mission_title.to_owned(),
        count: 1,
        ..Default::default()
    };
    (id, row)
}

#[gpui::test]
fn folds_neighbours_within_ten_minutes_and_preserves_all_keys(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let base = 1_778_544_000;
    let (id1, mut r1) = activity_row(
        1,
        v1::ActivityKind::AgentFailed,
        v1::ActivitySeverity::Error,
        base,
        Some("m1"),
        "Live courier tracking",
    );
    r1.agent_id = Some("a1".to_owned());
    r1.agent_title = "Runner".to_owned();
    r1.count = 2;

    let (id2, mut r2) = activity_row(
        2,
        v1::ActivityKind::AgentFailed,
        v1::ActivitySeverity::Error,
        base + 5 * 60,
        Some("m1"),
        "Live courier tracking",
    );
    r2.agent_id = Some("a2".to_owned());
    r2.agent_title = "Builder".to_owned();

    let (id3, r3) = activity_row(
        3,
        v1::ActivityKind::AgentFailed,
        v1::ActivitySeverity::Error,
        base + 16 * 60,
        Some("m1"),
        "Live courier tracking",
    );

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let feed = Arc::make_mut(&mut snap.activity);
                feed.rows.clear();
                feed.rows.insert(id1.clone(), r1);
                feed.rows.insert(id2.clone(), r2);
                feed.rows.insert(id3.clone(), r3);
            },
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        let list = items(s, &RecentQuery::default());
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].keys, vec![EventKey::Host(id3.clone())]);
        assert_eq!(list[0].times, 1);
        assert!(list[0].unread);

        assert_eq!(
            list[1].keys,
            vec![EventKey::Host(id2.clone()), EventKey::Host(id1.clone())]
        );
        assert_eq!(list[1].times, 3);
        assert_eq!(list[1].title, "3 agents failed in Live courier tracking");
        assert_eq!(list[1].jump, Some(Jump::Thread("m1".to_owned())));
        assert!(list[1].unread);
    });

    // Marking only one key leaves the folded row unread; marking all keys makes it read.
    session.update(cx, |s, _| {
        s.center.marks.read.insert(id2.clone());
    });
    session.read_with(cx, |s, _| {
        let list = items(s, &RecentQuery::default());
        assert!(list[1].unread);
    });
    session.update(cx, |s, _| {
        s.center.marks.read.insert(id1.clone());
    });
    session.read_with(cx, |s, _| {
        let list = items(s, &RecentQuery::default());
        assert!(list[0].unread);
        assert!(!list[1].unread);
    });
}

#[gpui::test]
fn showing_since_only_appears_after_eviction(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    // 2026-05-12T00:00:00Z
    let may_12 = 1_778_544_000;
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let feed = Arc::make_mut(&mut snap.activity);
                feed.rows.clear();
                feed.evicted_through = 0;
                for cursor in 1..=1_000 {
                    let (id, row) = activity_row(
                        cursor,
                        v1::ActivityKind::ThreadFinished,
                        v1::ActivitySeverity::Success,
                        may_12 + cursor as i64,
                        Some(&format!("m-{cursor}")),
                        "Thread",
                    );
                    feed.rows.insert(id, row);
                }
            },
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        let v = view(
            s,
            &RecentQuery {
                filter: RecentFilter::All,
                limit: Some(20),
            },
        );
        assert_eq!(v.items.len(), 20);
        assert_eq!(v.showing_since, None);
    });

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let feed = Arc::make_mut(&mut snap.activity);
                feed.evicted_through = 1;
                feed.rows.pop_first();
            },
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        let v = view(
            s,
            &RecentQuery {
                filter: RecentFilter::All,
                limit: Some(20),
            },
        );
        assert_eq!(
            v.showing_since.as_deref(),
            Some("Showing events since 12 May")
        );
    });
}

#[gpui::test]
fn filters_hidden_unread_failures_and_status_notes(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let base = 1_778_544_000;
    let (id_sched, mut r_sched) = activity_row(
        1,
        v1::ActivityKind::ScheduledRunFailed,
        v1::ActivitySeverity::Error,
        base + 10,
        None,
        "",
    );
    r_sched.subject = Some(v1::Ref {
        kind: "schedule_run".to_owned(),
        id: "sched-1#4".to_owned(),
        ..Default::default()
    });
    r_sched.subject_title = "Nightly triage".to_owned();
    r_sched.project_id = Some("p1".to_owned());

    let (id_route, mut r_route) = activity_row(
        2,
        v1::ActivityKind::RouteRollover,
        v1::ActivitySeverity::Warning,
        base + 20,
        Some("m1"),
        "Map view",
    );
    r_route.project_id = Some("p1".to_owned());

    let (id_dismissed, r_dismissed) = activity_row(
        3,
        v1::ActivityKind::UpdateFailed,
        v1::ActivitySeverity::Error,
        base + 30,
        None,
        "",
    );

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let feed = Arc::make_mut(&mut snap.activity);
                feed.rows.clear();
                feed.rows.insert(id_sched.clone(), r_sched);
                feed.rows.insert(id_route.clone(), r_route);
                feed.rows.insert(id_dismissed.clone(), r_dismissed);
                feed.load_failed = true;
                feed.refused = 2;
            },
            cx,
        );
        s.center.marks.dismissed.insert(id_dismissed.clone());
        s.center.log.push(DeviceLogEntry {
            id: 7,
            at_ms: (base + 5) * 1_000,
            title: "Could not send message".to_owned(),
            detail: Some("offline".to_owned()),
            times: 1,
            manifest_id: None,
            action: None,
            unread: true,
        });
    });

    session.read_with(cx, |s, _| {
        let v = view(
            s,
            &RecentQuery {
                filter: RecentFilter::All,
                limit: Some(1),
            },
        );
        assert_eq!(v.items.len(), 1);
        assert_eq!(v.total_items, 3);
        assert_eq!(v.hidden_unread_failures, 2);
        assert!(v.load_failed);
        assert_eq!(v.load_failed_label, Some("Events could not be loaded"));
        assert_eq!(
            v.refused_note.as_deref(),
            Some("2 events could not be read")
        );
        assert_eq!(v.items[0].class, EventClass::Route);

        let failures = items(
            s,
            &RecentQuery {
                filter: RecentFilter::Failures,
                limit: None,
            },
        );
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].title, "Nightly triage could not start");
        assert_eq!(failures[0].severity, Severity::Error);
        assert_eq!(failures[0].jump, Some(Jump::Schedule("sched-1".to_owned())));
        assert_eq!(
            failures[0].action,
            Some(Action::RunSchedule("sched-1".to_owned()))
        );
        assert_eq!(failures[1].keys, vec![EventKey::Device(7)]);
    });

    // Filtering by project drops device log entries and rows from other projects.
    session.update(cx, |s, _| s.center.project = Some("p1".to_owned()));
    session.read_with(cx, |s, _| {
        let failures = items(
            s,
            &RecentQuery {
                filter: RecentFilter::Failures,
                limit: None,
            },
        );
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].keys, vec![EventKey::Host(id_sched)]);
    });
}
