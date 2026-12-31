//! The messages of one agent chat: their order, their place and which conversations stay open.

use std::collections::BTreeSet;
use std::sync::Arc;

use akort_client::{InterestPhase, StoreSnapshot};
use gpui::{App, TestAppContext, px};

use super::test_chat::{Chat, Screen};
use crate::v1;
use akort_ui_chat::agent_chat::citations;
use akort_ui_chat::agent_chat::test_support::{GROUP_GAP, TURN_GAP, row_gap};
use akort_ui_chat::chat_view::test_support::{self as conversations, Surface, views_of};
use akort_ui_kit::scale_counters::{REGIONS, Surface as Counted};
use akort_ui_session::test_support::scale::{coordinator_id, put_row, row_id, thread_id};

/// Most one-line rows that fit in the panel and the list's overdraw.
const VISIBLE_AND_OVERDRAW: usize = 24;

#[gpui::test]
fn messages_stand_in_order_and_other_threads_stay_out(cx: &mut TestAppContext) {
    let mut chat = Chat::open(0, cx);
    assert!(chat.inline.bounds("agent-chat-empty").is_some());

    chat.app.publish(|snapshot| {
        put_row(snapshot, 0, 3, "Third message".to_owned());
        put_row(snapshot, 1, 1, "Unrelated thread".to_owned());
        put_row(snapshot, 0, 1, "First prompt".to_owned());
        put_row(snapshot, 0, 2, String::new());
        let edited = Arc::make_mut(&mut snapshot.transcript);
        let mut tool = edited.get_mut(&row_id(0, 2)).expect("just added");
        tool.body = Some(v1::transcript_item::Body::Tool(v1::ToolSummary {
            tool_key: "edit_file".to_owned(),
            summary: "Patched src/map/renderer.rs".to_owned(),
            outcome: Some(v1::ToolOutcome::Succeeded as i32),
            detail_ref: None,
        }));
    });
    assert!(chat.inline.bounds("agent-chat-empty").is_none());
    let drawn = chat.inline.drawn(10);
    let order: Vec<usize> = drawn.iter().map(|(ordinal, _)| *ordinal).collect();
    assert_eq!(order, [1, 2, 3]);
    assert!(drawn.is_sorted_by(|(_, a), (_, b)| a < b));
    assert_eq!(chat.inline.y_in(1, 1), None);
}

/// Publishes what the store knows about its interests, each in `phase`.
fn publish_phase(chat: &mut Chat, phase: InterestPhase) {
    let store = chat
        .app
        .session
        .read_with(&chat.app.vcx, |s, _| s.store.snapshot());
    chat.app.publish(|snapshot| {
        let mut interests = (*store.interests).clone();
        for interest in &mut interests {
            interest.phase = phase.clone();
            interest.applied_cursor = (phase == InterestPhase::Live).then_some(1);
        }
        snapshot.interests = Arc::new(interests);
    });
}

#[gpui::test]
fn a_chat_whose_messages_cannot_load_says_why_inline_and_popped_out(cx: &mut TestAppContext) {
    for rows in [0, 3] {
        let mut chat = Chat::open(rows, cx);
        let mut popout = chat.pop_out(cx);
        let (notice, retry) = if rows == 0 {
            ("conversation-failed", "conversation-retry")
        } else {
            ("conversation-outdated", "conversation-outdated-retry")
        };
        for screen in [&mut chat.inline, &mut popout] {
            assert!(screen.bounds(notice).is_none(), "{rows} rows");
        }

        publish_phase(&mut chat, InterestPhase::Failed("not served".into()));
        popout.vcx.run_until_parked();
        for screen in [&mut chat.inline, &mut popout] {
            assert!(screen.bounds(notice).is_some(), "{rows} rows");
            assert!(screen.bounds(retry).is_some(), "{rows} rows");
            assert!(screen.bounds("agent-chat-empty").is_none());
            assert_eq!(screen.y(0).is_some(), rows > 0, "loaded rows stay");
        }

        publish_phase(&mut chat, InterestPhase::Live);
        popout.vcx.run_until_parked();
        for screen in [&mut chat.inline, &mut popout] {
            assert!(screen.bounds(notice).is_none(), "{rows} rows");
        }
    }
}

#[gpui::test]
fn an_unchanged_transcript_reads_no_row_and_a_new_message_only_itself(cx: &mut TestAppContext) {
    let mut chat = Chat::open(150, cx);
    let view = chat.inline.view(0);
    let before = view.read_with(&chat.app.vcx, |view, _| Arc::clone(view.rows().window()));
    chat.app.take_counts();

    chat.app.act(|session, cx| {
        session.set_thread_draft(&thread_id(0), "typing".to_owned(), cx);
        cx.notify();
    });
    let after = view.read_with(&chat.app.vcx, |view, _| Arc::clone(view.rows().window()));
    assert!(Arc::ptr_eq(&before, &after));
    assert_eq!(chat.app.take_counts().rows(Counted::AgentChat).visited, 0);

    chat.put(150, "One more");
    assert_eq!(
        view.read_with(&chat.app.vcx, |view, _| view.rows().len()),
        151
    );
    assert!(chat.app.take_counts().rows(Counted::AgentChat).visited <= 1);
    assert!(chat.inline.y(150).is_some());
}

#[gpui::test]
fn every_loaded_message_is_reached_by_scrolling(cx: &mut TestAppContext) {
    let mut chat = Chat::open(150, cx);
    let built = chat.app.take_counts().rows(Counted::AgentChat).built;
    assert!((1..=VISIBLE_AND_OVERDRAW).contains(&built), "{built} built");
    assert!(chat.inline.y(149).is_some(), "it opens at the end");
    assert_eq!(chat.inline.y(0), None);

    let mut seen = BTreeSet::new();
    for _ in 0..100 {
        seen.extend(chat.inline.drawn(150).into_iter().map(|(row, _)| row));
        if seen.contains(&0) {
            break;
        }
        chat.inline.scroll(300.0);
        let built = chat.app.take_counts().rows(Counted::AgentChat).built;
        assert!(built <= VISIBLE_AND_OVERDRAW, "{built} built");
    }
    assert_eq!(seen.len(), 150);
}

#[gpui::test]
fn each_thread_keeps_its_own_place(cx: &mut TestAppContext) {
    let mut chat = Chat::open(120, cx);
    chat.inline.scroll(900.0);
    let reading = chat.inline.drawn(120);
    assert!(!reading.iter().any(|(row, _)| *row == 119));

    chat.open_agent(&coordinator_id(1));
    assert!(
        chat.inline.y_in(1, 59).is_some(),
        "another thread is at its end"
    );
    chat.open_agent(&coordinator_id(0));
    assert_eq!(chat.inline.drawn(120), reading);
}

#[gpui::test]
fn one_thread_has_a_place_of_its_own_in_every_window(cx: &mut TestAppContext) {
    let mut chat = Chat::open(120, cx);
    let (mut first, mut second) = (chat.pop_out(cx), chat.pop_out(cx));
    first.scroll(900.0);
    second.scroll(1800.0);
    let places = [first.drawn(120), second.drawn(120)];
    assert_ne!(places[0][0].0, places[1][0].0);
    assert!(chat.inline.y(119).is_some());

    chat.put(120, "New at the end");
    assert_eq!([first.drawn(121), second.drawn(121)], places);
    assert!(
        chat.inline.y(120).is_some(),
        "only this one follows the end"
    );
    assert!(chat.inline.bounds("jump-to-latest-message").is_none());
    assert!(first.bounds("jump-to-latest-message").is_some());
}

/// Fills the registry's list of recent conversations with others.
fn visit_others(chat: &mut Chat) {
    chat.app.vcx.update(|window, cx| {
        let window_id = window.window_handle().window_id();
        for ix in 0..20 {
            conversations::open(
                Surface::Popout,
                window_id,
                &format!("other-{ix}"),
                row_gap,
                cx,
            );
        }
    });
}

fn views_of_inline(chat: &mut Chat) -> usize {
    let thread = thread_id(0);
    let views = |cx: &mut App| views_of(&thread, cx).len();
    chat.app.vcx.update(|_, cx| views(cx))
}

#[gpui::test]
fn a_chat_stays_open_while_its_panel_is_replayed_from_the_cache(cx: &mut TestAppContext) {
    let mut chat = Chat::open(20, cx);
    let open = views_of_inline(&mut chat);
    chat.app.take_counts();
    let root = chat.app.root.clone();
    for _ in 0..3 {
        root.update(&mut chat.app.vcx, |_, cx| cx.notify());
        chat.app.vcx.run_until_parked();
    }
    assert_eq!(
        chat.app.take_counts().renders,
        [0; REGIONS],
        "every region came from its cache"
    );
    visit_others(&mut chat);
    assert_eq!(views_of_inline(&mut chat), open);

    chat.app.act(|session, cx| session.back_to_tree(cx));
    visit_others(&mut chat);
    assert_eq!(views_of_inline(&mut chat), open - 1);
}

#[gpui::test]
fn a_chat_opened_again_is_where_it_was_left(cx: &mut TestAppContext) {
    let mut chat = Chat::open(120, cx);
    chat.inline.scroll(900.0);
    let reading = chat.inline.drawn(120);
    chat.app.act(|session, cx| session.back_to_tree(cx));
    assert!(chat.inline.drawn(120).is_empty());
    chat.open_agent(&coordinator_id(0));
    assert_eq!(chat.inline.drawn(120), reading);
}

#[gpui::test]
fn a_closed_pop_out_leaves_no_conversation_open(cx: &mut TestAppContext) {
    let mut chat = Chat::open(20, cx);
    let open = views_of_inline(&mut chat);
    let mut popout = chat.pop_out(cx);
    assert_eq!(views_of_inline(&mut chat), open + 1);
    popout.vcx.update(|window, _| window.remove_window());
    popout.vcx.run_until_parked();
    visit_others(&mut chat);
    assert_eq!(views_of_inline(&mut chat), open);
}

#[gpui::test]
fn a_citation_jump_shows_and_marks_a_message_far_above(cx: &mut TestAppContext) {
    let mut chat = Chat::open(300, cx);
    // The Coordinator shows thread 0 too, and would take the jump.
    chat.open_agent(&coordinator_id(1));
    let source = row_id(1, 7);
    chat.app.vcx.update(|window, cx| {
        cx.default_global::<citations::TranscriptCitationUiState>()
            .request_jump(&thread_id(1), &source, 0);
        window.refresh();
    });
    chat.app.vcx.run_until_parked();
    let top = chat.inline.bounds("agent-chat-transcript").unwrap().top();
    let y = chat
        .inline
        .y_in(1, 7)
        .expect("the quoted message is on screen");
    assert!(y >= top && y < top + px(60.0), "{y:?} is not at the top");
    chat.app.vcx.update(|_, cx| {
        let ui = cx.global::<citations::TranscriptCitationUiState>();
        assert!(ui.is_highlighted(&thread_id(1), &source));
    });
    assert!(chat.inline.bounds("jump-to-latest-message").is_some());
}

#[gpui::test]
fn a_low_window_puts_turns_closer_together(cx: &mut TestAppContext) {
    let mut chat = Chat::open(20, cx);
    let step = |screen: &mut Screen| screen.y(19).unwrap() - screen.y(18).unwrap();
    let mut roomy = chat.pop_out(cx);
    let mut low = chat.pop_out_of_height(420.0, cx);
    assert_eq!(step(&mut roomy) - step(&mut low), px(TURN_GAP - 14.0));
}

#[gpui::test]
fn the_verification_card_closes_the_conversation(cx: &mut TestAppContext) {
    let mut chat = Chat::open(20, cx);
    assert!(chat.inline.bounds("verification-card").is_none());
    let lane = |snapshot: &mut StoreSnapshot| {
        let node = v1::PlanNode {
            id: "node-a".to_owned(),
            owner: coordinator_id(0),
            verdict: Some(v1::Verdict::Approve as i32),
            ..Default::default()
        };
        let pr = v1::PullRequest {
            r#ref: Some(v1::Ref {
                id: "pr-1".to_owned(),
                ..Default::default()
            }),
            lane_id: "node-a".to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.plan_nodes).insert("node-a".to_owned(), node);
        Arc::make_mut(&mut snapshot.prs).insert("pr-1".to_owned(), pr);
    };
    chat.app.publish(lane);
    for last in [19, 20] {
        chat.put(last, "The newest message");
        let row = format!("agent-chat-row-{}", row_id(0, last));
        let row = chat.inline.bounds(&row).expect("the end is on screen");
        let card = chat.inline.bounds("verification-card").expect("below it");
        assert_eq!(card.top() - row.bottom(), px(2.0 * GROUP_GAP));
    }
}
