use akort_client::transcripts::measure;
use gpui::TestAppContext;

use super::super::registry::Surface;
use super::super::test_host::{Screen, older, sized};
use super::super::test_rows::TestThread;
use super::*;
use akort_ui_kit::scale_counters;

const ROW: usize = 40;
/// A row and the gap above it.
const STEP: f32 = 60.0;
const VIEWPORT: f32 = 600.0;

fn screen(messages: usize, cx: &mut TestAppContext) -> Screen {
    let mut screen = Screen::new(0, Surface::Coordinator, cx);
    screen.thread = TestThread::filled(messages, |_| sized(ROW));
    screen.show();
    screen
}

fn trigger(screen: &mut Screen) -> Option<OlderTrigger> {
    screen
        .view
        .update(&mut screen.vcx, |view, _| view.older_trigger(true))
}

/// Scrolls until about `rows` messages are above the viewport.
fn scroll_to_rows_above(screen: &mut Screen, rows: usize) {
    for _ in 0..1_000 {
        let above = screen.view.read_with(&screen.vcx, |view, _| {
            view.list.logical_scroll_top().item_ix
        });
        if above.abs_diff(rows) <= 1 {
            return;
        }
        screen.scroll(if above > rows { STEP } else { -STEP });
    }
    panic!("{rows} rows above are never reached");
}

#[gpui::test]
fn an_arrival_near_the_top_asks_once(cx: &mut TestAppContext) {
    let mut screen = screen(100, cx);
    assert_eq!(trigger(&mut screen), None, "the reader has not scrolled");

    scroll_to_rows_above(&mut screen, 30);
    assert_eq!(trigger(&mut screen), None, "1800 px are above");
    scroll_to_rows_above(&mut screen, 15);
    assert_eq!(trigger(&mut screen), Some(OlderTrigger::Scroll));
    for rows in [12, 8, 2, 10] {
        scroll_to_rows_above(&mut screen, rows);
        assert_eq!(trigger(&mut screen), None, "still the same arrival");
    }
    scroll_to_rows_above(&mut screen, 30);
    assert_eq!(trigger(&mut screen), None);
    scroll_to_rows_above(&mut screen, 15);
    assert_eq!(
        trigger(&mut screen),
        Some(OlderTrigger::Scroll),
        "back again"
    );
}

#[gpui::test]
fn the_distance_is_two_viewports(cx: &mut TestAppContext) {
    let mut screen = screen(100, cx);
    let mut last = f32::MAX;
    for _ in 0..300 {
        screen.scroll(20.0);
        let top = screen.view.read_with(&screen.vcx, |view, _| {
            let top = view.list.logical_scroll_top();
            top.item_ix as f32 * STEP + f32::from(top.offset_in_item)
        });
        if trigger(&mut screen).is_some() {
            assert!(
                top <= 2.0 * VIEWPORT + STEP && last >= 2.0 * VIEWPORT - STEP,
                "{top}"
            );
            return;
        }
        last = top;
    }
    panic!("the top was never near");
}

#[gpui::test]
fn a_page_that_leaves_the_reader_near_the_top_waits_for_the_next_scroll(cx: &mut TestAppContext) {
    let mut screen = screen(100, cx);
    scroll_to_rows_above(&mut screen, 5);
    assert_eq!(trigger(&mut screen), Some(OlderTrigger::Scroll));
    screen.scroll(5.0);
    let refused = screen
        .view
        .update(&mut screen.vcx, |view, _| view.older_trigger(false));
    assert_eq!(refused, None, "the page is on its way");

    screen.thread.prepend(3, |_| sized(ROW));
    for _ in 0..3 {
        screen.show();
        assert_eq!(trigger(&mut screen), None, "nobody scrolled");
    }
    screen.scroll(5.0);
    assert_eq!(
        trigger(&mut screen),
        Some(OlderTrigger::Scroll),
        "a new top"
    );
}

#[gpui::test]
fn a_short_thread_asks_until_it_fills_the_viewport(cx: &mut TestAppContext) {
    let mut screen = screen(2, cx);
    let mut pages = 0;
    while let Some(asked) = trigger(&mut screen) {
        assert_eq!(asked, OlderTrigger::Fill);
        for _ in 0..3 {
            screen.redraw();
            assert_eq!(trigger(&mut screen), None, "one page per top");
        }
        pages += 1;
        screen.thread.prepend(3, |_| sized(ROW));
        screen.show();
    }
    // The control and 8 rows are not enough for 600 px, 11 are.
    assert_eq!(pages, 3);
}

#[gpui::test]
fn pages_that_draw_nothing_do_not_load_the_whole_thread(cx: &mut TestAppContext) {
    let mut screen = screen(1, cx);
    let mut pages = 0;
    let spawn = |_: u64| sized(0);
    while trigger(&mut screen).is_some() {
        pages += 1;
        assert!(pages <= PAGES_BY_ITSELF);
        screen.thread.prepend(1, spawn);
        screen.show();
    }
    assert_eq!(pages, PAGES_BY_ITSELF);
}

#[gpui::test]
fn a_thread_whose_start_is_loaded_asks_for_nothing(cx: &mut TestAppContext) {
    let mut screen = screen(2, cx);
    screen.older = older(false);
    screen.show();
    screen.scroll(10.0);
    assert_eq!(trigger(&mut screen), None);
}

#[gpui::test]
fn a_page_costs_the_same_in_a_short_and_in_a_very_long_thread(cx: &mut TestAppContext) {
    let costs = [1_000, 100_000].map(|messages| {
        let mut screen = screen(messages, cx);
        screen.scroll_to_top(0.0);
        scale_counters::take();
        let (asked, client) = measure(|| {
            screen.thread.prepend(50, |_| sized(ROW));
            screen.show();
            trigger(&mut screen)
        });
        assert_eq!(asked, None);
        let rows = scale_counters::take().rows(scale_counters::Surface::Coordinator);
        println!("{messages} messages: {rows:?}, client {client:?}");
        (rows, client.rows_visited)
    });
    assert_eq!(costs[0].0, costs[1].0);
    assert!(
        costs
            .iter()
            .all(|(rows, _)| rows.visited <= 50 && rows.built < 80)
    );
}
