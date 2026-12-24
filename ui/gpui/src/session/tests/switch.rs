//! A mission switch shows what is loaded at once and reads no message to do it.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_client::transcripts::measure;
use gpui::TestAppContext;

use crate::scale_counters::Region;
use crate::session::interests::COORDINATOR_TRANSCRIPT;
use crate::test_support::scale::{Scale, coordinator_id, mission_id, row_id, thread_id};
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

fn shows(app: &mut ScaleApp, selector: String) -> bool {
    app.vcx.debug_bounds(selector.leak()).is_some()
}

fn shows_last_row_of(app: &mut ScaleApp, thread: usize) -> bool {
    shows(
        app,
        format!("conversation-row-{}", row_id(thread, ROWS - 1)),
    )
}

fn turn_state(app: &ScaleApp, thread: usize) -> TurnState {
    app.session
        .read_with(&app.vcx, |s, _| s.turn_state(&thread_id(thread)))
}

fn select(app: &mut ScaleApp, thread: usize) {
    app.act(|session, cx| session.select_mission(mission_id(thread), cx));
}

fn has_transcript_interest(app: &ScaleApp) -> bool {
    app.session.read_with(&app.vcx, |session, _| {
        let snapshot = session.store.snapshot();
        snapshot.interest(COORDINATOR_TRANSCRIPT).is_some()
    })
}

/// Says that no transcript is loaded yet, as right after the interest was opened.
fn forget_transcript_interest(snapshot: &mut StoreSnapshot) {
    let interests = Arc::make_mut(&mut snapshot.interests);
    interests.retain(|status| status.interest_id != COORDINATOR_TRANSCRIPT);
}

#[gpui::test]
fn a_loaded_thread_is_there_in_the_first_frame(cx: &mut TestAppContext) {
    let mut app = ScaleApp::open(scale(ROWS), cx);
    app.publish(forget_transcript_interest);
    app.take_counts();
    select(&mut app, 1);
    assert_eq!(app.take_counts().renders[Region::Chat as usize], 1);
    assert!(shows_last_row_of(&mut app, 1));
    assert!(!shows_last_row_of(&mut app, 0));
}

#[gpui::test]
fn a_stale_thread_is_shown_while_its_turn_stays_unknown(cx: &mut TestAppContext) {
    let mut app = ScaleApp::open(scale(ROWS), cx);
    app.publish(|snapshot| snapshot.set_thread_stale(&thread_id(1), true));
    select(&mut app, 1);
    assert!(shows_last_row_of(&mut app, 1));
    assert_eq!(turn_state(&app, 1), TurnState::Loading);
    app.session.read_with(&app.vcx, |session, _| {
        assert_eq!(session.known_turn(&thread_id(1)), None);
        let stop = session.current_turn(&thread_id(1));
        assert_eq!(stop.as_deref(), Some("turn-0001-1"));
    });
    app.publish(|snapshot| snapshot.set_thread_stale(&thread_id(1), false));
    assert!(matches!(turn_state(&app, 1), TurnState::Running(_)));
}

#[gpui::test]
fn a_thread_never_loaded_shows_the_placeholder_until_its_rows_arrive(cx: &mut TestAppContext) {
    let mut app = ScaleApp::open(scale(ROWS), cx);
    let full = app.session.read_with(&app.vcx, |s, _| s.snapshot.clone());
    app.publish(|snapshot| {
        let rows = full.transcript.iter();
        let kept = rows.filter(|(_, row)| row.thread_id == thread_id(0));
        let kept = kept.map(|(id, row)| (id.clone(), row.clone())).collect();
        snapshot.transcript = Arc::new(kept);
        forget_transcript_interest(snapshot);
    });
    select(&mut app, 1);
    assert!(shows(&mut app, "conversation-loading".to_owned()));
    app.publish(|snapshot| snapshot.transcript = full.transcript.clone());
    assert!(shows_last_row_of(&mut app, 1));
}

#[gpui::test]
fn a_switch_finishes_when_the_snapshot_names_the_thread(cx: &mut TestAppContext) {
    let mut app = ScaleApp::open(scale(ROWS), cx);
    let full = app.session.read_with(&app.vcx, |s, _| s.snapshot.clone());
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.missions).remove(&mission_id(1));
        Arc::make_mut(&mut snapshot.agents).remove(&coordinator_id(1));
    });

    select(&mut app, 1);
    assert!(!has_transcript_interest(&app), "nobody shows thread 0 now");
    app.publish(|snapshot| snapshot.missions = full.missions.clone());
    assert!(!has_transcript_interest(&app));
    app.act(|session, _| session.store.set_draft(&thread_id(1), "Half a thought"));
    app.publish(|snapshot| snapshot.agents = full.agents.clone());
    assert!(has_transcript_interest(&app));
    assert!(shows_last_row_of(&mut app, 1));
    app.act(|session, _| {
        assert_eq!(session.composer_draft, "Half a thought");
        session.composer_draft = "Half a thought, longer".to_owned();
    });
    app.publish(|_| {});
    app.session.read_with(&app.vcx, |session, _| {
        assert_eq!(session.composer_draft, "Half a thought, longer");
    });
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
