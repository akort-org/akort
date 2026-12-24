//! A quote's jump marks its source and repaints only the conversation that shows it.

use gpui::{Modifiers, TestAppContext};

use crate::v1;
use crate::window_tests::scale::ScaleApp;
use akort_ui_chat::agent_chat::citations::TranscriptCitationUiState;
use akort_ui_chat::agent_chat::test_support::HIGHLIGHT_DURATION;
use akort_ui_session::test_support::scale::{Scale, row_id, text_row, thread_id};

#[gpui::test]
fn the_end_of_a_highlight_repaints_only_the_chat_that_shows_it(cx: &mut TestAppContext) {
    let scale = Scale {
        visible_rows: 100,
        other_rows: 100,
        agents: 20,
        threads: 5,
        projects: 2,
    };
    let mut app = ScaleApp::open(scale, cx);
    let last = scale.rows_in(0);
    let quoting = row_id(0, last);
    app.publish(|snapshot| {
        let mut item = text_row(0, last, "About that".to_owned());
        item.citations = vec![v1::MessageCitation {
            id: "quote".to_owned(),
            source_item_id: row_id(0, last - 3),
            quoted_text: "words".to_owned(),
            ..Default::default()
        }];
        std::sync::Arc::make_mut(&mut snapshot.transcript).insert(quoting.clone(), item);
    });
    // Running agents pulse in the Tree all the time.
    let renders_while_time_passes = |app: &mut ScaleApp| {
        app.take_counts();
        app.vcx.executor().advance_clock(HIGHLIGHT_DURATION * 2);
        app.vcx.run_until_parked();
        app.take_counts().renders
    };
    let mut expected = renders_while_time_passes(&mut app);
    assert_eq!(expected[2], 0, "the chat rests without a highlight");

    let name: &'static str = format!("citation-jump-{quoting}").leak();
    let button = app.vcx.debug_bounds(name).expect("a quote with its button");
    app.vcx.simulate_click(button.center(), Modifiers::none());
    app.vcx.run_until_parked();
    let is_highlighted = app.vcx.update(|_, cx| {
        let ui = cx.global::<TranscriptCitationUiState>();
        ui.is_highlighted(&thread_id(0), &row_id(0, last - 3)) && ui.pending_jump.is_none()
    });
    assert!(is_highlighted);

    let renders = renders_while_time_passes(&mut app);
    println!("regions drawn while a highlight ends: {renders:?}, else {expected:?}");
    expected[2] = 1;
    assert_eq!(
        renders, expected,
        "the Coordinator chat once, and nothing more"
    );
}
