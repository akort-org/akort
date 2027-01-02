//! A Send whose CLI cannot launch, or dies before it takes the turn, says why once and leaves the thread usable.

use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_harness::settle::{Settled, SettlementBridge};
use akort_daemon_harness::transcript::TranscriptBridge;
use akort_daemon_kernel::session::{
    Ended, HandleState, NotRun, PoolError, SessionKey, StrayProcess,
};
use akort_daemon_mission::harness::session_store as store;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use akort_providers::pool::{FakeCall, TurnAttempt, TurnObserver, TurnOutcome};
use parking_lot::Mutex;

use super::chat_ux_trio_r2_recheck::Rig;
use super::send_auto_pin::{Thread, connect_only, create, markers, send};
use crate::common::{self, TestDir, assert_accepted, clock, entity, meta, owner};

/// Stands for whatever a provider or program may have written.
const SECRET: &str = "sk-secret";

fn cause() -> NotRun {
    NotRun::Program {
        adapter: "claude",
        program: "/x/claude".into(),
        exit_code: 127,
    }
}

fn over() -> NotRun {
    NotRun::SessionOver("claude")
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    /// Asserts one WARN names the agent, its harness and `cause`.
    fn assert_warned(&self, agent: &str, cause: &str) {
        let text = String::from_utf8(self.0.lock().clone()).unwrap();
        let named = |line: &str| {
            line.contains("WARN")
                && line.contains(&format!("agent_id={agent}"))
                && line.contains("harness=claude")
                && line.contains(cause)
        };
        assert!(text.lines().any(named), "{text}");
        assert!(!text.contains(SECRET), "{text}");
    }
}

async fn claude_thread(d: &Arc<AkortDaemon>) -> Thread {
    connect_only(d, &[ids::HARNESS_CLAUDE]).await;
    create(d).await
}

/// Several worker passes, so a retry loop or a repeated marker shows.
async fn passes(rig: &Rig) {
    for _ in 0..6 {
        rig.0
            .drain_agent_outbox_gated(&rig.4, rig.2.clone())
            .await
            .unwrap();
        rig.2.join_resumes().await;
    }
}

fn spawns(rig: &Rig) -> usize {
    let launched = |call: &FakeCall| matches!(call, FakeCall::Spawn(_) | FakeCall::Resume { .. });
    rig.1.calls().iter().filter(|call| launched(call)).count()
}

async fn session_of(d: &AkortDaemon, thread: &Thread) -> store::SessionHandle {
    let agent = thread.agent.clone();
    d.host(move |tx| Ok(store::list_for_agent(tx.sql, &agent).unwrap()))
        .await
        .unwrap()
        .unwrap()
        .pop()
        .expect("a session")
}

async fn open_sends(d: &AkortDaemon, thread: &Thread) -> i64 {
    let agent = thread.agent.clone();
    d.host(move |tx| {
        Ok(tx
            .sql()
            .query_row(
                "SELECT count(*) FROM outbox WHERE kind = 'send_agent' AND target_id = ?1 AND state != 'done'",
                [agent],
                |row| row.get(0),
            )
            .unwrap())
    })
    .await
    .unwrap()
    .unwrap()
}

/// A second Send is delivered and adds no marker.
async fn assert_usable(d: &AkortDaemon, rig: &Rig, thread: &Thread) {
    let (before, delivered) = (markers(d, &thread.thread), rig.1.delivered_turns().len());
    assert_accepted(&send(d, thread, None, false).await);
    rig.drain().await;
    assert_eq!(rig.1.delivered_turns().len(), delivered + 1);
    assert_eq!(markers(d, &thread.thread), before);
}

#[tokio::test]
async fn a_launch_that_never_ran_ends_the_send_with_one_marker() {
    let dir = TestDir::new("failed-launch-never-ran");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    let (log, _guard) = Log::start();
    rig.1.fail_next_launch(PoolError::NeverRan(cause()));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    assert_eq!(
        markers(&d, &thread.thread),
        [format!("Not delivered: {}", cause())]
    );
    assert_eq!((spawns(&rig), open_sends(&d, &thread).await), (1, 0));
    log.assert_warned(&thread.agent, &cause().to_string());
    assert_usable(&d, &rig, &thread).await;
}

#[tokio::test]
async fn a_launch_that_may_have_started_stays_held_and_says_so_once() {
    let dir = TestDir::new("failed-launch-held");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    let (log, _guard) = Log::start();
    rig.1
        .fail_next_launch(PoolError::Launch(format!("HTTP 500: {SECRET}")));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    let labels = markers(&d, &thread.thread);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].starts_with("Not delivered yet: "), "{labels:?}");
    assert!(labels[0].contains("claude failed to launch"), "{labels:?}");
    assert!(!labels[0].contains(SECRET), "{labels:?}");
    let held = session_of(&d, &thread).await.state;
    assert_eq!(held, HandleState::RecoveryHold);
    assert_eq!((spawns(&rig), open_sends(&d, &thread).await), (1, 1));
    log.assert_warned(&thread.agent, "claude failed to launch");
}

/// A host that never got ready and could not be proven gone: one hold, no second host, the Send still waiting.
#[tokio::test]
async fn a_host_that_may_still_run_is_never_joined_by_a_second() {
    let dir = TestDir::new("failed-launch-stray");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    rig.1
        .fail_next_prepare(PoolError::MayStillRun(Some(StrayProcess {
            pid: 4242,
            start_identity: "boot:1".into(),
        })));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    let labels = markers(&d, &thread.thread);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].starts_with("Not delivered yet: "), "{labels:?}");
    let held = session_of(&d, &thread).await.state;
    assert_eq!(held, HandleState::RecoveryHold);
    assert_eq!((rig.1.prepares(), spawns(&rig)), (1, 0));
    assert_eq!(open_sends(&d, &thread).await, 1);
}

#[tokio::test]
async fn a_providers_own_words_never_reach_the_thread() {
    let dir = TestDir::new("failed-launch-rejected");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    let rejected = format!("prompt: HTTP 400: {SECRET}");
    rig.1.fail_next_delivery(PoolError::TurnRejected(rejected));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;
    assert_eq!(
        markers(&d, &thread.thread),
        ["Not delivered: the provider refused the message"]
    );
}

#[tokio::test]
async fn a_refusal_whose_session_is_held_never_ends_the_send() {
    let dir = TestDir::new("failed-launch-mismatch");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    rig.1
        .fail_next_launch(PoolError::BindingMismatch("another host answered".into()));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    let labels = markers(&d, &thread.thread);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].starts_with("Not delivered yet: "), "{labels:?}");
    assert_eq!((spawns(&rig), open_sends(&d, &thread).await), (1, 1));
}

#[tokio::test]
async fn a_host_that_keeps_failing_to_start_ends_the_send_after_the_window() {
    let dir = TestDir::new("failed-launch-window");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::with(&d, |hibernator| {
        hibernator.with_launch_retry_window(Duration::from_millis(50))
    });
    let cause = format!("codex app-server not ready: {SECRET}");
    rig.1.fail_next_prepare(PoolError::Launch(cause.clone()));
    assert_accepted(&send(&d, &thread, None, false).await);
    rig.0
        .drain_agent_outbox_gated(&rig.4, rig.2.clone())
        .await
        .unwrap();
    assert!(markers(&d, &thread.thread).is_empty(), "still retried");

    tokio::time::sleep(Duration::from_millis(60)).await;
    rig.1.fail_next_prepare(PoolError::Launch(cause));
    passes(&rig).await;
    assert_eq!(
        markers(&d, &thread.thread),
        [format!(
            "Not delivered: {}",
            NotRun::KeptFailing("claude".into())
        )]
    );
    assert_eq!(open_sends(&d, &thread).await, 0);
    assert_usable(&d, &rig, &thread).await;
}

#[tokio::test]
async fn a_cli_that_died_before_it_took_the_turn_ends_the_send_with_one_marker() {
    let dir = TestDir::new("failed-launch-died");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    let (log, _guard) = Log::start();
    rig.1.fail_next_delivery(PoolError::NeverRan(cause()));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    assert_eq!(
        markers(&d, &thread.thread),
        [format!("Not delivered: {}", cause())]
    );
    let session = session_of(&d, &thread).await;
    assert_eq!(session.state, HandleState::Hibernated);
    assert_eq!(session.external_session_id, None, "never resumed natively");
    assert_eq!((spawns(&rig), open_sends(&d, &thread).await), (1, 0));
    log.assert_warned(&thread.agent, &cause().to_string());
    assert_usable(&d, &rig, &thread).await;
}

#[tokio::test]
async fn a_warm_session_found_over_is_relaunched_once_for_the_send() {
    let dir = TestDir::new("failed-launch-warm");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    assert_usable(&d, &rig, &thread).await;
    rig.settle(&thread.agent).await;

    rig.1.fail_next_delivery(PoolError::NeverRan(over()));
    assert_accepted(&send(&d, &thread, None, false).await);
    rig.drain().await;
    assert_eq!((spawns(&rig), rig.1.delivered_turns().len()), (2, 2));
    assert!(markers(&d, &thread.thread).is_empty());
    rig.settle(&thread.agent).await;

    let ends = || rig.1.fail_next_delivery(PoolError::NeverRan(over()));
    ends();
    assert_accepted(&send(&d, &thread, None, false).await);
    for _ in 0..8 {
        rig.0
            .drain_agent_outbox_gated(&rig.4, rig.2.clone())
            .await
            .unwrap();
        rig.2.join_resumes().await;
        ends();
    }
    assert_eq!(
        markers(&d, &thread.thread),
        [format!("Not delivered: {}", over())]
    );
    assert_eq!(spawns(&rig), 3, "relaunched once, then given up");
}

#[tokio::test]
async fn a_turn_whose_runtime_died_without_a_word_is_marked_unanswered_once() {
    let failed = TurnOutcome::Failed(format!("claude exited: {SECRET}"));
    unanswered("died", failed, "claude failed before it answered").await;
}

#[tokio::test]
async fn a_turn_whose_program_never_started_says_so_once() {
    let why = cause();
    unanswered(
        "not-run",
        TurnOutcome::NotRun(why.clone()),
        &why.to_string(),
    )
    .await;
}

/// Nothing of the sentence comes from a provider: [`Ended`] has no place for it.
#[tokio::test]
async fn a_turn_that_akort_ended_says_why_once_after_the_agents_words_and_after_a_restart() {
    let mut variants = 0;
    for program in ["Claude Code", "OpenCode"] {
        let dir = TestDir::new("failed-launch-ended");
        let d = common::open_seeded(&dir, clock());
        let thread = claude_thread(&d).await;
        let rig = Rig::new(&d);
        assert_usable(&d, &rig, &thread).await;
        let attempt = open_attempt(&d, &thread);
        let ticket = rig.3.ticket(&attempt.intent_key).unwrap();
        TranscriptBridge::new(rig.3.clone())
            .on_text(&thread.agent, &attempt, "half an answer")
            .await;
        let why = Ended::PermissionRequestLost(program);
        let bridge = SettlementBridge::new(rig.3.clone());
        let ends = |outcome| bridge.on_turn_settled(&thread.agent, &attempt, outcome);
        ends(TurnOutcome::Ended(why.clone())).await;
        // The provider ends it at the same moment, before the first end is written.
        ends(TurnOutcome::Cancelled).await;
        assert_eq!(ticket.wait().await, Some(Settled::Settled));
        ends(TurnOutcome::Ended(why.clone())).await;
        let sentence = why.to_string();
        assert!(sentence.contains(program) && !sentence.contains("Not answered"));
        let said = || words(&d, &thread.thread);
        assert!(
            said().ends_with(&["half an answer".to_owned(), sentence.clone()]),
            "{:?}",
            said()
        );
        assert_usable(&d, &rig, &thread).await;
        rig.settle(&thread.agent).await;
        assert_eq!(markers(&d, &thread.thread), std::slice::from_ref(&sentence));

        drop((bridge, rig));
        common::shutdown(d);
        let d = common::open_seeded(&dir, clock());
        assert_eq!(markers(&d, &thread.thread), [sentence], "after a restart");
        common::shutdown(d);
        variants += 1;
    }
    assert_eq!(variants, 2);
    println!("variants: {variants}");
}

#[tokio::test]
async fn a_turn_the_person_stopped_never_says_that_akort_ended_it() {
    let dir = TestDir::new("failed-launch-stopped");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    assert_usable(&d, &rig, &thread).await;
    let attempt = open_attempt(&d, &thread);
    let ticket = rig.3.ticket(&attempt.intent_key).unwrap();
    let stop = v1::StopAgentRequest {
        meta: meta(entity(&thread.agent), 0),
        turn_id: String::new(),
    };
    assert_accepted(&d.submit(&owner(), stop).await.unwrap());
    let why = Ended::PermissionRequestLost("OpenCode");
    SettlementBridge::new(rig.3.clone())
        .on_turn_settled(&thread.agent, &attempt, TurnOutcome::Ended(why.clone()))
        .await;
    assert_eq!(ticket.wait().await, Some(Settled::Dropped));
    assert!(!words(&d, &thread.thread).contains(&why.to_string()));
}

/// Every text and every marker of the thread, in order.
fn words(d: &AkortDaemon, thread: &str) -> Vec<String> {
    let rows = d.transcript_rows(thread).expect("rows");
    let words = rows.into_iter().filter_map(|item| match item.body {
        Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
        Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
        _ => None,
    });
    words.collect()
}

fn open_attempt(d: &AkortDaemon, thread: &Thread) -> TurnAttempt {
    let active = d.read(|s| {
        let meta = &s.internal.agents[&thread.agent];
        meta.active_attempt.clone().expect("an open turn")
    });
    TurnAttempt {
        intent_key: active.intent_key,
        turn_id: active.turn_id,
        turn_generation: active.turn_generation,
    }
}

async fn unanswered(name: &str, outcome: TurnOutcome, reason: &str) {
    let dir = TestDir::new(&format!("failed-launch-{name}"));
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    assert_usable(&d, &rig, &thread).await;
    let attempt = open_attempt(&d, &thread);
    let ticket = rig.3.ticket(&attempt.intent_key).unwrap();
    SettlementBridge::new(rig.3.clone())
        .on_turn_settled(&thread.agent, &attempt, outcome)
        .await;
    assert_eq!(ticket.wait().await, Some(Settled::Settled));

    assert_eq!(
        markers(&d, &thread.thread),
        [format!("Not answered: {reason}")]
    );
    let state = d.read(|s| s.get::<v1::Agent>(&thread.agent).unwrap().state);
    assert_eq!(state, Some(v1::AgentState::Waiting as i32));
    assert_usable(&d, &rig, &thread).await;
}

#[tokio::test]
async fn a_refused_resume_is_tried_again_by_the_next_send() {
    let dir = TestDir::new("failed-launch-resume");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    assert_usable(&d, &rig, &thread).await;
    rig.settle(&thread.agent).await;
    let key: SessionKey = session_of(&d, &thread).await.key;
    let released = key.clone();
    d.host(move |tx| {
        let row = store::load(tx.sql, &released).unwrap().unwrap();
        store::release_warm(tx, &released, row.fence(), false).unwrap();
        Ok(())
    })
    .await
    .unwrap()
    .unwrap();

    rig.1
        .fail_next_launch(PoolError::LaunchRefused("claude is not installed".into()));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;
    let labels = markers(&d, &thread.thread);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].contains("claude is not installed"), "{labels:?}");
    assert_usable(&d, &rig, &thread).await;
}
