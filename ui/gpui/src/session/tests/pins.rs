//! Every surface pins the thread it shows, for exactly as long as it shows it.

use akort_client::AkortStore;
use gpui::TestAppContext;

use crate::test_support::scale::{Scale, coordinator_id, mission_id, thread_id};
use crate::test_support::test_session;
use crate::window_tests::scale::ScaleApp;

const WORKER: &str = "worker-0000";
const WORKER_THREAD: &str = "thread-worker-0000";

fn open(cx: &mut TestAppContext) -> (ScaleApp, AkortStore) {
    let scale = Scale {
        visible_rows: 20,
        other_rows: 60,
        agents: 6,
        threads: 4,
        projects: 1,
    };
    let app = ScaleApp::open(scale, cx);
    let store = app
        .session
        .read_with(cx, |session, _| session.store.clone());
    (app, store)
}

fn client_pins(store: &AkortStore, thread: &str) -> usize {
    store.thread_pins(thread)
}

#[gpui::test]
fn the_client_counts_pins(cx: &mut TestAppContext) {
    let (_app, store) = open(cx);
    assert_eq!(client_pins(&store, "thread-x"), 0);
    let first = store.pin_thread("thread-x");
    let second = store.pin_thread("thread-x");
    assert_eq!(client_pins(&store, "thread-x"), 2);
    drop((first, second));
    assert_eq!(client_pins(&store, "thread-x"), 0);
}

#[gpui::test]
fn the_coordinator_pin_follows_every_switch(cx: &mut TestAppContext) {
    let (mut app, store) = open(cx);
    let pins = || [0, 1].map(|thread| client_pins(&store, &thread_id(thread)));
    assert_eq!(pins(), [1, 0]);
    app.act(|session, cx| {
        session.select_mission(mission_id(1), cx);
        assert_eq!(pins(), [0, 1]);
        session.select_mission(mission_id(0), cx);
        assert_eq!(pins(), [1, 0]);
        session.select_mission(mission_id(0), cx);
    });
    assert_eq!(pins(), [1, 0]);
}

#[gpui::test]
fn the_inline_agent_pins_its_thread_until_it_is_left(cx: &mut TestAppContext) {
    let (mut app, store) = open(cx);
    let pins = || client_pins(&store, WORKER_THREAD);
    let open_agent = |app: &mut ScaleApp, id: &str| {
        app.act(|session, cx| assert!(session.open_agent_inline_by_id(id, cx)));
    };
    open_agent(&mut app, WORKER);
    open_agent(&mut app, WORKER);
    assert_eq!(pins(), 1);
    open_agent(&mut app, &coordinator_id(0));
    assert_eq!((pins(), client_pins(&store, &thread_id(0))), (0, 2));
    open_agent(&mut app, WORKER);
    assert_eq!((pins(), client_pins(&store, &thread_id(0))), (1, 1));
    app.act(|session, cx| session.back_to_tree(cx));
    assert_eq!(pins(), 0);
    open_agent(&mut app, WORKER);
    app.act(|session, cx| session.select_mission(mission_id(1), cx));
    assert_eq!(pins(), 0);
}

#[gpui::test]
fn a_dropped_session_holds_no_pin(cx: &mut TestAppContext) {
    let session = test_session(cx, true);
    let (store, thread) = session.read_with(cx, |session, _| {
        let thread = session.coordinator_thread_id().expect("a coordinator");
        (session.store.clone(), thread)
    });
    assert_eq!(client_pins(&store, &thread), 1);
    drop(session);
    cx.update(|_| {});
    cx.run_until_parked();
    assert_eq!(client_pins(&store, &thread), 0);
}
