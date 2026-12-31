//! The drawer in a real window: what lies above it, what a changed request runs, and where the focus is.

use gpui::{Bounds, Focusable as _, Modifiers, MouseButton, Pixels, TestAppContext, point};

use super::*;
use crate::views::command_center::drawer::model::RowKey;
use crate::views::command_center::rows::needs_element_id;
use crate::views::shell::DOCS_SEARCH_INPUT_KEY;
use akort_ui_chat::coordinator::coordinator_composer_focus_handle;
use akort_ui_kit::text_input::{TextInputConfig, input_for};
use akort_ui_session::command_center::NeedsKey;
use akort_ui_session::session::ManagementView;

const REQUEST: &str = "request-1";

fn question() -> NeedsKey {
    NeedsKey::Request(REQUEST.to_owned())
}

/// Without motion, so that the drawer stands where it ends.
fn open_still(cx: &mut TestAppContext) -> ScaleApp {
    let mut app = open(cx);
    app.vcx.update(|_, cx| cx.set_reduce_motion(true));
    app
}

fn put_question(app: &mut ScaleApp, revision: u64, option: &str) {
    let request = v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: REQUEST.to_owned(),
            kind: "requests".to_owned(),
            revision,
            ..Default::default()
        }),
        body: Some(v1::owner_request::Body::Decision(v1::DecisionBody {
            options: vec![v1::DecisionOption {
                option_key: option.to_owned(),
                label: format!("Choose {option}"),
                recommended: true,
            }],
            ..Default::default()
        })),
        ..Default::default()
    };
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.requests).insert(REQUEST.to_owned(), request);
    });
}

fn open_drawer(app: &mut ScaleApp) {
    app.act(|s, cx| s.toggle_command_center(cx));
    assert!(drawer_open(app));
}

fn drawer_open(app: &ScaleApp) -> bool {
    app.session.read_with(&app.vcx, |s, _| s.center.drawer_open)
}

fn is_answering(app: &ScaleApp) -> bool {
    app.session
        .read_with(&app.vcx, |s, _| s.is_answering(REQUEST))
}

fn highlight(app: &ScaleApp) -> Option<RowKey> {
    let ui = app
        .root
        .read_with(&app.vcx, |root, _| root.center_ui.clone());
    ui.read_with(&app.vcx, |ui, _| ui.highlight.clone())
}

fn menu_open(app: &ScaleApp) -> bool {
    let ui = app
        .root
        .read_with(&app.vcx, |root, _| root.shell_ui.clone());
    ui.read_with(&app.vcx, |ui, _| ui.pause_menu_open)
}

fn drawer_has_focus(app: &mut ScaleApp) -> bool {
    let ui = app
        .root
        .read_with(&app.vcx, |root, _| root.center_ui.clone());
    app.vcx.update(|window, cx| {
        let focus = ui.read(cx).focus.clone();
        focus.contains_focused(window, cx)
    })
}

fn press(app: &mut ScaleApp, keys: &str) {
    app.vcx.simulate_keystrokes(keys);
    app.vcx.run_until_parked();
}

fn primary(app: &mut ScaleApp) -> Bounds<Pixels> {
    let selector = format!("{}-primary", needs_element_id(&question()));
    let bounds = app.vcx.debug_bounds(Box::leak(selector.into_boxed_str()));
    bounds.expect("the button is drawn")
}

#[gpui::test]
fn the_pause_menu_takes_the_keys_and_goes_before_the_drawer(cx: &mut TestAppContext) {
    let mut app = open_still(cx);
    put_question(&mut app, 1, "a");
    open_drawer(&mut app);
    press(&mut app, "j");
    let row = RowKey::Need(question());
    assert_eq!(highlight(&app), Some(row));

    press(&mut app, "ctrl-shift-.");
    assert!(menu_open(&app));
    press(&mut app, "ctrl-enter");
    assert!(!is_answering(&app), "the drawer has no keys under the menu");
    press(&mut app, "enter");
    assert!(drawer_open(&app));

    press(&mut app, "escape");
    assert_eq!((menu_open(&app), drawer_open(&app)), (false, true));
    press(&mut app, "ctrl-enter");
    assert!(is_answering(&app), "the keys are back");
    press(&mut app, "escape");
    assert!(!drawer_open(&app));
}

#[gpui::test]
fn a_click_on_the_pause_menu_reaches_no_row_of_the_drawer(cx: &mut TestAppContext) {
    let mut app = open_still(cx);
    for n in 0..3 {
        app.publish(|snapshot| {
            add_request(snapshot, &format!("request-{n}"));
        });
    }
    open_drawer(&mut app);
    press(&mut app, "ctrl-shift-.");
    let menu = app.vcx.debug_bounds("thread-menu").expect("the menu");
    let drawer = app.vcx.debug_bounds("cc-drawer-body").expect("the drawer");
    assert!(menu.intersects(&drawer), "the menu lies over the rows");
    let place = menu.intersect(&drawer).center();
    app.vcx.simulate_click(place, Modifiers::default());
    app.vcx.run_until_parked();
    app.session.read_with(&app.vcx, |s, _| {
        assert!(s.center.drawer_open, "no row was opened");
        assert_eq!(s.center.reveal_request, None);
    });
}

#[gpui::test]
fn a_changed_question_must_be_highlighted_again(cx: &mut TestAppContext) {
    let mut app = open_still(cx);
    put_question(&mut app, 1, "a");
    open_drawer(&mut app);
    press(&mut app, "j");
    let row = highlight(&app);
    assert!(row.is_some());

    put_question(&mut app, 2, "b");
    assert_eq!(highlight(&app), row, "the row keeps its place for j and k");
    press(&mut app, "ctrl-enter");
    assert!(!is_answering(&app));
    press(&mut app, "k ctrl-enter");
    assert!(is_answering(&app));
}

#[gpui::test]
fn a_press_that_began_on_another_offer_runs_nothing(cx: &mut TestAppContext) {
    let mut app = open_still(cx);
    put_question(&mut app, 1, "a");
    open_drawer(&mut app);
    let place = primary(&mut app).center();
    let left = MouseButton::Left;
    app.vcx
        .simulate_mouse_down(place, left, Modifiers::default());
    put_question(&mut app, 2, "b");
    app.vcx.simulate_mouse_up(place, left, Modifiers::default());
    app.vcx.run_until_parked();
    assert!(!is_answering(&app));

    let place = primary(&mut app).center();
    app.vcx.simulate_click(place, Modifiers::default());
    app.vcx.run_until_parked();
    assert!(is_answering(&app));

    let sending = primary(&mut app).center();
    app.vcx.simulate_click(sending, Modifiers::default());
    app.vcx.run_until_parked();
    assert!(drawer_open(&app), "the disabled button opens nothing");
}

#[gpui::test]
fn find_over_docs_leaves_the_focus_in_the_drawer_and_closing_gives_it_back(
    cx: &mut TestAppContext,
) {
    type Close = fn(&mut ScaleApp);
    let closings: [(&str, Close); 4] = [
        ("escape", |app| press(app, "escape")),
        ("shortcut", |app| press(app, "ctrl-shift-a")),
        ("button", |app| click(app, "cc-drawer-close")),
        ("beside it", |app| {
            app.vcx
                .simulate_click(point(px(300.0), px(400.0)), Modifiers::default());
            app.vcx.run_until_parked();
        }),
    ];
    for (name, close) in closings {
        let mut app = open_still(cx);
        app.act(|s, cx| s.open_management(Some(ManagementView::Docs), cx));
        let field = app.vcx.update(|_, cx| {
            let config = TextInputConfig::single_line("Search docs…");
            input_for(DOCS_SEARCH_INPUT_KEY, config, cx)
        });
        let in_field = |app: &mut ScaleApp| {
            app.vcx
                .update(|window, cx| field.focus_handle(cx).is_focused(window))
        };
        press(&mut app, "ctrl-f");
        assert!(in_field(&mut app), "without the drawer it works");

        open_drawer(&mut app);
        assert!(drawer_has_focus(&mut app), "{name}");
        press(&mut app, "ctrl-f");
        assert!(drawer_has_focus(&mut app) && !in_field(&mut app), "{name}");
        close(&mut app);
        assert!(!drawer_open(&app), "{name}");
        assert!(in_field(&mut app), "{name} gives the focus back");
    }
}

#[gpui::test]
fn the_drawer_takes_back_a_focus_that_moved_below_it(cx: &mut TestAppContext) {
    let mut app = open_still(cx);
    open_drawer(&mut app);
    app.vcx.update(|window, cx| {
        coordinator_composer_focus_handle(cx).focus(window, cx);
    });
    app.vcx.run_until_parked();
    assert!(drawer_has_focus(&mut app));
}

fn click(app: &mut ScaleApp, selector: &'static str) {
    let place = app
        .vcx
        .debug_bounds(selector)
        .expect("it is drawn")
        .center();
    app.vcx.simulate_click(place, Modifiers::default());
    app.vcx.run_until_parked();
}
