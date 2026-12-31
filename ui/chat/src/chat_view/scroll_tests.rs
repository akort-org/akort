//! Where rows stand on screen, in the first frame after each change.

use std::sync::Arc;

use gpui::{Pixels, TestAppContext};

use super::super::model::CoordinatorModel;
use super::super::reply_rows::ReplyStart;
use super::super::test_host::{Screen, older, sent, sized, style, tool, varied};
use super::super::test_rows::{REPLY_ROWS_BEFORE, TestThread, id};
use super::*;
use crate::coordinator::JumpFilter;
use crate::v1::{self, transcript_item::Body};

/// Every message seen before is still where it was, unless it left the screen.
fn assert_still(before: &[(String, Pixels)], screen: &mut Screen, case: &str) {
    assert!(before.len() > 1, "{case}: the screen shows messages");
    for (id, y) in before {
        let now = screen.y(id);
        assert!(
            now.is_some_and(|now| (now - *y).abs() < px(0.01)),
            "{case}: {id} was at {y:?} and is at {now:?}"
        );
    }
}

fn coordinator(filter: JumpFilter) -> CoordinatorModel {
    CoordinatorModel {
        root_id: "root".into(),
        filter,
        agents: Arc::default(),
        waves: Arc::default(),
        route_switch: None,
    }
}

fn load_older(screen: &mut Screen, count: usize, has_more: bool) {
    screen
        .thread
        .prepend(count, |ordinal| sized(varied(ordinal)));
    screen.older = older(has_more);
}

#[gpui::test]
fn an_older_page_moves_nothing_on_a_view_never_scrolled(cx: &mut TestAppContext) {
    let mut screen = Screen::new(200, Surface::Coordinator, cx);
    let before = screen.visible();
    load_older(&mut screen, 50, true);
    let tail = screen.show();
    assert_still(&before, &mut screen, "never scrolled");
    assert!(tail.is_at_end);
    assert_eq!(tail.unread, 0);
}

#[gpui::test]
fn an_older_page_moves_nothing_on_a_scrolled_view(cx: &mut TestAppContext) {
    let mut screen = Screen::new(200, Surface::Coordinator, cx);
    screen.scroll(2_345.0);
    let before = screen.visible();
    load_older(&mut screen, 50, true);
    let tail = screen.show();
    assert_still(&before, &mut screen, "scrolled");
    assert_eq!((tail.is_at_end, tail.unread), (false, 0));
}

/// The button is on screen when it is clicked, so the page goes between it and the messages.
#[gpui::test]
fn an_older_page_moves_nothing_below_the_older_row(cx: &mut TestAppContext) {
    for offset in [0.0, 9.0, 27.0, 29.0, 47.0, 60.0] {
        for has_more in [true, false] {
            for count in [1, 3, 50] {
                let mut screen = Screen::new(60, Surface::Coordinator, cx);
                screen.scroll_to_top(offset);
                let before = screen.visible();
                load_older(&mut screen, count, has_more);
                screen.show();
                let case = format!("offset {offset}, has_more {has_more}, {count} rows");
                assert_still(&before, &mut screen, &case);
                screen.redraw();
                assert_still(&before, &mut screen, &format!("{case}, next frame"));
            }
        }
    }
}

/// Little content below the viewport leaves the list no room to start with the held message.
#[gpui::test]
fn an_older_page_moves_nothing_in_a_thread_barely_taller_than_the_viewport(
    cx: &mut TestAppContext,
) {
    for extra in [2, 8, 15, 30, 80] {
        let mut screen = Screen::new(0, Surface::Coordinator, cx);
        // Paddings 36, the control 28, and four gaps of 20 leave 456 of the 600.
        screen.thread.append(3, |_| sized(100));
        screen.thread.append(1, |_| sized(156 + extra));
        screen.show();
        screen.scroll_to_top(0.0);
        let at_end = screen.redraw().is_at_end;
        assert!(!at_end, "{extra} px are below the viewport");
        let before = screen.visible();
        load_older(&mut screen, 50, false);
        screen.show();
        assert_still(&before, &mut screen, &format!("{extra} px below"));
    }
}

#[gpui::test]
fn a_trim_moves_nothing_and_a_trimmed_top_gives_way_to_the_first_message_left(
    cx: &mut TestAppContext,
) {
    let mut screen = Screen::new(200, Surface::Coordinator, cx);
    screen.scroll(2_345.0);
    let before = screen.visible();
    screen.thread.trim(60);
    screen.show();
    assert_still(&before, &mut screen, "trim above");

    screen.scroll_to_top(200.0);
    screen.thread.trim(30);
    screen.show();
    let first = id(screen.thread.ordinals[0]);
    let y = screen
        .y(&first)
        .expect("the first message left is on screen");
    assert!(y >= px(0.0) && y < px(100.0), "{y:?}");
}

#[gpui::test]
fn the_held_back_rows_of_a_reply_come_above_the_reader(cx: &mut TestAppContext) {
    let mut screen = Screen::new(0, Surface::InlineAgent, cx);
    screen.thread = TestThread::of_reply();
    screen.thread.append(10, |ordinal| sized(varied(ordinal)));
    screen.thread.append(1, |_| tool(40));
    screen.thread.append(40, |ordinal| sized(varied(ordinal)));
    screen.show();
    let start = |screen: &Screen| {
        let view = &screen.view;
        view.read_with(&screen.vcx, |view, _| view.rows().reply_start())
    };
    assert_eq!(start(&screen), ReplyStart::Awaited);
    let waiting = (screen.thread.name)(screen.thread.ordinals[9]);
    for offset in [0.0, 9.0, 60.0] {
        screen.scroll_to_top(offset);
        assert_eq!(screen.y(&waiting), None, "it is held back");
    }
    let before = screen.visible();
    let call = (screen.thread.name)(screen.thread.ordinals[10]);
    assert_eq!(before[0].0, call, "the first row that shows");
    let page = usize::try_from(REPLY_ROWS_BEFORE).expect("small");
    load_older(&mut screen, page, false);
    screen.show();
    assert_eq!(start(&screen), ReplyStart::Loaded);
    assert_still(&before, &mut screen, "the start came");
    screen.scroll(200.0);
    assert!(screen.y(&waiting).is_some(), "right above the reader");
}

#[gpui::test]
fn a_trim_inside_a_reply_moves_nothing(cx: &mut TestAppContext) {
    let mut screen = Screen::new(0, Surface::InlineAgent, cx);
    screen.thread = TestThread::of_reply();
    screen.thread.append(40, |ordinal| sized(varied(ordinal)));
    let page = usize::try_from(REPLY_ROWS_BEFORE).expect("small");
    load_older(&mut screen, page, false);
    screen.show();
    screen.scroll(2_345.0);
    let before = screen.visible();
    let is_first = |ordinal: &u64| (screen.thread.name)(*ordinal) == before[0].0;
    let first = screen.thread.ordinals.iter().position(is_first);
    // The row at the top edge and the one above it stay.
    screen.thread.trim(first.expect("loaded") - 2);
    screen.show();
    assert_still(&before, &mut screen, "right above the reader");
}

#[gpui::test]
fn messages_below_a_reader_move_nothing_and_count_as_unread(cx: &mut TestAppContext) {
    let mut screen = Screen::new(200, Surface::Coordinator, cx);
    screen.scroll(1_000.0);
    let before = screen.visible();
    for unread in 1..=5 {
        screen.thread.append(1, |_| sized(300));
        let tail = screen.show();
        assert_eq!((tail.is_at_end, tail.unread), (false, unread));
        assert_still(&before, &mut screen, "append");
    }
    load_older(&mut screen, 50, true);
    assert_eq!(screen.show().unread, 5, "older messages are not new ones");
    screen.thread.remove(screen.thread.ordinals.len() - 6);
    assert_eq!(screen.show().unread, 5, "the last message seen was removed");
    let last_seen = screen.thread.ordinals.len() - 5;
    screen.thread.trim(last_seen);
    screen.thread.append(1, |_| sized(300));
    assert_eq!(
        screen.show().unread,
        6,
        "counted from the front once the last seen is gone"
    );

    screen
        .view
        .read_with(&screen.vcx, |view, _| view.scroll_to_end());
    let tail = screen.redraw();
    assert_eq!((tail.is_at_end, tail.unread), (true, 0));
}

#[gpui::test]
fn the_end_stays_the_end_while_messages_come_and_grow(cx: &mut TestAppContext) {
    let mut screen = Screen::new(100, Surface::Coordinator, cx);
    for height in [30, 200, 900] {
        screen.thread.append(1, |_| sized(height));
        assert!(screen.show().is_at_end);
        let last = *screen.thread.ordinals.back().expect("a message");
        for grown in [height + 40, height + 400] {
            screen.thread.put(last, sized(grown));
            assert!(screen.show().is_at_end);
            let bottom = screen.y(&id(last)).expect("on screen") + px(grown as f32);
            assert_eq!(
                bottom,
                px(580.0),
                "the last row ends above the bottom padding"
            );
        }
    }
}

#[gpui::test]
fn a_changed_message_above_the_viewport_moves_nothing(cx: &mut TestAppContext) {
    let mut screen = Screen::new(200, Surface::Coordinator, cx);
    screen.scroll(1_500.0);
    let before = screen.visible();
    let first = screen
        .thread
        .ordinals
        .iter()
        .position(|o| id(*o) == before[0].0)
        .expect("loaded");
    for above in [2, 3, 60] {
        let ordinal = screen.thread.ordinals[first - above];
        screen.thread.put(ordinal, sized(700));
        screen.show();
        assert_still(&before, &mut screen, &format!("{above} above"));
    }
    screen.thread.remove(first - 5);
    screen.show();
    assert_still(&before, &mut screen, "a message removed inside the thread");
}

#[gpui::test]
fn scrolling_up_to_a_message_that_grew_out_of_sight_does_not_jump(cx: &mut TestAppContext) {
    let mut screen = Screen::new(200, Surface::Coordinator, cx);
    screen.scroll(1_500.0);
    let mut before = screen.visible();
    let first = &before[0].0;
    let loaded = screen.thread.ordinals.iter();
    let above = loaded.rev().find(|ordinal| id(**ordinal) < *first).copied();
    screen
        .thread
        .put(above.expect("a message above"), sized(700));
    screen.show();
    screen.scroll(60.0);
    for (_, y) in &mut before {
        *y += px(60.0);
    }
    before.retain(|(_, y)| *y < px(600.0));
    assert_still(&before, &mut screen, "scrolled into the message above");
}

/// The space above the top message depends on its neighbour, which a trim and a page replace.
#[gpui::test]
fn a_new_neighbour_above_the_top_message_does_not_move_it(cx: &mut TestAppContext) {
    let mut screen = Screen::new(0, Surface::Coordinator, cx);
    screen.thread.append(80, |ordinal| tool(varied(ordinal)));
    screen.show();
    let put_on_top = |screen: &mut Screen, index: usize| {
        let row = RowId::Item(id(screen.thread.ordinals[index]).into());
        screen
            .view
            .read_with(&screen.vcx, |view, _| assert!(view.scroll_to_row(&row)));
        screen.redraw();
    };
    put_on_top(&mut screen, 20);
    let before = screen.visible();
    screen.thread.trim(20);
    screen.show();
    assert_still(&before, &mut screen, "the gap grew");

    put_on_top(&mut screen, 0);
    let before = screen.visible();
    screen.thread.prepend(50, |ordinal| tool(varied(ordinal)));
    screen.show();
    assert_still(&before, &mut screen, "the gap shrank");
}

#[gpui::test]
fn a_host_row_takes_the_place_of_the_sent_message_in_one_frame(cx: &mut TestAppContext) {
    let mut screen = Screen::new(100, Surface::InlineAgent, cx);
    screen.scroll(1_000.0);
    let mut model = screen.model();
    model.outgoing = sent("request-1");
    let tail = screen.show_model(model);
    assert!(tail.is_at_end, "sending shows the end");
    let y = screen
        .y("outgoing-request-1")
        .expect("the sent message shows");

    screen.thread.append(1, |_| sized(90));
    let host = id(*screen.thread.ordinals.back().expect("a message"));
    let rows = [("request-1".to_owned(), host.clone())];
    let mut model = screen.model();
    model.outgoing.clear();
    model.request_rows = Arc::new(rows.into_iter().collect());
    screen.show_model(model);
    assert_eq!(screen.y(&host), Some(y));
    assert_eq!(screen.y("outgoing-request-1"), None);
}

#[gpui::test]
fn a_host_row_keeps_the_place_of_a_sent_message_that_the_reader_has_on_top(
    cx: &mut TestAppContext,
) {
    let mut screen = Screen::new(100, Surface::InlineAgent, cx);
    let mut model = screen.model();
    model.outgoing = (0..12).map(|ix| format!("request-{ix}").into()).collect();
    screen.show_model(model);
    screen.view.read_with(&screen.vcx, |view, _| {
        assert!(view.scroll_to_row(&RowId::Outgoing("request-3".into())));
    });
    screen.redraw();
    let y = screen.y("outgoing-request-3").expect("on top");

    screen.thread.append(4, |_| sized(130));
    let newest = screen.thread.ordinals.iter().rev().take(4).rev();
    let hosts: Vec<String> = newest.map(|ordinal| id(*ordinal)).collect();
    let rows = hosts.iter().enumerate();
    let mut model = screen.model();
    model.outgoing.drain(..4);
    model.request_rows = Arc::new(
        rows.map(|(ix, id)| (format!("request-{ix}"), id.clone()))
            .collect(),
    );
    let tail = screen.show_model(model);
    assert!(!tail.is_at_end);
    assert_eq!(screen.y(&hosts[3]), Some(y));
}

#[gpui::test]
fn a_font_change_measures_every_row_again(cx: &mut TestAppContext) {
    let mut screen = Screen::new(100, Surface::Coordinator, cx);
    let mut model = screen.model();
    model.style = style(3.0);
    assert!(screen.show_model(model).is_at_end);
    let (last, y) = screen.visible().pop().expect("a message");
    let height = varied(*screen.thread.ordinals.back().expect("a message")) as f32;
    assert_eq!(last, id(*screen.thread.ordinals.back().expect("a message")));
    assert_eq!(y + px(height + 3.0), px(580.0));
}

#[gpui::test]
fn a_wheel_wins_over_the_hold_of_an_older_page(cx: &mut TestAppContext) {
    let mut screen = Screen::new(60, Surface::Coordinator, cx);
    screen.scroll_to_top(0.0);
    let before = screen.visible();
    load_older(&mut screen, 50, true);
    let model = screen.model();
    let host = screen.host.clone();
    screen.vcx.update(|window, cx| {
        window.dispatch_event(Screen::wheel(-70.0), cx);
        host.update(cx, |host, cx| {
            host.model = model;
            cx.notify();
        });
    });
    screen.vcx.run_until_parked();
    let scrolled = |before: &[(String, Pixels)], by: f32| -> Vec<(String, Pixels)> {
        let moved = before.iter().map(|(id, y)| (id.clone(), *y - px(by)));
        moved.filter(|(_, y)| *y > px(0.0)).collect()
    };
    assert_still(
        &scrolled(&before, 70.0),
        &mut screen,
        "a wheel with the page",
    );

    let before = screen.visible();
    screen.scroll(-35.0);
    assert_still(
        &scrolled(&before, 35.0),
        &mut screen,
        "a wheel after the page",
    );
}

/// A sync without a layout after it must not use up the hold.
#[gpui::test]
fn two_older_pages_before_a_layout_move_nothing(cx: &mut TestAppContext) {
    let mut screen = Screen::new(60, Surface::Coordinator, cx);
    screen.scroll_to_top(5.0);
    let before = screen.visible();
    load_older(&mut screen, 50, true);
    let first = screen.model();
    screen
        .view
        .update(&mut screen.vcx, |view, _| view.sync(&first));
    load_older(&mut screen, 50, false);
    screen.show();
    assert_still(&before, &mut screen, "two pages");
}

#[gpui::test]
fn the_error_list_starts_at_the_message_that_was_on_top(cx: &mut TestAppContext) {
    let mut screen = Screen::new(0, Surface::Coordinator, cx);
    screen.thread.append(200, |ordinal| {
        let mut item = tool(40);
        if let Some(Body::Tool(tool)) = &mut item.body {
            let outcomes = [v1::ToolOutcome::Failed, v1::ToolOutcome::Succeeded];
            tool.outcome = Some(outcomes[usize::from(ordinal % 4 != 0)] as i32);
        }
        item
    });
    let show = |screen: &mut Screen, filter| {
        let mut model = screen.model();
        model.coordinator = Some(coordinator(filter));
        screen.show_model(model)
    };
    show(&mut screen, JumpFilter::Latest);
    let row = |screen: &Screen, index: usize| id(screen.thread.ordinals[index]);
    let top = RowId::Item(row(&screen, 81).into());
    screen
        .view
        .read_with(&screen.vcx, |view, _| assert!(view.scroll_to_row(&top)));
    screen.redraw();

    show(&mut screen, JumpFilter::Errors);
    let next_error = row(&screen, 84);
    assert_eq!(screen.visible()[0].0, next_error);
    let y = screen.y(&next_error);
    show(&mut screen, JumpFilter::Latest);
    assert_eq!(screen.y(&next_error), y);
}

#[gpui::test]
fn a_row_is_above_on_or_below_the_screen(cx: &mut TestAppContext) {
    let mut screen = Screen::new(200, Surface::InlineAgent, cx);
    let side = |screen: &Screen, row: RowId| {
        let view = screen
            .view
            .read_with(&screen.vcx, |view, _| view.side_of_row(&row));
        view.map(|side| side as i8)
    };
    let message =
        |screen: &Screen, index: usize| RowId::Item(id(screen.thread.ordinals[index]).into());
    assert_eq!(side(&screen, message(&screen, 199)), Some(0), "at the end");
    assert_eq!(side(&screen, message(&screen, 100)), Some(-1));
    assert_eq!(side(&screen, RowId::Outgoing("none".into())), None);

    let mut model = screen.model();
    model.verification = Some("agent".into());
    screen.show_model(model);
    let card = RowId::Verification("agent".into());
    assert_eq!(side(&screen, card.clone()), Some(0));
    // The card is measured again in every sync, and is asked for between the sync and the layout.
    screen.scroll(200.0);
    let model = screen.model();
    screen.view.update(&mut screen.vcx, |view, _| {
        view.sync(&model);
    });
    assert_eq!(side(&screen, card.clone()), Some(1), "scrolled away");
    screen.scroll(-150.0);
    screen.view.update(&mut screen.vcx, |view, _| {
        view.sync(&model);
    });
    assert_eq!(side(&screen, card.clone()), Some(0), "partly on screen");

    screen.scroll_to_top(0.0);
    assert_eq!(side(&screen, message(&screen, 0)), Some(0));
    assert_eq!(
        side(&screen, message(&screen, 199)),
        Some(1),
        "not measured"
    );
    assert_eq!(side(&screen, card.clone()), Some(1));
    screen
        .view
        .update(&mut screen.vcx, |view, _| view.scroll_to_end());
    assert_eq!(
        side(&screen, card),
        Some(0),
        "sent to the end, not laid out"
    );
}

#[gpui::test]
fn reads_count_for_the_surface_that_makes_them(cx: &mut TestAppContext) {
    use akort_ui_kit::scale_counters::{self, Surface as Counted};
    let mut screen = Screen::new(50, Surface::InlineAgent, cx);
    scale_counters::take();
    screen.thread.remove(20);
    screen.show();
    let counts = scale_counters::take();
    assert!(counts.rows(Counted::AgentChat).visited > 0);
    assert_eq!(counts.rows(Counted::Coordinator).visited, 0);
}

#[gpui::test]
fn an_empty_error_list_leaves_the_reader_at_the_same_place(cx: &mut TestAppContext) {
    let mut screen = Screen::new(200, Surface::Coordinator, cx);
    let show = |screen: &mut Screen, filter| {
        let mut model = screen.model();
        model.coordinator = Some(coordinator(filter));
        screen.show_model(model);
        screen.view.read_with(&screen.vcx, |view, _| view.filter())
    };
    show(&mut screen, JumpFilter::Latest);
    screen.scroll(2_345.0);
    let before = screen.visible();
    assert_eq!(show(&mut screen, JumpFilter::Errors), JumpFilter::Latest);
    assert_eq!(show(&mut screen, JumpFilter::Latest), JumpFilter::Latest);
    assert_still(&before, &mut screen, "back from no errors");

    let mut failed = tool(40);
    if let Some(Body::Tool(tool)) = &mut failed.body {
        tool.outcome = Some(v1::ToolOutcome::Failed as i32);
    }
    screen.thread.append(1, |_| failed.clone());
    assert_eq!(show(&mut screen, JumpFilter::Errors), JumpFilter::Errors);
    let rows = screen
        .view
        .read_with(&screen.vcx, |view, _| view.rows().len());
    assert_eq!(rows, 1);
}
