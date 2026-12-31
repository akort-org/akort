//! A surface repaints alone, and every window is known by what draws it.

use gpui::{TestAppContext, VisualTestContext, px, size};

use crate::views::popout::PopoutView;
use crate::window_tests::scale::{ScaleApp, once};
use akort_ui_chat::agent_chat::quote_active_assistant_selection;
use akort_ui_chat::agent_chat::selectable_text::{ActiveAssistantSelection, select_in_thread};
use akort_ui_chat::coordinator::coordinator_composer_focus_handle;
use akort_ui_kit::repaint::{chat, forget_windows, panel, registered_windows};
use akort_ui_kit::scale_counters::Region;
use akort_ui_session::session::WindowKey;
use akort_ui_session::test_support::scale::{Scale, mission_id, thread_id};

/// The Command Center drawer is closed and draws nothing.
const EVERY_REGION_ONCE: [Region; 6] = [
    Region::Rail,
    Region::Header,
    Region::Chat,
    Region::Panel,
    Region::Status,
    Region::Overlays,
];

fn open(cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 20,
        other_rows: 20,
        agents: 10,
        threads: 4,
        projects: 3,
    };
    let mut app = ScaleApp::open(scale, cx);
    app.take_counts();
    app
}

fn registered(cx: &TestAppContext) -> usize {
    cx.read(registered_windows)
}

#[gpui::test]
fn only_the_named_surface_is_drawn_again(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.vcx.update(panel);
    assert_eq!(app.take_counts().renders, once(&[Region::Panel]));
    app.vcx.update(chat);
    assert_eq!(app.take_counts().renders, once(&[Region::Chat]));
}

#[gpui::test]
fn a_window_without_surfaces_is_drawn_whole(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.vcx.update(|_, cx| forget_windows(cx));
    app.vcx.update(panel);
    assert_eq!(app.take_counts().renders, once(&EVERY_REGION_ONCE));
}

#[gpui::test]
fn a_pop_out_repaints_itself_and_is_forgotten_when_closed(cx: &mut TestAppContext) {
    let mut app = open(cx);
    assert_eq!(registered(cx), 1);
    let popout = cx.open_window(size(px(1100.0), px(820.0)), {
        let session = app.session.clone();
        move |window, cx| PopoutView::new(session, WindowKey::tree(mission_id(0)), window, cx)
    });
    let mut vcx = VisualTestContext::from_window(popout.into(), cx);
    vcx.run_until_parked();
    assert_eq!(registered(cx), 2);

    app.take_counts();
    vcx.update(panel);
    let counts = app.take_counts();
    // Its overlay host was drawn; no region of the main window was.
    assert_eq!(counts.renders, once(&[Region::Overlays]));

    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    assert_eq!(registered(cx), 1);
}

#[gpui::test]
fn a_quote_repaints_both_conversations_and_nothing_else(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.vcx.update(|window, cx| {
        coordinator_composer_focus_handle(cx).focus(window, cx);
        let selection = ActiveAssistantSelection {
            thread_id: thread_id(0),
            source_item_id: "m-1".to_owned(),
            block_id: "0".to_owned(),
            full_text: "quoted".to_owned(),
            anchor_offset: 0,
            head_offset: 6,
            dragging: false,
        };
        assert!(select_in_thread(selection, cx));
    });
    app.take_counts();
    let quoted = app.vcx.update(quote_active_assistant_selection);
    assert!(quoted);
    assert_eq!(
        app.take_counts().renders,
        once(&[Region::Chat, Region::Panel])
    );
}
