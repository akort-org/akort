use std::sync::Arc;

use crate::common;
use akort_daemon::fixture::ids;
use akort_daemon::harness::pool::UsageRecorder;
use akort_daemon::harness::pool::{ToolCallEvent, TurnAttempt, TurnObserver, TurnOutcome};
use akort_daemon::harness::settle::{
    ATTEMPT_CAP, DRAIN_TICKS, HOLD_ATTEMPTS, POISON_AFTER, SettleTicket, Settled, SettlementBridge,
    TICK, TICK_BYTES, TICK_TOOLS, TickReport, TurnLedger,
};
use akort_daemon::harness::transcript::{SEGMENT_BYTES, TOOL_SUMMARY_BYTES, TranscriptBridge};
use akort_daemon::mcp::advisories::UsageSample;
use akort_daemon::state::HoldReason;
use akort_daemon::{AkortDaemon, v1};
use common::*;

const AGENT: &str = ids::AGENT_MAP_VIEW;

struct Rig {
    dir: TestDir,
    daemon: Arc<AkortDaemon>,
    ledger: Arc<TurnLedger>,
    text: TranscriptBridge,
    settle: SettlementBridge,
}

fn rig(name: &str) -> Rig {
    let dir = TestDir::new(name);
    let daemon = open_seeded(&dir, clock());
    with_daemon(dir, daemon)
}

/// The seed's 136 agents make a snapshot that is stored compressed, which no trigger on its text can match.
async fn text_snapshot_rig(name: &str) -> Rig {
    let rig = rig(name);
    let kept = rig.daemon.host(|tx| {
        let agents = &mut tx.internal().agents;
        agents.retain(|id, _| [AGENT, ids::AGENT_QUALITY].contains(&id.as_str()));
        Ok(agents.len())
    });
    assert_eq!(kept.await.expect("host").expect("trimmed"), 2);
    rig
}

fn with_daemon(dir: TestDir, daemon: Arc<AkortDaemon>) -> Rig {
    let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
    Rig {
        dir,
        text: TranscriptBridge::new(ledger.clone()),
        settle: SettlementBridge::new(ledger.clone()),
        daemon,
        ledger,
    }
}

fn tool(name: &str, arguments: &str) -> ToolCallEvent {
    ToolCallEvent {
        id: "call".into(),
        name: name.into(),
        arguments_json: arguments.into(),
    }
}

impl Rig {
    async fn deliver(&self, intent: &str) -> TurnAttempt {
        self.deliver_for(AGENT, intent).await
    }

    /// Puts `agent` in a Running turn at generation 1 and records `intent` for it, as the runner does before delivery.
    async fn deliver_for(&self, agent: &'static str, intent: &str) -> TurnAttempt {
        let turn_id = self
            .daemon
            .host(move |tx| {
                let meta = tx.internal().agents.get_mut(agent).expect("agent meta");
                meta.turn_id = "turn-tr".to_owned();
                meta.turn_generation = 1;
                meta.turn_settled = false;
                let turn_id = meta.turn_id.clone();
                let mut row = tx.get::<v1::Agent>(agent).cloned().expect("agent");
                row.state = Some(v1::AgentState::Running as i32);
                tx.put(row);
                Ok(turn_id)
            })
            .await
            .expect("host")
            .expect("running");
        let attempt = TurnAttempt {
            intent_key: intent.to_owned(),
            turn_id,
            turn_generation: 1,
        };
        let pin = self.daemon.active_turn(agent).expect("pinned agent").1;
        self.ledger.expect(agent, &attempt, pin);
        attempt
    }

    fn pin(&self) -> u64 {
        self.daemon.active_turn(AGENT).expect("pinned agent").1
    }

    async fn started(&self, intent: &str) -> TurnAttempt {
        let attempt = self.deliver(intent).await;
        self.ledger.started(intent).await;
        attempt
    }

    /// Reports the terminal event, which only enqueues, and returns the ticket for the tick that applies it.
    async fn finish(&self, attempt: &TurnAttempt) -> SettleTicket {
        self.settle
            .on_turn_settled(AGENT, attempt, TurnOutcome::Completed)
            .await;
        self.ledger
            .ticket(&attempt.intent_key)
            .expect("attempt in the ledger")
    }

    fn state(&self) -> (Option<v1::AgentState>, bool) {
        self.daemon.read(|s| {
            let agent = s.get::<v1::Agent>(AGENT).expect("agent");
            (
                agent
                    .state
                    .and_then(|raw| v1::AgentState::try_from(raw).ok()),
                s.internal.agents[AGENT].turn_settled,
            )
        })
    }

    fn hold(&self) -> Option<akort_daemon::state::AgentHold> {
        self.daemon.read(|s| s.internal.agents[AGENT].hold.clone())
    }

    /// The attempt's rows, in ordinal order.
    fn rows(&self, attempt: &TurnAttempt) -> Vec<v1::TranscriptItem> {
        let mut rows = agent_transcripts(&self.daemon);
        rows.retain(|item| {
            item.turn_id == attempt.turn_id
                && match &item.body {
                    Some(v1::transcript_item::Body::Text(t)) => t.author_id == AGENT,
                    Some(v1::transcript_item::Body::Tool(_)) => true,
                    _ => false,
                }
        });
        rows.sort_by_key(|item| item.ordinal);
        rows
    }

    fn text(&self, attempt: &TurnAttempt) -> String {
        self.rows(attempt)
            .iter()
            .filter_map(|item| match &item.body {
                Some(v1::transcript_item::Body::Text(t)) => Some(t.text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// SyncEvents frames logged for transcript rows.
    fn transcript_frames(&self) -> i64 {
        count(
            &self.daemon,
            "SELECT COUNT(*) FROM event_log WHERE aggregate_kind = 'transcript'",
        )
    }

    fn fail_settles(&self, fail: bool) {
        self.fail_settles_of(AGENT, fail);
    }

    /// A trigger on `agent`'s row makes its settles fail in their own savepoint, as a failing hook would; one trigger per agent.
    fn fail_settles_of(&self, agent: &str, fail: bool) {
        let conn = rusqlite::Connection::open(self.daemon.database_path()).expect("open db");
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .expect("busy timeout");
        let name = format!("fail_settle_{}", agent.replace('-', "_"));
        let sql = if fail {
            format!(
                "CREATE TRIGGER {name} BEFORE INSERT ON entities WHEN NEW.kind = 'agents' AND NEW.id = '{agent}' BEGIN SELECT RAISE(ABORT, 'injected {agent}'); END"
            )
        } else {
            format!("DROP TRIGGER {name}")
        };
        conn.execute_batch(&sql).expect("trigger");
    }
}

/// Ticks until one reports a terminal, within the drain bound.
async fn ticks_to_settle(rig: &Rig) -> usize {
    for tick in 1..=DRAIN_TICKS {
        let report = rig.ledger.tick().await;
        assert!(!report.failed);
        if !report.terminals.is_empty() {
            return tick;
        }
    }
    panic!("not settled within {DRAIN_TICKS} ticks");
}

fn texts(rows: &[v1::TranscriptItem]) -> Vec<usize> {
    rows.iter()
        .map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(t)) => t.text.len(),
            _ => 0,
        })
        .collect()
}

#[tokio::test]
async fn early_settle_held_until_started_then_flushed() {
    let rig = rig("tr-early");
    let attempt = rig.deliver("intent-early").await;
    rig.text.on_text(AGENT, &attempt, "hello ").await;
    rig.text.on_text(AGENT, &attempt, "world").await;
    let mut ticket = rig.finish(&attempt).await;

    let idle = rig.ledger.tick().await;
    assert_eq!(
        idle.transactions, 0,
        "nothing is written before the dispatch commits"
    );
    assert!(rig.rows(&attempt).is_empty());

    rig.ledger.started("intent-early").await;
    let tick = rig.ledger.tick().await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(tick.transactions, 1);
    assert_eq!(tick.writes.segments, 1);
    assert_eq!(rig.text(&attempt), "hello world");
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn callbacks_enqueue_without_waiting_for_a_tick() {
    let rig = rig("tr-nonblocking");
    let attempt = rig.started("intent-nb").await;
    rig.text.on_text(AGENT, &attempt, "streamed").await;
    rig.settle
        .on_turn_settled(AGENT, &attempt, TurnOutcome::Completed)
        .await;
    rig.ledger.started("intent-nb").await;
    assert_eq!(
        rig.state(),
        (Some(v1::AgentState::Running), false),
        "returned before any tick ran"
    );

    let mut ticket = rig.ledger.ticket("intent-nb").expect("ticket");
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn forgotten_attempt_writes_nothing() {
    let rig = rig("tr-forget");
    let attempt = rig.deliver("intent-forget").await;
    let frames = rig.transcript_frames();
    rig.text.on_text(AGENT, &attempt, "never persisted").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.ledger.forget("intent-forget");
    rig.ledger.started("intent-forget").await;

    assert_eq!(rig.ledger.tick().await.transactions, 0);
    assert_eq!(ticket.try_settled(), None);
    assert!(rig.rows(&attempt).is_empty());
    assert_eq!(rig.transcript_frames(), frames);
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
}

#[tokio::test]
async fn rejected_attempts_write_and_settle_nothing() {
    let rig = rig("tr-rejected");
    let attempt = rig.started("intent-real").await;
    let stranger = TurnAttempt {
        intent_key: "intent-unknown".into(),
        ..attempt.clone()
    };
    let superseded = TurnAttempt {
        turn_generation: 7,
        ..attempt.clone()
    };
    for other in [&stranger, &superseded] {
        rig.text.on_text(AGENT, other, "foreign").await;
        rig.text
            .on_tool_call(AGENT, other, tool("bash", "{}"))
            .await;
        rig.settle
            .on_turn_settled(AGENT, other, TurnOutcome::Completed)
            .await;
    }
    rig.text.on_text(AGENT, &attempt, "own").await;
    let tick = rig.ledger.tick().await;
    assert_eq!(tick.writes.segments, 1);
    assert_eq!(tick.writes.tools, 0);
    assert!(tick.terminals.is_empty());
    assert_eq!(rig.text(&attempt), "own");
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
}

#[tokio::test]
async fn stale_or_uncertain_settle_drops_terminal_commits_output_never_holds() {
    let rig = rig("tr-stale");
    let attempt = rig.started("intent-stale").await;
    rig.daemon
        .host(|tx| {
            let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            agent.overlay = Some(Default::default());
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("overlay");
    rig.text.on_text(AGENT, &attempt, "kept").await;
    let mut ticket = rig.finish(&attempt).await;

    let tick = rig.ledger.tick().await;

    assert!(!tick.failed);
    assert_eq!(ticket.try_settled(), Some(Settled::Dropped));
    assert_eq!(rig.text(&attempt), "kept");
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
    assert!(rig.hold().is_none());
    for _ in 0..3 {
        assert_eq!(rig.ledger.tick().await.transactions, 0);
    }
}

#[tokio::test]
async fn utf8_boundary_split() {
    let rig = rig("tr-utf8");
    let attempt = rig.started("intent-utf8").await;
    // 3 bytes then 4-byte chars, so neither 8 KiB nor 64 KiB lands on a char boundary.
    let text = format!("abc{}", "😀".repeat(20_000));
    rig.text.on_text(AGENT, &attempt, &text).await;
    let mut ticket = rig.finish(&attempt).await;

    let ticks = ticks_to_settle(&rig).await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    let rows = rig.rows(&attempt);
    assert!(texts(&rows).iter().all(|len| *len <= SEGMENT_BYTES));
    assert!(
        texts(&rows)
            .iter()
            .any(|len| *len < SEGMENT_BYTES && *len > SEGMENT_BYTES - 4)
    );
    assert_eq!(rig.text(&attempt), text);
    assert_eq!(
        ticks, 2,
        "65,535 bytes on tick 1 (char boundary), the rest and the settle on tick 2"
    );
}

#[tokio::test]
async fn backlog_200k_settles_after_full_drain_tick4() {
    let rig = rig("tr-backlog");
    let attempt = rig.started("intent-backlog").await;
    let chunk = "x".repeat(1024);
    for _ in 0..200 {
        rig.text.on_text(AGENT, &attempt, &chunk).await;
    }
    let mut ticket = rig.finish(&attempt).await;

    for tick in 1..=3 {
        let report = rig.ledger.tick().await;
        assert!(report.terminals.is_empty(), "tick {tick} still has backlog");
        assert_eq!(report.writes.segments, TICK_BYTES / SEGMENT_BYTES);
        assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));
    }
    let report = rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(report.writes.segments, 1);
    assert_eq!(rig.text(&attempt).len(), 200 * 1024);
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn burst_multiple_segments_one_tick() {
    let rig = rig("tr-burst");
    let attempt = rig.started("intent-burst").await;
    let frames = rig.transcript_frames();
    rig.text
        .on_text(AGENT, &attempt, &"a".repeat(20 * 1024))
        .await;
    rig.text
        .on_tool_call(
            AGENT,
            &attempt,
            tool(
                "read_file",
                &format!("{{\"path\":\"{}\"}}", "p".repeat(2_000)),
            ),
        )
        .await;
    for _ in 0..100 {
        rig.text.on_text(AGENT, &attempt, "b").await;
    }

    let first = rig.ledger.tick().await;
    assert_eq!(
        (
            first.transactions,
            first.writes.segments,
            first.writes.tools
        ),
        (1, 4, 1)
    );
    assert_eq!(
        rig.transcript_frames() - frames,
        5,
        "one frame per segment and tool row"
    );

    rig.text.on_text(AGENT, &attempt, "c").await;
    let second = rig.ledger.tick().await;
    assert_eq!(
        (second.writes.segments, second.writes.tools),
        (1, 0),
        "the open segment is rewritten in place"
    );

    let rows = rig.rows(&attempt);
    assert_eq!(texts(&rows), vec![8192, 8192, 4096, 0, 101]);
    let Some(v1::transcript_item::Body::Tool(summary)) = &rows[3].body else {
        panic!("tool row");
    };
    assert_eq!(summary.tool_key, "read_file");
    assert_eq!(summary.summary.len(), TOOL_SUMMARY_BYTES);
    assert_eq!(rows[4].r#ref.as_ref().map(|r| r.revision), Some(2));
    let ordinals: Vec<u64> = rows.iter().map(|r| r.ordinal).collect();
    assert!(
        ordinals.windows(2).all(|w| w[1] == w[0] + 1),
        "{ordinals:?}"
    );
}

#[tokio::test]
async fn tool_rows_capped_per_tick() {
    let rig = rig("tr-tool-cap");
    let attempt = rig.started("intent-tools").await;
    for _ in 0..100 {
        rig.text.on_tool_call(AGENT, &attempt, tool("t", "")).await;
    }
    let mut ticket = rig.finish(&attempt).await;

    let mut tools = Vec::new();
    loop {
        let report = rig.ledger.tick().await;
        tools.push(report.writes.tools);
        if !report.terminals.is_empty() {
            break;
        }
    }
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(tools, vec![TICK_TOOLS, 16, 16, 16, 16, 16, 4]);
}

#[tokio::test]
async fn intervening_row_closes_the_open_segment() {
    let rig = rig("tr-intervene");
    let attempt = rig.started("intent-intervene").await;
    rig.text.on_text(AGENT, &attempt, "before ").await;
    rig.ledger.tick().await;
    let thread = rig.rows(&attempt)[0].thread_id.clone();
    rig.daemon
        .host(move |tx| {
            let max = tx.transcripts().max_ordinal(&thread).expect("newest");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "owner-note", 1)),
                thread_id: thread,
                turn_id: "turn-owner".into(),
                ordinal: max + 1,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "owner".into(),
                    text: "steer".into(),
                    ..Default::default()
                })),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("owner row");

    rig.text.on_text(AGENT, &attempt, "after").await;
    let report = rig.ledger.tick().await;

    assert_eq!(report.writes.segments, 1);
    let rows = rig.rows(&attempt);
    assert_eq!(
        texts(&rows),
        vec![7, 5],
        "a new segment follows the owner row"
    );
    assert_eq!(rows[0].r#ref.as_ref().map(|r| r.revision), Some(1));
    let owner = transcript_item(&rig.daemon, "owner-note").map(|item| item.ordinal);
    assert!(rows[0].ordinal < owner.unwrap() && owner.unwrap() < rows[1].ordinal);
}

#[tokio::test]
async fn wal_reopen_and_sync_events_frames() {
    let rig = rig("tr-wal");
    let attempt = rig.started("intent-wal").await;
    let frames = rig.transcript_frames();
    rig.text.on_text(AGENT, &attempt, "durable ").await;
    rig.ledger.tick().await;
    rig.text.on_text(AGENT, &attempt, "text").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(
        rig.transcript_frames() - frames,
        2,
        "two ticks, one frame each for the one segment"
    );

    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let reopened = with_daemon(dir, daemon);
    assert_eq!(reopened.text(&attempt), "durable text");
    assert_eq!(reopened.state(), (Some(v1::AgentState::Waiting), true));
    let cursors: Vec<i64> = {
        let conn = rusqlite::Connection::open_with_flags(
            reopened.daemon.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open");
        let mut stmt = conn
            .prepare("SELECT cursor FROM event_log WHERE aggregate_kind = 'transcript' ORDER BY cursor DESC LIMIT 2")
            .expect("prepare");
        stmt.query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    assert_eq!(cursors.len(), 2);
    assert!(
        cursors[0] > cursors[1],
        "each tick's frame has its own cursor"
    );
}

#[tokio::test]
async fn failed_tick_rolls_back_and_replays_buffers() {
    let rig = text_snapshot_rig("tr-rollback").await;
    let attempt = rig.started("intent-rollback").await;
    let frames = rig.transcript_frames();
    rig.text.on_text(AGENT, &attempt, "replayed").await;
    let mut ticket = rig.finish(&attempt).await;

    // Only the final flush rewrites an unchanged snapshot, so this fails the tick after every savepoint succeeded.
    rig.exec_on_snapshot("CREATE TRIGGER fail_commit BEFORE UPDATE ON state_snapshots WHEN OLD.body = NEW.body BEGIN SELECT RAISE(ABORT, 'io'); END");
    for _ in 0..2 * POISON_AFTER + 1 {
        let failed = rig.ledger.tick().await;
        assert_eq!((failed.transactions, failed.failed), (1, true));
        assert!(
            failed.faults.is_empty(),
            "an unattributable failure blames no attempt"
        );
    }
    assert!(
        rig.rows(&attempt).is_empty(),
        "the tick's rows rolled back with it"
    );
    assert_eq!(rig.transcript_frames(), frames);
    assert_eq!(rig.state(), (Some(v1::AgentState::Running), false));

    rig.exec_on_snapshot("DROP TRIGGER fail_commit");
    let replay = rig.ledger.tick().await;
    assert_eq!(
        ticket.try_settled(),
        Some(Settled::Settled),
        "never struck, so never held"
    );
    assert_eq!(replay.writes.segments, 1);
    assert_eq!(rig.text(&attempt), "replayed");
    assert_eq!(rig.state(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn thread_watermark_commits_with_the_settle_and_rolls_back_with_it() {
    const ACCOUNT: &str = ids::ACCOUNT_NORTH;
    let rig = rig("tr-watermark");
    let attempt = rig.started("intent-watermark").await;
    let usage = UsageSample {
        context_tokens: 7,
        ..UsageSample::default()
    };
    rig.settle.on_attempt_usage(AGENT, &attempt, usage).await;
    rig.settle
        .on_thread_watermark(AGENT, &attempt, ACCOUNT, "thread-1", 500)
        .await;
    let mut ticket = rig.finish(&attempt).await;

    rig.fail_settles(true);
    assert_eq!(rig.ledger.tick().await.faults, ["intent-watermark"]);
    assert_eq!(
        rig.settle.thread_watermark(ACCOUNT, "thread-1").await,
        0,
        "the rolled-back tick moved nothing; the attempt's usage and watermark stay buffered whole"
    );
    rig.fail_settles(false);
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.settle.thread_watermark(ACCOUNT, "thread-1").await, 500);
    assert_eq!(rig.settle.thread_watermark(ACCOUNT, "other").await, 0);

    let later = rig.started("intent-later").await;
    rig.settle
        .on_thread_watermark(AGENT, &later, ACCOUNT, "thread-1", 300)
        .await;
    let mut ticket = rig.finish(&later).await;
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(
        rig.settle.thread_watermark(ACCOUNT, "thread-1").await,
        500,
        "a total never lowers"
    );
}

/// Bytes and rows of "kept", a `read_file` tool row with `{}` arguments, then "tail".
const TAIL: (u64, u32) = (4 + 9 + 2 + 4, 3);

impl Rig {
    async fn tail(&self, attempt: &TurnAttempt) {
        self.text.on_text(AGENT, attempt, "kept").await;
        self.text
            .on_tool_call(AGENT, attempt, tool("read_file", "{}"))
            .await;
        self.text.on_text(AGENT, attempt, "tail").await;
    }

    fn connect(&self) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(self.daemon.database_path()).expect("open db");
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .expect("busy timeout");
        conn
    }

    fn exec(&self, sql: &str) {
        self.connect().execute_batch(sql).expect("trigger");
    }

    /// Adds or drops triggers that match the snapshot, which must be text both times.
    fn exec_on_snapshot(&self, sql: &str) {
        stored::assert_snapshot_is_text(&self.connect());
        self.exec(sql);
    }

    /// Every hold write fails in its own savepoint; nothing else touches a snapshot carrying `SettleFailed`.
    fn hold_writes_fail(&self, fail: bool) {
        self.exec_on_snapshot(if fail {
            "CREATE TRIGGER fail_hold_insert BEFORE INSERT ON state_snapshots WHEN NEW.body LIKE '%SettleFailed%' BEGIN SELECT RAISE(ABORT, 'hold'); END;
             CREATE TRIGGER fail_hold_update BEFORE UPDATE ON state_snapshots WHEN NEW.body LIKE '%SettleFailed%' BEGIN SELECT RAISE(ABORT, 'hold'); END;"
        } else {
            "DROP TRIGGER fail_hold_insert; DROP TRIGGER fail_hold_update;"
        });
    }

    /// The hold's own savepoint succeeds, then the tick's final snapshot write fails, so the whole tx rolls back.
    fn commit_after_hold_fails(&self, fail: bool) {
        self.exec_on_snapshot(if fail {
            "CREATE TRIGGER fail_after_hold BEFORE UPDATE ON state_snapshots WHEN OLD.body LIKE '%SettleFailed%' BEGIN SELECT RAISE(ABORT, 'commit'); END;"
        } else {
            "DROP TRIGGER fail_after_hold;"
        });
    }

    /// `intent`'s transcript rows fail in its savepoint while its usage and hold would not.
    fn fail_rows_of(&self, intent: &str) {
        self.exec(&format!(
            "CREATE TRIGGER fail_rows BEFORE INSERT ON transcript_items WHEN NEW.id LIKE 'transcript-{intent}-%' BEGIN SELECT RAISE(ABORT, 'rows'); END"
        ));
    }

    /// A persistent failure tied to one attempt: its usage insert raises inside its own savepoint.
    fn fail_usage_of(&self, agent: &str) {
        let name = format!("fail_usage_{}", agent.replace('-', "_"));
        self.exec(&format!(
            "CREATE TRIGGER {name} BEFORE INSERT ON usage_calls WHEN NEW.agent_id = '{agent}' BEGIN SELECT RAISE(ABORT, 'injected {agent}'); END"
        ));
    }

    /// Ticks once, asserting it committed and that `intent`'s own savepoint failed.
    async fn struck(&self, intent: &str) -> TickReport {
        let report = self.ledger.tick().await;
        assert_eq!((report.transactions, report.failed), (1, false));
        assert!(report.faults.iter().any(|key| key == intent), "{report:?}");
        report
    }
}

#[tokio::test]
async fn poisoned_attempt_is_held_never_settled_and_its_tail_is_counted() {
    let rig = rig("tr-poison");
    let attempt = rig.started("intent-poison").await;
    let other = TurnAttempt {
        intent_key: "intent-bystander".into(),
        ..attempt.clone()
    };
    rig.ledger.expect(AGENT, &other, rig.pin());
    rig.ledger.started("intent-bystander").await;
    rig.text.on_text(AGENT, &other, "bystander").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);

    let first = rig.struck("intent-poison").await;
    assert!(first.terminals.is_empty());
    assert_eq!(ticket.try_settled(), None);
    assert_eq!(rig.text(&attempt), "bystander", "the batchmate committed");
    let held = rig.struck("intent-poison").await;

    assert_eq!(
        held.terminals,
        [("intent-poison".to_owned(), Settled::Held)],
        "the POISON_AFTER-th failure holds in its own tick"
    );
    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    let Some(HoldReason::SettleFailed {
        truncated_bytes,
        truncated_rows,
        ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    assert_eq!((truncated_bytes, truncated_rows), TAIL);
    assert_eq!(
        rig.state(),
        (Some(v1::AgentState::Running), false),
        "never settled"
    );
    for _ in 0..3 {
        assert_eq!(
            rig.ledger.tick().await.transactions,
            0,
            "the tail left memory with the hold"
        );
    }
    assert_eq!(
        rig.text(&attempt),
        "bystander",
        "the tail is recorded only by the hold's counts"
    );
}

#[tokio::test]
async fn ticket_is_never_held_before_the_hold_commits() {
    let rig = text_snapshot_rig("tr-poison-ticket").await;
    let attempt = rig.started("intent-poison").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);
    rig.struck("intent-poison").await;
    rig.commit_after_hold_fails(true);

    let failed = rig.ledger.tick().await;
    assert_eq!((failed.transactions, failed.failed), (1, true));
    assert_eq!(
        ticket.try_settled(),
        None,
        "a rolled-back hold resolves nothing"
    );
    assert!(rig.hold().is_none());

    rig.commit_after_hold_fails(false);
    let held = rig.struck("intent-poison").await;
    assert_eq!(
        held.terminals.len(),
        1,
        "the whole-tx rollback struck nothing"
    );
    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    assert!(rig.hold().is_some());
}

#[tokio::test]
async fn poison_hold_fenced_when_ownership_moves_on() {
    let rig = rig("tr-poison-fence");
    let attempt = rig.started("intent-poison").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_rows_of("intent-poison");
    rig.struck("intent-poison").await;

    rig.daemon
        .host(|tx| {
            let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
            meta.turn_generation = 2;
            Ok(())
        })
        .await
        .expect("host")
        .expect("next turn");
    let report = rig.struck("intent-poison").await;

    assert_eq!(report.transactions, 1);
    assert_eq!(ticket.try_settled(), Some(Settled::Dropped));
    assert!(rig.hold().is_none(), "no hold lands on the newer turn");
}

#[tokio::test]
async fn poison_settle_durable_hold_survives_reopen() {
    let rig = rig("tr-poison-reopen");
    let attempt = rig.accounted("intent-poison").await;
    rig.tail(&attempt).await;
    let pin = rig.pin();
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);
    for _ in 0..POISON_AFTER {
        rig.struck("intent-poison").await;
    }
    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    rig.fail_settles(false);

    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let hold = daemon
        .read(|s| s.internal.agents[AGENT].hold.clone())
        .expect("durable hold");
    let HoldReason::SettleFailed {
        attempt: held,
        usage,
        truncated_bytes,
        truncated_rows,
    } = hold.reason
    else {
        panic!("settle-failed hold, got {hold:?}");
    };
    assert_eq!(
        (
            held.intent_key.as_str(),
            held.turn_id.as_str(),
            held.turn_generation,
            held.pin_generation
        ),
        ("intent-poison", attempt.turn_id.as_str(), 1, pin)
    );
    assert_eq!(
        usage,
        vec![usage_sample("intent-poison", 42)],
        "the unwritten usage is durable"
    );
    assert_eq!(
        (truncated_bytes, truncated_rows),
        TAIL,
        "the unwritten tail is counted, never silently lost"
    );
}

#[tokio::test]
async fn held_usage_never_advances_the_watermark() {
    let rig = rig("tr-poison-usage");
    let attempt = rig.accounted("intent-poison").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_usage_of(AGENT);
    for _ in 0..POISON_AFTER {
        rig.struck("intent-poison").await;
    }
    assert_eq!(ticket.try_settled(), Some(Settled::Held));

    let Some(HoldReason::SettleFailed { usage, .. }) = rig.hold().map(|h| h.reason) else {
        panic!("settle-failed hold");
    };
    assert_eq!(usage, vec![usage_sample("intent-poison", 42)]);
    assert!(rig.usage_rows().is_empty());
    rig.settle
        .on_thread_watermark(AGENT, &attempt, "acct-usage", "thread-1", 42)
        .await;
    rig.ledger.tick().await;
    assert!(
        rig.watermark() < 42,
        "a late codex update cannot count the held usage"
    );
}

#[tokio::test]
async fn quarantined_attempt_leaves_the_turn_open() {
    let rig = text_snapshot_rig("tr-quarantine-open").await;
    let attempt = rig.started("intent-quarantine").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);
    rig.hold_writes_fail(true);
    for _ in 0..POISON_AFTER - 1 + HOLD_ATTEMPTS {
        rig.struck("intent-quarantine").await;
    }
    rig.hold_writes_fail(false);

    assert!(rig.ledger.quarantined(AGENT));
    assert!(!rig.ledger.quarantined(ids::AGENT_QUALITY));
    assert_eq!(rig.ledger.tick().await.transactions, 0, "never retried");
    assert_eq!(ticket.try_settled(), None);
    assert_eq!(
        rig.state(),
        (Some(v1::AgentState::Running), false),
        "open in the DB"
    );
    assert!(rig.hold().is_none());
}

const POISONED: [&str; 3] = [
    ids::AGENT_QUALITY,
    ids::AGENT_OFFLINE_SUITE,
    ids::AGENT_MAP_VIEW,
];

impl Rig {
    /// One attempt per agent in `POISONED`; the first two fail their usage insert, the last its settle after a > 64 KiB tail.
    async fn independent_poisons(&self, tail: &str) -> Vec<SettleTicket> {
        let mut tickets = Vec::new();
        for agent in POISONED {
            let intent = format!("intent-{agent}");
            let poisoned = self.deliver_for(agent, &intent).await;
            self.ledger.started(&intent).await;
            self.settle
                .on_attempt_usage(agent, &poisoned, usage_sample(&intent, 7))
                .await;
            if agent == AGENT {
                self.text.on_text(agent, &poisoned, tail).await;
                self.fail_settles_of(agent, true);
            } else {
                self.fail_usage_of(agent);
            }
            self.settle
                .on_turn_settled(agent, &poisoned, TurnOutcome::Completed)
                .await;
            tickets.push(self.ledger.ticket(&intent).expect("ticket"));
        }
        tickets
    }

    fn assert_holds(&self) {
        for agent in POISONED {
            let hold = self
                .daemon
                .read(|s| s.internal.agents[agent].hold.clone())
                .expect("durable hold");
            let HoldReason::SettleFailed { attempt, .. } = hold.reason else {
                panic!("settle-failed hold");
            };
            assert_eq!(
                attempt.intent_key,
                format!("intent-{agent}"),
                "each hold carries its own fence"
            );
        }
    }
}

#[tokio::test]
async fn own_savepoint_failures_never_delay_a_healthy_full_drain_one_tx_per_tick() {
    let rig = rig("tr-mixed");
    let tail = "p".repeat(TICK_BYTES + 36 * 1024);
    let tickets = rig.independent_poisons(&tail).await;
    let healthy = rig
        .deliver_for(ids::AGENT_COORDINATOR, "intent-healthy")
        .await;
    rig.ledger.started("intent-healthy").await;
    let full = "h".repeat(ATTEMPT_CAP);
    TranscriptBridge::new(rig.ledger.clone())
        .on_text(ids::AGENT_COORDINATOR, &healthy, &full)
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_COORDINATOR, &healthy, TurnOutcome::Completed)
        .await;
    let mut ticket = rig.ledger.ticket("intent-healthy").expect("healthy ticket");

    let mut settled_on = std::collections::HashMap::new();
    for tick in 1..=DRAIN_TICKS {
        let report = rig.ledger.tick().await;
        assert!(
            report.transactions <= 1 && !report.failed,
            "tick {tick}: {report:?}"
        );
        for (key, _) in report.terminals {
            settled_on.insert(key, tick);
        }
        if settled_on.len() == POISONED.len() + 1 {
            break;
        }
    }

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    let healthy_tick = settled_on["intent-healthy"];
    assert!(
        healthy_tick <= DRAIN_TICKS,
        "healthy drain took {healthy_tick}"
    );
    assert_eq!(
        rig.text_of(ids::AGENT_COORDINATOR, &healthy),
        full,
        "the full tail landed"
    );
    let n = POISON_AFTER as usize;
    for agent in &POISONED[..2] {
        assert_eq!(settled_on[&format!("intent-{agent}")], n, "{agent}");
    }
    assert_eq!(
        settled_on[&format!("intent-{AGENT}")],
        n + 1,
        "the first 64 KiB committed, then N own failures"
    );
    for mut ticket in tickets {
        assert_eq!(ticket.try_settled(), Some(Settled::Held));
    }
    rig.assert_holds();
    let Some(HoldReason::SettleFailed {
        truncated_bytes, ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    assert_eq!(
        truncated_bytes as usize,
        tail.len() - TICK_BYTES,
        "only the rolled-back slice is unwritten"
    );
}

#[tokio::test]
async fn poisons_are_held_within_the_bound_under_sustained_healthy_load() {
    let rig = rig("tr-starve");
    let tickets = rig.independent_poisons("short tail").await;
    let healthy = rig
        .deliver_for(ids::AGENT_COORDINATOR, "intent-stream")
        .await;
    rig.ledger.started("intent-stream").await;
    let chunk = "s".repeat(TICK_BYTES);
    let producer = TranscriptBridge::new(rig.ledger.clone());

    let mut held = Vec::new();
    for tick in 1..=POISON_AFTER as usize + 1 {
        producer
            .on_text(ids::AGENT_COORDINATOR, &healthy, &chunk)
            .await;
        let report = rig.ledger.tick().await;
        assert_eq!((report.transactions, report.failed), (1, false));
        assert!(report.writes.segments > 0, "healthy output every tick");
        held.extend(
            report
                .terminals
                .iter()
                .filter(|(_, settled)| *settled == Settled::Held)
                .map(|_| tick),
        );
    }

    assert_eq!(held, [POISON_AFTER as usize; 3]);
    for mut ticket in tickets {
        assert_eq!(ticket.try_settled(), Some(Settled::Held));
    }
    rig.assert_holds();
}

#[tokio::test]
async fn failing_hold_is_quarantined_and_never_blocks_the_queue() {
    let rig = text_snapshot_rig("tr-quarantine").await;
    let attempt = rig.started("intent-quarantine").await;
    let quarantined = rig.finish(&attempt).await;
    rig.fail_settles(true);
    rig.struck("intent-quarantine").await;
    rig.hold_writes_fail(true);
    for _ in 0..HOLD_ATTEMPTS {
        rig.struck("intent-quarantine").await;
    }
    let idle = rig.ledger.tick().await;
    assert_eq!(
        (idle.transactions, idle.failed),
        (0, false),
        "quarantined: never retried"
    );
    rig.hold_writes_fail(false);

    let other = rig.deliver_for(ids::AGENT_QUALITY, "intent-next").await;
    rig.ledger.started("intent-next").await;
    rig.settle
        .on_attempt_usage(ids::AGENT_QUALITY, &other, usage_sample("intent-next", 1))
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_QUALITY, &other, TurnOutcome::Completed)
        .await;
    let mut next = rig.ledger.ticket("intent-next").expect("ticket");
    rig.fail_usage_of(ids::AGENT_QUALITY);
    for _ in 0..POISON_AFTER {
        rig.struck("intent-next").await;
    }
    assert_eq!(
        next.try_settled(),
        Some(Settled::Held),
        "the quarantined attempt blocks nothing"
    );
    assert!(
        rig.hold().is_none(),
        "the quarantined turn stays open without a hold"
    );
    drop(quarantined);
}

#[tokio::test]
async fn backpressure_reserves_before_enqueue_and_drops_nothing() {
    let rig = rig("tr-backpressure");
    let attempt = rig.started("intent-bp").await;
    let delta = "é".repeat(ATTEMPT_CAP);
    let (ledger, producer_attempt, producer_delta) =
        (rig.ledger.clone(), attempt.clone(), delta.clone());
    let producer = tokio::spawn(async move {
        TranscriptBridge::new(ledger)
            .on_text(AGENT, &producer_attempt, &producer_delta)
            .await;
    });
    tokio::task::yield_now().await;
    assert!(
        !producer.is_finished(),
        "a delta over the cap is admitted only up to it"
    );

    let mut ticks = 0;
    while !producer.is_finished() {
        rig.ledger.tick().await;
        tokio::task::yield_now().await;
        ticks += 1;
        assert!(ticks <= 64);
    }
    producer.await.expect("producer");
    let mut ticket = rig.finish(&attempt).await;
    let drain = ticks_to_settle(&rig).await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert!(drain <= DRAIN_TICKS);
    assert_eq!(rig.text(&attempt), delta);
}

const ATTEMPTS: usize = 64;

/// `ATTEMPTS` agents on distinct threads, each with a full 64 KiB slice and a tool call queued behind it.
async fn a64_rig(name: &str, existing_rows: usize) -> (Rig, Vec<TurnAttempt>) {
    let rig = rig(name);
    let seed = rig.started("intent-seed").await;
    rig.daemon
        .host(move |tx| {
            let template = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            for n in 0..ATTEMPTS {
                let id = format!("agent-a64-{n}");
                let mut agent = template.clone();
                agent.r#ref = Some(tx.make_ref("agents", &id, 1));
                agent.thread_id = format!("thread-a64-{n}");
                tx.put(agent);
            }
            for row in 0..existing_rows {
                let id = format!("existing-{row}");
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: format!("thread-a64-{}", row % ATTEMPTS),
                    turn_id: "turn-old".into(),
                    ordinal: (row / ATTEMPTS + 1) as u64,
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("agents");
    let chunk = "q".repeat(TICK_BYTES);
    let mut attempts = Vec::new();
    for n in 0..ATTEMPTS {
        let agent = format!("agent-a64-{n}");
        let attempt = TurnAttempt {
            intent_key: format!("intent-a64-{n}"),
            ..seed.clone()
        };
        rig.ledger.expect(&agent, &attempt, rig.pin());
        rig.ledger.started(&attempt.intent_key).await;
        rig.text.on_text(&agent, &attempt, &chunk).await;
        rig.text
            .on_tool_call(&agent, &attempt, tool("bash", "ls"))
            .await;
        attempts.push(attempt);
    }
    (rig, attempts)
}

#[tokio::test]
async fn tick_budget_a64() {
    let (rig, _) = a64_rig("tr-a64", 0).await;
    let tick = rig.ledger.tick().await;
    assert_eq!(tick.transactions, 1);
    assert_eq!(tick.writes.segments, ATTEMPTS * TICK_BYTES / SEGMENT_BYTES);
    assert_eq!(
        tick.writes.tools, 0,
        "tool rows wait behind a spent 64 KiB budget"
    );
    assert!(
        tick.in_tx <= TICK,
        "ledger work and savepoint flushes took {:?} at A={ATTEMPTS}",
        tick.in_tx
    );
    let next = rig.ledger.tick().await;
    assert_eq!((next.writes.segments, next.writes.tools), (0, ATTEMPTS));
}

#[tokio::test]
#[ignore = "wall-clock bound for a quiet machine in release: cargo test --release -- --ignored tick_wall_clock_a64"]
async fn tick_wall_clock_a64_distinct_threads_50k_rows() {
    let (rig, _) = a64_rig("tr-a64-wall", 50_000).await;
    let started = std::time::Instant::now();
    let tick = rig.ledger.tick().await;
    let elapsed = started.elapsed();
    eprintln!(
        "A={ATTEMPTS} R=50k: in_tx {:?}, whole tick {elapsed:?}",
        tick.in_tx
    );
    assert_eq!(tick.writes.segments, ATTEMPTS * TICK_BYTES / SEGMENT_BYTES);
    assert!(
        tick.in_tx.as_millis() <= 60,
        "regression guard (median 40 ms measured + 50%): ledger work and savepoint flushes took {:?} at R=50k",
        tick.in_tx
    );
    assert!(
        elapsed <= TICK,
        "tick took {elapsed:?} at A={ATTEMPTS}, R=50k, over one tick interval"
    );
}

fn usage_sample(intent: &str, output_tokens: u64) -> akort_daemon::mcp::advisories::UsageSample {
    akort_daemon::mcp::advisories::UsageSample {
        session: Some(akort_daemon::mcp::advisories::SampleSession {
            harness_key: "codex".into(),
            provider_key: "openai".into(),
            account_key: "acct-usage".into(),
            session_gen: 1,
        }),
        call: Some(akort_daemon::mcp::advisories::CallUsage {
            call_key: intent.into(),
            model_key: "gpt".into(),
            output_tokens,
            ..Default::default()
        }),
        ..Default::default()
    }
}

impl Rig {
    /// Delivers an attempt carrying one usage sample and a thread watermark, as codex reports them.
    async fn accounted(&self, intent: &str) -> TurnAttempt {
        self.daemon
            .host(|tx| {
                tx.internal()
                    .accounts
                    .entry("acct-usage".into())
                    .or_default();
                Ok(())
            })
            .await
            .expect("host")
            .expect("account");
        let attempt = self.started(intent).await;
        self.settle
            .on_attempt_usage(AGENT, &attempt, usage_sample(intent, 42))
            .await;
        self.settle
            .on_thread_watermark(AGENT, &attempt, "acct-usage", "thread-1", 42)
            .await;
        attempt
    }

    fn usage_rows(&self) -> Vec<(String, i64)> {
        let conn = rusqlite::Connection::open_with_flags(
            self.daemon.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open");
        let mut stmt = conn
            .prepare("SELECT event_id, call_ordinal FROM usage_calls WHERE agent_id = ?1 ORDER BY call_ordinal")
            .expect("prepare");
        stmt.query_map([AGENT], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }

    fn watermark(&self) -> u64 {
        self.ledger.committed_watermark("acct-usage", "thread-1")
    }
}

#[tokio::test]
async fn usage_commits_with_the_settle_without_any_separate_write() {
    let rig = rig("tr-usage-atomic");
    let attempt = rig.accounted("intent-usage").await;
    let mut ticket = rig.finish(&attempt).await;

    rig.ledger.tick().await;

    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.watermark(), 42);
    assert_eq!(
        rig.usage_rows().len(),
        1,
        "no UsageRecorder ran, yet usage landed with the watermark"
    );
    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let reopened = with_daemon(dir, daemon);
    assert_eq!((reopened.watermark(), reopened.usage_rows().len()), (42, 1));
}

#[tokio::test]
async fn rolled_back_tick_leaves_neither_usage_nor_watermark() {
    let rig = rig("tr-usage-rollback");
    let attempt = rig.accounted("intent-usage").await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_settles(true);

    assert_eq!(rig.ledger.tick().await.faults, ["intent-usage"]);
    assert_eq!(rig.watermark(), 0);
    assert!(rig.usage_rows().is_empty());

    rig.fail_settles(false);
    rig.ledger.tick().await;
    assert_eq!(ticket.try_settled(), Some(Settled::Settled));
    assert_eq!((rig.watermark(), rig.usage_rows().len()), (42, 1));
}

#[tokio::test]
async fn usage_recorder_leaves_attempt_keyed_samples_to_the_ledger() {
    let rig = rig("tr-usage-owner");
    let attempt = rig.accounted("intent-usage").await;
    let (done, mut landed) = tokio::sync::mpsc::unbounded_channel();
    let recorder = UsageRecorder::new(
        rig.daemon.clone(),
        Arc::new(
            akort_daemon::telemetry::UsageCallWriter::new(rig.daemon.clone()).with_completion(done),
        ),
    );
    recorder
        .on_attempt_usage(AGENT, &attempt, usage_sample("intent-usage", 42))
        .await;
    recorder.on_usage(AGENT, usage_sample("unkeyed", 1)).await;
    let written = landed.recv().await.expect("un-keyed write committed");

    let rows = rig.usage_rows();
    assert_eq!(
        rows.len(),
        1,
        "only the un-keyed sample is written asynchronously"
    );
    assert_eq!(rows[0].0, written);
}

#[tokio::test]
async fn an_attempt_lost_before_its_terminal_loses_its_usage_with_its_transcript() {
    let rig = rig("tr-usage-crash");
    let attempt = rig.accounted("intent-usage").await;
    rig.text.on_text(AGENT, &attempt, "in memory").await;

    let Rig { dir, daemon, .. } = rig;
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock());
    let reopened = with_daemon(dir, daemon);
    assert!(reopened.usage_rows().is_empty());
    assert_eq!(reopened.text(&attempt), "");
    assert_eq!(
        reopened.state(),
        (Some(v1::AgentState::Running), false),
        "the open attempt is L4b's boot recovery hold"
    );
}

impl Rig {
    /// The agent's own text for `attempt`'s turn, in ordinal order.
    fn text_of(&self, agent: &str, attempt: &TurnAttempt) -> String {
        let mut rows: Vec<(u64, String)> = agent_transcripts(&self.daemon)
            .into_iter()
            .filter(|item| item.turn_id == attempt.turn_id)
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(t)) if t.author_id == agent => {
                    Some((item.ordinal, t.text))
                }
                _ => None,
            })
            .collect();
        rows.sort();
        rows.into_iter().map(|(_, text)| text).collect()
    }

    async fn set_overlay(&self, on: bool) {
        self.daemon
            .host(move |tx| {
                let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
                agent.overlay = on.then(Default::default);
                tx.put(agent);
                Ok(())
            })
            .await
            .expect("host")
            .expect("overlay");
    }
}

#[tokio::test]
async fn another_agents_flush_failure_never_holds_a_healthy_batchmate() {
    let rig = rig("tr-suspect");
    let broken = rig.started("intent-broken").await;
    rig.text.on_text(AGENT, &broken, "broken tail").await;
    let mut broken_ticket = rig.finish(&broken).await;
    let healthy = rig
        .deliver_for(ids::AGENT_QUALITY, "intent-healthy-mate")
        .await;
    rig.ledger.started("intent-healthy-mate").await;
    TranscriptBridge::new(rig.ledger.clone())
        .on_text(ids::AGENT_QUALITY, &healthy, "healthy tail")
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_QUALITY, &healthy, TurnOutcome::Completed)
        .await;
    let mut healthy_ticket = rig.ledger.ticket("intent-healthy-mate").expect("ticket");
    rig.fail_settles(true);

    let mut finished = 0;
    for tick in 1..=20 {
        let report = rig.ledger.tick().await;
        assert!(
            report.transactions + usize::from(report.failed) <= 1,
            "tick {tick}"
        );
        finished += report.terminals.len();
        if finished == 2 {
            break;
        }
    }

    assert_eq!(
        healthy_ticket.try_settled(),
        Some(Settled::Settled),
        "cleared by settling alone"
    );
    assert_eq!(rig.text_of(ids::AGENT_QUALITY, &healthy), "healthy tail");
    assert_eq!(broken_ticket.try_settled(), Some(Settled::Held));
    assert!(matches!(
        rig.hold().map(|h| h.reason),
        Some(HoldReason::SettleFailed { .. })
    ));
}

#[tokio::test]
async fn transient_overlay_defers_the_hold_then_holds_with_all_evidence() {
    let rig = rig("tr-hold-transient");
    let attempt = rig.accounted("intent-poison").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_rows_of("intent-poison");
    rig.set_overlay(true).await;

    for _ in 0..POISON_AFTER + 1 {
        let deferred = rig.ledger.tick().await;
        assert_eq!((deferred.transactions, deferred.failed), (1, false));
        assert!(
            deferred.terminals.is_empty(),
            "same turn and pin: retried, not dropped"
        );
    }
    assert_eq!(ticket.try_settled(), None);
    rig.set_overlay(false).await;
    rig.ledger.tick().await;

    assert_eq!(ticket.try_settled(), Some(Settled::Held));
    let Some(HoldReason::SettleFailed {
        usage,
        truncated_bytes,
        truncated_rows,
        ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    assert_eq!(usage, vec![usage_sample("intent-poison", 42)]);
    assert_eq!((truncated_bytes, truncated_rows), TAIL);
}

#[tokio::test]
async fn superseded_poison_keeps_its_usage_drops_its_tail_and_writes_no_hold() {
    let rig = rig("tr-hold-superseded");
    let attempt = rig.accounted("intent-poison").await;
    rig.tail(&attempt).await;
    let mut ticket = rig.finish(&attempt).await;
    rig.fail_rows_of("intent-poison");
    rig.struck("intent-poison").await;
    rig.daemon
        .host(|tx| {
            tx.internal()
                .agents
                .get_mut(AGENT)
                .expect("meta")
                .turn_generation = 2;
            Ok(())
        })
        .await
        .expect("host")
        .expect("next turn");

    let report = rig.struck("intent-poison").await;

    assert_eq!(report.transactions, 1);
    assert_eq!(ticket.try_settled(), Some(Settled::Dropped));
    assert_eq!(rig.usage_rows().len(), 1, "consumed usage is persisted");
    assert_eq!(rig.watermark(), 0, "the watermark never advances past it");
    assert!(rig.hold().is_none());
    assert_eq!(
        rig.text(&attempt),
        "",
        "the tail is discarded like a stale settle's"
    );
    assert_eq!(rig.ledger.tick().await.transactions, 0);
}

#[tokio::test]
async fn an_attempt_s_event_failure_never_rolls_back_a_batchmate() {
    let rig = rig("tr-event-scoped");
    let broken = rig.started("intent-a").await;
    rig.text.on_text(AGENT, &broken, "a tail").await;
    let mut broken_ticket = rig.finish(&broken).await;
    let healthy = rig.deliver_for(ids::AGENT_QUALITY, "intent-b").await;
    rig.ledger.started("intent-b").await;
    rig.text
        .on_text(ids::AGENT_QUALITY, &healthy, "b tail")
        .await;
    rig.settle
        .on_turn_settled(ids::AGENT_QUALITY, &healthy, TurnOutcome::Completed)
        .await;
    let mut healthy_ticket = rig.ledger.ticket("intent-b").expect("ticket");
    rig.exec(
        "CREATE TRIGGER fail_a_event BEFORE INSERT ON event_log WHEN NEW.aggregate_kind = 'transcript' AND NEW.aggregate_id LIKE 'transcript-intent-a-%' BEGIN SELECT RAISE(ABORT, 'event'); END",
    );

    let report = rig.ledger.tick().await;

    assert_eq!((report.transactions, report.failed), (1, false));
    assert_eq!(report.faults, ["intent-a"], "A alone takes the strike");
    assert_eq!(
        report.terminals,
        [("intent-b".to_owned(), Settled::Settled)]
    );
    assert_eq!(healthy_ticket.try_settled(), Some(Settled::Settled));
    assert_eq!(rig.text_of(ids::AGENT_QUALITY, &healthy), "b tail");
    assert_eq!(broken_ticket.try_settled(), None);
    assert_eq!(rig.text(&broken), "");
}

#[tokio::test]
async fn persistent_output_failure_never_blocks_its_producer_and_holds_with_counts() {
    let rig = rig("tr-truncate");
    let attempt = rig.accounted("intent-stuck").await;
    let mut ticket = rig.ledger.ticket("intent-stuck").expect("ticket");
    rig.fail_rows_of("intent-stuck");
    let chunk = "x".repeat(TICK_BYTES);
    let chunks = 3 * ATTEMPT_CAP / TICK_BYTES;
    let (ledger, produced) = (rig.ledger.clone(), attempt.clone());
    let producer = tokio::spawn(async move {
        let text = TranscriptBridge::new(ledger.clone());
        for _ in 0..chunks {
            text.on_text(AGENT, &produced, &chunk).await;
        }
        SettlementBridge::new(ledger)
            .on_turn_settled(AGENT, &produced, TurnOutcome::Completed)
            .await;
    });

    for _ in 0..POISON_AFTER as usize + 2 {
        rig.ledger.tick().await;
        for _ in 0..chunks {
            tokio::task::yield_now().await;
        }
        if ticket.try_settled().is_some() {
            break;
        }
    }
    assert!(producer.is_finished(), "the producer was released");
    producer.await.expect("producer");
    if rig.hold().is_none() {
        rig.ledger.tick().await;
    }

    let Some(HoldReason::SettleFailed {
        usage,
        truncated_bytes,
        truncated_rows,
        ..
    }) = rig.hold().map(|h| h.reason)
    else {
        panic!("settle-failed hold");
    };
    let bytes = (chunks * TICK_BYTES) as u64;
    assert_eq!(
        (truncated_bytes, truncated_rows),
        (bytes, (bytes / SEGMENT_BYTES as u64) as u32)
    );
    assert_eq!(usage, vec![usage_sample("intent-stuck", 42)]);
    assert_eq!(rig.text(&attempt), "");
}

#[tokio::test]
async fn poisoning_and_quarantine_release_the_shared_budget() {
    const FILLERS: usize = 34;
    let rig = text_snapshot_rig("tr-budget").await;
    let filler = "f".repeat(ATTEMPT_CAP);
    for n in 0..FILLERS {
        let attempt = TurnAttempt {
            intent_key: format!("filler-{n}"),
            turn_id: "turn-filler".into(),
            turn_generation: 1,
        };
        rig.ledger.expect("agent-filler", &attempt, 1);
        rig.text.on_text("agent-filler", &attempt, &filler).await;
    }
    let left = 32 * 1024 * 1024 - FILLERS * ATTEMPT_CAP;
    let stuck = rig.started("intent-stuck").await;
    rig.text.on_text(AGENT, &stuck, &"s".repeat(left)).await;
    let mut stuck_ticket = rig.finish(&stuck).await;
    rig.fail_rows_of("intent-stuck");
    rig.hold_writes_fail(true);

    let healthy = rig.deliver_for(ids::AGENT_QUALITY, "intent-b").await;
    rig.ledger.started("intent-b").await;
    let (ledger, produced) = (rig.ledger.clone(), healthy.clone());
    let wanted = "b".repeat(left);
    let producer = tokio::spawn(async move {
        TranscriptBridge::new(ledger)
            .on_text(ids::AGENT_QUALITY, &produced, &wanted)
            .await;
    });
    tokio::task::yield_now().await;
    assert!(!producer.is_finished(), "the shared budget is full");

    for _ in 0..POISON_AFTER - 1 + HOLD_ATTEMPTS {
        rig.struck("intent-stuck").await;
        tokio::task::yield_now().await;
    }
    assert!(rig.ledger.quarantined(AGENT));
    assert_eq!(stuck_ticket.try_settled(), None);
    assert!(producer.is_finished(), "the released charge admitted it");
    producer.await.expect("producer");
    rig.ledger.tick().await;
    assert_eq!(rig.text_of(ids::AGENT_QUALITY, &healthy).len(), left);
}
