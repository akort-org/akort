//! A turn is read off its own thread's window, and stale rows never confirm one.

use std::cell::Cell;
use std::rc::Rc;

use akort_client::transcripts::measure;
use gpui::TestAppContext;

use super::*;
use crate::session::DesktopSession;
use crate::test_support::scale::{Scale, coordinator_id, put_row, text_row, thread_id};
use crate::v1::SendDeliveryMode as Mode;
use crate::views::agent_chat::delivery::{TurnState, select_delivery_mode};
use crate::window_tests::scale::ScaleApp;

const ROWS: usize = 25;

fn open(cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: ROWS,
        other_rows: 500,
        agents: 4,
        threads: 4,
        projects: 1,
    };
    ScaleApp::open(scale, cx)
}

fn turn(name: &str) -> ActiveTurn {
    ActiveTurn {
        agent_id: coordinator_id(0),
        turn_id: name.to_owned(),
    }
}

fn restart_turn(app: &ScaleApp) -> TurnState {
    let read = |session: &DesktopSession| session.restart_turn(&thread_id(0));
    app.session.read_with(&app.vcx, |session, _| read(session))
}

fn turn_state(app: &ScaleApp) -> TurnState {
    app.session
        .read_with(&app.vcx, |session, _| session.turn_state(&thread_id(0)))
}

#[gpui::test]
fn a_row_without_a_turn_does_not_end_the_running_one(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.publish(|snapshot| {
        let mut notice = text_row(0, ROWS, "A notice".to_owned());
        notice.turn_id.clear();
        Arc::make_mut(&mut snapshot.transcript).insert("notice".to_owned(), notice);
    });
    assert_eq!(turn_state(&app), TurnState::Running(turn("turn-0000-2")));
}

#[gpui::test]
fn a_stale_window_confirms_no_turn(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let running = turn("turn-0000-2");
    assert_eq!(turn_state(&app), TurnState::Running(running.clone()));
    let fence = app.session.read_with(&app.vcx, |session, _| {
        let fence = session.turns.fence(&running, &thread_id(0), true);
        assert!(fence.holds(&session.snapshot));
        fence
    });

    app.publish(|snapshot| snapshot.set_thread_stale(&thread_id(0), true));
    assert_eq!(turn_state(&app), TurnState::Loading);
    app.session.read_with(&app.vcx, |session, _| {
        assert!(!fence.holds(&session.snapshot));
        assert_eq!(session.known_turn(&thread_id(0)), None);
    });

    // An agent that waits has a last turn; not knowing it is not the same as having none.
    app.publish(|snapshot| {
        let agents = Arc::make_mut(&mut snapshot.agents);
        let agent = agents.get_mut(&coordinator_id(0)).expect("the agent");
        agent.state = Some(AgentState::Waiting as i32);
    });
    assert_eq!(restart_turn(&app), TurnState::Loading);
    app.publish(|snapshot| snapshot.set_thread_stale(&thread_id(0), false));
    assert_eq!(restart_turn(&app), TurnState::Running(running));
}

#[gpui::test]
fn a_dropped_delivery_mode_notifies_and_an_unconfirmed_one_stays(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.act(|_, cx| {
        select_delivery_mode(&thread_id(0), turn("turn-0000-2"), Mode::Restart, cx);
    });
    let notified = Rc::new(Cell::new(0));
    let _observer = app.vcx.update(|_, cx| {
        let notified = notified.clone();
        cx.observe(&app.session, move |_, _| notified.set(notified.get() + 1))
    });
    let mode = |app: &ScaleApp| {
        app.session
            .read_with(&app.vcx, |s, cx| s.delivery_mode(&thread_id(0), cx))
    };

    app.publish(|snapshot| snapshot.set_thread_stale(&thread_id(0), true));
    app.publish(|snapshot| snapshot.set_thread_stale(&thread_id(0), false));
    assert_eq!((notified.get(), mode(&app)), (0, Mode::Restart));

    app.publish(|snapshot| put_row(snapshot, 0, 30, "The next turn".to_owned()));
    assert_eq!((notified.get(), mode(&app)), (1, Mode::Queue));
}

#[gpui::test]
fn the_accessors_of_one_thread_read_only_its_rows(cx: &mut TestAppContext) {
    let app = open(cx);
    app.session.read_with(&app.vcx, |session, _| {
        let (items, cost) = measure(|| session.transcript_items_for_thread(&thread_id(0)).len());
        assert_eq!((items, cost.rows_visited), (ROWS, ROWS));
        let attachments = || {
            session
                .transcript_attachments_for_thread(&thread_id(0))
                .len()
        };
        assert_eq!(measure(attachments).1.rows_visited, ROWS);
    });
}
