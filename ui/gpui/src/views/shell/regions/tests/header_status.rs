//! The header and the status strip draw only when what they show changed.

use gpui::{Modifiers, TestAppContext};

use super::*;
use akort_ui_session::favicon_cache::{FaviconCache, FaviconState, favicon_cache_key};
use akort_ui_session::session::PanelTab;
use akort_ui_session::test_support::scale::put_row;
use akort_ui_work::tree::hover::ENTER_DELAY_MS;

/// Renders of the header and of the status strip since the last call.
fn drawn(app: &mut ScaleApp) -> (usize, usize) {
    let renders = app.take_counts().renders;
    (renders[1], renders[4])
}

fn assert_neither_draws(app: &mut ScaleApp) {
    for text in ["h", "he", "hey"] {
        app.act(|session, cx| session.set_composer_draft(text.to_owned(), cx));
    }
    assert_eq!(drawn(app), (0, 0), "typing");
    for thread in [0, 1] {
        app.publish(|snapshot| put_row(snapshot, thread, 0, "A streamed answer".to_owned()));
    }
    assert_eq!(drawn(app), (0, 0), "transcript deltas");
    app.act(|_, cx| cx.notify());
    assert_eq!(drawn(app), (0, 0), "a bare notify");
}

#[gpui::test]
fn typing_deltas_and_hovers_draw_neither(cx: &mut TestAppContext) {
    let mut app = open(cx);
    assert_neither_draws(&mut app);

    let card = app
        .vcx
        .debug_bounds("tree-card-coordinator-0000")
        .expect("the tree shows its root");
    app.vcx
        .simulate_mouse_move(card.center(), None, Modifiers::default());
    app.vcx
        .executor()
        .advance_clock(std::time::Duration::from_millis(ENTER_DELAY_MS + 10));
    let renders = app.take_counts().renders;
    assert!(renders[3] > 0, "the hover reached the tree");
    assert_eq!((renders[1], renders[4]), (0, 0), "tree hover");
}

#[gpui::test]
fn each_signal_draws_only_the_region_it_concerns(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.publish(|snapshot| add_request(snapshot, "request-1"));
    assert_eq!(drawn(&mut app), (1, 0), "store, header");
    app.publish(offer_update);
    assert_eq!(drawn(&mut app), (0, 1), "store, status");
    app.act(|session, cx| session.set_tab(PanelTab::Details, cx));
    assert_eq!(drawn(&mut app), (1, 0), "notify, header");
    app.act(|session, cx| session.set_dev_mode(!session.dev_mode, cx));
    assert_eq!(drawn(&mut app), (0, 1), "notify, status");
    app.act(|session, cx| session.toggle_panel(cx));
    assert_eq!(
        drawn(&mut app).0,
        1,
        "the tabs show whether the panel is open"
    );
    assert_fresh(&mut app, "panel hidden");
}

/// The favicon lives in a gpui global, which a bare notify announces.
#[gpui::test]
fn a_favicon_draws_the_header_only_when_there_is_news(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let state = |app: &mut ScaleApp| {
        app.vcx.update(|_, cx| {
            let cache = cx.global::<FaviconCache>();
            cache.state("proj-000", &favicon_cache_key(0, "")).cloned()
        })
    };
    assert!(matches!(state(&mut app), Some(FaviconState::Loading)));
    assert_neither_draws(&mut app);

    let rt = app
        .session
        .read_with(&app.vcx, |session, _| session.rt.clone());
    for _ in 0..50 {
        rt.block_on(tokio::task::yield_now());
        app.vcx.run_until_parked();
    }
    let settled = state(&mut app);
    assert!(matches!(
        settled,
        Some(FaviconState::Empty | FaviconState::Failed)
    ));
    assert_eq!(drawn(&mut app).0, 0, "a load that found no icon");
    assert_neither_draws(&mut app);

    app.act(|_, cx| {
        cx.global_mut::<FaviconCache>().invalidate("proj-000");
        cx.notify();
    });
    assert_eq!(drawn(&mut app).0, 1, "the icon is asked for again, once");
    assert!(matches!(state(&mut app), Some(FaviconState::Loading)));
    assert_neither_draws(&mut app);
}
