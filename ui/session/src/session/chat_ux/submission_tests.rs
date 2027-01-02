use std::sync::Arc;

use akort_client::shadow::atlas::{
    AGENT_MAP_VIEW, MISSION_LIVE, THREAD_COORDINATOR, THREAD_MAP_VIEW,
};
use akort_client::{AkortStore, SendOptions};
use gpui::{Entity, TestAppContext};

use super::outgoing::OutgoingPhase;
use super::saving::ComposedMessage;
use super::submission::{SubmissionGuard, is_submitting};
use crate::composer::delivery::{TURN_LOADING, TurnState};
use crate::session::{DesktopSession, PanelTab};
use crate::test_support::{open_transcripts, shadow_session, test_runtime, wait_until};
use crate::v1::SendDeliveryMode as Mode;

#[gpui::test]
fn guard_is_per_thread_and_released_by_drop(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        let first = SubmissionGuard::acquire("a", cx).expect("free thread");
        assert!(SubmissionGuard::acquire("a", cx).is_none());
        assert!(
            is_submitting("a", cx),
            "a refused claim must not release it"
        );
        assert!(SubmissionGuard::acquire("b", cx).is_some());
        assert!(!is_submitting("b", cx));
        drop(first);
        assert!(!is_submitting("a", cx));
    });
}

#[gpui::test]
async fn guard_is_released_when_its_task_is_dropped(cx: &mut gpui::TestAppContext) {
    let guard = cx.update(|cx| SubmissionGuard::acquire("a", cx).expect("free thread"));
    let task = cx.spawn(async move |_| {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    cx.run_until_parked();
    assert!(cx.update(|cx| is_submitting("a", cx)));
    drop(task);
    cx.run_until_parked();
    assert!(!cx.update(|cx| is_submitting("a", cx)));
}

#[gpui::test]
fn restart_submitted_for_a_turn_that_ended_during_uploads_is_queued(cx: &mut gpui::TestAppContext) {
    let (rt, store, session) = running_coordinator(cx);
    let submission = session.update(cx, |s, cx| {
        let submission = s
            .begin_submission(THREAD_COORDINATOR, cx)
            .expect("free thread");
        for mode in [Mode::Restart, Mode::Queue] {
            assert_eq!(s.mode_at_dispatch(&submission, mode, cx), mode);
        }
        submission
    });
    let old = session.read_with(cx, |s, _| s.current_turn(THREAD_COORDINATOR));
    restart_coordinator(&rt, &store, "new turn");
    wait_until(cx, &rt, &session, |s| {
        s.current_turn(THREAD_COORDINATOR) != old
    });
    session.update(cx, |s, cx| {
        assert_eq!(
            s.mode_at_dispatch(&submission, Mode::Restart, cx),
            Mode::Queue
        );
        assert!(s.toasts.iter().any(|t| t.title.contains("queued instead")));
    });
}

/// The coordinator on a turn this session knows.
fn running_coordinator(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    AkortStore,
    Entity<DesktopSession>,
) {
    let (rt, store, session) = shadow_session(cx);
    restart_coordinator(&rt, &store, "first turn");
    wait_until(cx, &rt, &session, |s| {
        matches!(s.turn_state(THREAD_COORDINATOR), TurnState::Running(_))
    });
    (rt, store, session)
}

fn restart_coordinator(rt: &tokio::runtime::Runtime, store: &AkortStore, text: &str) {
    let options = SendOptions {
        delivery_mode: Some(Mode::Restart),
        ..Default::default()
    };
    rt.block_on(store.send_message_with_options(THREAD_COORDINATOR, text, options))
        .expect("restart accepted");
}

fn covering(cx: &TestAppContext, session: &Entity<DesktopSession>) -> usize {
    session.read_with(cx, |s, _| s.turns.covering(THREAD_MAP_VIEW).len())
}

#[gpui::test]
fn grids_follow_the_turns_of_their_own_panes_while_shown(cx: &mut TestAppContext) {
    let (rt, store, session) = shadow_session(cx);
    let before = open_transcripts(&store);
    let main = [(AGENT_MAP_VIEW, THREAD_MAP_VIEW)];
    let popout = Some(MISSION_LIVE.to_owned());
    session.update(cx, |s, cx| {
        s.set_tab(PanelTab::Grid, cx);
        assert_eq!(
            s.pane_steer_block(AGENT_MAP_VIEW, THREAD_MAP_VIEW),
            Some(TURN_LOADING)
        );
        for _ in 0..3 {
            s.follow_grid_turns(None, main.into_iter());
            s.follow_grid_turns(popout.clone(), main.into_iter());
        }
    });
    assert_eq!(covering(cx, &session), 2);
    assert_eq!(open_transcripts(&store), before + 2);
    wait_until(cx, &rt, &session, |s| {
        s.pane_steer_block(AGENT_MAP_VIEW, THREAD_MAP_VIEW)
            .is_none()
    });

    session.update(cx, |s, cx| s.set_tab(PanelTab::Tree, cx));
    assert_eq!(covering(cx, &session), 1, "the detached grid is still open");
    session.update(cx, |s, _| {
        s.follow_grid_turns(popout.clone(), std::iter::empty())
    });
    assert_eq!(covering(cx, &session), 0);
    session.update(cx, |s, _| s.release_grid_turns(&popout));
    assert_eq!(open_transcripts(&store), before);
}

#[gpui::test]
fn a_thread_switch_does_not_vouch_for_the_old_transcript(cx: &mut TestAppContext) {
    let (rt, _store, session) = running_coordinator(cx);
    session.update(cx, |s, cx| {
        s.select_mission(MISSION_LIVE.to_owned(), cx);
        assert_eq!(s.turn_state(THREAD_COORDINATOR), TurnState::Loading);
    });
    wait_until(cx, &rt, &session, |s| {
        matches!(s.turn_state(THREAD_COORDINATOR), TurnState::Running(_))
    });
}

/// The runtime below the sender's task goes away, so the task dies without an outcome.
#[gpui::test]
fn a_send_whose_task_dies_keeps_its_message_and_says_so(cx: &mut TestAppContext) {
    const TEXT: &str = "Look at the map";
    let (rt, store, session) = shadow_session(cx);
    let dying = test_runtime();
    session.update(cx, |s, cx| {
        s.rt = dying.clone();
        let submission = s.begin_submission(THREAD_COORDINATOR, cx);
        let message = ComposedMessage::text_only(String::new(), TEXT.to_owned());
        let submission = submission.expect("free thread");
        s.save_then_send(submission, message, cx, |s, submission, _, cx| {
            let options = SendOptions::default();
            s.dispatch_submission(submission, TEXT.to_owned(), options, cx);
        });
    });
    cx.run_until_parked();
    session.update(cx, |s, _| s.rt = rt.clone());
    let dying = Arc::into_inner(dying).expect("nobody else holds the runtime");
    dying.shutdown_background();
    cx.run_until_parked();

    let assert_kept = |s: &DesktopSession, cx: &gpui::App| {
        let sent: Vec<_> = s.outgoing_in(THREAD_COORDINATOR).collect();
        assert_eq!((sent.len(), sent[0].body.as_str()), (1, TEXT));
        assert_eq!(s.outgoing_phase(sent[0], cx), OutgoingPhase::AwaitingReply);
    };
    session.update(cx, |s, cx| {
        assert!(s.last_error.is_some());
        assert_kept(s, cx);
        assert!(s.composer_content(THREAD_COORDINATOR, cx).is_empty());
        // Nobody can say how far it got, so another Enter must not send a second message.
        assert!(s.begin_submission(THREAD_COORDINATOR, cx).is_none());
        assert_kept(s, cx);
    });
    assert!(store.snapshot().sent.is_empty());
}
