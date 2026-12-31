use std::sync::Arc;

use akort_client::v1;
use gpui::TestAppContext;

use super::{RecentFilter, RecentQuery, items, view};
use crate::command_center::{Action, EventClass, EventKey, Jump, Severity};
use crate::session::DeviceLogEntry;
use crate::test_support::test_session;

mod order;

fn activity_row(
    cursor: u64,
    kind: v1::ActivityKind,
    severity: v1::ActivitySeverity,
    seconds: i64,
    mission_id: Option<&str>,
    mission_title: &str,
) -> (String, v1::ActivityEvent) {
    let id = format!("{cursor:020}-{cursor:032x}");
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

    session.update(cx, |s, _| {
        Arc::make_mut(&mut s.center.marks).read.insert(id2.clone());
    });
    session.read_with(cx, |s, _| {
        let list = items(s, &RecentQuery::default());
        assert!(list[1].unread);
    });
    session.update(cx, |s, _| {
        Arc::make_mut(&mut s.center.marks).read.insert(id1.clone());
    });
    session.read_with(cx, |s, _| {
        let list = items(s, &RecentQuery::default());
        assert!(list[0].unread);
        assert!(!list[1].unread);
    });
}

#[gpui::test]
fn fold_boundaries_schedules_jumps_and_missing_timestamps(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let base = 1_778_544_000;
    let sched = |cursor: u64, seconds: i64, task: &str, title: &str| {
        let (id, mut row) = activity_row(
            cursor,
            v1::ActivityKind::ScheduledRunFailed,
            v1::ActivitySeverity::Error,
            seconds,
            Some("m1"),
            "Thread",
        );
        row.subject = Some(v1::Ref {
            kind: "schedule_run".to_owned(),
            id: task.to_owned(),
            ..Default::default()
        });
        row.subject_title = title.to_owned();
        (id, row)
    };
    let (s1, r_s1) = sched(1, base + 10, "sched-a#1", "Nightly");
    let (s2, r_s2) = sched(2, base + 20, "sched-a#2", "Nightly");
    let (s3, r_s3) = sched(3, base + 30, "sched-b#1", "Hourly");

    // Different threads, different kinds, and intervening rows must not fold.
    let (t1, r_t1) = activity_row(
        4,
        v1::ActivityKind::AgentFailed,
        v1::ActivitySeverity::Error,
        base + 40,
        Some("m1"),
        "One",
    );
    let (t_mid, r_tmid) = activity_row(
        5,
        v1::ActivityKind::RouteRollover,
        v1::ActivitySeverity::Warning,
        base + 50,
        Some("m1"),
        "One",
    );
    let (t2, r_t2) = activity_row(
        6,
        v1::ActivityKind::AgentFailed,
        v1::ActivitySeverity::Error,
        base + 60,
        Some("m1"),
        "One",
    );
    let (t3, r_t3) = activity_row(
        7,
        v1::ActivityKind::AgentFailed,
        v1::ActivitySeverity::Error,
        base + 70,
        Some("m2"),
        "Two",
    );

    // LeadsResumed and PR without a mission.
    let (lr1, mut r_lr1) = activity_row(
        8,
        v1::ActivityKind::LeadsResumed,
        v1::ActivitySeverity::Success,
        base + 80,
        Some("m1"),
        "One",
    );
    r_lr1.subject = Some(v1::Ref {
        kind: "recovery".to_owned(),
        id: "rec-done".to_owned(),
        ..Default::default()
    });
    let (lr2, mut r_lr2) = activity_row(
        9,
        v1::ActivityKind::LeadsResumed,
        v1::ActivitySeverity::Success,
        base + 90,
        None,
        "",
    );
    r_lr2.subject = Some(v1::Ref {
        kind: "recovery".to_owned(),
        id: "rec-done-2".to_owned(),
        ..Default::default()
    });
    let (pr_id, mut r_pr) = activity_row(
        10,
        v1::ActivityKind::PrMerged,
        v1::ActivitySeverity::Success,
        base + 100,
        None,
        "",
    );
    r_pr.subject = Some(v1::Ref {
        kind: "prs".to_owned(),
        id: "pr-42".to_owned(),
        ..Default::default()
    });
    r_pr.subject_title = "PR #42".to_owned();

    // Missing occurred_at sorts by journal cursor between cursor 10 and cursor 12, with at_ms == 0.
    let (no_ts, mut r_no_ts) = activity_row(
        11,
        v1::ActivityKind::ThreadFinished,
        v1::ActivitySeverity::Success,
        0,
        Some("m9"),
        "Untimestamped",
    );
    r_no_ts.occurred_at = None;
    let (after_no_ts, r_after_no_ts) = activity_row(
        12,
        v1::ActivityKind::ThreadFinished,
        v1::ActivitySeverity::Success,
        base + 200,
        Some("m10"),
        "Newest",
    );

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let feed = Arc::make_mut(&mut snap.activity);
                feed.rows.clear();
                for (id, row) in [
                    (s1.clone(), r_s1),
                    (s2.clone(), r_s2),
                    (s3.clone(), r_s3),
                    (t1.clone(), r_t1),
                    (t_mid.clone(), r_tmid),
                    (t2.clone(), r_t2),
                    (t3.clone(), r_t3),
                    (lr1.clone(), r_lr1),
                    (lr2.clone(), r_lr2),
                    (pr_id.clone(), r_pr),
                    (no_ts.clone(), r_no_ts),
                    (after_no_ts.clone(), r_after_no_ts),
                ] {
                    feed.rows.insert(id, row);
                }
            },
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        let list = items(s, &RecentQuery::default());
        assert_eq!(list[0].keys, vec![EventKey::Host(after_no_ts)]);
        assert_eq!(list[1].keys, vec![EventKey::Host(no_ts)]);
        assert_eq!(list[1].at_ms, 0);
        assert_eq!(list[2].keys, vec![EventKey::Host(pr_id)]);
        assert_eq!(
            list[2].jump,
            Some(Jump::Pr {
                mission_id: String::new(),
                pr_id: "pr-42".to_owned(),
            })
        );
        assert_eq!(list[3].keys, vec![EventKey::Host(lr2)]);
        assert_eq!(list[3].jump, None);
        assert_eq!(list[4].keys, vec![EventKey::Host(lr1)]);
        assert_eq!(list[4].jump, Some(Jump::Thread("m1".to_owned())));

        // t3, t2, t_mid, t1 stay separate.
        assert_eq!(list[5].keys, vec![EventKey::Host(t3)]);
        assert_eq!(list[6].keys, vec![EventKey::Host(t2)]);
        assert_eq!(list[7].keys, vec![EventKey::Host(t_mid)]);
        assert_eq!(list[8].keys, vec![EventKey::Host(t1)]);

        // sched-b stays separate from folded sched-a.
        assert_eq!(list[9].keys, vec![EventKey::Host(s3)]);
        assert_eq!(
            list[9].action,
            Some(Action::RunSchedule("sched-b".to_owned()))
        );
        assert_eq!(list[10].keys, vec![EventKey::Host(s2), EventKey::Host(s1)]);
        assert_eq!(list[10].times, 2);
        assert_eq!(list[10].title, "Nightly failed 2 times");
        assert_eq!(
            list[10].action,
            Some(Action::RunSchedule("sched-a".to_owned()))
        );
    });
}

#[gpui::test]
fn showing_since_only_appears_after_eviction(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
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

    let v_query = RecentQuery {
        limit: Some(20),
        ..Default::default()
    };
    session.read_with(cx, |s, _| {
        let v = view(s, &v_query);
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
        let v = view(s, &v_query);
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

    let (id_other_proj, mut r_other_proj) = activity_row(
        2,
        v1::ActivityKind::AgentFailed,
        v1::ActivitySeverity::Error,
        base + 15,
        Some("m2"),
        "Other",
    );
    r_other_proj.project_id = Some("p2".to_owned());

    let (id_route, mut r_route) = activity_row(
        3,
        v1::ActivityKind::RouteRollover,
        v1::ActivitySeverity::Warning,
        base + 20,
        Some("m1"),
        "Map view",
    );
    r_route.project_id = Some("p1".to_owned());

    let (id_dismissed, r_dismissed) = activity_row(
        4,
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
                feed.rows.insert(id_other_proj.clone(), r_other_proj);
                feed.rows.insert(id_route.clone(), r_route);
                feed.rows.insert(id_dismissed.clone(), r_dismissed);
                feed.load_failed = true;
                feed.refused = 2;
            },
            cx,
        );
        Arc::make_mut(&mut s.center.marks)
            .dismissed
            .insert(id_dismissed.clone());
        Arc::make_mut(&mut s.center.log).push(DeviceLogEntry {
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
                limit: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(v.items.len(), 1);
        assert_eq!(v.total_items, 4);
        assert_eq!(v.hidden_unread_failures, 3);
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
                ..Default::default()
            },
        );
        assert_eq!(failures.len(), 3);
        assert_eq!(failures[1].title, "Nightly triage could not start");
        assert_eq!(failures[1].severity, Severity::Error);
        assert_eq!(failures[1].jump, Some(Jump::Schedule("sched-1".to_owned())));
        assert_eq!(
            failures[1].action,
            Some(Action::RunSchedule("sched-1".to_owned()))
        );
        assert_eq!(failures[2].keys, vec![EventKey::Device(7)]);
    });

    // The query's project drops device log entries and rows of other projects; the page's own filter does not.
    session.update(cx, |s, _| s.center.project = Some("p1".to_owned()));
    session.read_with(cx, |s, _| {
        let mut query = RecentQuery {
            filter: RecentFilter::Failures,
            ..Default::default()
        };
        assert_eq!(items(s, &query).len(), 3);
        query.project = Some("p1".to_owned());
        let failures = items(s, &query);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].keys, vec![EventKey::Host(id_sched)]);
    });
}

#[test]
fn rollover_without_agent_title_names_the_new_provider_when_known() {
    use super::text::{folded_title, single_title};

    let mut row = v1::ActivityEvent {
        subject_title: "Codex".to_owned(),
        mission_title: "Atlas".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        single_title(v1::ActivityKind::RouteRollover, &row),
        "Route moved to Codex in Atlas"
    );

    row.mission_title.clear();
    assert_eq!(
        single_title(v1::ActivityKind::RouteRollover, &row),
        "Route moved to Codex"
    );

    row.subject_title.clear();
    row.mission_title = "Atlas".to_owned();
    assert_eq!(
        single_title(v1::ActivityKind::RouteRollover, &row),
        "Route rolled over in Atlas"
    );

    assert_eq!(
        folded_title(v1::ActivityKind::RouteRollover, 2, "Atlas", "Codex"),
        "2 route rollovers in Atlas"
    );
}
