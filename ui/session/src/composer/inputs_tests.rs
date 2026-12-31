use akort_ui_kit::text_input::TextInputConfig;
use gpui::{Entity, TestAppContext, VisualTestContext};

use super::*;

/// Shows `agent` in the window's own chat, as drawing it does.
fn show_in(vcx: &mut VisualTestContext, agent: &str) -> Entity<TextInput> {
    vcx.update(|window, cx| {
        let window_id = window.window_handle().window_id();
        let presentation = AgentPresentation::Detached;
        let key = composer_draft_key(presentation, Some(window_id), agent);
        let input = text_input::input_for(&key, TextInputConfig::composer("Message…"), cx);
        let thread_id = format!("thread-{agent}");
        mount_composer(
            ComposerMount::Agent(presentation),
            &key,
            &thread_id,
            &input,
            cx,
        );
        input
    })
}

fn focus(vcx: &mut VisualTestContext, agent: &str) -> bool {
    let thread_id = format!("thread-{agent}");
    vcx.update(|window, cx| focus_composer_for_thread(&thread_id, window, cx))
}

#[gpui::test]
fn focus_goes_only_to_a_composer_that_is_on_screen(cx: &mut TestAppContext) {
    let mut first = cx.add_window_view(|_, _| gpui::Empty).1.clone();
    let mut second = cx.add_window_view(|_, _| gpui::Empty).1.clone();
    show_in(&mut first, "a");
    let shown = show_in(&mut second, "a");
    assert!(focus(&mut second, "a"));
    assert!(second.update(|window, cx| shown.read(cx).is_focused(window)));

    show_in(&mut second, "b");
    assert!(!focus(&mut second, "a"), "this pop-out moved on");
    assert!(focus(&mut second, "b"));
    assert!(focus(&mut first, "a"), "the other one still shows it");

    first.update(|window, cx| forget_window(window.window_handle().window_id(), cx));
    assert!(!focus(&mut first, "a"));
    assert!(focus(&mut second, "b"));
}

#[gpui::test]
fn every_composer_of_a_thread_shows_a_draft_written_from_outside(cx: &mut TestAppContext) {
    let mut first = cx.add_window_view(|_, _| gpui::Empty).1.clone();
    let mut second = cx.add_window_view(|_, _| gpui::Empty).1.clone();
    let inputs = [show_in(&mut first, "a"), show_in(&mut second, "a")];
    for draft in ["Unsent", ""] {
        cx.update(|cx| show_draft("thread-a", draft, cx));
        for input in &inputs {
            assert_eq!(cx.read(|cx| input.read(cx).text().to_owned()), draft);
        }
    }
}
