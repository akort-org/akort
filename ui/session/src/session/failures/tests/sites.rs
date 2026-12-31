//! Real failing calls across the session's error sites: each reports once and shows at most one toast.

use akort_client::ClientError;
use gpui::TestAppContext;

use super::quiet_session;
use crate::session::failures::Failure;
use crate::session::{AgentTarget, QueueItemBase, ToastKind};
use crate::test_support::{shadow_session, wait_until};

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
            Box::pin(async { Err::<(), _>(ClientError::Transport("offline".into())) }),
            cx,
            |_, _, _| {},
        );
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert!(s.toasts.is_empty());
    });
}

#[gpui::test]
fn replace_queue_item_logs_once_with_one_toast(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let base = QueueItemBase {
            item_id: "missing-item".into(),
            revision: 1,
            preview: "old".into(),
        };
        s.replace_queue_item(base, "new".into(), cx, |_, _, _| {});
    });
    wait_until(cx, &rt, &session, |s| s.last_error.is_some());
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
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
        assert_eq!(s.center.log[0].manifest_id.as_deref(), Some("manifest-42"));
        assert_eq!(s.toasts.len(), 1);
    });
}

#[gpui::test]
fn shown_error_site_logs_once_without_toast(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        s.start_named_sign_in("claude", "", cx);
        assert!(s.last_error.is_some());
        assert_eq!(s.center.log.len(), 1);
        assert!(s.toasts.is_empty());
    });
}

#[gpui::test]
fn steer_without_active_turn_logs_once_with_one_toast(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        let target = AgentTarget {
            mission_id: "m-1".into(),
            agent_id: "a-1".into(),
            thread_id: "no-active-turn".into(),
        };
        s.steer_queue_item(&target, "item-1", cx);
        assert_eq!(s.last_error.as_deref(), Some("steer: no active turn"));
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
    });
}

#[gpui::test]
fn rename_mission_empty_title_shows_toast_without_logging(cx: &mut TestAppContext) {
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
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
    });
}

#[gpui::test]
fn refuse_steer_in_pane_logs_once_with_one_toast(cx: &mut TestAppContext) {
    let session = quiet_session(cx);
    session.update(cx, |s, cx| {
        let target = AgentTarget {
            mission_id: "m-1".into(),
            agent_id: "a-1".into(),
            thread_id: "idle-thread".into(),
        };
        s.submit_pane_draft(&target, "hello", true, cx);
        assert!(s.last_error.is_some());
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(s.toasts[0].kind, ToastKind::Error);
    });
}
