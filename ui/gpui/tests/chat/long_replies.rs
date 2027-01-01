//! Replies of several rows on every surface: they read, copy and quote as one message, whatever is loaded.

mod texts;

use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_gpui::views::agent_chat::citations::{
    ComposerCitationsState, DraftCitation, TranscriptCitationUiState,
};
use akort_gpui::views::agent_chat::quote_active_assistant_selection;
use akort_gpui::views::agent_chat::selectable_text::active_selection;
use gpui::{
    Bounds, Modifiers, MouseButton, MouseDownEvent, Pixels, Point, TestAppContext, point, px,
};

use crate::paged_client::{Page, Thread};
use crate::screen::*;
use texts::{CODE, OLDER, SENTENCE, TWICE, row_of, rows_in};

const LOADING_START: &str = "reply-start-loading";
const MISSING_START: &str = "reply-start-missing";
const LOAD_MORE: &str = "older-messages-load";

fn code_thread() -> Thread {
    Thread {
        messages: rows_in(&CODE),
        newest: 1,
        page: 5,
        make: Some(texts::code),
        ..LONG
    }
}

fn bounds(screen: &mut Screen, name: &str) -> Option<Bounds<Pixels>> {
    let name: &'static str = Box::leak(name.to_owned().into_boxed_str());
    screen.vcx.debug_bounds(name)
}

/// How the parts of a message are named; the author of these has no ID.
fn key(screen: &Screen, ordinal: u64) -> String {
    format!("{}::{}", screen.thread_id(), screen.id_of(ordinal))
}

/// Scrolls up until the top of `name` is inside the list.
fn scroll_up_to(screen: &mut Screen, name: &str) {
    screen.scroll_until(name, |s| {
        let list = s.list();
        s.y(name)
            .is_some_and(|y| y >= list.top() && y < list.bottom() - px(20.0))
    });
}

fn clipboard(screen: &mut Screen) -> Option<String> {
    let item = screen.vcx.read_from_clipboard();
    item.and_then(|item| item.text())
}

fn publish(screen: &mut Screen, edit: impl FnOnce(&mut StoreSnapshot)) {
    screen.session.update(&mut screen.vcx, |session, cx| {
        session.publish_edit_for_test(edit, cx);
    });
    screen.vcx.run_until_parked();
}

/// Code of three rows is one block: each part ends where the next begins, and only the first has a header.
fn assert_one_block(screen: &mut Screen) {
    for _ in 0..10 {
        screen.scroll(-3_000.0);
    }
    let last = rows_in(&CODE);
    for ordinal in (1..=last).rev() {
        let row = screen.row(ordinal);
        screen.scroll_until("a row of the code", |s| s.shows(&row));
        let block = if ordinal == 1 { 1 } else { 0 };
        let copy = format!("copy-code-{}-{block}:Copy", key(screen, ordinal));
        let lines = format!("rich-code-lines-{}-{block}", key(screen, ordinal));
        assert!(screen.shows(&lines), "{:?}: {ordinal}", screen.surface);
        assert_eq!(screen.shows(&copy), ordinal == 1, "row {ordinal}");
        let message = format!("copy-message-{}:Copy", key(screen, ordinal));
        assert_eq!(screen.shows(&message), ordinal == 1, "row {ordinal}");
        let next = (ordinal < last).then(|| screen.row(ordinal + 1));
        if let Some(next) = next.and_then(|next| bounds(screen, &next)) {
            let row = bounds(screen, &row).expect("drawn");
            let gap = next.top() - row.bottom();
            assert!(gap.abs() < px(0.01), "{gap:?} below row {ordinal}");
        }
    }
}

#[gpui::test]
fn a_reply_shows_only_once_its_start_is_loaded(cx: &mut TestAppContext) {
    for surface in SURFACES {
        let (release, held) = tokio::sync::oneshot::channel();
        let pages = [Page::Hold(held)];
        let mut screen = Screen::open_planned(surface, code_thread(), pages, cx);
        screen.settle();
        assert_eq!(screen.asked(), 1, "{surface:?}: it loads by itself");
        screen.scroll_until("the notice", |s| s.shows(LOADING_START));
        assert!(!screen.has_row(rows_in(&CODE)), "{surface:?}");
        release.send(()).unwrap();
        screen.pump_until("the start", |s| s.oldest() == 1);
        screen.settle();
        assert_one_block(&mut screen);
        assert!(!screen.shows(LOADING_START) && !screen.shows(MISSING_START));
    }
}

/// The paragraphs of the reply that are on screen, each with its y.
fn paragraphs(screen: &mut Screen) -> Vec<(String, Pixels)> {
    let list = screen.list();
    let oldest = screen.oldest();
    let ordinals = oldest..oldest + screen.loaded() as u64;
    let mut found = Vec::new();
    for ordinal in ordinals {
        let row = screen.row(ordinal);
        if !screen.shows(&row) {
            continue;
        }
        let key = key(screen, ordinal);
        found.extend((0..80).filter_map(|block| {
            let name = format!("rich-paragraph-{key}-{block}");
            let y = screen.y(&name)?;
            (y >= list.top() && y < list.bottom()).then_some((name, y))
        }));
    }
    found
}

#[gpui::test]
fn a_line_inside_a_long_reply_stays_while_the_front_comes_and_goes(cx: &mut TestAppContext) {
    let thread = Thread {
        messages: OLDER + texts::ROWS,
        newest: 50,
        page: 20,
        make: Some(texts::behind_older),
        ..LONG
    };
    for surface in SURFACES {
        let mut screen = Screen::open(surface, thread, cx);
        screen.pump_until("the start of the reply", |s| s.oldest() == OLDER + 1);
        screen.settle();
        // Into the reply, far from its start.
        let reading = OLDER + 68;
        let row = screen.row(reading);
        screen.scroll_until("a row in the middle", |s| {
            let list = s.list();
            let row = bounds(s, &row);
            row.is_some_and(|row| {
                row.top() < list.top() - px(100.0) && row.bottom() > list.bottom()
            })
        });
        let before = paragraphs(&mut screen);
        assert!(before.len() > 2, "{surface:?}: {before:?}");

        let thread_id = screen.thread_id().to_owned();
        let load = screen
            .session
            .read_with(&screen.vcx, |s, _| s.store.load_older(&thread_id));
        screen.rt.clone().block_on(load).expect("a page");
        screen.pump_until("an older page", |s| s.oldest() <= OLDER);
        screen.assert_still(&before, "a page came in front");

        // Then up to the row that is read, whose predecessor goes too.
        for kept in [reading - 5, reading] {
            let gone: Vec<String> = (screen.oldest()..kept).map(|at| screen.id_of(at)).collect();
            publish(&mut screen, |snapshot| {
                let transcript = Arc::make_mut(&mut snapshot.transcript);
                for id in &gone {
                    transcript.remove(id);
                }
            });
            assert_eq!(screen.oldest(), kept);
            screen.assert_still(&before, "the front was trimmed");
        }
    }
}

/// Selects the whole line of the source that stands at `at`.
fn select_line(screen: &mut Screen, at: Point<Pixels>) -> String {
    screen.vcx.simulate_event(MouseDownEvent {
        position: at,
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 3,
        first_mouse: false,
    });
    screen.vcx.run_until_parked();
    screen.vcx.update(|_, cx| {
        let selection = active_selection(cx).expect("a line is selected");
        selection.selected_text().expect("words")
    })
}

/// The quote that a composer took last, which it forgets.
fn take_quote(screen: &mut Screen) -> DraftCitation {
    let thread_id = screen.thread_id().to_owned();
    let quote = screen.vcx.update(|window, cx| {
        let drafts = cx.global_mut::<ComposerCitationsState>();
        let quote = drafts.citations_for_thread(&thread_id).last().cloned();
        let quote = quote.expect("the composer has a quote");
        drafts.remove_citation(&thread_id, &quote.id);
        window.refresh();
        quote
    });
    screen.vcx.run_until_parked();
    quote
}

fn quote_selection(screen: &mut Screen) -> DraftCitation {
    let is_quoted = screen
        .vcx
        .update(|window, cx| quote_active_assistant_selection(window, cx));
    assert!(is_quoted);
    screen.vcx.run_until_parked();
    take_quote(screen)
}

/// The first and the second place of the sentence; both begin in the first row.
fn places() -> [usize; 2] {
    let first = TWICE.find(SENTENCE).expect("in the text");
    let second = TWICE.rfind(SENTENCE).expect("in the text");
    assert!(first < second && second < row_of(&TWICE, 1).len());
    assert!(second + SENTENCE.len() > row_of(&TWICE, 1).len());
    [first, second]
}

fn assert_quotes(screen: &Screen, quote: &DraftCitation, place: usize) {
    assert_eq!(quote.quoted_text, SENTENCE);
    assert_eq!(quote.source_item_id, screen.id_of(1));
    let range = quote.start_offset as usize..quote.end_offset as usize;
    assert_eq!(range, place..place + SENTENCE.len(), "{:?}", screen.surface);
    assert_eq!(&TWICE[range], SENTENCE);
}

/// Jumps to a quote and checks that `ordinal` shows it, on top and highlighted.
fn assert_jumps_to(screen: &mut Screen, offset: usize, ordinal: u64) {
    screen.jump_to(1, offset);
    let row = screen.row(ordinal);
    screen.pump_until("the quoted row", |s| {
        s.shows(&row) && !s.shows("citation-search")
    });
    let below = screen.y(&row).expect("drawn") - screen.list().top();
    assert!(
        below >= px(0.0) && below < px(60.0),
        "{:?}: {below:?}",
        screen.surface
    );
    let (thread_id, id) = (screen.thread_id().to_owned(), screen.id_of(ordinal));
    screen.vcx.update(|window, cx| {
        let ui = cx.global_mut::<TranscriptCitationUiState>();
        assert!(ui.is_highlighted(&thread_id, &id), "row {ordinal}");
        // It would end in the middle of a slow test, and its border with it.
        ui.highlighted_item = None;
        window.refresh();
    });
    screen.vcx.run_until_parked();
}

fn twice_thread() -> Thread {
    Thread {
        messages: rows_in(&TWICE),
        newest: 10,
        page: 10,
        make: Some(texts::twice),
        ..LONG
    }
}

/// A place on the last line of a block.
fn on_last_line(block: Bounds<Pixels>) -> Point<Pixels> {
    point(block.left() + px(24.0), block.bottom() - px(8.0))
}

#[gpui::test]
fn a_sentence_that_stands_twice_is_found_by_its_place(cx: &mut TestAppContext) {
    let [first, second] = places();
    for surface in SURFACES {
        let mut screen = Screen::open(surface, twice_thread(), cx);
        screen.settle();
        // The end of the first row moved down into the second.
        assert_jumps_to(&mut screen, second, 2);
        let moved = format!("rich-quote-{}-0", key(&screen, 2));
        let block = bounds(&mut screen, &moved).expect("the end of the first row");
        assert_eq!(select_line(&mut screen, on_last_line(block)), SENTENCE);
        let pill = bounds(&mut screen, "continued-quote-pill").expect("a pill without a header");
        let after = bounds(&mut screen, &moved).expect("drawn");
        assert_eq!(after, block, "the pill moves nothing");
        screen.vcx.simulate_click(pill.center(), Modifiers::none());
        screen.vcx.run_until_parked();
        let quote = take_quote(&mut screen);
        assert_quotes(&screen, &quote, second);

        assert_jumps_to(&mut screen, first, 1);
        let index = TWICE[..first].matches("\r\n\r\n").count();
        let paragraph = format!("rich-paragraph-{}-{index}", key(&screen, 1));
        screen.scroll_until("the first sentence", |s| {
            s.scroll(-240.0);
            let list = s.list();
            bounds(s, &paragraph)
                .is_some_and(|p| p.top() > list.top() && p.bottom() < list.bottom())
        });
        let block = bounds(&mut screen, &paragraph).expect("drawn");
        assert_eq!(select_line(&mut screen, on_last_line(block)), SENTENCE);
        let quote = quote_selection(&mut screen);
        assert_quotes(&screen, &quote, first);
        assert_jumps_to(&mut screen, quote.start_offset as usize, 1);
    }
}

#[gpui::test]
fn a_quote_leads_to_a_row_that_is_not_loaded(cx: &mut TestAppContext) {
    let thread = Thread {
        messages: rows_in(&TWICE) + texts::LATER,
        newest: 50,
        page: 12,
        make: Some(texts::quoted_far_above),
        ..LONG
    };
    let [first, second] = places();
    for surface in SURFACES {
        for (place, row) in [(second, 2), (first, 1)] {
            let mut screen = Screen::open(surface, thread, cx);
            assert!(screen.oldest() > rows_in(&TWICE), "{surface:?}");
            assert_jumps_to(&mut screen, place, row);
            screen.settle();
            assert!(screen.has_row(row), "{surface:?}: it stays there");
        }
    }
}

#[gpui::test]
fn a_quote_made_before_its_text_moved_is_found_and_its_selection_is_gone(cx: &mut TestAppContext) {
    let [_, second] = places();
    let alone = Thread {
        messages: 1,
        ..twice_thread()
    };
    for surface in SURFACES {
        let mut screen = Screen::open(surface, alone, cx);
        screen.settle();
        let last = TWICE[..second].matches("\r\n\r\n").count();
        let name = format!("rich-quote-{}-{last}", key(&screen, 1));
        scroll_up_to(&mut screen, &name);
        let block = bounds(&mut screen, &name).expect("the end of the row");
        let head = &SENTENCE[..row_of(&TWICE, 1).len() - second];
        assert_eq!(select_line(&mut screen, on_last_line(block)), head);
        let quote = quote_selection(&mut screen);
        assert_eq!(quote.start_offset as usize, second, "{surface:?}");
        assert_eq!(quote.source_item_id, screen.id_of(1));

        let block = bounds(&mut screen, &name).expect("the end of the row");
        select_line(&mut screen, on_last_line(block));
        let next = texts::twice(screen.thread_id(), 2);
        let id = screen.id_of(2);
        publish(&mut screen, |snapshot| {
            Arc::make_mut(&mut snapshot.transcript).insert(id, next);
        });
        screen.vcx.update(|_, cx| {
            assert_eq!(active_selection(cx), None, "the selected text moved");
        });
        assert_jumps_to(&mut screen, quote.start_offset as usize, 2);
    }
}

#[gpui::test]
fn a_reply_without_its_start_is_plain_text_until_more_is_loaded(cx: &mut TestAppContext) {
    for surface in SURFACES {
        let last = rows_in(&CODE);
        let mut screen = Screen::open_planned(surface, code_thread(), [Page::Refuse], cx);
        screen.pump_until("the failed page", |s| s.asked() == 1);
        screen.settle();
        let plain = format!("rich-plain-{}", key(&screen, last));
        let code = format!("rich-code-lines-{}-0", key(&screen, last));
        screen.scroll_until("the plain text", |s| s.shows(&plain));
        assert!(!screen.shows(&code), "{surface:?}");
        scroll_up_to(&mut screen, MISSING_START);
        assert!(!screen.shows(LOADING_START));
        assert_eq!(
            screen.asked(),
            1,
            "{surface:?}: it does not retry by itself"
        );

        screen.click(LOAD_MORE);
        screen.pump_until("the start", |s| s.oldest() == 1);
        screen.settle();
        assert!(!screen.shows(&plain) && !screen.shows(MISSING_START));
        assert_one_block(&mut screen);
    }
}

#[gpui::test]
fn copy_takes_the_whole_reply_and_the_whole_block(cx: &mut TestAppContext) {
    let thread = Thread {
        newest: 10,
        ..code_thread()
    };
    assert_eq!(rows_in(&CODE), 3);
    for surface in SURFACES {
        let mut screen = Screen::open(surface, thread, cx);
        screen.settle();
        let first = key(&screen, 1);
        for (button, source) in [
            (format!("copy-code-{first}-1"), texts::code_lines()),
            (format!("copy-message-{first}"), CODE.clone()),
        ] {
            let name = format!("{button}:Copy");
            scroll_up_to(&mut screen, &name);
            screen.click(&name);
            let copied = clipboard(&mut screen);
            assert!(copied.as_ref() == Some(&source), "{surface:?}: {button}");
            assert!(screen.shows(&format!("{button}:Copied")));
        }
    }
}
