use std::sync::Arc;

use akort_client::v1;
use gpui::TestAppContext;

use super::{RecentFilter, RecentQuery, items, view};
use crate::command_center::{Action, EventClass, EventKey, Jump, Severity};
use crate::session::DeviceLogEntry;
use crate::test_support::test_session;

mod folding;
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

#[test]
fn wave_finished_title_leads_with_thread_name_and_keeps_folded_form() {
    use super::text::{folded_title, single_title};

    let mut row = v1::ActivityEvent {
        mission_title: "Usage export".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        single_title(v1::ActivityKind::WaveFinished, &row),
        "Usage export wave finished"
    );

    row.mission_title.clear();
    assert_eq!(
        single_title(v1::ActivityKind::WaveFinished, &row),
        "Wave finished"
    );

    assert_eq!(
        folded_title(v1::ActivityKind::WaveFinished, 3, "Usage export", ""),
        "3 waves finished in Usage export"
    );
    assert_eq!(
        folded_title(v1::ActivityKind::WaveFinished, 3, "", ""),
        "3 waves finished"
    );
}
