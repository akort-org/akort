//! Moving between a Lead's chat and its Worker's, in the panel and in windows of their own.

use std::sync::Arc;

use akort_client::AkortStore;
use gpui::{Modifiers, TestAppContext, VisualTestContext, WindowId};

use super::scale::ScaleApp;
use crate::v1;
use akort_ui_session::composer::inputs::{focus_composer_for_thread, is_any_composer_focused};
use akort_ui_session::session::{DesktopSession, WindowKey, WindowSlot};
use akort_ui_session::test_support::open_transcripts;
use akort_ui_session::test_support::scale::{Scale, mission_id, summarize_threads};

const LEAD: &str = "worker-0000";
const LEAD_THREAD: &str = "thread-worker-0000";
const WORKER: &str = "worker-0001";
const WORKER_THREAD: &str = "thread-worker-0001";
const BACK: &str = "ctrl-shift-b";
const PARENT_LINK: &str = "agent-chat-parent";
const BACK_BUTTON: &str = "agent-chat-previous";
const WORKER_CARD: &str = "agent-chat-spawn-worker-0001";

/// Thread 0, where the Lead started the Worker and its chat says so.
fn open(cx: &mut TestAppContext) -> (ScaleApp, AkortStore) {
    let scale = Scale {
        visible_rows: 20,
        other_rows: 60,
        agents: 6,
        threads: 4,
        projects: 1,
    };
    let mut app = ScaleApp::open(scale, cx);
    app.publish(|snapshot| {
        let agents = Arc::make_mut(&mut snapshot.agents);
        let worker = agents.get_mut(WORKER).expect("the Worker");
        worker.parent_id = Some(LEAD.to_owned());
        let started = v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                kind: "transcript".to_owned(),
                id: "item-spawn".to_owned(),
                ..Default::default()
            }),
            thread_id: LEAD_THREAD.to_owned(),
            turn_id: "turn-spawn".to_owned(),
            body: Some(v1::transcript_item::Body::Spawn(v1::SpawnNotice {
                child_agent_id: WORKER.to_owned(),
                role_key: "worker".to_owned(),
                title: "Worker".to_owned(),
            })),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.transcript).insert("item-spawn".to_owned(), started);
        summarize_threads(snapshot);
    });
    let store = app.session.read_with(cx, |s, _| s.store.clone());
    (app, store)
}

fn open_inline(app: &mut ScaleApp, agent_id: &str) {
    app.act(|s, cx| assert!(s.open_agent_inline_by_id(agent_id, cx)));
}

fn inline(app: &ScaleApp) -> Option<String> {
    let id = |s: &DesktopSession| s.inline_agent.as_ref().map(|t| t.agent_id.clone());
    app.session.read_with(&app.vcx, |s, _| id(s))
}

fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx.debug_bounds(selector);
    let at = bounds.unwrap_or_else(|| panic!("{selector} is not drawn"));
    vcx.simulate_click(at.center(), Modifiers::none());
    vcx.run_until_parked();
}

fn focus_composer(vcx: &mut VisualTestContext, thread_id: &str) {
    vcx.update(|window, cx| {
        assert!(focus_composer_for_thread(thread_id, window, cx));
        assert!(is_any_composer_focused(window, cx));
    });
    vcx.run_until_parked();
}

/// Asks for the agent's own window from the main one, as Pop out does.
fn ask_popout(app: &mut ScaleApp, agent_id: &str) {
    let session = app.session.clone();
    let key = WindowKey::agent(mission_id(0), agent_id);
    app.vcx.update(|window, cx| {
        session.update(cx, |s, cx| s.open_or_focus_popout(key, window, cx));
    });
    app.vcx.run_until_parked();
}

/// The window that was opened for `agent_id`.
fn popout_of(app: &ScaleApp, agent_id: &str, cx: &TestAppContext) -> VisualTestContext {
    let key = WindowKey::agent(mission_id(0), agent_id);
    let slot = app
        .session
        .read_with(cx, |s, _| s.window_registry.get(&key).copied());
    let Some(WindowSlot::Open(handle)) = slot else {
        panic!("no window for {agent_id}: {slot:?}");
    };
    VisualTestContext::from_window(handle, cx)
}

fn id_of(vcx: &mut VisualTestContext) -> WindowId {
    vcx.update(|window, _| window.window_handle().window_id())
}

fn shown(app: &ScaleApp, window_id: WindowId) -> Option<String> {
    app.session.read_with(&app.vcx, |s, _| {
        s.popout_target(window_id).map(|t| t.agent_id.clone())
    })
}

fn active(cx: &mut TestAppContext) -> Option<WindowId> {
    cx.update(|cx| cx.active_window().map(|window| window.window_id()))
}

#[gpui::test]
fn the_parent_link_returns_to_the_lead(cx: &mut TestAppContext) {
    let (mut app, _) = open(cx);
    open_inline(&mut app, LEAD);
    assert!(
        app.vcx.debug_bounds(PARENT_LINK).is_none(),
        "the Coordinator is no parent link"
    );
    assert!(app.vcx.debug_bounds(BACK_BUTTON).is_none());
    click(&mut app.vcx, WORKER_CARD);
    assert_eq!(inline(&app).as_deref(), Some(WORKER));
    click(&mut app.vcx, PARENT_LINK);
    assert_eq!(inline(&app).as_deref(), Some(LEAD));
    click(&mut app.vcx, BACK_BUTTON);
    assert_eq!(inline(&app).as_deref(), Some(WORKER));
}

#[gpui::test]
fn back_works_from_the_composer_of_the_panel(cx: &mut TestAppContext) {
    let (mut app, _) = open(cx);
    open_inline(&mut app, LEAD);
    open_inline(&mut app, WORKER);
    focus_composer(&mut app.vcx, WORKER_THREAD);
    app.vcx.simulate_keystrokes(BACK);
    assert_eq!(inline(&app).as_deref(), Some(LEAD));
    app.vcx.simulate_keystrokes(BACK);
    assert_eq!(inline(&app).as_deref(), Some(LEAD), "nothing came before");
}

#[gpui::test]
fn back_leaves_covered_pages_and_other_missions_alone(cx: &mut TestAppContext) {
    let (mut app, _) = open(cx);
    open_inline(&mut app, LEAD);
    open_inline(&mut app, WORKER);
    app.vcx.simulate_keystrokes("ctrl-k");
    app.vcx.simulate_keystrokes(BACK);
    assert_eq!(inline(&app).as_deref(), Some(WORKER), "below the palette");
    app.vcx.simulate_keystrokes("escape");

    app.act(|s, cx| s.back_to_tree(cx));
    app.vcx.simulate_keystrokes(BACK);
    assert_eq!(inline(&app).as_deref(), Some(WORKER), "from the Tree");

    app.act(|s, cx| {
        s.select_mission(mission_id(1), cx);
        s.select_mission(mission_id(0), cx);
        assert!(!s.can_go_back(None));
    });
    app.vcx.simulate_keystrokes(BACK);
    assert_eq!(inline(&app), None);
}

#[gpui::test]
fn a_popout_changes_its_own_chat_and_swaps_its_interests_once(cx: &mut TestAppContext) {
    let (mut app, store) = open(cx);
    let before = open_transcripts(&store);
    ask_popout(&mut app, LEAD);
    let mut popout = popout_of(&app, LEAD, cx);
    let window_id = id_of(&mut popout);
    let pins = || [LEAD_THREAD, WORKER_THREAD].map(|thread| store.thread_pins(thread));
    let following = |app: &ScaleApp| {
        app.session
            .read_with(&app.vcx, |s, _| s.covering_for_test(WORKER_THREAD))
    };
    assert_eq!((pins(), open_transcripts(&store)), ([1, 0], before + 1));

    click(&mut popout, WORKER_CARD);
    assert_eq!(shown(&app, window_id).as_deref(), Some(WORKER));
    assert_eq!(inline(&app), None, "the panel stays as it was");
    assert_eq!((pins(), open_transcripts(&store)), ([0, 1], before + 1));
    assert!(
        popout
            .window_title()
            .is_some_and(|t| t.contains("Worker 0001"))
    );

    let opened = following(&app);
    assert_eq!(opened.len(), 1);
    app.publish(|_| {});
    popout.update(|window, _| window.refresh());
    popout.run_until_parked();
    assert_eq!(following(&app), opened, "a repaint opens nothing again");

    focus_composer(&mut popout, WORKER_THREAD);
    popout.simulate_keystrokes(BACK);
    assert_eq!(shown(&app, window_id).as_deref(), Some(LEAD));
    assert_eq!(inline(&app), None);
    assert_eq!((pins(), open_transcripts(&store)), ([1, 0], before + 1));

    popout.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert_eq!((pins(), open_transcripts(&store)), ([0, 0], before));
    assert_eq!(shown(&app, window_id), None);
}

#[gpui::test]
fn an_agent_that_goes_away_keeps_its_interests_until_the_chat_is_left(cx: &mut TestAppContext) {
    let (mut app, store) = open(cx);
    let before = open_transcripts(&store);
    ask_popout(&mut app, LEAD);
    let mut popout = popout_of(&app, LEAD, cx);
    let window_id = id_of(&mut popout);
    let pins = || [LEAD_THREAD, WORKER_THREAD].map(|thread| store.thread_pins(thread));
    click(&mut popout, WORKER_CARD);
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.agents).remove(WORKER);
    });
    assert_eq!(shown(&app, window_id).as_deref(), Some(WORKER));
    assert_eq!((pins(), open_transcripts(&store)), ([0, 1], before + 1));

    popout.simulate_keystrokes(BACK);
    assert_eq!(shown(&app, window_id).as_deref(), Some(LEAD));
    assert_eq!((pins(), open_transcripts(&store)), ([1, 0], before + 1));
    popout.simulate_keystrokes(BACK);
    assert_eq!(shown(&app, window_id).as_deref(), Some(LEAD));
}

#[gpui::test]
fn an_agent_shown_in_another_window_is_focused_there(cx: &mut TestAppContext) {
    let (mut app, _) = open(cx);
    ask_popout(&mut app, LEAD);
    let mut popout = popout_of(&app, LEAD, cx);
    let window_id = id_of(&mut popout);
    click(&mut popout, WORKER_CARD);
    app.vcx.update(|window, _| window.activate_window());
    assert_ne!(active(cx), Some(window_id));

    ask_popout(&mut app, WORKER);
    assert_eq!(active(cx), Some(window_id));
    assert_eq!(shown(&app, window_id).as_deref(), Some(WORKER));
    let windows = app.session.read_with(cx, |s, _| s.window_registry.len());
    assert_eq!(windows, 1, "no second window for the Worker");
}

#[gpui::test]
fn a_window_that_moved_on_comes_back_to_the_agent_asked_for(cx: &mut TestAppContext) {
    let (mut app, _) = open(cx);
    ask_popout(&mut app, LEAD);
    let mut popout = popout_of(&app, LEAD, cx);
    let window_id = id_of(&mut popout);
    click(&mut popout, WORKER_CARD);
    app.vcx.update(|window, _| window.activate_window());

    ask_popout(&mut app, LEAD);
    assert_eq!(active(cx), Some(window_id));
    assert_eq!(shown(&app, window_id).as_deref(), Some(LEAD));
    let windows = app.session.read_with(cx, |s, _| s.window_registry.len());
    assert_eq!(windows, 1);
    popout.simulate_keystrokes(BACK);
    assert_eq!(shown(&app, window_id).as_deref(), Some(WORKER));
}
