use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common;
use akort_daemon_harness::settle::{
    DRAIN_TICKS, SettleTicket, SettlementBridge, TickReport, TurnLedger,
};
use akort_daemon_harness::transcript::TranscriptBridge;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use akort_providers::pool::{ToolCallEvent, TurnAttempt, TurnObserver, TurnOutcome};
use common::*;

mod holds;
mod load;
mod ticks;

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

/// A new call each time: a repeated id would be a replay, which writes nothing.
fn tool(name: &str, arguments: &str) -> ToolCallEvent {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    ToolCallEvent {
        id: format!("call-{}", CALLS.fetch_add(1, Ordering::Relaxed)),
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

    fn hold(&self) -> Option<akort_daemon_kernel::state::AgentHold> {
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

    /// The hold's own savepoint succeeds, then COMMIT fails on a deferred foreign key, rolling back the whole tx.
    fn commit_after_hold_fails(&self, fail: bool) {
        self.exec_on_snapshot(if fail {
            "CREATE TRIGGER fail_after_hold_insert AFTER INSERT ON state_snapshots WHEN NEW.body LIKE '%SettleFailed%' BEGIN \
             INSERT OR IGNORE INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor) \
             VALUES ('__fail_after_hold__', 'obs', 'fail', 0, 0, 0); END; \
             CREATE TRIGGER fail_after_hold_update AFTER UPDATE ON state_snapshots WHEN NEW.body LIKE '%SettleFailed%' BEGIN \
             INSERT OR IGNORE INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor) \
             VALUES ('__fail_after_hold__', 'obs', 'fail', 0, 0, 0); END;"
        } else {
            "DROP TRIGGER fail_after_hold_insert; DROP TRIGGER fail_after_hold_update;"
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
