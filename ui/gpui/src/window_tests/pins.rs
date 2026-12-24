//! Each window pins the threads it shows, apart from every other window.

use akort_client::AkortStore;
use gpui::{TestAppContext, VisualTestContext, WindowHandle};

use super::scale::ScaleApp;
use crate::views::popout::PopoutView;
use akort_ui_session::session::{PanelTab, WindowKey};
use akort_ui_session::test_support::scale::{Scale, mission_id};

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
