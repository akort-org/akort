//! What counts as seen while the drawer slides in, with motion on.

use std::time::Duration;

use gpui::{TestAppContext, px};

use super::drawer_repaints::{put_event, row_id};
use super::*;
use crate::views::command_center::rows::DRAWER_ANIM_MS;
use akort_ui_session::command_center::Action;

const PROMPT: &str = "prompt-1";

fn add_banner(snapshot: &mut StoreSnapshot) {
    let prompt = v1::ActionPromptBody {
        title: "Sign in again".to_owned(),
        surface: Some(v1::PromptSurface::Banner as i32),
        severity: Some(v1::PromptSeverity::Warning as i32),
        ..Default::default()
    };
    let request = v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: PROMPT.to_owned(),
            kind: "requests".to_owned(),
            ..Default::default()
        }),
        body: Some(v1::owner_request::Body::ActionPrompt(prompt)),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.requests).insert(PROMPT.to_owned(), request);
}

/// An active window with one unread failure and a banner, and the drawer in the first frame of its entrance.
fn open_drawer(cx: &mut TestAppContext) -> ScaleApp {
    let mut app = open(cx);
    app.vcx.update(|window, cx| {
        assert!(!cx.reduce_motion());
        window.activate_window();
    });
    app.publish(|snapshot| {
        let feed = Arc::make_mut(&mut snapshot.activity);
        put_event(feed, 1, v1::ActivityKind::AgentFailed);
        add_banner(snapshot);
    });
    assert!(banner_shows(&app));
    app.act(|s, cx| s.toggle_command_center(cx));
    app
}

fn is_read(app: &ScaleApp) -> bool {
    app.session
        .read_with(&app.vcx, |s, _| s.center.marks.is_read(&row_id(1)))
}

fn banner_shows(app: &ScaleApp) -> bool {
    app.session
        .read_with(&app.vcx, |s, _| s.shown_prompt_banner().is_some())
}

fn toasts(app: &ScaleApp) -> usize {
    app.session.read_with(&app.vcx, |s, _| s.toasts.len())
}

/// Lets `millis` pass and draws the frame the animation asked for, with nothing else changing.
fn pass(app: &mut ScaleApp, millis: u64) {
    app.vcx
        .executor()
        .advance_clock(Duration::from_millis(millis));
    app.vcx.update(|window, cx| window.simulate_next_frame(cx));
    app.vcx.run_until_parked();
}

/// An action that fails on this device at once.
fn fail(app: &mut ScaleApp) {
    app.act(|s, cx| s.run_action(Action::CancelImport("gone".to_owned()), cx));
}

#[gpui::test]
fn closing_before_the_entrance_ends_leaves_everything_unseen(cx: &mut TestAppContext) {
    for shown_for in [None, Some(DRAWER_ANIM_MS / 2)] {
        let mut app = open_drawer(cx);
        if let Some(millis) = shown_for {
            pass(&mut app, millis);
        }
        assert!(!is_read(&app), "{shown_for:?}");
        app.act(|s, cx| s.close_command_center(cx));
        pass(&mut app, DRAWER_ANIM_MS);
        assert!(!is_read(&app), "{shown_for:?}, closed");
        assert!(banner_shows(&app), "{shown_for:?}");
    }
}

#[gpui::test]
fn the_end_of_the_entrance_counts_the_rows_once(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    pass(&mut app, DRAWER_ANIM_MS / 2);
    assert!(!is_read(&app));
    pass(&mut app, DRAWER_ANIM_MS);
    assert!(is_read(&app));
    let marks = |app: &ScaleApp| {
        app.session
            .read_with(&app.vcx, |s, _| Arc::clone(&s.center.marks))
    };
    let counted = marks(&app);
    pass(&mut app, DRAWER_ANIM_MS);
    app.vcx.update(|window, _| window.refresh());
    app.vcx.run_until_parked();
    assert!(Arc::ptr_eq(&counted, &marks(&app)));
    app.act(|s, cx| s.close_command_center(cx));
    assert!(!banner_shows(&app), "its row was seen");
}

#[gpui::test]
fn without_motion_the_first_frame_counts(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.vcx.update(|window, cx| {
        cx.set_reduce_motion(true);
        window.activate_window();
    });
    app.publish(|snapshot| {
        let feed = Arc::make_mut(&mut snapshot.activity);
        put_event(feed, 1, v1::ActivityKind::AgentFailed);
    });
    app.act(|s, cx| s.toggle_command_center(cx));
    assert!(is_read(&app));
}

#[gpui::test]
fn a_failure_during_the_entrance_waits_for_its_end(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    pass(&mut app, DRAWER_ANIM_MS / 4);
    fail(&mut app);
    pass(&mut app, DRAWER_ANIM_MS / 4);
    assert_eq!(toasts(&app), 0, "not decided yet");
    pass(&mut app, DRAWER_ANIM_MS);
    app.session.read_with(&app.vcx, |s, _| {
        assert!(!s.center.log[0].unread, "its row was seen");
    });
    pass(&mut app, 1_000);
    assert_eq!(toasts(&app), 0);
}

#[gpui::test]
fn a_failure_during_an_entrance_cut_short_gets_its_toast(cx: &mut TestAppContext) {
    let mut app = open_drawer(cx);
    pass(&mut app, DRAWER_ANIM_MS / 4);
    fail(&mut app);
    assert_eq!(toasts(&app), 0);
    app.act(|s, cx| s.close_command_center(cx));
    assert_eq!(toasts(&app), 1);
    app.session.read_with(&app.vcx, |s, _| {
        assert!(s.center.log[0].unread);
    });
}

#[gpui::test]
fn an_entrance_that_ends_in_an_inactive_window_counts_when_it_is_active_again(
    cx: &mut TestAppContext,
) {
    let mut app = open_drawer(cx);
    pass(&mut app, DRAWER_ANIM_MS / 2);
    let place = |app: &mut ScaleApp| {
        let drawer = app.vcx.debug_bounds("cc-drawer").expect("the drawer");
        let window = app.vcx.update(|window, _| window.viewport_size());
        drawer.right() - window.width
    };
    assert!(place(&mut app) > px(0.0), "it is still sliding in");
    app.vcx.deactivate_window();
    pass(&mut app, DRAWER_ANIM_MS);
    assert_eq!(place(&mut app), px(0.0), "the last frame was drawn");
    pass(&mut app, DRAWER_ANIM_MS);
    let asked = app.vcx.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(asked, 0, "the entrance is over");
    assert!(!is_read(&app), "nobody looked");

    app.vcx.update(|window, _| window.activate_window());
    app.vcx.run_until_parked();
    assert!(is_read(&app));
}

#[gpui::test]
fn a_failure_during_an_entrance_that_reduced_motion_ends_is_settled_by_the_next_frame(
    cx: &mut TestAppContext,
) {
    let mut app = open_drawer(cx);
    pass(&mut app, DRAWER_ANIM_MS / 4);
    fail(&mut app);
    let is_unread = |app: &ScaleApp| {
        app.session
            .read_with(&app.vcx, |s, _| s.center.log[0].unread)
    };
    assert!(is_unread(&app) && toasts(&app) == 0, "not decided yet");

    app.vcx.update(|_, cx| cx.set_reduce_motion(true));
    // Long before the toast would come by itself after 250 ms.
    pass(&mut app, 1);
    let told = |app: &ScaleApp| (is_unread(app), toasts(app));
    assert_eq!(told(&app), (false, 0), "its row is read, so no toast");
    pass(&mut app, 1_000);
    assert_eq!(told(&app), (false, 0), "decided once");
}
