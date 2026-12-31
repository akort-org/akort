//! Real failing calls across the session's error sites: each reports once and shows at most one toast.

mod client;

use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use akort_client::{ClientError, QueueEdit};
use gpui::TestAppContext;

use super::quiet_session;
use crate::composer::delivery::NO_TURN;
use crate::session::failures::Failure;
use crate::session::{AgentTarget, GuideLoad, QueueItemBase, ToastKind};
use crate::test_support::{shadow_session, wait_until};
use crate::v1;
use client::intercepted_session;

#[gpui::test]
fn run_receipt_with_toast_logs_once_with_one_toast(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.run_receipt_with_toast(
            "rename thread",
            Box::pin(async { Err(ClientError::Transport("offline".into())) }),
            None,
            cx,
            |_, _, _| {},
        );
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
    });
}

#[gpui::test]
fn run_read_failure_logs_once_without_toast(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.run(
            "refresh imports",
            Box::pin(async { Err::<(), _>(ClientError::Unauthorized("denied".into())) }),
            cx,
            |_, _, _| {},
        );
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert!(s.toasts.is_empty());
    });
}

#[gpui::test]
fn run_owner_only_read_is_neither_logged_nor_toasted(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.run(
            "refresh accounts",
            Box::pin(async { Err::<(), _>(ClientError::OwnerOnly("owner only".into())) }),
            cx,
            |_, _, _| {},
        );
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert!(s.center.log.is_empty());
        assert!(s.toasts.is_empty());
    });
}

fn seed_queued_prompt(env: &client::InterceptedSession, text: &str) -> QueueItemBase {
    env.sync_rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut changes = env.store.changes();
            env.store
                .queue_message(THREAD_COORDINATOR, text)
                .await
                .expect("queue prompt");
            loop {
                let snap = env.store.snapshot();
                if let Some(item) = snap
                    .queue
                    .values()
                    .find(|item| item.thread_id == THREAD_COORDINATOR && item.text_preview == text)
                {
                    let id = item.r#ref.as_ref().expect("queue ref").id.clone();
                    return QueueItemBase::of(&snap, &id).expect("queue item base");
                }
                changes.changed().await.expect("store feed closed");
            }
        })
        .await
        .expect("queued item did not arrive")
    })
}

#[gpui::test]
fn queue_change_real_failure_logs_once_with_one_toast(cx: &mut TestAppContext) {
    let env = intercepted_session(cx);
    env.session.update(cx, |s, _| s.detach_store_feed());
    let base = seed_queued_prompt(&env, "First prompt");
    env.faults.edit_queue_calls.store(0, Ordering::SeqCst);
    env.faults.refuse_edit_queue.store(true, Ordering::SeqCst);

    env.session.update(cx, |s, cx| {
        s.replace_queue_item(base, "Edited prompt".into(), cx, |_, _, _| {});
    });
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.last_error.is_some()
    });
    assert_eq!(env.faults.edit_queue_calls.load(Ordering::SeqCst), 1);
    env.session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
    });
}

#[gpui::test]
fn replace_queue_item_changed_before_task_runs_does_not_upload_send_log_or_toast(
    cx: &mut TestAppContext,
) {
    let env = intercepted_session(cx);
    env.session.update(cx, |s, _| s.detach_store_feed());
    let base = seed_queued_prompt(&env, "First prompt");
    assert!(
        !base.is_superseded(&env.store.snapshot()),
        "prompt is still current at click time"
    );

    env.session.update(cx, |s, cx| {
        s.replace_queue_item(base.clone(), "Outdated edit".into(), cx, |_, _, _| {});
    });

    // Mutate the prompt on sync_rt before session_rt polls the spawned replace task.
    env.sync_rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut changes = env.store.changes();
            env.store
                .edit_queue(
                    &base.item_id,
                    QueueEdit::Replace("Newer from elsewhere".into()),
                )
                .await
                .expect("newer edit");
            while !base.is_superseded(&env.store.snapshot()) {
                changes.changed().await.expect("store feed closed");
            }
        })
        .await
        .expect("newer edit did not land");
    });

    env.faults.stage_calls.store(0, Ordering::SeqCst);
    env.faults.edit_queue_calls.store(0, Ordering::SeqCst);
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.last_error.is_some()
    });
    assert_eq!(env.faults.stage_calls.load(Ordering::SeqCst), 0);
    assert_eq!(env.faults.edit_queue_calls.load(Ordering::SeqCst), 0);
    env.session.read_with(cx, |s, _| {
        assert_eq!(
            s.last_error.as_deref(),
            Some("edit queue: conflict: this prompt changed; nothing was saved")
        );
        assert!(s.center.log.is_empty());
        assert!(s.toasts.is_empty());
    });
}

#[gpui::test]
fn run_receipt_with_result_carries_manifest_id(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let manifest_id = "manifest-42".to_owned();
        s.run_receipt_with_result(
            "commit import",
            Box::pin(async { Err(ClientError::Transport("offline".into())) }),
            move |message| Failure::action(message, None).with_manifest(manifest_id),
            cx,
            |_, _, _| {},
        );
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.center.log[0].manifest_id.as_deref(), Some("manifest-42"));
        assert_eq!(s.toasts.len(), 1);
    });
}

#[gpui::test]
fn pr_guide_failure_logs_once_without_toast(cx: &mut TestAppContext) {
    let env = intercepted_session(cx);
    env.session.update(cx, |s, _| s.detach_store_feed());
    env.faults.guide_calls.store(0, Ordering::SeqCst);
    env.faults.fail_guide.store(true, Ordering::SeqCst);

    env.session.update(cx, |s, cx| {
        s.refresh_pr_guide("pr-1", cx);
    });
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.last_error.is_some()
    });
    assert_eq!(env.faults.guide_calls.load(Ordering::SeqCst), 1);
    env.session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert!(s.toasts.is_empty());
    });
}

#[gpui::test]
fn overlapping_schedule_list_refresh_clears_earlier_failure(cx: &mut TestAppContext) {
    let env = intercepted_session(cx);
    env.session.update(cx, |s, _| s.detach_store_feed());
    let (tx1, rx1) = tokio::sync::oneshot::channel();
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    {
        let mut replies = env.faults.schedule_replies.lock();
        replies.push_back(rx1);
        replies.push_back(rx2);
    }

    env.session.update(cx, |s, cx| {
        s.refresh_scheduled_tasks(None, cx);
        s.refresh_scheduled_tasks(None, cx);
    });
    tx1.send(Err(ClientError::Transport("offline".into())))
        .expect("fail first refresh");
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.last_error.is_some()
    });

    tx2.send(Ok(v1::ListScheduledTasksResponse::default()))
        .expect("succeed second refresh");
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.schedules_ui.is_listed && s.schedules_ui.list_error.is_none()
    });
    env.session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
    });
}

#[gpui::test]
fn late_schedule_list_failure_does_not_overwrite_later_success(cx: &mut TestAppContext) {
    let env = intercepted_session(cx);
    env.session.update(cx, |s, _| s.detach_store_feed());
    let (tx1, rx1) = tokio::sync::oneshot::channel();
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    {
        let mut replies = env.faults.schedule_replies.lock();
        replies.push_back(rx1);
        replies.push_back(rx2);
    }

    env.session.update(cx, |s, cx| {
        s.refresh_scheduled_tasks(None, cx);
        s.refresh_scheduled_tasks(None, cx);
    });
    tx2.send(Ok(v1::ListScheduledTasksResponse::default()))
        .expect("succeed second refresh");
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.schedules_ui.is_listed
    });

    tx1.send(Err(ClientError::Transport("stale offline".into())))
        .expect("fail first refresh late");
    for _ in 0..8 {
        env.session_rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
    }
    env.session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(s.schedules_ui.list_error, None);
        assert!(s.center.log.is_empty());
    });
}

#[gpui::test]
fn pr_guide_success_does_not_clear_another_pr_guides_same_text_error(cx: &mut TestAppContext) {
    let env = intercepted_session(cx);
    env.session.update(cx, |s, _| s.detach_store_feed());
    env.faults.fail_guide.store(true, Ordering::SeqCst);

    env.session
        .update(cx, |s, cx| s.refresh_pr_guide("pr-a", cx));
    wait_until(cx, &env.session_rt, &env.session, |s| {
        matches!(s.pr_guide_load("pr-a"), Some(GuideLoad::Failed(_)))
    });
    env.session
        .update(cx, |s, cx| s.refresh_pr_guide("pr-b", cx));
    wait_until(cx, &env.session_rt, &env.session, |s| {
        matches!(s.pr_guide_load("pr-b"), Some(GuideLoad::Failed(_)))
    });
    let expected = env
        .session
        .read_with(cx, |s, _| s.last_error.clone().expect("pr-b error shown"));

    env.faults.fail_guide.store(false, Ordering::SeqCst);
    env.session
        .update(cx, |s, cx| s.refresh_pr_guide("pr-a", cx));
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.pr_guide_load("pr-a") == Some(&GuideLoad::Loaded)
    });
    env.session.read_with(cx, |s, _| {
        assert_eq!(
            s.last_error.as_deref(),
            Some(expected.as_str()),
            "pr-a's success must not clear pr-b's error"
        );
    });

    env.session
        .update(cx, |s, cx| s.refresh_pr_guide("pr-b", cx));
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.pr_guide_load("pr-b") == Some(&GuideLoad::Loaded)
    });
    env.session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
    });
}

#[gpui::test]
fn project_and_doc_forms_use_shown_while_direct_actions_toast(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.docs_mark_verified_then(
            "missing-proj",
            "missing-doc",
            "deadbeef",
            Failure::shown,
            cx,
            |_, _, _| {},
        );
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert!(s.toasts.is_empty());
    });

    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.docs_mark_verified("missing-proj", "missing-doc", "deadbeef", cx);
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.toasts.len(), 1);
    });

    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.update_project_settings_with_callback(
            "missing-proj".into(),
            Some("New".into()),
            None,
            false,
            None,
            None,
            false,
            Vec::new(),
            None,
            cx,
            |_, _, _| {},
        );
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert!(s.toasts.is_empty());
    });

    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.toggle_project_archived("missing-proj".into(), true, cx);
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.toasts.len(), 1);
    });
}

#[gpui::test]
fn refused_before_sending_sites_are_not_logged(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.start_named_sign_in("claude", "", cx);
        assert!(s.last_error.is_some());
        assert!(s.center.log.is_empty());
        assert!(s.toasts.is_empty());
    });

    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        let target = AgentTarget {
            mission_id: "m-1".into(),
            agent_id: "a-1".into(),
            thread_id: "no-active-turn".into(),
        };
        s.steer_queue_item(&target, "item-1", cx);
        assert_eq!(s.last_error.as_deref(), Some("steer: no active turn"));
        assert!(s.center.log.is_empty());
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
    });

    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        let target = AgentTarget {
            mission_id: "m-1".into(),
            agent_id: "a-1".into(),
            thread_id: "idle-thread".into(),
        };
        s.submit_pane_draft(&target, "hello", true, cx);
        assert_eq!(s.last_error.as_deref(), Some(NO_TURN));
        assert!(s.center.log.is_empty());
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Info);
        assert_eq!(
            s.toasts[0].detail.as_deref(),
            Some("Your message is still in the composer")
        );
    });

    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.rename_mission("mission-1".into(), "   ".into(), cx);
        assert_eq!(
            s.last_error.as_deref(),
            Some("Thread title cannot be empty")
        );
        assert!(s.center.log.is_empty());
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].title, "Thread title cannot be empty");
    });
}

#[gpui::test]
fn answer_builder_error_and_stale_turn_are_not_logged_but_real_refusal_is(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.approve_model("", v1::ModelApprovalBinding::default(), cx);
        assert!(s.last_error.is_some());
        assert!(s.center.log.is_empty());
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
    });

    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        let stale = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::StaleTurn as i32),
                ..Default::default()
            }),
            ..Default::default()
        };
        s.report_submission_receipt("steer", stale, cx);
        assert_eq!(
            s.last_error.as_deref(),
            Some("The turn changed, so your message was not sent")
        );
        assert!(s.center.log.is_empty());
        assert_eq!(s.toasts.len(), 1);

        let real = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Failed as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::InvalidArgument as i32),
                ..Default::default()
            }),
            ..Default::default()
        };
        s.report_submission_receipt("send", real, cx);
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.toasts.len(), 2);
    });
}

#[gpui::test]
fn schedule_run_host_failure_is_not_logged_while_unconfirmed_is(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        let failed = v1::ScheduledTask {
            title: "Nightly".into(),
            last_run_status: Some(v1::ScheduledTaskRunStatus::Failed as i32),
            last_error: Some("branch missing".into()),
            ..Default::default()
        };
        s.report_recorded_run(Some(&failed), cx);
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|e| e.contains("Nightly"))
        );
        assert!(s.center.log.is_empty());
        assert_eq!(s.toasts.len(), 1);
    });

    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.report_recorded_run(None, cx);
        assert!(s.last_error.is_some());
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.toasts.len(), 1);
    });
}

#[gpui::test]
fn setup_choice_failure_keeps_status_notice(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.status_notice = Some("Connecting…".into());
        s.report_failure(
            Failure::action("Couldn't save your setup choice: disk full", None)
                .keep_status_notice(),
            cx,
        );
        assert_eq!(s.status_notice.as_deref(), Some("Connecting…"));
        assert!(s.last_error.is_some());
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.toasts.len(), 1);
    });
}
