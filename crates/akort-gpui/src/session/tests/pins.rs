//! Every surface pins the thread it shows, for exactly as long as it shows it.

use akort_client::AkortStore;
use gpui::{TestAppContext, VisualTestContext, WindowHandle};

use crate::session::{PanelTab, WindowKey};
use crate::views::popout::PopoutView;
use crate::views::scale_support::{Scale, ScaleApp, coordinator_id, mission_id, thread_id};
use crate::views::test_support::test_session;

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

/// The client's own count, which only the debug form of a pin shows.
fn client_pins(store: &AkortStore, thread: &str) -> usize {
    let shown = format!("{:?}", store.pin_thread(thread));
    let entry = format!("{thread:?}: ");
    let (_, count) = shown.split_once(&entry).expect("the probe itself is a pin");
    let digits: String = count.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<usize>().expect("a count") - 1
}

fn popout(app: &ScaleApp, key: WindowKey, cx: &mut TestAppContext) -> WindowHandle<PopoutView> {
    let session = app.session.clone();
    let window = cx.add_window(|window, cx| PopoutView::new(session, key, window, cx));
    cx.run_until_parked();
    window
}

fn close(window: WindowHandle<PopoutView>, cx: &mut TestAppContext) {
    VisualTestContext::from_window(window.into(), cx).update(|window, _| window.remove_window());
    cx.run_until_parked();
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
fn a_popout_and_the_inline_agent_pin_one_thread_independently(cx: &mut TestAppContext) {
    let (mut app, store) = open(cx);
    let pins = || client_pins(&store, WORKER_THREAD);
    app.act(|session, cx| assert!(session.open_agent_inline_by_id(WORKER, cx)));
    let window = popout(&app, WindowKey::agent(mission_id(0), WORKER), cx);
    assert_eq!(pins(), 2);
    app.act(|session, cx| session.back_to_tree(cx));
    assert_eq!(pins(), 1);
    app.act(|session, cx| session.select_mission(mission_id(1), cx));
    assert_eq!(pins(), 1);
    close(window, cx);
    assert_eq!(pins(), 0);
}

#[gpui::test]
fn each_grid_pins_the_panes_it_shows(cx: &mut TestAppContext) {
    let (mut app, store) = open(cx);
    let pins = || client_pins(&store, WORKER_THREAD);
    app.act(|session, cx| {
        session.pinned_grid_ids = vec![WORKER.to_owned()];
        session.set_tab(PanelTab::Grid, cx);
    });
    assert_eq!(pins(), 1);
    let window = popout(&app, WindowKey::grid(mission_id(0)), cx);
    assert_eq!(pins(), 2);
    app.act(|session, cx| session.set_tab(PanelTab::Tree, cx));
    assert_eq!(pins(), 1);
    close(window, cx);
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
