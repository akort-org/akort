//! Copying from messages in the main window, by keyboard and by button.

use std::sync::Arc;

use gpui::{Bounds, Modifiers, MouseButton, Pixels, TestAppContext, point, px};

use crate::v1::{TranscriptSpeakerRole, transcript_item::Body};
use crate::window_tests::scale::ScaleApp;
use akort_ui_chat::coordinator::coordinator_composer_focus_handle;
use akort_ui_session::composer::inputs::is_any_composer_focused;
use akort_ui_session::test_support::scale::{Scale, put_row, row_id, thread_id};

const ROWS: usize = 10;
const WORDS: &str = "Words of the owner that are worth a copy.";

/// The Coordinator's conversation, with a message of the owner at its end.
fn open(cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: ROWS,
        other_rows: 1,
        agents: 2,
        threads: 2,
        projects: 1,
    };
    let mut app = ScaleApp::open(scale, cx);
    app.publish(|snapshot| {
        put_row(snapshot, 0, ROWS - 1, WORDS.to_owned());
        let transcript = Arc::make_mut(&mut snapshot.transcript);
        let mut item = transcript.get_mut(&row_id(0, ROWS - 1)).expect("loaded");
        let Some(Body::Text(text)) = &mut item.body else {
            panic!("a text row");
        };
        text.author_role = Some(TranscriptSpeakerRole::TranscriptSpeakerOwner as i32);
    });
    app
}

fn bounds(app: &mut ScaleApp, name: String) -> Bounds<Pixels> {
    let selector: &'static str = Box::leak(name.into_boxed_str());
    let bounds = app.vcx.debug_bounds(selector);
    bounds.unwrap_or_else(|| panic!("{selector} is not drawn"))
}

fn clipboard(app: &mut ScaleApp) -> Option<String> {
    app.vcx.read_from_clipboard().and_then(|item| item.text())
}

#[gpui::test]
fn an_owner_message_copies_while_the_coordinator_composer_has_focus(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let row = bounds(
        &mut app,
        format!("conversation-row-{}", row_id(0, ROWS - 1)),
    );
    let start = point(row.left() + px(41.0), row.bottom() - px(8.0));
    let end = point(start.x + px(160.0), start.y);
    let none = Modifiers::none();
    app.vcx.simulate_mouse_down(start, MouseButton::Left, none);
    app.vcx
        .simulate_mouse_move(end, Some(MouseButton::Left), none);
    app.vcx.simulate_mouse_up(end, MouseButton::Left, none);
    app.vcx.run_until_parked();
    app.vcx.update(|window, cx| {
        let handle = coordinator_composer_focus_handle(cx);
        window.focus(&handle, cx);
        assert!(is_any_composer_focused(window, cx));
    });
    app.vcx.run_until_parked();

    app.vcx.simulate_keystrokes("ctrl-c");
    let copied = clipboard(&mut app).expect("the selected words");
    assert!(WORDS.starts_with(&copied) && !copied.is_empty(), "{copied}");
}

#[gpui::test]
fn every_message_has_a_button_that_copies_its_source(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let source = "**Bold** and `code`\n\n- one";
    app.publish(|snapshot| put_row(snapshot, 0, ROWS - 2, source.to_owned()));
    for (ordinal, text) in [(ROWS - 1, WORDS), (ROWS - 2, source)] {
        let message = format!("copy-message-{}::{}", thread_id(0), row_id(0, ordinal));
        let button = bounds(&mut app, format!("{message}:Copy"));
        app.vcx.simulate_click(button.center(), Modifiers::none());
        app.vcx.run_until_parked();
        assert_eq!(clipboard(&mut app).as_deref(), Some(text));
        bounds(&mut app, format!("{message}:Copied"));
    }
}
