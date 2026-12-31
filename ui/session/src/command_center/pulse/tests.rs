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
                    "00000000000000000001-a".to_owned(),
                    v1::ActivityEvent {
                        r#ref: Some(v1::Ref {
                            kind: "activity".to_owned(),
                            id: "00000000000000000001-a".to_owned(),
                            ..Default::default()
                        }),
                        kind: Some(v1::ActivityKind::AgentFailed as i32),
                        severity: Some(v1::ActivitySeverity::Error as i32),
                        ..Default::default()
                    },
                );
                feed.rows.insert(
                    "00000000000000000002-b".to_owned(),
                    v1::ActivityEvent {
                        r#ref: Some(v1::Ref {
                            kind: "activity".to_owned(),
                            id: "00000000000000000002-b".to_owned(),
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
        s.center.log.push(DeviceLogEntry {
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
        // Second call reuses the cached headline buffer without changing its result.
        let cached_again = pulse_cached(s, &mut cache);
        assert_eq!(cached_again, &fresh);
    });

    // In-place mark updates and recovery dismissals reflect immediately through the cache.
    session.update(cx, |s, cx| {
        s.center
            .marks
            .read
            .insert("00000000000000000001-a".to_owned());
        s.center.log[0].unread = false;
        s.publish_edit_for_test(
            |snap| {
                Arc::make_mut(&mut snap.dismissed_recoveries).insert("rec-1".to_owned());
                snap.update_status = Some(Arc::new(v1::UpdateStatus {
                    phase: Some(v1::UpdatePhase::Staged as i32),
                    ..Default::default()
                }));
            },
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        let fresh = pulse(s);
        let cached = pulse_cached(s, &mut cache);
        assert_eq!(cached, &fresh);
        assert_eq!(fresh.needs, 1);
        assert_eq!(fresh.unread_failures, 0);
        assert_eq!(fresh.running, 1);
        assert_eq!(fresh.job, None);
    });
}
