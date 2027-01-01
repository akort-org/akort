//! What a runtime may forget while a strict turn is held, and how its output comes back after a restart.

use super::*;
use crate::pool::{FakeAdapter, RuntimeClass, SessionLaunch};
use crate::settle::dispatched::OUTPUT_MAY_BE_MISSING;
use crate::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase};

const OTHER: &str = "another-agent";

fn open_attempt(rig: &Rig, attempt: &TurnAttempt) -> ActiveAttempt {
    ActiveAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: "bind".into(),
        pin_generation: rig.daemon.active_turn(AGENT).expect("pinned agent").1,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    }
}

/// Stores what admission stores, which the rig only keeps in memory.
async fn stored(rig: &Rig, attempt: &TurnAttempt) {
    let governance = rig
        .ledger
        .dispatched_governance(&attempt.intent_key)
        .expect("recorded");
    let open = open_attempt(rig, attempt);
    crate::session_store::write(&rig.daemon, move |tx| governance.store_in_tx(tx, &open))
        .await
        .expect("store");
}

/// Replaces the ledger as a daemon restart does, and resumes the turn in the new one.
async fn restart(rig: &mut Rig, attempt: &TurnAttempt, replays: bool) {
    rig.ledger = TurnLedger::manual(rig.daemon.clone());
    let adapter = FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess);
    let adapter = match replays {
        true => adapter.with_output_replay(),
        false => adapter,
    };
    adapter.script_resume_tracking(Ok(()));
    let launch = SessionLaunch {
        external_session_id: "ext".into(),
        pid: None,
        start_identity: None,
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: "bind".into(),
    };
    rig.ledger
        .resume_tracking(AGENT, &open_attempt(rig, attempt), &adapter, &launch)
        .await
        .expect("resumed");
}

#[tokio::test]
async fn a_flush_reports_held_strict_output_until_its_turn_settles() {
    let (rig, attempt) = rig("strict-flush").await;
    assert!(rig.ledger.flush_agent_durably(AGENT).await, "nothing yet");
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("held".into()))
        .await;
    let flush = rig.ledger.flush_agent_durably(AGENT);
    let flushed = tokio::time::timeout(Duration::from_secs(30), flush).await;
    assert_eq!(flushed, Ok(false), "held, and the flush does not wait");
    assert!(rig.rows(&attempt).is_empty());

    rig.report(&attempt, &rig.model.clone());
    let mut ticket = rig.finish(&attempt);
    assert!(rig.ledger.flush_agent_durably(AGENT).await);
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.text(&attempt), "held");
}

#[tokio::test]
async fn a_held_strict_turn_does_not_stop_the_flush_of_another_agent() {
    let (rig, attempt) = rig("strict-flush-other").await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("held".into()))
        .await;
    let other = TurnAttempt {
        intent_key: "intent-other".into(),
        turn_id: "turn-other".into(),
        turn_generation: 1,
    };
    rig.ledger.expect(OTHER, &other, 1);
    rig.ledger
        .push_output(OTHER, &other, Output::Text("written".into()))
        .await;
    assert!(
        !rig.ledger.flush_agent_durably(OTHER).await,
        "its dispatch is not committed, so its output is only in memory"
    );
    rig.ledger.started(&other.intent_key).await;
    assert!(rig.ledger.flush_agent_durably(OTHER).await);
    assert!(!rig.ledger.flush_agent_durably(AGENT).await);
}

#[tokio::test]
async fn a_strict_turn_replayed_after_a_half_written_settle_is_written_once() {
    let (mut rig, attempt) = rig("strict-replay").await;
    stored(&rig, &attempt).await;
    let (first, second) = (big_text(TICK_BYTES + 17), big_text(2 * TICK_BYTES));
    let output = [
        Output::Text(first.clone()),
        tool(),
        Output::Text(second.clone()),
    ];
    for restarted in [false, true] {
        if restarted {
            let written = rig.text(&attempt).len();
            assert!(written > 0 && written < first.len() + second.len());
            restart(&mut rig, &attempt, true).await;
        }
        for output in output.clone() {
            rig.ledger.push_output(AGENT, &attempt, output).await;
        }
        rig.report(&attempt, &rig.model.clone());
        let _ticket = rig.finish(&attempt);
        if !restarted {
            for _ in 0..2 {
                let report = rig.ledger.tick().await;
                assert!(report.terminals.is_empty(), "the daemon stops half way");
            }
        }
    }
    assert!(rig.ledger.flush_agent_durably(AGENT).await);
    assert_eq!(rig.text(&attempt), format!("{first}{second}"));
    let tools = rig.rows(&attempt).into_iter();
    let tools = tools.filter(|row| matches!(row.body, Some(v1::transcript_item::Body::Tool(_))));
    assert_eq!(tools.count(), 1);
}

/// Whether `words` are anywhere in what the ending of an agent left behind.
fn told(rig: &Rig, words: &str) -> bool {
    let agents = rig
        .daemon
        .read(|state| format!("{:?}", state.internal.agents));
    agents.contains(words)
}

#[tokio::test]
async fn a_given_up_turn_is_verified_and_published_by_the_daemon_that_gave_it_up() {
    let (rig, attempt) = rig("strict-given-up-live").await;
    stored(&rig, &attempt).await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("whole".into()))
        .await;
    assert!(rig.ledger.release_unwritten(AGENT).await);
    rig.report(&attempt, &rig.model.clone());
    let mut ticket = rig.finish(&attempt);
    assert!(rig.ledger.flush_agent_durably(AGENT).await);
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.text(&attempt), "whole");
}

#[tokio::test]
async fn a_wrong_model_before_a_restart_never_publishes_a_given_up_turn() {
    let (mut rig, attempt) = rig("strict-given-up-model").await;
    stored(&rig, &attempt).await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("early".into()))
        .await;
    rig.report(&attempt, "substituted-model");
    assert!(rig.ledger.release_unwritten(AGENT).await);

    restart(&mut rig, &attempt, true).await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("rest".into()))
        .await;
    rig.report(&attempt, &rig.model.clone());
    let mut ticket = rig.finish(&attempt);
    assert!(rig.ledger.flush_agent_durably(AGENT).await);
    assert_eq!(ticket.try_settled(), Some(Settled::MismatchBlocked));
    assert_eq!(rig.text(&attempt), "");
    assert_eq!(rig.state(), Some(v1::AgentState::Failed));
    assert!(told(&rig, "too long to be checked again"));
}

#[tokio::test]
async fn a_given_up_turn_keeps_what_was_written_when_the_daemon_stops_between_two_writes() {
    let (mut rig, attempt) = rig("strict-given-up-cut").await;
    stored(&rig, &attempt).await;
    let text = big_text(2 * TICK_BYTES);
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text(text.clone()))
        .await;
    assert!(rig.ledger.release_unwritten(AGENT).await);
    rig.report(&attempt, &rig.model.clone());
    let _ticket = rig.finish(&attempt);
    assert!(rig.ledger.tick().await.terminals.is_empty());
    let written = rig.text(&attempt);
    assert!(!written.is_empty() && written.len() < text.len());

    restart(&mut rig, &attempt, true).await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("the end of it".into()))
        .await;
    rig.report(&attempt, &rig.model.clone());
    let mut ticket = rig.finish(&attempt);
    assert!(rig.ledger.flush_agent_durably(AGENT).await);
    assert_eq!(ticket.try_settled(), Some(Settled::MismatchBlocked));
    assert_eq!(rig.text(&attempt), written, "kept, and nothing added");
    assert_eq!(rig.state(), Some(v1::AgentState::Failed));
    assert!(told(&rig, "its remaining output is not shown"));
}

#[tokio::test]
async fn output_that_found_the_whole_buffer_full_is_not_reported_as_written() {
    let (rig, attempt) = rig("strict-buffer-full").await;
    let mut left = TOTAL_CAP;
    for n in 0.. {
        if left == 0 {
            break;
        }
        let other = TurnAttempt {
            intent_key: format!("intent-filler-{n}"),
            turn_id: format!("turn-filler-{n}"),
            turn_generation: 1,
        };
        let bytes = left.min(ATTEMPT_CAP);
        rig.ledger.expect(OTHER, &other, 1);
        rig.ledger
            .push_output(OTHER, &other, Output::Text("x".repeat(bytes)))
            .await;
        left -= bytes;
    }
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("dropped".into()))
        .await;
    assert!(!rig.ledger.flush_agent_durably(AGENT).await);
}

#[test]
fn replayed_text_is_dropped_across_any_split_and_kept_when_it_differs() {
    use crate::settle::dispatched::unwritten;
    let mut replayed = "abcdef".to_owned();
    assert_eq!(unwritten(&mut replayed, "abcd".into()), None);
    assert_eq!(unwritten(&mut replayed, "efgh".into()), Some("gh".into()));
    assert!(replayed.is_empty());
    let mut replayed = "abcdef".to_owned();
    assert_eq!(
        unwritten(&mut replayed, "other".into()),
        Some("other".into())
    );
    assert!(replayed.is_empty(), "the comparison ends there");
}

#[tokio::test]
async fn only_a_resumed_strict_turn_whose_runtime_repeats_nothing_says_output_may_be_missing() {
    for (role, replays, notice) in [
        ("reviewer", false, OUTPUT_MAY_BE_MISSING),
        ("reviewer", true, ""),
        ("implementer", false, ""),
    ] {
        let (mut rig, attempt) = rig("strict-no-replay").await;
        let mut governance = rig
            .ledger
            .dispatched_governance(&attempt.intent_key)
            .expect("recorded");
        governance.role = role.into();
        governance.policy.require_owner_approval = false;
        rig.ledger
            .record_dispatched_governance(&attempt.intent_key, governance);
        stored(&rig, &attempt).await;
        // Two restarts before anything is written still leave one notice.
        for _ in 0..2 {
            restart(&mut rig, &attempt, replays).await;
        }
        rig.ledger
            .push_output(AGENT, &attempt, Output::Text("rest".into()))
            .await;
        rig.report(&attempt, &rig.model.clone());
        let _ticket = rig.finish(&attempt);
        assert!(rig.ledger.flush_agent_durably(AGENT).await);
        let expected = format!("{notice}rest");
        assert_eq!(rig.text(&attempt), expected, "{role}, replays {replays}");
    }
}

#[tokio::test]
async fn output_lost_between_two_writes_of_a_strict_turn_leaves_one_notice_where_it_was() {
    let (mut rig, attempt) = rig("strict-no-replay-cut").await;
    stored(&rig, &attempt).await;
    let text = big_text(2 * TICK_BYTES);
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text(text.clone()))
        .await;
    rig.report(&attempt, &rig.model.clone());
    let _ticket = rig.finish(&attempt);
    assert!(rig.ledger.tick().await.terminals.is_empty());
    let written = rig.text(&attempt);
    assert!(!written.is_empty() && written.len() < text.len());

    restart(&mut rig, &attempt, false).await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("rest".into()))
        .await;
    rig.report(&attempt, &rig.model.clone());
    let _ticket = rig.finish(&attempt);
    assert!(rig.ledger.flush_agent_durably(AGENT).await);
    assert_eq!(
        rig.text(&attempt),
        format!("{written}{OUTPUT_MAY_BE_MISSING}rest")
    );
}
