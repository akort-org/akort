use std::sync::Arc;

use akort_client::v1;
use gpui::TestAppContext;

use super::{PulseCache, pulse, pulse_cached};
use crate::command_center::Headline;
use crate::session::DeviceLogEntry;
use crate::test_support::test_session;

#[gpui::test]
fn pulse_counts_requests_recovery_failures_running_and_job(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                Arc::make_mut(&mut snap.requests).clear();
                Arc::make_mut(&mut snap.requests).insert(
                    "req-1".to_owned(),
                    v1::OwnerRequest {
                        r#ref: Some(v1::Ref {
                            kind: "requests".to_owned(),
                            id: "req-1".to_owned(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
                Arc::make_mut(&mut snap.recovery_batches).clear();
                Arc::make_mut(&mut snap.recovery_batches).insert(
                    "rec-1".to_owned(),
                    v1::RecoveryBatch {
                        recovery_id: "rec-1".to_owned(),
                        unresolved_count: 2,
                        total_leads: 2,
                        ..Default::default()
                    },
                );
                let missions = Arc::make_mut(&mut snap.missions);
                missions.clear();
                missions.insert(
                    "m-run".to_owned(),
                    v1::Mission {
                        r#ref: Some(v1::Ref {
                            kind: "missions".to_owned(),
                            id: "m-run".to_owned(),
                            ..Default::default()
                        }),
                        pause_phase: Some(v1::PausePhase::Live as i32),
                        counts: Some(v1::AgentCounts {
                            running: 1,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
                missions.insert(
                    "m-paused".to_owned(),
                    v1::Mission {
                        r#ref: Some(v1::Ref {
                            kind: "missions".to_owned(),
                            id: "m-paused".to_owned(),
                            ..Default::default()
                        }),
                        pause_phase: Some(v1::PausePhase::Paused as i32),
                        counts: Some(v1::AgentCounts {
                            queued: 3,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
                let feed = Arc::make_mut(&mut snap.activity);
                feed.rows.clear();
                feed.rows.insert(
                    "00000000000000000001-00000000000000000000000000000001".to_owned(),
                    v1::ActivityEvent {
                        r#ref: Some(v1::Ref {
                            kind: "activity".to_owned(),
                            id: "00000000000000000001-00000000000000000000000000000001".to_owned(),
                            ..Default::default()
                        }),
                        kind: Some(v1::ActivityKind::AgentFailed as i32),
                        severity: Some(v1::ActivitySeverity::Error as i32),
                        ..Default::default()
                    },
                );
                feed.rows.insert(
                    "00000000000000000002-00000000000000000000000000000002".to_owned(),
                    v1::ActivityEvent {
                        r#ref: Some(v1::Ref {
                            kind: "activity".to_owned(),
                            id: "00000000000000000002-00000000000000000000000000000002".to_owned(),
                            ..Default::default()
                        }),
                        kind: Some(v1::ActivityKind::ThreadFinished as i32),
                        severity: Some(v1::ActivitySeverity::Success as i32),
                        ..Default::default()
                    },
                );
                snap.update_status = Some(Arc::new(v1::UpdateStatus {
                    phase: Some(v1::UpdatePhase::Staging as i32),
                    ..Default::default()
                }));
            },
            cx,
        );
        Arc::make_mut(&mut s.center.log).push(DeviceLogEntry {
            id: 1,
            at_ms: 1_000,
            title: "Failed".to_owned(),
            detail: None,
            times: 1,
            manifest_id: None,
            action: None,
            unread: true,
        });
    });

    let mut cache = PulseCache::default();
    session.read_with(cx, |s, _| {
        let fresh = pulse(s);
        let cached = pulse_cached(s, &mut cache).clone();
        assert_eq!(fresh, cached);
        assert_eq!(fresh.needs, 2);
        assert_eq!(fresh.unread_failures, 2);
        assert_eq!(fresh.running, 2);
        assert_eq!(
            fresh.job,
            Some(Headline {
                label: "Downloading update".to_owned(),
                animating: true,
            })
        );
        assert_eq!(pulse_cached(s, &mut cache), &fresh);
    });

    // Each cache input changing alone invalidates its slice and matches `pulse`.
    let check = |cx: &mut TestAppContext, cache: &mut PulseCache| {
        session.read_with(cx, |s, _| assert_eq!(pulse_cached(s, cache), &pulse(s)));
    };

    // 1. marks only
    session.update(cx, |s, _| {
        Arc::make_mut(&mut s.center.marks)
            .read
            .insert("00000000000000000001-00000000000000000000000000000001".to_owned());
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).unread_failures),
        1
    );

    // 2. log only
    session.update(cx, |s, _| {
        Arc::make_mut(&mut s.center.log)[0].unread = false;
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).unread_failures),
        0
    );

    // 3. activity only
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                Arc::make_mut(&mut snap.activity).rows.insert(
                    "00000000000000000003-00000000000000000000000000000003".to_owned(),
                    v1::ActivityEvent {
                        r#ref: Some(v1::Ref {
                            kind: "activity".to_owned(),
                            id: "00000000000000000003-00000000000000000000000000000003".to_owned(),
                            ..Default::default()
                        }),
                        kind: Some(v1::ActivityKind::AgentFailed as i32),
                        severity: Some(v1::ActivitySeverity::Error as i32),
                        ..Default::default()
                    },
                );
            },
            cx,
        );
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).unread_failures),
        1
    );

    // 4. requests only
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                Arc::make_mut(&mut snap.requests).insert(
                    "req-2".to_owned(),
                    v1::OwnerRequest {
                        r#ref: Some(v1::Ref {
                            kind: "requests".to_owned(),
                            id: "req-2".to_owned(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
            },
            cx,
        );
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).needs),
        3
    );

    // 5. capture_home_zero only
    session.update(cx, |s, _| s.capture_home_zero = true);
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).needs),
        1
    );
    session.update(cx, |s, _| s.capture_home_zero = false);
    check(cx, &mut cache);

    // 6. dismissed_recoveries only
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                Arc::make_mut(&mut snap.dismissed_recoveries).insert("rec-1".to_owned());
            },
            cx,
        );
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).needs),
        2
    );

    // 7. recovery_batches only
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                Arc::make_mut(&mut snap.recovery_batches).insert(
                    "rec-2".to_owned(),
                    v1::RecoveryBatch {
                        recovery_id: "rec-2".to_owned(),
                        unresolved_count: 1,
                        total_leads: 1,
                        ..Default::default()
                    },
                );
            },
            cx,
        );
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).needs),
        3
    );

    // 8. missions only
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                Arc::make_mut(&mut snap.missions).clear();
            },
            cx,
        );
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).running),
        1
    );

    // 9. update_status only
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                snap.update_status = Some(Arc::new(v1::UpdateStatus {
                    phase: Some(v1::UpdatePhase::Staged as i32),
                    ..Default::default()
                }));
            },
            cx,
        );
    });
    check(cx, &mut cache);
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).running),
        0
    );
    assert_eq!(
        session.read_with(cx, |s, _| pulse_cached(s, &mut cache).job.clone()),
        None
    );
}
