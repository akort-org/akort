//! An ended attempt is complete before the account it frees starts another agent (A8).

use akort_daemon_kernel::tool_outputs::call_identity;
use rusqlite::params;

use super::*;

const CALL: &str = "transcript-open-call";

/// Refuses to start the waiter while any tool call is still open for output.
const NO_START_BEFORE_THE_END: &str = "CREATE TRIGGER waiter_starts_last BEFORE INSERT ON outbox
    WHEN NEW.target_id = 'agent-waiter' AND EXISTS (SELECT 1 FROM tool_outputs WHERE ended = 0)
    BEGIN SELECT RAISE(ABORT, 'the ended attempt is not complete'); END";

/// Gives the open attempt of `agent` one tool call that never answered.
async fn open_call(daemon: &AkortDaemon, agent: &str) {
    let id = agent.to_owned();
    host(daemon, move |tx| {
        let open = tx.internal_ref().agents[&id].active_attempt.clone();
        let open = open.expect("the reserved attempt");
        let thread = tx.get::<v1::Agent>(&id).expect("agent").thread_id.clone();
        let identity = call_identity(&open.intent_key, open.turn_generation, "call-1");
        let newest = tx.transcripts().max_ordinal(&thread);
        let ordinal = newest.map_err(crate::transcript::unreadable)? + 1;
        let summary = v1::ToolSummary {
            tool_key: "bash".into(),
            summary: "ls".into(),
            outcome: Some(v1::ToolOutcome::Pending as i32),
            detail_ref: Some(tx.make_ref("tool_call", &identity, 1)),
        };
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", CALL, 1)),
            thread_id: thread.clone(),
            ordinal,
            body: Some(v1::transcript_item::Body::Tool(summary)),
            ..Default::default()
        });
        let generation = i64::try_from(open.turn_generation).expect("generation");
        let inserted = tx.sql.execute(
            "INSERT INTO tool_outputs (intent_key, turn_generation, call_id, item_id, thread_id, artifact_id, state, created_at_ms)
             VALUES (?1, ?2, 'call-1', ?3, ?4, ?5, 'open', 1)",
            params![open.intent_key, generation, CALL, thread, identity],
        );
        assert_eq!(inserted.expect("the open call"), 1);
        tx.sql
            .execute_batch(NO_START_BEFORE_THE_END)
            .expect("the trigger");
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn an_ended_attempt_is_complete_before_its_account_starts_another_agent() {
    let (daemon, dir) = seeded_daemon("attempt-complete-first");
    let (agent, settlement) = two_threads_one_account(&daemon).await;
    reserve(&daemon, &agent, &settlement).await;
    open_call(&daemon, &agent).await;
    let key = settlement.intent_key.clone();
    host(&daemon, move |tx| settle_dispatched(tx, settlement, None)).await;
    let (turn, pin) = daemon.active_turn(&agent).expect("turn");
    let generation = daemon.active_turn_generation(&agent).expect("generation");
    daemon
        .settle_turn(&agent, &turn, generation, pin)
        .await
        .expect("settle");
    assert_eq!(started(&daemon, WAITER), 0, "the attempt still holds it");
    let id = agent.clone();
    let cleared = host(&daemon, move |tx| {
        Ok(clear_attempt_in_tx(tx, &id, |open| open.intent_key == key))
    })
    .await;
    assert!(cleared.is_some());
    assert_eq!(started(&daemon, WAITER), 1);
    let (state, ended, outcome) = host(&daemon, |tx| {
        let call = tx.sql.query_row(
            "SELECT state, ended FROM tool_outputs WHERE item_id = ?1",
            [CALL],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        );
        let (state, ended) = call.expect("the call");
        let item = tx.transcripts().get(CALL);
        let item = item.map_err(crate::transcript::unreadable)?;
        let Some(v1::transcript_item::Body::Tool(tool)) = item.expect("the row").body else {
            panic!("the row is no tool call");
        };
        Ok((state, ended, tool.outcome))
    })
    .await;
    assert_eq!((state.as_str(), ended), ("ambiguous", true));
    assert_eq!(outcome, Some(v1::ToolOutcome::Ambiguous as i32));
    close(daemon, &dir);
}
