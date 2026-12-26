//! A Send whose CLI cannot launch, or dies before it takes the turn, says why once and leaves the thread usable.

use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon::AkortDaemon;
use akort_daemon::fixture::ids;
use akort_daemon::harness::pool::{
    FakeCall, PoolError, SessionKey, TurnAttempt, TurnObserver, TurnOutcome,
};
use akort_daemon::harness::session_store::{self as store, HandleState};
use akort_daemon::harness::settle::{Settled, SettlementBridge};
use akort_daemon::v1;
use parking_lot::Mutex;

use super::chat_ux_trio_r2_recheck::Rig;
use super::send_auto_pin::{Thread, connect_only, create, markers, send};
use crate::common::{self, TestDir, assert_accepted, clock};

const CAUSE: &str = "claude: worker exited before signalling readiness";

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
    rig.1.fail_next_launch(PoolError::NeverRan(CAUSE.into()));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    assert_eq!(
        markers(&d, &thread.thread),
        [format!("Not delivered: {CAUSE}")]
    );
    assert_eq!((spawns(&rig), open_sends(&d, &thread).await), (1, 0));
    log.assert_warned(&thread.agent, CAUSE);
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
        .fail_next_launch(PoolError::Launch("exit status unknown".into()));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    let labels = markers(&d, &thread.thread);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].starts_with("Not delivered yet: "), "{labels:?}");
    assert!(labels[0].contains("exit status unknown"), "{labels:?}");
    let held = session_of(&d, &thread).await.state;
    assert_eq!(held, HandleState::RecoveryHold);
    assert_eq!((spawns(&rig), open_sends(&d, &thread).await), (1, 1));
    log.assert_warned(&thread.agent, "exit status unknown");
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
    let cause = "codex app-server not ready";
    rig.1.fail_next_prepare(PoolError::Launch(cause.into()));
    assert_accepted(&send(&d, &thread, None, false).await);
    rig.0
        .drain_agent_outbox_gated(&rig.4, rig.2.clone())
        .await
        .unwrap();
    assert!(markers(&d, &thread.thread).is_empty(), "still retried");

    tokio::time::sleep(Duration::from_millis(60)).await;
    rig.1.fail_next_prepare(PoolError::Launch(cause.into()));
    passes(&rig).await;
    assert_eq!(
        markers(&d, &thread.thread),
        [format!("Not delivered: {cause}")]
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
    let cause = "claude could not run: /bin/sh: claude: No such file or directory";
    rig.1.fail_next_delivery(PoolError::NeverRan(cause.into()));
    assert_accepted(&send(&d, &thread, None, false).await);
    passes(&rig).await;

    assert_eq!(
        markers(&d, &thread.thread),
        [format!("Not delivered: {cause}")]
    );
    let session = session_of(&d, &thread).await;
    assert_eq!(session.state, HandleState::Hibernated);
    assert_eq!(session.external_session_id, None, "never resumed natively");
    assert_eq!((spawns(&rig), open_sends(&d, &thread).await), (1, 0));
    log.assert_warned(&thread.agent, cause);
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

    rig.1
        .fail_next_delivery(PoolError::NeverRan("claude exited".into()));
    assert_accepted(&send(&d, &thread, None, false).await);
    rig.drain().await;
    assert_eq!((spawns(&rig), rig.1.delivered_turns().len()), (2, 2));
    assert!(markers(&d, &thread.thread).is_empty());
    rig.settle(&thread.agent).await;

    let ends = || {
        rig.1
            .fail_next_delivery(PoolError::NeverRan("claude exited".into()))
    };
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
        ["Not delivered: claude exited"]
    );
    assert_eq!(spawns(&rig), 3, "relaunched once, then given up");
}

#[tokio::test]
async fn a_turn_whose_runtime_died_without_a_word_is_marked_unanswered_once() {
    let dir = TestDir::new("failed-launch-unanswered");
    let d = common::open_seeded(&dir, clock());
    let thread = claude_thread(&d).await;
    let rig = Rig::new(&d);
    assert_usable(&d, &rig, &thread).await;
    let active = d.read(|s| {
        let meta = &s.internal.agents[&thread.agent];
        meta.active_attempt.clone().expect("an open turn")
    });
    let attempt = TurnAttempt {
        intent_key: active.intent_key,
        turn_id: active.turn_id,
        turn_generation: active.turn_generation,
    };
    let ticket = rig.3.ticket(&attempt.intent_key).unwrap();
    SettlementBridge::new(rig.3.clone())
        .on_turn_settled(
            &thread.agent,
            &attempt,
            TurnOutcome::Failed("claude exited".into()),
        )
        .await;
    assert_eq!(ticket.wait().await, Some(Settled::Settled));

    assert_eq!(markers(&d, &thread.thread), ["Not answered: claude exited"]);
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
