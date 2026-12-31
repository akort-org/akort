//! Real failing calls across the session's error sites: each reports once and shows at most one toast.

mod client;
mod local;

use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use akort_client::{ClientError, QueueEdit};
use gpui::TestAppContext;

use crate::session::failures::Failure;
use crate::session::{GuideLoad, QueueItemBase, ToastKind};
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

/// The store shows the rows of an overtaken full list, so the page must not go on loading.
#[gpui::test]
fn a_full_schedule_list_counts_although_a_later_request_was_faster(cx: &mut TestAppContext) {
    let env = intercepted_session(cx);
    env.session.update(cx, |s, _| s.detach_store_feed());
    let (full, full_reply) = tokio::sync::oneshot::channel();
    let (project, project_reply) = tokio::sync::oneshot::channel();
    env.faults
        .schedule_replies
        .lock()
        .extend([full_reply, project_reply]);
    env.session.update(cx, |s, cx| {
        s.refresh_scheduled_tasks(None, cx);
        s.refresh_scheduled_tasks(Some("project".to_owned()), cx);
    });
    project
        .send(Err(ClientError::Transport("offline".into())))
        .expect("fail the later request");
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.schedules_ui.list_error.is_some()
    });
    assert!(!env.session.read_with(cx, |s, _| s.schedules_ui.is_listed));

    full.send(Ok(v1::ListScheduledTasksResponse::default()))
        .expect("answer the full list");
    wait_until(cx, &env.session_rt, &env.session, |s| {
        s.schedules_ui.is_listed
    });
    let is_error_kept = env
        .session
        .read_with(cx, |s, _| s.schedules_ui.list_error.is_some());
    assert!(is_error_kept, "the later request did fail");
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
