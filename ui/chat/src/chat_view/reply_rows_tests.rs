//! Which rows read as one message, and what becomes of a selection when text moves.

use akort_proto::live_row_id;

use super::model::ChatModel;
use super::registry::Surface;
use super::test_rows::{TestThread, text};
use super::view::ChatView;
use crate::agent_chat::selectable_text::ActiveAssistantSelection;
use crate::v1::{self, transcript_item::Body};
use akort_ui_kit::markdown::{Line, SourceText};

const ROW: usize = 8 * 1_024;

fn from_the_start(ordinal: u64) -> String {
    live_row_id("a", ordinal - 999_999)
}

/// The third message is one of the owner, between two rows of a reply.
fn around_an_owner(ordinal: u64) -> String {
    match ordinal - 999_999 {
        3 => "owner-1".to_owned(),
        n => live_row_id("a", if n > 3 { n - 1 } else { n }),
    }
}

fn thread(name: fn(u64) -> String) -> TestThread {
    TestThread {
        name,
        ..TestThread::new(0)
    }
}

fn view() -> ChatView {
    ChatView::new(Surface::InlineAgent, |_, _, _| 0.0)
}

fn sync(thread: &TestThread, view: &mut ChatView) {
    view.sync(&ChatModel {
        window: thread.window(),
        ..Default::default()
    });
}

fn continued(view: &ChatView) -> Vec<bool> {
    let rows = view.rows();
    (0..rows.len())
        .map(|position| rows.goes_on_from_above(position))
        .collect()
}

#[test]
fn a_row_goes_on_only_right_below_the_one_before_it() {
    let (mut plain, mut owner) = (thread(from_the_start), thread(around_an_owner));
    for thread in [&mut plain, &mut owner] {
        thread.append(5, |_| text("words "));
    }
    let mut held = view();
    sync(&plain, &mut held);
    assert_eq!(continued(&held), [false, true, true, true, true]);
    let call = v1::TranscriptItem {
        body: Some(Body::Tool(v1::ToolSummary::default())),
        ..Default::default()
    };
    plain.put(plain.ordinals[2], call);
    sync(&plain, &mut held);
    assert_eq!(continued(&held), [false, true, false, false, true]);

    let mut held = view();
    sync(&owner, &mut held);
    assert_eq!(continued(&held), [false, true, false, false, true]);
}

#[test]
fn a_trim_and_a_page_give_no_row_a_header_or_take_one() {
    let mut thread = thread(from_the_start);
    thread.append(5, |_| text("words "));
    let mut held = view();
    sync(&thread, &mut held);
    thread.trim(2);
    sync(&thread, &mut held);
    assert_eq!(
        continued(&held),
        [true; 3],
        "the reader may be in the first"
    );
    thread.prepend(2, |_| text("words "));
    sync(&thread, &mut held);
    assert_eq!(continued(&held), [false, true, true, true, true]);
}

#[test]
fn a_selection_goes_when_its_text_moves_and_stays_when_more_comes() {
    let mut thread = thread(from_the_start);
    let words = "Some words. ".repeat(ROW / 12 + 1);
    let last = "\n\nThe last words";
    let row = format!("{}{last}", &words[..ROW - last.len()]);
    thread.append(1, |_| text(&row[..ROW - 6]));
    let select = |view: &mut ChatView, from: usize| {
        let full_text = SourceText::from_lines([Line {
            text: "words",
            start: from,
        }]);
        view.reader.selection = Some(ActiveAssistantSelection {
            thread_id: "t".to_owned(),
            source_item_id: from_the_start(1_000_000),
            block_id: "b".to_owned(),
            full_text,
            anchor_offset: 0,
            head_offset: 5,
            dragging: false,
        });
    };
    let mut held = view();
    sync(&thread, &mut held);
    select(&mut held, ROW - 11);
    thread.put(1_000_000, text(&row));
    sync(&thread, &mut held);
    assert!(held.selection().is_some(), "the row only grew");

    thread.append(1, |_| text(" go on"));
    sync(&thread, &mut held);
    assert!(held.selection().is_none(), "its text moved down");
    select(&mut held, 5);
    thread.append(1, |_| text("and on"));
    sync(&thread, &mut held);
    assert!(held.selection().is_some(), "the start of the row stays");
}
