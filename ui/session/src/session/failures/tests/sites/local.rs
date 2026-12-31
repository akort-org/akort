//! Local refusal and synchronous failure sites that do not round-trip through a host.

use gpui::TestAppContext;

use super::super::quiet_session;
use crate::composer::delivery::NO_TURN;
use crate::session::failures::Failure;
use crate::session::{AgentTarget, ToastKind};
use crate::v1;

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
