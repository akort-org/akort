//! A mission switch keeps every draft with its thread and reads no message.

use std::sync::Arc;

use akort_client::transcripts::measure;
use gpui::TestAppContext;

use crate::test_support::scale::{Scale, coordinator_id, mission_id, thread_id};
use crate::views::agent_chat::delivery::TurnState;
use crate::window_tests::scale::ScaleApp;

const ROWS: usize = 20;

fn scale(rows: usize) -> Scale {
    Scale {
        visible_rows: rows,
        other_rows: rows,
        agents: 2,
        threads: 2,
        projects: 1,
    }
}

fn turn_state(app: &ScaleApp, thread: usize) -> TurnState {
    app.session
        .read_with(&app.vcx, |s, _| s.turn_state(&thread_id(thread)))
}

fn select(app: &mut ScaleApp, thread: usize) {
    app.act(|session, cx| session.select_mission(mission_id(thread), cx));
}

/// The published snapshot never hears of the draft here, as when its listener has not run yet.
#[gpui::test]
fn a_draft_survives_a_quick_switch_away_and_back(cx: &mut TestAppContext) {
    let mut app = ScaleApp::open(scale(ROWS), cx);
    app.act(|session, cx| {
        session.set_composer_draft("Half a thought".to_owned(), cx);
        session.select_mission(mission_id(1), cx);
        assert_eq!(session.composer_draft, "");
        session.select_mission(mission_id(0), cx);
        assert!(session.snapshot.drafts.is_empty(), "the listener lags");
        assert_eq!(session.composer_draft, "Half a thought");
    });
}

/// Types into thread 1 before its agent is loaded; returns the composer and the stored draft afterwards.
fn type_before_the_agent_loads(saved: &str, cx: &mut TestAppContext) -> [String; 2] {
    let mut app = ScaleApp::open(scale(ROWS), cx);
    let full = app.session.read_with(&app.vcx, |s, _| s.snapshot.clone());
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.agents).remove(&coordinator_id(1));
    });
    app.act(|session, cx| {
        session.set_composer_draft("For thread 0".to_owned(), cx);
        session.store.set_draft(&thread_id(1), saved);
        session.select_mission(mission_id(1), cx);
        session.set_composer_draft("Typed early".to_owned(), cx);
        session.select_mission(mission_id(1), cx);
        assert_eq!(session.composer_draft, "Typed early", "selected again");
    });
    app.publish(|snapshot| snapshot.agents = full.agents.clone());
    app.session.read_with(&app.vcx, |session, _| {
        let drafts = session.store.snapshot().drafts.clone();
        assert_eq!(drafts[&thread_id(0)], "For thread 0");
        [
            session.composer_draft.clone(),
            drafts.get(&thread_id(1)).cloned().unwrap_or_default(),
        ]
    })
}

#[gpui::test]
fn text_typed_before_the_agent_loads_becomes_its_draft(cx: &mut TestAppContext) {
    assert_eq!(type_before_the_agent_loads("", cx), ["Typed early"; 2]);
}

#[gpui::test]
fn text_typed_before_the_agent_loads_goes_below_the_saved_draft(cx: &mut TestAppContext) {
    let both = "Saved\n\nTyped early";
    assert_eq!(type_before_the_agent_loads("Saved", cx), [both; 2]);
}

#[gpui::test]
fn a_switch_left_before_it_finished_opens_nothing_later(cx: &mut TestAppContext) {
    let mut app = ScaleApp::open(scale(ROWS), cx);
    let full = app.session.read_with(&app.vcx, |s, _| s.snapshot.clone());
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.agents).remove(&coordinator_id(1));
    });
    select(&mut app, 1);
    select(&mut app, 0);
    app.act(|session, _| session.composer_draft = "For thread 0".to_owned());
    app.publish(|snapshot| snapshot.agents = full.agents.clone());
    assert_eq!(turn_state(&app, 1), TurnState::Loading);
    assert!(matches!(turn_state(&app, 0), TurnState::Running(_)));
    app.session.read_with(&app.vcx, |session, _| {
        assert_eq!(session.composer_draft, "For thread 0");
    });
}

#[gpui::test]
fn a_switch_reads_no_rows_whatever_the_history(cx: &mut TestAppContext) {
    let costs = [1_000, 100_000].map(|rows| {
        let app = ScaleApp::open(scale(rows), cx);
        let mut vcx = app.vcx.clone();
        app.session.update(&mut vcx, |session, cx| {
            measure(|| session.select_mission(mission_id(1), cx)).1
        })
    });
    assert_eq!(costs[0], costs[1]);
    assert_eq!(costs[0].rows_visited, 0);
}
