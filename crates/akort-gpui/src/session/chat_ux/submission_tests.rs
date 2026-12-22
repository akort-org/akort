use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_MAP_VIEW, ENV_LOCAL, MISSION_LIVE, THREAD_COORDINATOR, THREAD_MAP_VIEW,
};
use akort_client::{AkortStore, BackendMode, DeviceScope, SendOptions, connect};
use gpui::{AppContext as _, Entity, TestAppContext};

use super::submission::{SubmissionGuard, is_submitting};
use crate::session::{DesktopSession, PanelTab, WindowKey, bootstrap_store};
use crate::v1::SendDeliveryMode as Mode;
use crate::views::agent_chat::delivery::{TURN_LOADING, TurnState};
use crate::views::popout::PopoutView;

fn shadow_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    AkortStore,
    Entity<DesktopSession>,
) {
    // Single-threaded: GPUI's test scheduler rejects wakes from other threads.
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.unwrap();
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.unwrap();
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "shadow",
            mission_id,
            false,
            cx,
        )
    });
    (rt, store, session)
}

fn wait_until(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    session: &Entity<DesktopSession>,
    pred: impl Fn(&DesktopSession) -> bool,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !session.read_with(cx, |s, _| pred(s)) {
        assert!(std::time::Instant::now() < deadline, "condition not met");
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(5)).await });
        cx.run_until_parked();
    }
}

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
            .begin_submission(THREAD_COORDINATOR, "again".to_owned(), cx)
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

/// Transcript interests the store really has open.
fn open_transcripts(store: &AkortStore) -> usize {
    let snapshot = store.snapshot();
    let ids = snapshot.interests.iter().map(|status| &status.interest_id);
    ids.filter(|id| id.contains("transcript")).count()
}

#[gpui::test]
fn every_window_closes_exactly_the_transcripts_it_opened(cx: &mut TestAppContext) {
    let (rt, store, session) = shadow_session(cx);
    let known = |s: &DesktopSession| s.known_turn(THREAD_MAP_VIEW).is_some();
    let before = open_transcripts(&store);
    assert!(!session.read_with(cx, |s, _| known(s)));
    session.update(cx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_MAP_VIEW, cx));
    });
    wait_until(cx, &rt, &session, known);

    let popout = |cx: &mut TestAppContext, key: WindowKey| {
        let session = session.clone();
        cx.add_window(|window, cx| PopoutView::new(session, key, window, cx))
    };
    let chat = popout(cx, WindowKey::agent(MISSION_LIVE, AGENT_MAP_VIEW));
    let other = popout(cx, WindowKey::agent(MISSION_LIVE, AGENT_COORDINATOR));
    cx.run_until_parked();
    assert_eq!(covering(cx, &session), 2, "the inline chat and its pop-out");
    assert_eq!(open_transcripts(&store), before + 3);

    session.update(cx, |s, cx| s.back_to_tree(cx));
    wait_until(cx, &rt, &session, known);
    assert_eq!(
        open_transcripts(&store),
        before + 2,
        "the pop-out keeps its own"
    );

    other
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert_eq!(covering(cx, &session), 1);
    chat.update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert_eq!(covering(cx, &session), 0);
    assert_eq!(open_transcripts(&store), before);
    assert!(!session.read_with(cx, |s, _| known(s)));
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
