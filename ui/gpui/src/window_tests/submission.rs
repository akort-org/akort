//! What the main window and its pop-outs follow on the store.

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_MAP_VIEW, MISSION_LIVE, THREAD_MAP_VIEW,
};
use gpui::TestAppContext;

use crate::views::popout::PopoutView;
use akort_ui_session::session::{DesktopSession, WindowKey};
use akort_ui_session::test_support::{open_transcripts, shadow_session, wait_until};

#[gpui::test]
fn every_window_closes_exactly_the_transcripts_it_opened(cx: &mut TestAppContext) {
    let (rt, store, session) = shadow_session(cx);
    let covering = |cx: &TestAppContext| {
        session.read_with(cx, |s, _| s.covering_for_test(THREAD_MAP_VIEW).len())
    };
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
    assert_eq!(covering(cx), 2, "the inline chat and its pop-out");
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
    assert_eq!(covering(cx), 1);
    chat.update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert_eq!(covering(cx), 0);
    assert_eq!(open_transcripts(&store), before);
    assert!(!session.read_with(cx, |s, _| known(s)));
}
