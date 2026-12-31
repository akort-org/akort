//! A call and its result share one transcript row, across ticks, restarts, repeats and the end of the attempt.

use akort_proto::v1::transcript_item::Body;

use super::*;
use crate::daemon::DaemonConfig;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::fixture::ids;
use crate::pool::{ToolCallEvent, ToolResultEvent};
use crate::transcript::TranscriptBridge;

const AGENT: &str = ids::AGENT_MAP_VIEW;

struct Rig {
    dir: TempDir,
    daemon: Arc<AkortDaemon>,
    ledger: Arc<TurnLedger>,
    bridge: TranscriptBridge,
    attempt: TurnAttempt,
}

impl Rig {
    async fn new(name: &str) -> Self {
        let dir = TempDir::new(name);
        let config = DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock());
        let daemon = AkortDaemon::open(config.with_atlas_seed()).expect("open seeded daemon");
        daemon
            .host(|tx| {
                let meta = tx.internal().agents.get_mut(AGENT).expect("agent meta");
                meta.turn_id = "turn-tools".to_owned();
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
        Self::over(dir, daemon).await
    }

    async fn over(dir: TempDir, daemon: Arc<AkortDaemon>) -> Self {
        let attempt = TurnAttempt {
            intent_key: "intent-tools".into(),
            turn_id: "turn-tools".into(),
            turn_generation: 1,
        };
        let pin = daemon.active_turn(AGENT).expect("pinned agent").1;
        let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
        ledger.expect(AGENT, &attempt, pin);
        ledger.started(&attempt.intent_key).await;
        Self {
            dir,
            daemon,
            bridge: TranscriptBridge::new(ledger.clone()),
            ledger,
            attempt,
        }
    }

    /// The same open attempt over a reopened database, with an empty ledger.
    async fn restarted(self) -> Self {
        let Self {
            dir,
            daemon,
            ledger,
            bridge,
            ..
        } = self;
        daemon.shutdown();
        drop((bridge, ledger, daemon));
        let config = DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock());
        let daemon = AkortDaemon::open(config).expect("reopen daemon");
        Self::over(dir, daemon).await
    }

    async fn text(&self, text: &str) {
        self.bridge.on_text(AGENT, &self.attempt, text).await;
    }

    async fn call(&self, id: &str) {
        let call = ToolCallEvent {
            id: id.into(),
            name: "bash".into(),
            arguments_json: id.into(),
        };
        self.bridge.on_tool_call(AGENT, &self.attempt, call).await;
    }

    async fn result(&self, id: &str, succeeded: bool, output: &str) {
        let result = ToolResultEvent {
            id: id.into(),
            succeeded,
            output: output.into(),
        };
        self.bridge
            .on_tool_result(AGENT, &self.attempt, result)
            .await;
    }

    async fn tick(&self) -> (usize, usize) {
        let report = self.ledger.tick().await;
        assert!(!report.failed && report.faults.is_empty(), "{report:?}");
        (report.writes.segments, report.writes.tools)
    }

    fn rows(&self) -> Vec<v1::TranscriptItem> {
        let thread = self
            .daemon
            .read(|state| state.tables.agents[AGENT].thread_id.clone());
        let mut rows = self.daemon.transcript_rows(&thread).expect("rows");
        rows.retain(|row| row.turn_id == self.attempt.turn_id);
        rows.sort_by_key(|row| row.ordinal);
        rows
    }

    /// Each row in order as `(text or call, revision, outcome)`.
    fn seen(&self) -> Vec<(String, u64, Option<v1::ToolOutcome>)> {
        let rows = self.rows().into_iter().map(|row| {
            let revision = row.r#ref.as_ref().map_or(0, |r| r.revision);
            match row.body {
                Some(Body::Text(segment)) => (segment.text, revision, None),
                Some(Body::Tool(tool)) => {
                    let outcome = tool
                        .outcome
                        .map(|raw| v1::ToolOutcome::try_from(raw).expect("outcome"));
                    (tool.summary, revision, outcome)
                }
                other => panic!("unexpected row {other:?}"),
            }
        });
        rows.collect()
    }

    /// Each tracked call in order as `(call id, state, ended, body)`.
    async fn stored(&self) -> Vec<(String, String, bool, Option<String>)> {
        let read = self.daemon.query_ledger(|sql| {
            let mut stmt = sql.prepare(
                "SELECT call_id, state, ended, CAST(body AS TEXT) FROM tool_outputs ORDER BY call_id",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        });
        read.await.expect("tool outputs")
    }
}

fn seen(
    text: &str,
    revision: u64,
    outcome: Option<v1::ToolOutcome>,
) -> (String, u64, Option<v1::ToolOutcome>) {
    (text.to_owned(), revision, outcome)
}

fn stored(
    call: &str,
    state: &str,
    ended: bool,
    body: Option<&str>,
) -> (String, String, bool, Option<String>) {
    (call.into(), state.into(), ended, body.map(str::to_owned))
}

/// T22, the row half: a failed result rewrites its call's row in place, and the text around it keeps its order.
#[tokio::test]
async fn a_failed_result_rewrites_its_calls_row_and_moves_no_text() {
    use v1::ToolOutcome::{Failed, Pending};
    let rig = Rig::new("tools-failed-result").await;
    rig.text("before").await;
    rig.call("ls").await;
    assert_eq!(rig.tick().await, (1, 1));
    assert_eq!(
        rig.seen(),
        [seen("before", 1, None), seen("ls", 1, Some(Pending))]
    );
    let placed = rig.rows()[1].clone();

    rig.text("after ").await;
    rig.result("ls", false, "no such file").await;
    rig.text("the call").await;
    assert_eq!(rig.tick().await, (1, 1), "a rewritten row is counted");
    rig.text(", still open").await;
    assert_eq!(rig.tick().await, (1, 0));

    assert_eq!(
        rig.seen(),
        [
            seen("before", 1, None),
            seen("ls", 2, Some(Failed)),
            seen("after the call, still open", 2, None),
        ]
    );
    let row = rig.rows()[1].clone();
    assert_eq!(
        crate::state::ref_id(&row.r#ref),
        "transcript-intent-tools-2"
    );
    assert_eq!(row.ordinal, placed.ordinal);
    let (Some(Body::Tool(was)), Some(Body::Tool(is))) = (&placed.body, &row.body) else {
        panic!("tool rows");
    };
    let identity = is.detail_ref.as_ref().expect("identity");
    assert_eq!(identity.kind, "tool_call");
    assert_eq!(was.detail_ref, is.detail_ref, "every rewrite keeps it");
    assert_eq!(row.attachments.len(), 1);
    assert_eq!(row.attachments[0].id, identity.id);
    assert_eq!(
        rig.stored().await,
        [stored("ls", "failed", false, Some("no such file"))]
    );
    rig.daemon.shutdown();
}

/// T23, the first half: a call without a result is ambiguous once its turn settles.
#[tokio::test]
async fn a_call_still_open_at_the_turns_end_becomes_ambiguous() {
    use v1::ToolOutcome::{Ambiguous, Succeeded};
    let rig = Rig::new("tools-open-at-end").await;
    rig.call("answered").await;
    rig.call("open").await;
    rig.result("answered", true, "").await;
    rig.ledger
        .settled(AGENT, &rig.attempt, TurnOutcome::Completed);
    let report = rig.ledger.tick().await;
    assert_eq!(
        report.terminals,
        [(rig.attempt.intent_key.clone(), Settled::Settled)]
    );
    assert_eq!(
        rig.seen(),
        [
            seen("answered", 2, Some(Succeeded)),
            seen("open", 2, Some(Ambiguous)),
        ]
    );
    assert_eq!(
        rig.stored().await,
        [
            stored("answered", "succeeded", true, None),
            stored("open", "ambiguous", true, None),
        ]
    );
    rig.daemon.shutdown();
}

/// A held attempt is not cleared, so the hold itself has to close its calls.
#[tokio::test]
async fn a_settle_failed_hold_ends_the_calls_of_its_attempt() {
    let rig = Rig::new("tools-held").await;
    rig.call("open").await;
    assert_eq!(rig.tick().await, (0, 1));
    rig.ledger.set_outage_terminal(Arc::new(|_, _| {
        Err(crate::error::issue(v1::IssueCode::Unsupported))
    }));
    let signal = ProviderSignal {
        network_failure: true,
        ..Default::default()
    };
    rig.ledger
        .record_provider_signal(AGENT, &rig.attempt, signal);
    rig.ledger
        .settled(AGENT, &rig.attempt, TurnOutcome::Completed);
    for _ in 1..POISON_AFTER {
        assert!(rig.ledger.tick().await.terminals.is_empty());
        assert_eq!(
            rig.stored().await,
            [stored("open", "open", false, None)],
            "a failed settle undoes the end of its calls too"
        );
    }
    assert_eq!(
        rig.ledger.tick().await.terminals,
        [(rig.attempt.intent_key.clone(), Settled::Held)]
    );
    assert_eq!(
        rig.seen(),
        [seen("open", 2, Some(v1::ToolOutcome::Ambiguous))]
    );
    assert_eq!(
        rig.stored().await,
        [stored("open", "ambiguous", true, None)]
    );
    rig.daemon.shutdown();
}

/// T24: nothing about an open call is kept in memory, so a new ledger finds each row by its call id.
#[tokio::test]
async fn results_after_a_restart_reach_their_own_rows_in_either_order() {
    use v1::ToolOutcome::{Failed, Succeeded};
    for (name, order) in [
        ("tools-restart-in-order", ["first", "second"]),
        ("tools-restart-reversed", ["second", "first"]),
    ] {
        let rig = Rig::new(name).await;
        rig.call("first").await;
        rig.call("second").await;
        assert_eq!(rig.tick().await, (0, 2));
        let rig = rig.restarted().await;
        for id in order {
            rig.result(id, id == "first", &format!("{id} output")).await;
            assert_eq!(rig.tick().await, (0, 1));
        }
        assert_eq!(
            rig.seen(),
            [
                seen("first", 2, Some(Succeeded)),
                seen("second", 2, Some(Failed)),
            ]
        );
        assert_eq!(
            rig.stored().await,
            [
                stored("first", "succeeded", false, Some("first output")),
                stored("second", "failed", false, Some("second output")),
            ]
        );
        rig.daemon.shutdown();
    }
}

/// T57: only the first result counts, and a replayed call neither adds a row nor splits the text around it.
#[tokio::test]
async fn repeated_results_and_replayed_calls_change_nothing_also_after_a_restart() {
    let rig = Rig::new("tools-repeated").await;
    let expected = [seen("ls", 2, Some(v1::ToolOutcome::Succeeded))];
    rig.call("ls").await;
    rig.result("ls", true, "files").await;
    rig.result("ls", false, "other").await;
    assert_eq!(rig.tick().await, (0, 2), "the call and its first result");
    assert_eq!(rig.seen(), expected);

    let rig = rig.restarted().await;
    rig.call("ls").await;
    rig.result("ls", false, "other").await;
    assert_eq!(rig.tick().await, (0, 0));
    assert_eq!(rig.seen(), expected);

    rig.text("one ").await;
    rig.call("ls").await;
    rig.text("segment").await;
    assert_eq!(rig.tick().await, (1, 0));
    assert_eq!(rig.seen()[1..], [seen("one segment", 1, None)]);
    assert_eq!(rig.rows()[0].attachments.len(), 1);
    assert_eq!(
        rig.stored().await,
        [stored("ls", "succeeded", false, Some("files"))]
    );
    rig.daemon.shutdown();
}

/// The longest result still leaves the attempt moving: each one fits a tick, and none is split.
#[test]
fn a_result_is_cut_before_it_is_charged_and_always_fits_a_tick() {
    let result = |output: String| {
        Output::result(ToolResultEvent {
            id: "c".into(),
            succeeded: true,
            output,
        })
    };
    assert_eq!(cost(&result("ok".into())), TOOL_COST);
    let longest = result("é".repeat(TICK_BYTES));
    assert!(cost(&longest) > TOOL_COST && cost(&longest) <= MAX_UNIT_COST);

    let mut waiting = entry(vec![longest; 9], true);
    let mut ticks = 0;
    while !waiting.pending.is_empty() {
        let batch = slice(&waiting);
        assert!(batch.whole >= TICK_BYTES / MAX_UNIT_COST || batch.terminal.is_some());
        assert_eq!(batch.partial, 0);
        assert!(batch.rows.iter().map(cost).sum::<usize>() <= TICK_BYTES);
        waiting.pending.drain(..batch.whole);
        ticks += 1;
    }
    assert_eq!(ticks, 3);
}

#[test]
fn a_dropped_result_counts_its_bytes_but_no_row_and_keeps_the_segment_open() {
    let mut tally = Tally::default();
    tally.add(&Output::Text("abc".into()));
    tally.add(&Output::ToolResult {
        call_id: "c".into(),
        succeeded: true,
        output: "12345".into(),
    });
    tally.add(&Output::Text("d".into()));
    assert_eq!((tally.bytes, tally.rows), (3 + 5 + 1, 1));
}

#[tokio::test]
async fn calls_without_an_id_each_keep_their_own_row() {
    let rig = Rig::new("tools-no-id").await;
    rig.call("").await;
    rig.call("").await;
    rig.result("", true, "whose?").await;
    assert_eq!(rig.tick().await, (0, 2), "the result finds no call");
    let ambiguous = (String::new(), 1, Some(v1::ToolOutcome::Ambiguous));
    assert_eq!(rig.seen(), [ambiguous.clone(), ambiguous]);
    assert_eq!(rig.stored().await, []);
    rig.daemon.shutdown();
}
