//! Who has the keys while a picture lies over the Command Center drawer, in either order of opening.

use gpui::{AppContext as _, FocusHandle, TestAppContext, VisualTestContext, WindowId};

use super::*;
use crate::views::popout::PopoutView;
use akort_ui_chat::agent_chat::overlays::{
    ChatMediaOverlayState, is_media_overlay_open_for_window, open_lightbox_for_window,
};
use akort_ui_chat::coordinator::coordinator_composer_focus_handle;
use akort_ui_kit::text_input::{TextInputConfig, input_for};
use akort_ui_session::session::{ManagementView, WindowKey};
use akort_ui_session::test_support::scale::{coordinator_id, mission_id};

/// A window without motion whose composer has the focus.
fn open_composer(cx: &mut TestAppContext) -> ScaleApp {
    let mut app = open(cx);
    app.vcx.update(|window, cx| {
        cx.set_reduce_motion(true);
        coordinator_composer_focus_handle(cx).focus(window, cx);
    });
    app.vcx.run_until_parked();
    app
}

fn open_picture(app: &mut ScaleApp) {
    let window_id = app.window_id();
    app.act(|_, cx| {
        open_lightbox_for_window(Some(window_id), shot(), cx);
        cx.notify();
    });
}

fn zoom_of(vcx: &VisualTestContext, window_id: WindowId) -> Option<f32> {
    vcx.read(|cx| {
        let state = cx.try_global::<ChatMediaOverlayState>()?;
        let lightbox = state.by_window.get(&Some(window_id))?.lightbox.as_ref()?;
        Some(lightbox.zoom)
    })
}

/// Presses the zoom key and returns the factor it had.
fn press_zoom(app: &mut ScaleApp) -> f32 {
    let window_id = app.window_id();
    let before = zoom_of(&app.vcx, window_id).expect("the picture is open");
    press(app, "=");
    zoom_of(&app.vcx, window_id).expect("the picture is open") / before
}

fn picture_open(app: &mut ScaleApp) -> bool {
    let window_id = app.window_id();
    zoom_of(&app.vcx, window_id).is_some()
}

fn press(app: &mut ScaleApp, keys: &str) {
    app.vcx.simulate_keystrokes(keys);
    app.vcx.run_until_parked();
}

fn drawer_open(app: &ScaleApp) -> bool {
    app.session.read_with(&app.vcx, |s, _| s.center.drawer_open)
}

fn drawer_focus(app: &ScaleApp) -> FocusHandle {
    app.root
        .read_with(&app.vcx, |root, _| root.center_focus.clone())
}

fn focused(app: &mut ScaleApp) -> Option<FocusHandle> {
    app.vcx.update(|window, cx| window.focused(cx))
}

/// Types into whatever has the focus and expects the text in the composer.
fn assert_typing_reaches_the_composer(app: &mut ScaleApp) {
    app.vcx.simulate_input("typed");
    app.vcx.run_until_parked();
    let composer = app
        .vcx
        .update(|_, cx| coordinator_composer_focus_handle(cx));
    assert_eq!(focused(app), Some(composer));
    let key = format!(
        "coordinator-composer:main:{:?}:{}",
        app.window_id(),
        coordinator_id(0)
    );
    let text = app.vcx.update(|_, cx| {
        let config = TextInputConfig::composer("Message Coordinator…");
        let input = input_for(key.as_str(), config, cx);
        input.read(cx).text().to_owned()
    });
    assert!(text.ends_with("typed"), "{text:?}");
}

#[gpui::test]
fn a_picture_keeps_its_keys_when_the_drawer_opens_beneath_it(cx: &mut TestAppContext) {
    let mut app = open_composer(cx);
    open_picture(&mut app);
    assert!(press_zoom(&mut app) > 1.0);

    press(&mut app, "ctrl-shift-a");
    assert!(drawer_open(&app) && picture_open(&mut app));
    assert!(press_zoom(&mut app) > 1.0, "the picture is still on top");

    press(&mut app, "escape");
    assert!(drawer_open(&app) && !picture_open(&mut app));
    assert_eq!(focused(&mut app), Some(drawer_focus(&app)));

    press(&mut app, "escape");
    assert!(!drawer_open(&app));
    assert_typing_reaches_the_composer(&mut app);
}

#[gpui::test]
fn a_picture_over_the_open_drawer_gives_the_keys_back_to_it(cx: &mut TestAppContext) {
    let mut app = open_composer(cx);
    press(&mut app, "ctrl-shift-a");
    assert_eq!(focused(&mut app), Some(drawer_focus(&app)));

    open_picture(&mut app);
    assert!(press_zoom(&mut app) > 1.0);
    press(&mut app, "escape");
    assert!(drawer_open(&app) && !picture_open(&mut app));
    assert_eq!(focused(&mut app), Some(drawer_focus(&app)));
    press(&mut app, "escape");
    assert_typing_reaches_the_composer(&mut app);
}

#[gpui::test]
fn a_drawer_that_closes_beneath_a_picture_is_not_focused_afterwards(cx: &mut TestAppContext) {
    let mut app = open_composer(cx);
    press(&mut app, "ctrl-shift-a");
    open_picture(&mut app);
    press(&mut app, "ctrl-shift-a");
    assert!(!drawer_open(&app) && picture_open(&mut app));
    assert!(press_zoom(&mut app) > 1.0);
    press(&mut app, "escape");
    assert_typing_reaches_the_composer(&mut app);
}

#[gpui::test]
fn no_shortcut_moves_the_focus_beneath_a_picture(cx: &mut TestAppContext) {
    for keys in ["f6", "ctrl-k", "ctrl-n", "ctrl-b"] {
        let mut app = open_composer(cx);
        open_picture(&mut app);
        press(&mut app, keys);
        assert!(press_zoom(&mut app) > 1.0, "{keys}");
    }
    for page in [ManagementView::Docs, ManagementView::Schedules] {
        let mut app = open_composer(cx);
        app.act(|s, cx| s.open_management(Some(page), cx));
        open_picture(&mut app);
        if page == ManagementView::Docs {
            press(&mut app, "ctrl-f");
        }
        assert!(press_zoom(&mut app) > 1.0, "{page:?}");
    }
    let mut app = open_composer(cx);
    app.act(|s, cx| s.reopen_settings(cx));
    open_picture(&mut app);
    press(&mut app, "/");
    assert!(press_zoom(&mut app) > 1.0, "search in Settings");
}

#[gpui::test]
fn a_picture_in_a_pop_out_moves_only_the_focus_of_that_window(cx: &mut TestAppContext) {
    let mut app = open_composer(cx);
    let composer = focused(&mut app);
    let popout = cx.open_window(size(px(1100.0), px(820.0)), {
        let session = app.session.clone();
        move |window, cx| {
            PopoutView::new(
                session,
                WindowKey::agent(mission_id(0), coordinator_id(0)),
                window,
                cx,
            )
        }
    });
    let mut vcx = VisualTestContext::from_window(popout.into(), cx);
    vcx.run_until_parked();
    let window_id = vcx.update(|window, _| window.window_handle().window_id());
    let before = vcx.update(|window, cx| window.focused(cx));
    assert!(before.is_some());

    app.act(|_, cx| {
        open_lightbox_for_window(Some(window_id), shot(), cx);
        cx.notify();
    });
    vcx.simulate_keystrokes("=");
    assert!(zoom_of(&vcx, window_id).is_some_and(|zoom| zoom > 1.0));
    press(&mut app, "ctrl-shift-a");
    assert_eq!(focused(&mut app), Some(drawer_focus(&app)));
    press(&mut app, "escape");
    assert_eq!(focused(&mut app), composer);

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| is_media_overlay_open_for_window(Some(window_id), cx)));
    assert_eq!(vcx.update(|window, cx| window.focused(cx)), before);
}
