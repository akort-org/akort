//! Tests for strict-governance model verification and outage closing before output publication.

mod flush;

use super::*;
use crate::daemon::DaemonConfig;
use crate::fixture::ids;
use crate::mcp::advisories::CallUsage;

const AGENT: &str = ids::AGENT_MAP_VIEW;

struct Rig {
    dir: std::path::PathBuf,
    daemon: Arc<AkortDaemon>,
    ledger: TurnLedger,
    model: String,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn rig(name: &str) -> (Rig, TurnAttempt) {
    let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(crate::clock::ManualClock::new(
                crate::fixture::at(10, 50),
            )))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    let gov = daemon
        .host(|tx| {
            let meta = tx.internal().agents.get_mut(AGENT).expect("agent meta");
            meta.turn_id = "turn-strict".to_owned();
            meta.turn_generation = 1;
            meta.turn_settled = false;
            let mut row = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
            row.state = Some(v1::AgentState::Running as i32);
            tx.put(row);
            let pin = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
            let route = pin.route.clone().expect("route");
            Ok(DispatchedGovernance {
                policy: EffectivePolicy::default_for(&route.model_key),
                mission_id: crate::mission::mission_of_agent(tx.state(), AGENT).unwrap_or_default(),
                agent_id: AGENT.to_owned(),
                plan_node_id: None,
                role: "reviewer".into(),
                adapter_key: route.harness_key.clone(),
                route,
                account_id: pin.account_key,
                credential_epoch: None,
                endpoint_fingerprint: None,
                chain_entry: ChainEntry::Standard,
            })
        })
        .await
        .expect("host")
        .expect("running");
    let attempt = TurnAttempt {
        intent_key: format!("intent-{name}"),
        turn_id: "turn-strict".into(),
        turn_generation: 1,
    };
    let pin = daemon.active_turn(AGENT).expect("pinned agent").1;
    let ledger = TurnLedger::manual(daemon.clone());
    ledger.expect(AGENT, &attempt, pin);
    let model = gov.route.model_key.clone();
    ledger.record_dispatched_governance(&attempt.intent_key, gov);
    ledger.started(&attempt.intent_key).await;
    (
        Rig {
            dir,
            daemon,
            ledger,
            model,
        },
        attempt,
    )
}

impl Rig {
    fn rows(&self, attempt: &TurnAttempt) -> Vec<v1::TranscriptItem> {
        let thread = self
            .daemon
            .read(|s| s.tables.agents[AGENT].thread_id.clone());
        let mut rows = self.daemon.transcript_rows(&thread).expect("rows");
        rows.retain(|item| item.turn_id == attempt.turn_id);
        rows
    }

    fn text(&self, attempt: &TurnAttempt) -> String {
        self.rows(attempt)
            .into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
                _ => None,
            })
            .collect()
    }

    fn report(&self, attempt: &TurnAttempt, model: &str) {
        self.ledger.record_usage(
            AGENT,
            attempt,
            UsageSample {
                call: Some(CallUsage {
                    call_key: "call-1".into(),
                    model_key: model.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    }

    fn finish(&self, attempt: &TurnAttempt) -> SettleTicket {
        self.ledger.settled(AGENT, attempt, TurnOutcome::Completed);
        self.ledger.ticket(&attempt.intent_key).expect("tracked")
    }

    fn state(&self) -> Option<v1::AgentState> {
        self.daemon.read(|s| {
            s.get::<v1::Agent>(AGENT)
                .and_then(|agent| agent.state)
                .and_then(|raw| v1::AgentState::try_from(raw).ok())
        })
    }

    async fn guardrails(&self) -> i64 {
        self.daemon
            .query_ledger(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM guardrail_events WHERE kind = 'executed_model_mismatch'",
                    [],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("guardrail count")
    }

    async fn tool_outputs(&self) -> i64 {
        self.daemon
            .query_ledger(|conn| {
                conn.query_row("SELECT COUNT(*) FROM tool_outputs", [], |row| row.get(0))
                    .map_err(Into::into)
            })
            .await
            .expect("tool output count")
    }

    /// Ticks until the attempt settles, returning every report.
    async fn drain(&self, ticket: &mut SettleTicket) -> Vec<TickReport> {
        let mut reports = Vec::new();
        for _ in 0..DRAIN_TICKS * 4 {
            reports.push(self.ledger.tick().await);
            if !reports.last().expect("report").terminals.is_empty() {
                break;
            }
        }
        assert!(
            ticket.try_settled().is_some() || !reports.last().expect("report").terminals.is_empty()
        );
        reports
    }
}

fn big_text(bytes: usize) -> String {
    (0..bytes)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect()
}

#[tokio::test]
async fn f559_a_strict_turn_publishes_nothing_mid_turn_and_nothing_on_mismatch() {
    let (rig, attempt) = rig("strict-mid-turn").await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("untrusted".into()))
        .await;
    rig.ledger.push_output(AGENT, &attempt, tool()).await;
    let mid = rig.ledger.tick().await;
    assert_eq!(mid.transactions, 0, "a held strict turn plans nothing");
    assert!(rig.rows(&attempt).is_empty());
    rig.report(&attempt, "substituted-model");
    let mut ticket = rig.finish(&attempt);
    let done = rig.ledger.tick().await;
    assert_eq!(
        done.terminals,
        vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
    );
    assert_eq!(ticket.try_settled(), Some(Settled::MismatchBlocked));
    assert!(rig.rows(&attempt).is_empty(), "zero rows ever committed");
    assert_eq!(rig.guardrails().await, 1);
    assert_eq!(rig.state(), Some(v1::AgentState::Failed));
}

/// T23, the second half: a held strict turn keeps its results in the buffer, and a refused one leaves no trace of them.
#[tokio::test]
async fn a_refused_strict_turn_leaves_no_tool_output_and_a_verified_one_stores_it() {
    for (name, verified) in [("strict-tool-refused", false), ("strict-tool-ok", true)] {
        let (rig, attempt) = rig(name).await;
        rig.ledger.push_output(AGENT, &attempt, tool()).await;
        let result = Output::ToolResult {
            call_id: "call-1".into(),
            succeeded: true,
            output: "untrusted".into(),
        };
        rig.ledger.push_output(AGENT, &attempt, result).await;
        assert_eq!(rig.ledger.tick().await.transactions, 0);
        assert_eq!(rig.tool_outputs().await, 0, "held, not written");
        let model = match verified {
            true => rig.model.clone(),
            false => "substituted-model".into(),
        };
        rig.report(&attempt, &model);
        let mut ticket = rig.finish(&attempt);
        let reports = rig.drain(&mut ticket).await;
        let (settled, written) = match verified {
            true => (Settled::Settled, 1),
            false => (Settled::MismatchBlocked, 0),
        };
        assert_eq!(
            reports.last().expect("report").terminals,
            [(attempt.intent_key.clone(), settled)]
        );
        assert_eq!(rig.tool_outputs().await, written as i64);
        assert_eq!(rig.rows(&attempt).len(), written);
    }
}

#[tokio::test]
async fn f559_a_multi_slice_mismatch_is_blocked_on_the_first_slice() {
    let (rig, attempt) = rig("strict-multi-mismatch").await;
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text(big_text(3 * TICK_BYTES)))
        .await;
    for _ in 0..3 {
        rig.ledger.push_output(AGENT, &attempt, tool()).await;
    }
    rig.report(&attempt, "substituted-model");
    let mut ticket = rig.finish(&attempt);
    let first = rig.ledger.tick().await;
    assert_eq!(
        first.terminals,
        vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
    );
    assert_eq!(ticket.try_settled(), Some(Settled::MismatchBlocked));
    assert!(
        !rig.ledger.tracks(&attempt.intent_key),
        "no follow-up slice remains"
    );
    assert_eq!(rig.ledger.tick().await.transactions, 0);
    assert!(rig.rows(&attempt).is_empty());
    assert_eq!(rig.state(), Some(v1::AgentState::Failed));
}

#[tokio::test]
async fn f559_a_verified_multi_slice_turn_commits_every_slice_in_order() {
    let (rig, attempt) = rig("strict-multi-match").await;
    let text = big_text(3 * TICK_BYTES + 17);
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text(text.clone()))
        .await;
    rig.report(&attempt, &rig.model.clone());
    let mut ticket = rig.finish(&attempt);
    let reports = rig.drain(&mut ticket).await;
    assert!(reports.len() > 1, "the output spans several slices");
    assert_eq!(
        reports.last().expect("report").terminals,
        vec![(attempt.intent_key.clone(), Settled::Settled)]
    );
    assert_eq!(rig.text(&attempt), text, "every slice commits, in order");
    assert_eq!(rig.guardrails().await, 0);
}

#[tokio::test]
async fn f559_a_held_strict_turn_past_the_attempt_cap_never_blocks_its_producer() {
    for matches in [false, true] {
        let (rig, attempt) = rig(&format!("strict-overflow-{matches}")).await;
        let pushed = tokio::time::timeout(
            Duration::from_secs(30),
            rig.ledger.push_output(
                AGENT,
                &attempt,
                Output::Text(big_text(ATTEMPT_CAP + TICK_BYTES)),
            ),
        )
        .await;
        assert!(
            pushed.is_ok(),
            "push_output must not wait on a held strict turn"
        );
        rig.ledger.push_output(AGENT, &attempt, tool()).await;
        let model = if matches {
            rig.model.clone()
        } else {
            "substituted-model".into()
        };
        rig.report(&attempt, &model);
        let mut ticket = rig.finish(&attempt);
        let reports = rig.drain(&mut ticket).await;
        let settled = reports.last().expect("report").terminals.clone();
        if matches {
            assert_eq!(
                settled,
                vec![(attempt.intent_key.clone(), Settled::Settled)]
            );
            assert_eq!(
                rig.text(&attempt).len(),
                ATTEMPT_CAP,
                "the buffered prefix drains; the tail is only counted"
            );
        } else {
            assert_eq!(
                settled,
                vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
            );
            assert!(rig.rows(&attempt).is_empty());
        }
    }
}

/// The model check fails a strict turn that failed without a word, as it did before failures left a marker.
#[tokio::test]
async fn a_strict_turn_that_fails_silently_is_still_blocked_and_says_so() {
    let not_run = NotRun::SessionOver("claude");
    let ended = Ended::PermissionRequestLost("OpenCode");
    let mut variants = 0;
    for (name, outcome, expected) in [
        (
            "strict-failed",
            TurnOutcome::Failed("API Error: bad key sk-secret".into()),
            "Not answered: codex failed before it answered".to_owned(),
        ),
        (
            "strict-not-run",
            TurnOutcome::NotRun(not_run.clone()),
            format!("Not answered: {not_run}"),
        ),
        (
            "strict-ended",
            TurnOutcome::Ended(ended.clone()),
            ended.to_string(),
        ),
    ] {
        let (rig, attempt) = rig(name).await;
        rig.ledger.settled(AGENT, &attempt, outcome);
        let mut ticket = rig.ledger.ticket(&attempt.intent_key).expect("tracked");
        let reports = rig.drain(&mut ticket).await;
        assert_eq!(
            reports.last().expect("report").terminals,
            vec![(attempt.intent_key.clone(), Settled::MismatchBlocked)]
        );
        assert_eq!(rig.guardrails().await, 1);
        assert_eq!(rig.state(), Some(v1::AgentState::Failed));
        let rows = rig.rows(&attempt);
        assert!(!format!("{rows:?}").contains("sk-secret"), "{rows:?}");
        let labels: Vec<_> = rows
            .into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
                _ => None,
            })
            .collect();
        assert_eq!(labels, [expected]);
        variants += 1;
    }
    assert_eq!(variants, 3);
    println!("variants: {variants}");
}

/// A strict turn that streamed output, then closed on an outage after reporting `model` (or nothing).
async fn outage_after(
    name: &str,
    model: Option<&str>,
) -> (
    Rig,
    TurnAttempt,
    Settled,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let (rig, attempt) = rig(name).await;
    let closes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = closes.clone();
    rig.ledger.set_outage_terminal(Arc::new(move |_, _| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }));
    rig.ledger
        .push_output(AGENT, &attempt, Output::Text("partial".into()))
        .await;
    rig.ledger.push_output(AGENT, &attempt, tool()).await;
    if let Some(model) = model {
        rig.report(&attempt, model);
    }
    rig.ledger.record_provider_signal(
        AGENT,
        &attempt,
        ProviderSignal {
            network_failure: true,
            ..Default::default()
        },
    );
    let mut ticket = rig.finish(&attempt);
    let reports = rig.drain(&mut ticket).await;
    let terminals = reports.last().expect("report").terminals.clone();
    assert_eq!(terminals.len(), 1);
    assert!(!rig.ledger.tracks(&attempt.intent_key), "no buffer remains");
    let settled = terminals[0].1;
    (rig, attempt, settled, closes)
}

#[tokio::test]
async fn f564_an_outage_never_hides_a_strict_model_substitution() {
    let (rig, attempt, settled, closes) =
        outage_after("strict-outage-mismatch", Some("substituted-model")).await;
    assert_eq!(settled, Settled::MismatchBlocked);
    assert!(rig.rows(&attempt).is_empty(), "zero rows ever committed");
    assert_eq!(rig.guardrails().await, 1);
    assert_eq!(rig.state(), Some(v1::AgentState::Failed));
    assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn f564_a_strict_outage_without_model_evidence_closes_unwritten() {
    let (rig, attempt, settled, closes) = outage_after("strict-outage-missing", None).await;
    assert_eq!(settled, Settled::OutageClosed);
    assert!(
        rig.rows(&attempt).is_empty(),
        "unverified output never published"
    );
    assert_eq!(rig.guardrails().await, 0);
    assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn f564_a_verified_strict_outage_writes_its_output_and_closes() {
    let model = rig("strict-outage-model").await.0.model.clone();
    let (rig, attempt, settled, closes) = outage_after("strict-outage-match", Some(&model)).await;
    assert_eq!(settled, Settled::OutageClosed);
    assert_eq!(rig.text(&attempt), "partial");
    assert_eq!(rig.rows(&attempt).len(), 2, "the text and tool rows commit");
    assert_eq!(rig.guardrails().await, 0);
    assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
}
