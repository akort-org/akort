//! Hook H1 end to end: a real local-v1 adapter turn feeds `usage_calls`; no usage sample arms a rotation until Wave 4.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_daemon_harness::adapters::LocalOpenAiV1;
use akort_daemon_harness::adapters::local_v1::LocalV1Config;
use akort_daemon_harness::observers::{AdvisoryBridge, UsageRecorder};
use akort_daemon_harness::settle::{FanOut, SettlementBridge, TurnLedger};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::session::{
    Prepared, ProviderSignal, SessionBinding, SessionKey, SessionLaunch,
};
use akort_daemon_kernel::state::AgentMeta;
use akort_daemon_kernel::usage::{CommandSample, UsageSample};
use akort_daemon_mcp::mcp::advisories::AdvisoryTracker;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_supervisor::rotation_sink::RotationSink;
use akort_proto::v1;
use akort_providers::pool::{
    LaunchSpec, RuntimeAdapter, TurnAttempt, TurnObserver, TurnOutcome, TurnRequest,
};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::post;
use common::{TestDir, clock, open_plain};
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::mpsc;

const MISSION: &str = "mission-hooks";
const LEAD: &str = "agent-hooks-lead";
const LIVE_GEN: i64 = 2;

fn key() -> SessionKey {
    SessionKey {
        agent_id: LEAD.into(),
        harness_key: "local-v1".into(),
        provider_key: "local".into(),
        account_key: "acct-hooks".into(),
    }
}

/// Reports each settled turn id, so the test waits on the adapter instead of sleeping.
struct Settled(mpsc::UnboundedSender<String>);

impl TurnObserver for Settled {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        assert_eq!(outcome, TurnOutcome::Completed);
        let _ = self.0.send(attempt.turn_id.clone());
        Box::pin(async {})
    }
}

/// Records the seam events; leaves `on_attempt_usage` at its default so the forward to `on_usage` is observable.
#[derive(Default)]
struct Seam {
    usage: Mutex<Vec<UsageSample>>,
    errors: Mutex<Vec<(String, String)>>,
}

impl TurnObserver for Seam {
    fn on_usage<'a>(&'a self, _: &'a str, sample: UsageSample) -> Io<'a, ()> {
        self.usage.lock().push(sample);
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        self.errors.lock().push((
            format!("{agent_id}/{}", attempt.intent_key),
            signal.reason_code,
        ));
        Box::pin(async {})
    }
}

/// Overrides `on_attempt_usage` and records exactly what it receives; plain `on_usage` is recorded apart.
#[derive(Default)]
struct AttemptSeam {
    attempt_usage: Mutex<Vec<(String, TurnAttempt, UsageSample)>>,
    plain_usage: Mutex<Vec<UsageSample>>,
}

impl TurnObserver for AttemptSeam {
    fn on_usage<'a>(&'a self, _: &'a str, sample: UsageSample) -> Io<'a, ()> {
        self.plain_usage.lock().push(sample);
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        self.attempt_usage
            .lock()
            .push((agent_id.to_owned(), attempt.clone(), sample));
        Box::pin(async {})
    }
}

#[tokio::test]
async fn fan_out_forwards_attempt_usage_and_provider_errors_to_every_observer() {
    let (first, second) = (Arc::new(Seam::default()), Arc::new(Seam::default()));
    let attempt_aware = Arc::new(AttemptSeam::default());
    let fan_out = FanOut(vec![first.clone(), attempt_aware.clone(), second.clone()]);
    let attempt = TurnAttempt {
        intent_key: "intent-seam".into(),
        turn_id: "turn-seam".into(),
        turn_generation: 1,
    };
    let sample = UsageSample {
        context_tokens: 4_321,
        cumulative_input_tokens: 8_765,
        ..UsageSample::default()
    };
    fan_out
        .on_attempt_usage(LEAD, &attempt, sample.clone())
        .await;
    assert_eq!(
        *attempt_aware.attempt_usage.lock(),
        [(LEAD.to_owned(), attempt.clone(), sample.clone())],
        "an overriding observer receives the exact agent, attempt and sample"
    );
    assert!(
        attempt_aware.plain_usage.lock().is_empty(),
        "an override is not routed through on_usage"
    );
    fan_out
        .on_provider_error(
            LEAD,
            &attempt,
            ProviderSignal {
                reason_code: "overloaded".into(),
                ..ProviderSignal::default()
            },
        )
        .await;
    for seam in [first, second] {
        assert_eq!(
            *seam.usage.lock(),
            std::slice::from_ref(&sample),
            "the default on_attempt_usage forwards the sample to on_usage"
        );
        assert_eq!(
            *seam.errors.lock(),
            [(format!("{LEAD}/intent-seam"), "overloaded".to_owned())]
        );
    }
}

/// One scripted `(prompt_tokens, completion_tokens)` completion per request.
type Script = Arc<Mutex<VecDeque<(u64, u64)>>>;

async fn completions(State(script): State<Script>) -> Response {
    let (prompt, completion) = script.lock().pop_front().expect("scripted turn");
    let body = [
        json!({"model":"test-model","choices":[{"index":0,"delta":{"content":"ok"}}]}),
        json!({"model":"test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"model":"test-model","choices":[],"usage":{"prompt_tokens":prompt,"completion_tokens":completion,"prompt_tokens_details":{"cached_tokens":prompt / 4}}}),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .chain(["data: [DONE]\n\n".to_owned()])
    .collect::<String>();
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(body))
        .unwrap()
}

async fn serve(script: Vec<(u64, u64)>) -> String {
    let app = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(Arc::new(Mutex::new(VecDeque::from(script))));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base_url
}

/// A running lead in a mission, pinned to local-v1, whose live `session_handles` row is at `LIVE_GEN`.
async fn seed(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                ..Default::default()
            });
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", LEAD, 1)),
                parent_id: Some("agent-hooks-root".into()),
                thread_id: "thread-hooks-lead".into(),
                role_key: "lead".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            tx.internal().agents.insert(
                LEAD.into(),
                AgentMeta {
                    mission_id: MISSION.into(),
                    turn_id: "turn-hooks".into(),
                    turn_generation: 1,
                    ..Default::default()
                },
            );
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", LEAD, 1)),
                agent_id: LEAD.into(),
                route: Some(v1::RouteTarget {
                    harness_key: "local-v1".into(),
                    model_key: "test-model".into(),
                    ..Default::default()
                }),
                account_key: "acct-hooks".into(),
                generation: 1,
                ..Default::default()
            });
            let key = key();
            tx.sql
                .execute(
                    "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
                     VALUES (?1, ?2, ?3, ?4, 'warm', ?5)",
                    rusqlite::params![key.agent_id, key.harness_key, key.provider_key, key.account_key, LIVE_GEN],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
}

struct Rig {
    _dir: TestDir,
    daemon: Arc<AkortDaemon>,
    adapter: LocalOpenAiV1,
    ledger: Arc<TurnLedger>,
    settled: mpsc::UnboundedReceiver<String>,
    turns: u32,
}

impl Rig {
    /// The production observer chain from `akortd`: advisories, the turn ledger owning attempt usage, and the quota recorder.
    async fn new(script: Vec<(u64, u64)>) -> Self {
        let dir = TestDir::new("hooks-usage");
        let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
        seed(&daemon).await;
        let tracker = Arc::new(AdvisoryTracker::new());
        tracker.set_context_sink(Arc::new(RotationSink::new(daemon.clone())));
        let (tx, settled) = mpsc::unbounded_channel();
        let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
        let observer = FanOut(vec![
            Arc::new(AdvisoryBridge::new(daemon.clone(), tracker)),
            Arc::new(SettlementBridge::new(ledger.clone())),
            Arc::new(UsageRecorder::new(daemon.clone())),
            Arc::new(Settled(tx)),
        ]);
        let adapter = LocalOpenAiV1::new(LocalV1Config {
            base_url: Some(serve(script).await),
            model: "test-model".into(),
            request_timeout: Duration::from_secs(10),
            ..LocalV1Config::default()
        })
        .with_observer(Arc::new(observer));
        Self {
            _dir: dir,
            daemon,
            adapter,
            ledger,
            settled,
            turns: 0,
        }
    }

    async fn launch(&self, session_gen: i64) -> SessionLaunch {
        let binding = SessionBinding {
            session_gen,
            ..SessionBinding::fresh(Prepared::default())
        };
        self.adapter
            .spawn(&key(), &LaunchSpec::default(), &binding)
            .await
            .expect("spawn")
    }

    /// Delivers one turn on `launch`, waits until the adapter settled it, then ticks the ledger that commits its usage call.
    async fn turn(&mut self, launch: &SessionLaunch) {
        self.turns += 1;
        let turn_id = format!("turn-{}", self.turns);
        let attempt = TurnAttempt {
            intent_key: format!("intent-{}", self.turns),
            turn_id: turn_id.clone(),
            turn_generation: 1,
        };
        self.ledger.expect(LEAD, &attempt, 1);
        self.ledger.started(&attempt.intent_key).await;
        let request = TurnRequest {
            attempt: attempt.clone(),
            thread_id: "thread-hooks-lead".into(),
            text: "go".into(),
            replay: None,
        };
        self.adapter
            .deliver_turn(launch, &request)
            .await
            .expect("deliver");
        assert_eq!(self.settled.recv().await.as_deref(), Some(turn_id.as_str()));
        let ticket = self.ledger.ticket(&attempt.intent_key).expect("in ledger");
        self.ledger.tick().await;
        ticket.wait().await.expect("settled in this tick");
    }

    fn rotation(&self) -> Option<akort_daemon_kernel::state::RotationIntent> {
        self.daemon.read(|s| {
            s.internal
                .agents
                .get(LEAD)
                .and_then(|meta| meta.rotation.clone())
        })
    }

    async fn usage_rows(&self) -> Vec<UsageRow> {
        self.daemon
            .query_ledger(|sql| {
                let mut stmt = sql.prepare(
                    "SELECT event_id, mission_id, role_key, is_coordinator, parent_agent_id, account_key,
                            harness_key, model_key, call_ordinal, uncached_in_tokens, cached_read_tokens, output_tokens
                     FROM usage_calls WHERE agent_id = ?1 ORDER BY call_ordinal",
                )?;
                let rows = stmt.query_map([LEAD], |row| {
                    Ok(UsageRow {
                        event_id: row.get(0)?,
                        mission_id: row.get(1)?,
                        role_key: row.get(2)?,
                        is_coordinator: row.get(3)?,
                        parent_agent_id: row.get(4)?,
                        account_key: row.get(5)?,
                        harness_key: row.get(6)?,
                        model_key: row.get(7)?,
                        call_ordinal: row.get(8)?,
                        tokens: (row.get(9)?, row.get(10)?, row.get(11)?),
                    })
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
            .expect("query usage_calls")
    }
}

#[derive(Debug)]
struct UsageRow {
    event_id: String,
    mission_id: String,
    role_key: String,
    is_coordinator: bool,
    parent_agent_id: Option<String>,
    account_key: String,
    harness_key: String,
    model_key: String,
    call_ordinal: i64,
    tokens: (i64, i64, i64),
}

#[tokio::test]
async fn turn_usage_records_a_usage_call_with_identity_and_ordinal() {
    let mut rig = Rig::new(vec![(1_000, 40), (2_000, 60)]).await;
    let launch = rig.launch(LIVE_GEN).await;
    rig.turn(&launch).await;
    rig.turn(&launch).await;

    let rows = rig.usage_rows().await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (row, ordinal) in rows.iter().zip(1..) {
        assert_eq!(row.call_ordinal, ordinal);
        assert_eq!(
            (
                row.mission_id.as_str(),
                row.role_key.as_str(),
                row.is_coordinator,
                row.parent_agent_id.as_deref()
            ),
            (MISSION, "lead", true, Some("agent-hooks-root")),
            "mission, role and parent come from daemon state"
        );
        assert_eq!(
            (
                row.harness_key.as_str(),
                row.account_key.as_str(),
                row.model_key.as_str()
            ),
            ("local-v1", "acct-hooks", "test-model"),
            "harness and account come from the session, model from what the server reported (F560)"
        );
    }
    assert_eq!(rows[0].tokens, (750, 250, 40), "uncached, cached, output");
    assert_eq!(rows[1].tokens, (1_500, 500, 60));
    assert_ne!(rows[0].event_id, rows[1].event_id);

    let projected = rig.daemon.read(|s| {
        s.rows::<v1::UsageSample>()
            .values()
            .filter(|sample| sample.agent_id == LEAD)
            .map(|sample| {
                (
                    sample.event_id.clone(),
                    sample.input_tokens,
                    sample.cached_tokens,
                    sample.output_tokens,
                    sample.is_coordinator,
                )
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        projected.len(),
        2,
        "every call feeds the Usage card: {projected:?}"
    );
    assert!(projected.contains(&(rows[0].event_id.clone(), 750, 250, 40, true)));
    assert!(
        rig.rotation().is_none(),
        "usage below the cap arms no rotation"
    );
}

#[tokio::test]
async fn a_live_session_sample_above_the_cap_arms_no_rotation() {
    let mut rig = Rig::new(vec![(230_000, 100)]).await;
    let launch = rig.launch(LIVE_GEN).await;
    rig.turn(&launch).await;
    assert!(
        rig.rotation().is_none(),
        "rotation arming is Wave 4: the sink only persists tokens and advises"
    );
    assert_eq!(rig.usage_rows().await.len(), 1);
}

#[tokio::test]
async fn usage_ordinals_stay_monotonic_across_sessions_and_nothing_arms() {
    let mut rig = Rig::new(vec![(230_000, 100), (230_000, 100)]).await;
    let stale = rig.launch(LIVE_GEN - 1).await;
    rig.turn(&stale).await;
    let rows = rig.usage_rows().await;
    assert_eq!(
        rows.len(),
        1,
        "the stale call is still real usage: {rows:?}"
    );

    let live = rig.launch(LIVE_GEN).await;
    rig.turn(&live).await;
    assert!(rig.rotation().is_none());
    let ordinals: Vec<_> = rig
        .usage_rows()
        .await
        .iter()
        .map(|row| row.call_ordinal)
        .collect();
    assert_eq!(ordinals, [1, 2], "ordinals stay monotonic across sessions");
}
