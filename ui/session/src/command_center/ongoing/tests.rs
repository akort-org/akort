use std::sync::Arc;

use akort_client::v1;
use gpui::TestAppContext;

use super::{items, running_thread_count, running_update_count};
use crate::command_center::{Action, Jump, OngoingKey, Progress};
use crate::test_support::test_session;

fn mission(
    id: &str,
    title: &str,
    project_id: &str,
    phase: v1::PausePhase,
    counts: v1::AgentCounts,
) -> v1::Mission {
    v1::Mission {
        r#ref: Some(v1::Ref {
            kind: "missions".to_owned(),
            id: id.to_owned(),
            ..Default::default()
        }),
        project_id: project_id.to_owned(),
        root_id: format!("root-{id}"),
        title: title.to_owned(),
        pause_phase: Some(phase as i32),
        counts: Some(counts),
        ..Default::default()
    }
}

fn counts(running: u64, waiting: u64, needs_you: u64, queued: u64, failed: u64) -> v1::AgentCounts {
    v1::AgentCounts {
        running,
        waiting,
        needs_you,
        queued,
        done: 0,
        failed,
        stopped: 0,
    }
}

#[gpui::test]
fn thread_table_matches_spec_5_3(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let missions = Arc::make_mut(&mut snap.missions);
                missions.clear();
                missions.insert(
                    "m1-live-run".to_owned(),
                    mission(
                        "m1-live-run",
                        "Search ranking",
                        "p1",
                        v1::PausePhase::Live,
                        counts(4, 1, 1, 0, 1),
                    ),
                );
                missions.insert(
                    "m2-live-queued".to_owned(),
                    mission(
                        "m2-live-queued",
                        "Queued thread",
                        "p1",
                        v1::PausePhase::Live,
                        counts(0, 1, 0, 3, 0),
                    ),
                );
                missions.insert(
                    "m3-live-idle".to_owned(),
                    mission(
                        "m3-live-idle",
                        "Idle thread",
                        "p1",
                        v1::PausePhase::Live,
                        counts(0, 2, 1, 0, 1),
                    ),
                );
                missions.insert(
                    "m4-pausing-run".to_owned(),
                    mission(
                        "m4-pausing-run",
                        "Pausing run",
                        "p1",
                        v1::PausePhase::PausePending,
                        counts(2, 0, 0, 0, 0),
                    ),
                );
                missions.insert(
                    "m5-pausing-queued".to_owned(),
                    mission(
                        "m5-pausing-queued",
                        "Pausing queued",
                        "p1",
                        v1::PausePhase::PausePending,
                        counts(0, 0, 0, 2, 0),
                    ),
                );
                missions.insert(
                    "m6-paused-queued".to_owned(),
                    mission(
                        "m6-paused-queued",
                        "Paused queued",
                        "p1",
                        v1::PausePhase::Paused,
                        counts(0, 0, 0, 3, 0),
                    ),
                );
                missions.insert(
                    "m7-paused-empty".to_owned(),
                    mission(
                        "m7-paused-empty",
                        "Paused empty",
                        "p1",
                        v1::PausePhase::Paused,
                        counts(0, 1, 0, 0, 0),
                    ),
                );
                missions.insert(
                    "m8-resuming".to_owned(),
                    mission(
                        "m8-resuming",
                        "Resuming thread",
                        "p1",
                        v1::PausePhase::Resuming,
                        counts(0, 1, 0, 0, 0),
                    ),
                );
                let waves = Arc::make_mut(&mut snap.waves);
                waves.clear();
                waves.insert(
                    "w1".to_owned(),
                    v1::Wave {
                        r#ref: Some(v1::Ref {
                            kind: "waves".to_owned(),
                            id: "w1".to_owned(),
                            ..Default::default()
                        }),
                        parent_id: "root-m1-live-run".to_owned(),
                        generation: 1,
                        finished_count: 3,
                        required_count: 6,
                        sealed: false,
                        ..Default::default()
                    },
                );
                snap.update_status = None;
            },
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        let rows = items(s, None);
        let keys: Vec<&OngoingKey> = rows.iter().map(|r| &r.key).collect();
        assert_eq!(
            keys,
            vec![
                &OngoingKey::Thread("m1-live-run".to_owned()),
                &OngoingKey::Thread("m2-live-queued".to_owned()),
                &OngoingKey::Thread("m4-pausing-run".to_owned()),
                &OngoingKey::Thread("m5-pausing-queued".to_owned()),
                &OngoingKey::Thread("m8-resuming".to_owned()),
                &OngoingKey::Thread("m6-paused-queued".to_owned()),
            ]
        );
        assert_eq!(running_thread_count(s), 5);

        assert_eq!(
            rows[0].detail.as_deref(),
            Some("4 agents working, 1 waiting, 1 failed, 1 waiting for you, wave 3 of 6 done")
        );
        assert!(rows[0].needs_you);
        assert_eq!(rows[0].progress, Progress::Busy);
        assert_eq!(
            rows[0].actions,
            vec![
                Action::Pause("m1-live-run".to_owned()),
                Action::Stop("m1-live-run".to_owned()),
            ]
        );

        assert_eq!(rows[1].detail.as_deref(), Some("3 queued"));
        assert!(!rows[1].needs_you);
        assert_eq!(
            rows[1].actions,
            vec![
                Action::Pause("m2-live-queued".to_owned()),
                Action::Stop("m2-live-queued".to_owned()),
            ]
        );

        assert_eq!(
            rows[2].detail.as_deref(),
            Some("Pausing, 2 agents finish their turn")
        );
        assert_eq!(
            rows[2].actions,
            vec![
                Action::Resume("m4-pausing-run".to_owned()),
                Action::Stop("m4-pausing-run".to_owned()),
            ]
        );

        assert_eq!(rows[3].detail.as_deref(), Some("Pausing, 2 queued"));
        assert_eq!(
            rows[3].actions,
            vec![
                Action::Resume("m5-pausing-queued".to_owned()),
                Action::Stop("m5-pausing-queued".to_owned()),
            ]
        );

        assert_eq!(rows[4].detail.as_deref(), Some("Resuming"));
        assert_eq!(
            rows[4].actions,
            vec![Action::Stop("m8-resuming".to_owned())]
        );

        assert_eq!(rows[5].detail.as_deref(), Some("Paused, 3 queued"));
        assert_eq!(rows[5].progress, Progress::Idle);
        assert_eq!(
            rows[5].actions,
            vec![
                Action::Resume("m6-paused-queued".to_owned()),
                Action::Stop("m6-paused-queued".to_owned()),
            ]
        );
    });
}

#[gpui::test]
fn sealed_waiting_wave_stays_and_unknown_pause_phase_has_no_actions(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let missions = Arc::make_mut(&mut snap.missions);
                missions.clear();
                missions.insert(
                    "m-sealed".to_owned(),
                    mission(
                        "m-sealed",
                        "Sealed wave",
                        "p1",
                        v1::PausePhase::Live,
                        counts(2, 0, 0, 0, 0),
                    ),
                );
                missions.insert(
                    "m-done".to_owned(),
                    mission(
                        "m-done",
                        "Finished wave",
                        "p1",
                        v1::PausePhase::Live,
                        counts(1, 0, 0, 0, 0),
                    ),
                );
                let mut unknown = mission(
                    "m-unknown",
                    "Future phase",
                    "p1",
                    v1::PausePhase::Live,
                    counts(1, 0, 0, 0, 0),
                );
                unknown.pause_phase = Some(99);
                missions.insert("m-unknown".to_owned(), unknown);

                let waves = Arc::make_mut(&mut snap.waves);
                waves.clear();
                waves.insert(
                    "w-waiting".to_owned(),
                    v1::Wave {
                        r#ref: Some(v1::Ref {
                            kind: "waves".to_owned(),
                            id: "w-waiting".to_owned(),
                            ..Default::default()
                        }),
                        parent_id: "root-m-sealed".to_owned(),
                        generation: 2,
                        finished_count: 3,
                        required_count: 6,
                        sealed: true,
                        wake_receipt: None,
                        ..Default::default()
                    },
                );
                waves.insert(
                    "w-done".to_owned(),
                    v1::Wave {
                        r#ref: Some(v1::Ref {
                            kind: "waves".to_owned(),
                            id: "w-done".to_owned(),
                            ..Default::default()
                        }),
                        parent_id: "root-m-done".to_owned(),
                        generation: 2,
                        finished_count: 6,
                        required_count: 6,
                        sealed: true,
                        wake_receipt: Some(v1::Receipt::default()),
                        ..Default::default()
                    },
                );
                snap.update_status = None;
            },
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        let rows = items(s, None);
        let sealed = rows
            .iter()
            .find(|r| r.key == OngoingKey::Thread("m-sealed".to_owned()))
            .expect("sealed wave thread");
        assert_eq!(
            sealed.detail.as_deref(),
            Some("2 agents working, wave 3 of 6 done")
        );

        let done = rows
            .iter()
            .find(|r| r.key == OngoingKey::Thread("m-done".to_owned()))
            .expect("finished wave thread");
        assert_eq!(done.detail.as_deref(), Some("1 agent working"));

        let unknown = rows
            .iter()
            .find(|r| r.key == OngoingKey::Thread("m-unknown".to_owned()))
            .expect("unknown phase thread");
        assert!(unknown.actions.is_empty());
        assert_eq!(unknown.detail.as_deref(), Some("1 agent working"));
    });
}

#[gpui::test]
fn update_phases_and_jobs_precede_threads(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let set_update = |s: &mut crate::session::DesktopSession,
                      cx: &mut gpui::Context<crate::session::DesktopSession>,
                      phase: v1::UpdatePhase,
                      progress: Option<v1::UpdateProgress>| {
        s.publish_edit_for_test(
            |snap| {
                let missions = Arc::make_mut(&mut snap.missions);
                missions.clear();
                missions.insert(
                    "m1".to_owned(),
                    mission(
                        "m1",
                        "Alpha",
                        "p1",
                        v1::PausePhase::Live,
                        counts(1, 0, 0, 0, 0),
                    ),
                );
                snap.update_status = Some(Arc::new(v1::UpdateStatus {
                    phase: Some(phase as i32),
                    available: Some(v1::UpdateCandidate {
                        version: "0.2.0".to_owned(),
                        ..Default::default()
                    }),
                    staged: Some(v1::UpdateCandidate {
                        version: "0.2.0".to_owned(),
                        ..Default::default()
                    }),
                    progress,
                    ..Default::default()
                }));
            },
            cx,
        );
    };

    for hidden in [
        v1::UpdatePhase::Idle,
        v1::UpdatePhase::Checking,
        v1::UpdatePhase::RolledBack,
        v1::UpdatePhase::Failed,
    ] {
        session.update(cx, |s, cx| set_update(s, cx, hidden, None));
        session.read_with(cx, |s, _| {
            let rows = items(s, None);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].key, OngoingKey::Thread("m1".to_owned()));
            assert_eq!(running_update_count(s), 0);
        });
    }

    session.update(cx, |s, cx| {
        set_update(s, cx, v1::UpdatePhase::Available, None)
    });
    session.read_with(cx, |s, _| {
        let rows = items(s, None);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, OngoingKey::Update);
        assert_eq!(rows[0].title, "Update 0.2.0 available");
        assert_eq!(rows[0].progress, Progress::Idle);
        assert_eq!(
            rows[0].actions,
            vec![Action::StageUpdate("0.2.0".to_owned())]
        );
        assert_eq!(rows[0].jump, Jump::Updates);
        assert_eq!(running_update_count(s), 0);
    });

    session.update(cx, |s, cx| {
        set_update(
            s,
            cx,
            v1::UpdatePhase::Staging,
            Some(v1::UpdateProgress {
                downloaded_bytes: 50,
                total_bytes: 100,
            }),
        );
    });
    session.read_with(cx, |s, _| {
        let rows = items(s, None);
        assert_eq!(rows[0].title, "Downloading update 0.2.0");
        assert_eq!(
            rows[0].progress,
            Progress::Counted {
                done: 50,
                total: 100
            }
        );
        assert_eq!(rows[0].actions, vec![Action::CancelUpdate]);
        assert_eq!(running_update_count(s), 1);
    });

    session.update(cx, |s, cx| set_update(s, cx, v1::UpdatePhase::Staged, None));
    session.read_with(cx, |s, _| {
        let rows = items(s, None);
        assert_eq!(rows[0].title, "Update 0.2.0 ready to install");
        assert_eq!(rows[0].progress, Progress::Idle);
        assert_eq!(rows[0].actions, vec![Action::OpenUpdates]);
        assert_eq!(running_update_count(s), 0);
    });

    session.update(cx, |s, cx| {
        set_update(s, cx, v1::UpdatePhase::Draining, None)
    });
    session.read_with(cx, |s, _| {
        let rows = items(s, None);
        assert_eq!(rows[0].title, "Preparing update 0.2.0");
        assert_eq!(rows[0].progress, Progress::Busy);
        assert_eq!(rows[0].actions, vec![Action::CancelUpdate]);
        assert_eq!(running_update_count(s), 1);
    });

    session.update(cx, |s, cx| {
        set_update(s, cx, v1::UpdatePhase::Applying, None)
    });
    session.read_with(cx, |s, _| {
        let rows = items(s, None);
        assert_eq!(rows[0].title, "Installing update 0.2.0");
        assert_eq!(rows[0].progress, Progress::Busy);
        assert!(rows[0].actions.is_empty());
        assert_eq!(running_update_count(s), 1);
    });

    // The page's own filter is not read here; only the argument counts.
    session.update(cx, |s, _| s.center.project = Some("p1".to_owned()));
    session.read_with(cx, |s, _| {
        assert_eq!(items(s, None)[0].key, OngoingKey::Update);
        let rows = items(s, Some("p1"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, OngoingKey::Thread("m1".to_owned()));
    });
}

fn gib_tenths(tenths: u64) -> u64 {
    ((u128::from(tenths) * (1u128 << 30)) / 10) as u64
}

fn project_with_limit(id: &str, name: &str, memory_max_mib: u32) -> v1::Project {
    v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: id.to_owned(),
            ..Default::default()
        }),
        name: name.to_owned(),
        settings: Some(v1::ProjectSettings {
            memory_max_mib,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[gpui::test]
fn memory_line_formats_limited_and_shared_projects_only_when_limited(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let projects = Arc::make_mut(&mut snap.projects);
                projects.clear();
                projects.insert(
                    "p-larp".to_owned(),
                    project_with_limit("p-larp", "gta-larp", 0),
                );
                projects.insert(
                    "p-other".to_owned(),
                    project_with_limit("p-other", "sunrise", 0),
                );
            },
            cx,
        );
        s.set_resource_usage_for_test(
            Some(v1::GetResourceUsageResponse {
                unavailable_reason: None,
                pool_bytes: gib_tenths(541),
                shared_max_bytes: gib_tenths(541),
                rows: vec![v1::ProjectMemory {
                    project_id: "p-other".to_owned(),
                    used_bytes: gib_tenths(110),
                    max_bytes: None,
                    high_bytes: None,
                    state: Some(v1::LimitState::None as i32),
                    detail: String::new(),
                }],
                shared_error: None,
            }),
            None,
            cx,
        );
    });
    session.read_with(cx, |s, _| {
        assert_eq!(super::memory_line(s), None);
    });

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let projects = Arc::make_mut(&mut snap.projects);
                projects.insert(
                    "p-larp".to_owned(),
                    project_with_limit("p-larp", "gta-larp", 26 * 1024),
                );
            },
            cx,
        );
        s.set_resource_usage_for_test(
            Some(v1::GetResourceUsageResponse {
                unavailable_reason: None,
                pool_bytes: gib_tenths(541),
                shared_max_bytes: gib_tenths(281),
                rows: vec![
                    v1::ProjectMemory {
                        project_id: "p-larp".to_owned(),
                        used_bytes: gib_tenths(192),
                        max_bytes: Some(gib_tenths(260)),
                        high_bytes: None,
                        state: Some(v1::LimitState::Applied as i32),
                        detail: String::new(),
                    },
                    v1::ProjectMemory {
                        project_id: "p-other".to_owned(),
                        used_bytes: gib_tenths(110),
                        max_bytes: None,
                        high_bytes: None,
                        state: Some(v1::LimitState::None as i32),
                        detail: String::new(),
                    },
                ],
                shared_error: None,
            }),
            None,
            cx,
        );
    });
    session.read_with(cx, |s, _| {
        let line = super::memory_line(s).expect("memory line");
        assert_eq!(
            line.display_text(),
            "gta-larp 19.2 of 26 GB · others 11.0 of 28.1 GB"
        );
        assert!(!line.stale && !line.unavailable);
    });

    // A failed refresh keeps the last reading and marks it outdated.
    session.update(cx, |s, cx| {
        let last = s.resource_usage().response.as_deref().cloned();
        s.set_resource_usage_for_test(last, Some("timeout".to_owned()), cx);
    });
    session.read_with(cx, |s, _| {
        let line = super::memory_line(s).expect("stale memory line");
        assert!(line.stale);
        assert_eq!(
            line.display_text(),
            "gta-larp 19.2 of 26 GB · others 11.0 of 28.1 GB · outdated"
        );
    });
}

#[gpui::test]
fn unavailable_host_shows_reason_in_ongoing_only_when_a_limit_is_stored(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let projects = Arc::make_mut(&mut snap.projects);
                projects.clear();
                projects.insert(
                    "p-larp".to_owned(),
                    project_with_limit("p-larp", "gta-larp", 0),
                );
            },
            cx,
        );
        s.set_resource_usage_for_test(
            Some(v1::GetResourceUsageResponse {
                unavailable_reason: Some(
                    "systemd user manager 254 or newer is required".to_owned(),
                ),
                ..Default::default()
            }),
            None,
            cx,
        );
    });
    session.read_with(cx, |s, _| {
        assert_eq!(super::memory_line(s), None);
    });

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let projects = Arc::make_mut(&mut snap.projects);
                projects.insert(
                    "p-larp".to_owned(),
                    project_with_limit("p-larp", "gta-larp", 16 * 1024),
                );
            },
            cx,
        );
    });
    session.read_with(cx, |s, _| {
        let line = super::memory_line(s).expect("unavailable reason");
        assert!(line.unavailable);
        assert_eq!(
            line.display_text(),
            "systemd user manager 254 or newer is required"
        );
    });
}

#[gpui::test]
fn memory_line_for_project_filter_shows_only_when_that_project_has_a_limit(
    cx: &mut TestAppContext,
) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let projects = Arc::make_mut(&mut snap.projects);
                projects.clear();
                projects.insert(
                    "p-larp".to_owned(),
                    project_with_limit("p-larp", "gta-larp", 26 * 1024),
                );
                projects.insert(
                    "p-other".to_owned(),
                    project_with_limit("p-other", "sunrise", 0),
                );
            },
            cx,
        );
        s.set_resource_usage_for_test(
            Some(v1::GetResourceUsageResponse {
                unavailable_reason: None,
                pool_bytes: gib_tenths(541),
                shared_max_bytes: gib_tenths(281),
                rows: vec![
                    v1::ProjectMemory {
                        project_id: "p-larp".to_owned(),
                        used_bytes: gib_tenths(192),
                        max_bytes: Some(gib_tenths(260)),
                        high_bytes: None,
                        state: Some(v1::LimitState::Applied as i32),
                        detail: String::new(),
                    },
                    v1::ProjectMemory {
                        project_id: "p-other".to_owned(),
                        used_bytes: gib_tenths(110),
                        max_bytes: None,
                        high_bytes: None,
                        state: Some(v1::LimitState::None as i32),
                        detail: String::new(),
                    },
                ],
                shared_error: None,
            }),
            None,
            cx,
        );
    });

    session.read_with(cx, |s, _| {
        assert_eq!(
            super::memory_line_for(s, Some("p-larp"))
                .expect("limited project")
                .display_text(),
            "gta-larp 19.2 of 26 GB · others 11.0 of 28.1 GB"
        );
        assert_eq!(super::memory_line_for(s, Some("p-other")), None);
    });

    session.update(cx, |s, cx| {
        s.set_resource_usage_for_test(
            Some(v1::GetResourceUsageResponse {
                unavailable_reason: Some("cgroup v2 is required".to_owned()),
                ..Default::default()
            }),
            None,
            cx,
        );
    });
    session.read_with(cx, |s, _| {
        assert_eq!(
            super::memory_line_for(s, Some("p-larp"))
                .expect("unavailable for limited project")
                .display_text(),
            "cgroup v2 is required"
        );
        assert_eq!(super::memory_line_for(s, Some("p-other")), None);
    });
}

#[gpui::test]
fn memory_line_says_others_unknown_when_the_shared_use_cannot_be_read(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |snap| {
                let projects = Arc::make_mut(&mut snap.projects);
                projects.clear();
                projects.insert(
                    "p-larp".to_owned(),
                    project_with_limit("p-larp", "gta-larp", 26 * 1024),
                );
            },
            cx,
        );
    });
    for shared_max_bytes in [0, gib_tenths(281)] {
        session.update(cx, |s, cx| {
            s.set_resource_usage_for_test(
                Some(v1::GetResourceUsageResponse {
                    shared_max_bytes,
                    rows: vec![v1::ProjectMemory {
                        project_id: "p-larp".to_owned(),
                        used_bytes: gib_tenths(192),
                        max_bytes: Some(gib_tenths(260)),
                        state: Some(v1::LimitState::Applied as i32),
                        ..Default::default()
                    }],
                    shared_error: Some("failed to read the shared slice".to_owned()),
                    ..Default::default()
                }),
                None,
                cx,
            );
        });
        session.read_with(cx, |s, _| {
            let line = super::memory_line(s).expect("memory line");
            assert_eq!(
                line.display_text(),
                "gta-larp 19.2 of 26 GB · others unknown"
            );
        });
    }
}
