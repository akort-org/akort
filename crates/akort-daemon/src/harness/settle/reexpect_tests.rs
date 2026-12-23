use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;

use super::TurnLedger;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::fixture::ids;
use crate::harness::ProviderSignal;
use crate::harness::pool::{TurnAttempt, TurnOutcome};
use crate::harness::session_store::test_support::{self as ts, TempDir};
use crate::harness::transcript::Output;
use crate::state::ref_id;

const AGENT: &str = ids::AGENT_MAP_VIEW;

fn attempt() -> TurnAttempt {
    TurnAttempt {
        intent_key: "intent-reexpect".into(),
        turn_id: "turn-reexpect".into(),
        turn_generation: 1,
    }
}

/// Expects the attempt again on `ledger` and buffers one text and one tool row for it.
async fn expect_and_buffer(daemon: &AkortDaemon, ledger: &TurnLedger, text: &str) {
    let attempt = attempt();
    let pin = daemon.active_turn(AGENT).expect("pinned agent").1;
    ledger.expect(AGENT, &attempt, pin);
    ledger.started(&attempt.intent_key).await;
    let tool = Output::Tool {
        key: "bash".into(),
        summary: text.into(),
    };
    for output in [Output::Text(text.into()), tool] {
        ledger.push_output(AGENT, &attempt, output).await;
    }
}

/// Each row the attempt has, as `(id, revision, text or tool summary)`.
fn written(daemon: &AkortDaemon) -> Vec<(String, u64, String)> {
    let thread = daemon.read(|state| state.tables.agents[AGENT].thread_id.clone());
    let rows = daemon.transcript_rows(&thread).expect("rows");
    rows.into_iter()
        .filter(|row| row.turn_id == attempt().turn_id)
        .map(|row| {
            let revision = row.r#ref.as_ref().map_or(0, |r| r.revision);
            let text = match row.body {
                Some(Body::Text(segment)) => segment.text,
                Some(Body::Tool(tool)) => tool.summary,
                other => panic!("unexpected row {other:?}"),
            };
            (ref_id(&row.r#ref), revision, text)
        })
        .collect()
}

#[tokio::test]
async fn a_reexpected_attempt_never_reuses_a_row_id_after_a_rollback_or_a_restart() {
    let row = |n: u64, text: &str| {
        (
            format!("transcript-intent-reexpect-{n}"),
            1,
            text.to_owned(),
        )
    };
    let dir = TempDir::new("settle-reexpect");
    let config = || DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock());
    let daemon = AkortDaemon::open(config().with_atlas_seed()).expect("open seeded daemon");
    daemon
        .host(|tx| {
            let meta = tx.internal().agents.get_mut(AGENT).expect("agent meta");
            meta.turn_id = attempt().turn_id;
            meta.turn_generation = 1;
            meta.turn_settled = false;
            let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            agent.state = Some(v1::AgentState::Running as i32);
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("running");

    let ledger = TurnLedger::manual(daemon.clone());
    expect_and_buffer(&daemon, &ledger, "first").await;
    assert!(ledger.flush_durably().await);
    let mut expected = vec![row(1, "first"), row(2, "first")];
    assert_eq!(written(&daemon), expected);

    ledger.set_outage_terminal(Arc::new(|_, _| {
        Err(crate::error::issue(v1::IssueCode::Unsupported))
    }));
    expect_and_buffer(&daemon, &ledger, "rolled back").await;
    let signal = ProviderSignal {
        network_failure: true,
        ..Default::default()
    };
    ledger.record_provider_signal(AGENT, &attempt(), signal);
    ledger.settled(AGENT, &attempt(), TurnOutcome::Completed);
    assert!(!ledger.flush_durably().await, "the savepoint rolls back");
    assert_eq!(written(&daemon), expected);

    expect_and_buffer(&daemon, &ledger, "second").await;
    assert!(ledger.flush_durably().await);
    expected.extend([row(3, "second"), row(4, "second")]);
    assert_eq!(written(&daemon), expected);
    daemon.shutdown();
    drop((ledger, daemon));

    let daemon = AkortDaemon::open(config()).expect("reopen daemon");
    let ledger = TurnLedger::manual(daemon.clone());
    expect_and_buffer(&daemon, &ledger, "third").await;
    assert!(ledger.flush_durably().await);
    expected.extend([row(5, "third"), row(6, "third")]);
    assert_eq!(written(&daemon), expected);
    daemon.shutdown();
}
