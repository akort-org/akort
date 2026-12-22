use gpui::{Modifiers, TestAppContext};

use super::*;
use crate::views::scale_support::{Scale, ScaleApp, row_id, text_row, thread_id};

#[test]
fn monotonic_numbering_cap_and_proto_conversion() {
    let sample = |source: &str, quote: &str| v1::MessageCitation {
        id: String::new(),
        source_item_id: source.into(),
        quoted_text: quote.into(),
        comment: String::new(),
        start_offset: 10,
        end_offset: 10 + quote.len() as u32,
        prefix: "before ".into(),
        suffix: " after".into(),
    };
    let mut s = ComposerCitationsState::default();
    let a = s.attach_citation("t-1", sample("m-1", "first")).unwrap();
    let b = s.attach_citation("t-1", sample("m-1", "second")).unwrap();
    assert_eq!(
        (a.as_str(), b.as_str()),
        ("assistant-quote-1", "assistant-quote-2")
    );
    assert!(s.remove_citation("t-1", &a) && !s.remove_citation("t-1", &a));
    assert_eq!(
        s.attach_citation("t-1", sample("m-2", "third")).as_deref(),
        Some("assistant-quote-3")
    );
    s.clear_thread("t-1");
    assert!(s.citations_for_thread("t-1").is_empty());
    for i in 0..MAX_CITATIONS_PER_MESSAGE {
        assert_eq!(
            s.attach_citation("t-cap", sample("src", &format!("q {i}"))),
            Some(format!("assistant-quote-{}", i + 1))
        );
    }
    assert!(
        s.attach_citation("t-cap", sample("src", "overflow"))
            .is_none()
    );
    assert!(s.set_comment("t-cap", "assistant-quote-1", "Clarify".into()));
    let protos = s.take_proto_citations("t-cap");
    assert_eq!(protos.len(), MAX_CITATIONS_PER_MESSAGE);
    assert_eq!(
        (protos[0].id.as_str(), protos[0].comment.as_str()),
        ("assistant-quote-1", "Clarify")
    );
    assert!(
        akort_proto::validate_citations(&protos).is_ok()
            && s.citations_for_thread("t-cap").is_empty()
    );
}

#[test]
fn a_jump_waits_for_the_conversation_that_was_clicked() {
    let (clicked, other) = (EntityId::from(1), EntityId::from(2));
    let mut ui = TranscriptCitationUiState::default();
    ui.request_jump("t-1", "m-1");
    ui.jumps_in = Some(clicked);
    assert_eq!(ui.take_jump_of("t-1", other), None);
    assert_eq!(ui.take_jump_of("t-2", clicked), None);
    assert_eq!(ui.take_jump_of("t-1", clicked).as_deref(), Some("m-1"));
    assert_eq!(ui.take_jump_of("t-1", clicked), None, "it jumps once");
    ui.request_jump("t-1", "m-2");
    assert_eq!(ui.take_jump_of("t-1", other).as_deref(), Some("m-2"));
}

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
