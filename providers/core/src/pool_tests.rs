use akort_daemon_containment::process::ProcfsHost;

use super::*;

const BEARER: &str = "akort-agent:0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const BRIDGE: &str = "akort-bridge:0198b1c0-8d3f-7b51-ae22-3b4c5d6e7f80:ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

#[test]
fn launch_spec_debug_never_prints_env_values() {
    let spec = LaunchSpec {
        env: BTreeMap::from([(
            akort_daemon_containment::containment::ENV_AGENT_TOKEN.to_owned(),
            BEARER.into(),
        )]),
        ..LaunchSpec::default()
    };
    let debug = format!("{spec:?}");
    assert!(debug.contains("AKORT_AGENT_TOKEN"), "{debug}");
    assert!(
        !debug.contains(BEARER) && !debug.contains("akort-agent"),
        "{debug}"
    );
}

#[test]
fn redact_bearers_masks_every_token_in_child_output() {
    let line = format!("auth failed for {BEARER}; retry {BEARER}. done");
    assert_eq!(
        redact_bearers(&line),
        "auth failed for [redacted]; retry [redacted]. done"
    );
    assert_eq!(redact_bearers("plain output"), "plain output");
    assert!(!redact_bearers(&format!("{{\"token\":\"{BEARER}\"}}")).contains("0198b1c0"));
}

#[test]
fn redact_bearers_masks_agent_and_bridge_tokens_in_any_order() {
    for line in [
        format!("bridge {BRIDGE} end"),
        format!("agent {BEARER} end"),
        format!("mixed {BRIDGE} then {BEARER} end"),
        format!("mixed {BEARER} then {BRIDGE} end"),
    ] {
        let redacted = redact_bearers(&line);
        assert!(
            !redacted.contains("0198b1c0")
                && !redacted.contains("ffeeddcc")
                && !redacted.contains("akort-agent:")
                && !redacted.contains("akort-bridge:"),
            "{line}: {redacted}"
        );
    }
    assert_eq!(
        redact_bearers(&format!("mixed {BRIDGE} then {BEARER} end")),
        "mixed [redacted] then [redacted] end"
    );
    assert_eq!(
        redact_bearers(&format!("mixed {BEARER} then {BRIDGE} end")),
        "mixed [redacted] then [redacted] end"
    );
    let spans: Vec<_> = bearer_spans(&format!("{BRIDGE} x {BEARER}"))
        .map(|span| span.len())
        .collect();
    assert_eq!(spans, [BRIDGE.len(), BEARER.len()]);
}

#[test]
fn bearer_spans_scan_many_single_prefix_tokens_linearly() {
    const COUNT: usize = 20_000;
    let line = format!("{BEARER} ").repeat(COUNT);
    let started = std::time::Instant::now();
    let spans: Vec<_> = bearer_spans(&line).collect();
    let elapsed = started.elapsed();
    assert_eq!(spans.len(), COUNT);
    let stride = BEARER.len() + 1;
    for (index, span) in spans.iter().enumerate() {
        assert_eq!(*span, index * stride..index * stride + BEARER.len());
    }
    // Rescanning the absent bridge prefix per token is quadratic (seconds at this size).
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "{elapsed:?}"
    );
    let mixed = format!("{BRIDGE} {BEARER} {BRIDGE} ").repeat(3);
    let lens: Vec<_> = bearer_spans(&mixed).map(|span| span.len()).collect();
    assert_eq!(lens, [BRIDGE.len(), BEARER.len(), BRIDGE.len()].repeat(3));
    let ordered: Vec<_> = bearer_spans(&mixed).collect();
    assert!(ordered.windows(2).all(|w| w[0].end < w[1].start));
}

fn key(account: &str) -> SessionKey {
    SessionKey {
        agent_id: "agent-1".into(),
        harness_key: "h".into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
    }
}

fn bare_binding() -> SessionBinding {
    SessionBinding::fresh(Prepared::default())
}

fn warm(id: &str, at: i64) -> WarmSession {
    WarmSession {
        adapter_key: "claude".into(),
        launch: in_process_launch(id.into(), &bare_binding()),
        last_activity_ms: at,
    }
}

fn attempt(intent_key: &str, turn_generation: u64) -> TurnAttempt {
    TurnAttempt {
        intent_key: intent_key.into(),
        turn_id: format!("turn-{turn_generation}"),
        turn_generation,
    }
}

fn turn(intent_key: &str, turn_generation: u64) -> TurnRequest {
    TurnRequest {
        attempt: attempt(intent_key, turn_generation),
        thread_id: "t".into(),
        text: "hi".into(),
        replay: None,
    }
}

/// Implements only the required methods, so every defaulted turn method is exercised as shipped.
struct Bare;

impl RuntimeAdapter for Bare {
    fn adapter_key(&self) -> &'static str {
        "bare"
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::InProcess
    }

    fn spawn<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(not_wired("bare", "spawn")) })
    }

    fn resume<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        _external_session_id: &'a str,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(not_wired("bare", "resume")) })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a SessionKey,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async { Err(ReattachRefused::NotReconnectable) })
    }

    fn terminate<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async { Ok(TerminateOutcome::NotRunning) })
    }
}

#[test]
fn an_adapter_seals_its_bearer_unless_it_says_otherwise() {
    assert!(Bare.seals_agent_bearer());
}

#[tokio::test]
async fn default_turn_methods_are_not_wired_and_reconcile_unknown() {
    let launch = in_process_launch("s".into(), &bare_binding());
    assert_eq!(
        Bare.deliver_turn(&launch, &turn("i", 1)).await,
        Err(not_wired("bare", "deliver_turn"))
    );
    assert_eq!(
        Bare.cancel_turn(&launch, &attempt("i", 1)).await,
        Err(not_wired("bare", "cancel_turn"))
    );
    assert!(matches!(
        Bare.reconcile_turn(&launch, "i").await,
        TurnReconcile::Unknown(_)
    ));
    assert_eq!(
        Bare.prepare(&key("a"), &LaunchSpec::default()).await,
        Ok(Prepared::default())
    );
}

#[test]
fn an_adapter_that_says_nothing_cannot_open_attachments() {
    let launch = in_process_launch("s".into(), &bare_binding());
    let refused = Bare.attachments_readable(&launch).unwrap_err();
    assert!(refused.contains("bare"), "{refused}");
}

#[test]
fn a_fake_refuses_attachments_unless_it_is_told_to_read_them() {
    let launch = in_process_launch("s".into(), &bare_binding());
    let fake = || FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess);
    assert!(fake().attachments_readable(&launch).is_err());
    let reader = fake().with_readable_attachments();
    assert_eq!(reader.attachments_readable(&launch), Ok(()));
}

/// Implements only the required methods, and counts them.
#[derive(Default)]
struct BareObserver(std::sync::atomic::AtomicU32);

impl BareObserver {
    fn seen(&self) -> Io<'_, ()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {})
    }
}

impl TurnObserver for BareObserver {
    fn on_usage<'a>(
        &'a self,
        _: &'a str,
        _: akort_daemon_kernel::usage::UsageSample,
    ) -> Io<'a, ()> {
        self.seen()
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        self.seen()
    }

    fn on_command<'a>(
        &'a self,
        _: &'a str,
        _: akort_daemon_kernel::usage::CommandSample,
    ) -> Io<'a, ()> {
        self.seen()
    }
}

#[tokio::test]
async fn a_tool_result_is_no_other_event_to_an_observer_that_ignores_it() {
    let observer = BareObserver::default();
    let result = ToolResultEvent {
        id: "call-1".into(),
        succeeded: false,
        output: "boom".into(),
    };
    observer
        .on_tool_result("agent-1", &attempt("i", 1), result)
        .await;
    assert_eq!(observer.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn seam_methods_default_to_unsupported_unknown_and_none() {
    let launch = in_process_launch("s".into(), &bare_binding());
    let at = attempt("i", 1);
    assert_eq!(
        Bare.steer_turn(&launch, &at, "x").await,
        Err(PoolError::Unsupported("steer_turn"))
    );
    assert_eq!(
        Bare.probe(&ProbeTarget {
            account_key: "a".into(),
            endpoint: None,
            epoch: 0
        })
        .await,
        ProbeOutcome::Unsupported
    );
    assert_eq!(Bare.turn_identity(&launch, &at).await, None);
    assert_eq!(
        Bare.resume_tracking(&launch, &at, Some("p")).await,
        Err(PoolError::Unsupported("resume_tracking"))
    );
    assert_eq!(
        Bare.cancel_provider_turn(&launch, &at, "p").await,
        CancelOutcome::Unknown
    );
}

#[tokio::test]
async fn fake_scripts_seam_outcomes_and_records_calls() {
    let fake = FakeAdapter::new("codex", RuntimeClass::Multiplexed);
    let launch = in_process_launch("s".into(), &bare_binding());
    let at = attempt("i", 1);
    assert_eq!(
        fake.probe(&ProbeTarget {
            account_key: "a".into(),
            endpoint: None,
            epoch: 0
        })
        .await,
        ProbeOutcome::Unsupported
    );
    assert_eq!(fake.turn_identity(&launch, &at).await, None);
    fake.script_probe(ProbeOutcome::Reachable);
    fake.script_steer(Ok(()));
    fake.script_turn_identity(Some("provider-turn".into()));
    fake.script_resume_tracking(Ok(()));
    fake.script_cancel_provider_turn(CancelOutcome::AlreadyTerminal);
    assert_eq!(
        fake.probe(&ProbeTarget {
            account_key: "a".into(),
            endpoint: None,
            epoch: 0
        })
        .await,
        ProbeOutcome::Reachable
    );
    assert_eq!(fake.steer_turn(&launch, &at, "x").await, Ok(()));
    assert_eq!(
        fake.turn_identity(&launch, &at).await.as_deref(),
        Some("provider-turn")
    );
    assert_eq!(fake.resume_tracking(&launch, &at, None).await, Ok(()));
    assert_eq!(
        fake.cancel_provider_turn(&launch, &at, "provider-turn")
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert_eq!(
        fake.calls().last(),
        Some(&FakeCall::CancelProviderTurn {
            attempt: at,
            provider_turn_id: "provider-turn".into()
        })
    );
    fake.script_reattach(Err(ReattachRefused::Absent));
    let refused = fake.reattach(&key("a"), &bare_binding()).await;
    assert_eq!(refused, Err(ReattachRefused::Absent));
}

#[test]
fn binding_check_requires_echo_and_no_process_on_shared_sessions() {
    let binding = SessionBinding::fresh(Prepared {
        control_channel_uri: Some("uds:///run/host.sock".into()),
    });
    let good = in_process_launch("s".into(), &binding);
    assert_eq!(binding.check(RuntimeClass::Multiplexed, &good), Ok(()));
    let cases = [
        SessionLaunch {
            session_bind_token: "other".into(),
            ..good.clone()
        },
        SessionLaunch {
            control_channel_uri: Some("uds:///run/replaced.sock".into()),
            ..good.clone()
        },
        SessionLaunch {
            external_session_id: String::new(),
            ..good.clone()
        },
        SessionLaunch {
            pid: Some(42),
            start_identity: Some("procfs:1".into()),
            ..good.clone()
        },
    ];
    for launch in cases {
        assert!(
            matches!(
                binding.check(RuntimeClass::Multiplexed, &launch),
                Err(PoolError::BindingMismatch(_))
            ),
            "{launch:?}"
        );
    }
    let subprocess = SessionLaunch {
        pid: Some(42),
        start_identity: Some("procfs:1".into()),
        control_channel_uri: None,
        ..good
    };
    let local = SessionBinding {
        control_channel_uri: None,
        ..binding
    };
    assert_eq!(
        local.check(RuntimeClass::PerSessionSubprocess, &subprocess),
        Ok(())
    );
    assert_ne!(new_bind_token(), new_bind_token());
}

#[tokio::test]
async fn fake_turn_retry_returns_the_same_ack_without_replaying_input() {
    let fake = FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess);
    let launch = fake
        .spawn(&key("a"), &LaunchSpec::default(), &bare_binding())
        .await
        .unwrap();
    assert_eq!(
        fake.reconcile_turn(&launch, "i1").await,
        TurnReconcile::NotExecuted
    );
    let first = fake.deliver_turn(&launch, &turn("i1", 1)).await.unwrap();
    assert!(!first.runtime_ack_id.is_empty());
    assert_eq!(
        fake.deliver_turn(&launch, &turn("i1", 1)).await,
        Ok(first.clone())
    );
    assert_eq!(
        fake.reconcile_turn(&launch, "i1").await,
        TurnReconcile::Accepted(first)
    );
    assert_eq!(fake.delivered_turns(), vec![turn("i1", 1)]);
    fake.cancel_turn(&launch, &attempt("i1", 1)).await.unwrap();
    assert_eq!(
        fake.calls().last(),
        Some(&FakeCall::CancelTurn(attempt("i1", 1)))
    );
}

#[test]
fn terminate_refuses_bare_pid() {
    let launch = SessionLaunch {
        pid: Some(1),
        start_identity: None,
        ..in_process_launch("x".into(), &bare_binding())
    };
    assert!(matches!(
        terminate_verified(&ProcfsHost, &launch),
        Err(PoolError::Unverified(_))
    ));
}
#[cfg(target_os = "linux")]
mod live_process {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command};

    use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};

    use super::super::*;
    use super::bare_binding;

    struct ReusedHost;
    impl ProcessHost for ReusedHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Reused
        }
    }

    struct Sleeper(Child);
    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn sleeper(group: i32) -> Sleeper {
        Sleeper(
            Command::new("sleep")
                .arg("30")
                .process_group(group)
                .spawn()
                .unwrap(),
        )
    }

    fn launch_of(child: &Sleeper, group_token: Option<String>) -> SessionLaunch {
        let pid = child.0.id();
        SessionLaunch {
            pid: Some(pid),
            start_identity: ProcfsHost::start_identity(pid),
            process_group_token: group_token,
            ..in_process_launch("s".into(), &bare_binding())
        }
    }

    fn leader_and_member() -> (Sleeper, Sleeper) {
        let leader = sleeper(0);
        let member = sleeper(i32::try_from(leader.0.id()).unwrap());
        (leader, member)
    }

    fn term_status(child: &mut Sleeper) -> Option<i32> {
        child.0.wait().unwrap().signal()
    }

    #[test]
    fn terminate_signals_only_the_leader_and_records_group_unverified() {
        let (mut leader, mut member) = leader_and_member();
        let token = process_group_token(leader.0.id());
        assert_eq!(
            terminate_verified(&ProcfsHost, &launch_of(&leader, Some(token))),
            Ok(TerminateOutcome::SignaledLeaderOnly)
        );
        assert_eq!(term_status(&mut leader), Some(15));
        assert!(member.0.try_wait().unwrap().is_none());
    }

    #[test]
    fn terminate_never_signals_a_reused_pgid() {
        let (mut other_leader, mut other_member) = leader_and_member();
        let reused_token = Some(process_group_token(other_leader.0.id()));
        let mut dead = sleeper(0);
        let dead_launch = launch_of(&dead, reused_token.clone());
        dead.0.kill().unwrap();
        dead.0.wait().unwrap();
        assert_eq!(
            terminate_verified(&ProcfsHost, &dead_launch),
            Ok(TerminateOutcome::NotRunning)
        );
        let mut live = sleeper(0);
        assert_eq!(
            terminate_verified(&ProcfsHost, &launch_of(&live, reused_token)),
            Ok(TerminateOutcome::SignaledLeaderOnly)
        );
        assert_eq!(term_status(&mut live), Some(15));
        assert!(other_leader.0.try_wait().unwrap().is_none());
        assert!(other_member.0.try_wait().unwrap().is_none());
    }

    #[test]
    fn terminate_refuses_identity_mismatch() {
        let mut child = sleeper(0);
        let token = process_group_token(child.0.id());
        let live = launch_of(&child, Some(token.clone()));
        let boot = live
            .start_identity
            .as_deref()
            .and_then(|identity| identity.rsplit_once(':'))
            .map(|(boot, _)| boot.to_owned())
            .unwrap();
        let stale = SessionLaunch {
            start_identity: Some(format!("{boot}:0")),
            ..live.clone()
        };
        assert_eq!(
            terminate_verified(&ProcfsHost, &stale),
            Ok(TerminateOutcome::NotRunning)
        );
        let legacy = SessionLaunch {
            start_identity: Some("procfs:0".into()),
            ..live
        };
        assert!(
            matches!(
                terminate_verified(&ProcfsHost, &legacy),
                Err(PoolError::Unverified(_))
            ),
            "a tick-only identity is never signalled"
        );
        assert_eq!(
            terminate_verified(&ReusedHost, &launch_of(&child, Some(token))),
            Ok(TerminateOutcome::NotRunning)
        );
        assert!(child.0.try_wait().unwrap().is_none());
    }

    #[test]
    fn terminate_reports_exited_process_as_not_running() {
        let mut child = sleeper(0);
        let launch = launch_of(&child, None);
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert_eq!(
            terminate_verified(&ProcfsHost, &launch),
            Ok(TerminateOutcome::NotRunning)
        );
    }
}

#[test]
fn pool_keeps_accounts_apart() {
    let pool = HarnessPool::new();
    assert!(pool.insert(key("acct-a"), warm("a", 20)).is_none());
    assert!(pool.insert(key("acct-b"), warm("b", 10)).is_none());
    assert_eq!(pool.len(), 2);
    assert_eq!(
        pool.get(&key("acct-a")).unwrap().launch.external_session_id,
        "a"
    );
    assert_eq!(
        pool.get(&key("acct-b")).unwrap().launch.external_session_id,
        "b"
    );
    assert_eq!(pool.lru_keys(), vec![key("acct-b"), key("acct-a")]);
    assert!(pool.touch(&key("acct-b"), 30));
    assert_eq!(pool.lru_keys(), vec![key("acct-a"), key("acct-b")]);
    assert_eq!(
        pool.remove(&key("acct-a"))
            .unwrap()
            .launch
            .external_session_id,
        "a"
    );
    assert!(pool.get(&key("acct-b")).is_some());
    assert!(!pool.touch(&key("acct-a"), 40));
}

#[tokio::test]
async fn fake_adapter_counts_live_sessions_per_key() {
    let fake = FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess);
    let spec = LaunchSpec::default();
    let a = fake.spawn(&key("a"), &spec, &bare_binding()).await.unwrap();
    let b = fake.spawn(&key("b"), &spec, &bare_binding()).await.unwrap();
    assert!(a.pid.is_some() && a.start_identity.is_some());
    assert_eq!(
        (fake.live_sessions(&key("a")), fake.total_live_sessions()),
        (1, 2)
    );
    assert_eq!(fake.terminate(&a).await, Ok(TerminateOutcome::Signaled));
    assert_eq!(fake.terminate(&a).await, Ok(TerminateOutcome::NotRunning));
    assert_eq!(fake.live_sessions(&key("a")), 0);

    fake.fail_next_launch(PoolError::Launch("boom".into()));
    assert!(
        fake.resume(&key("b"), &spec, &b.external_session_id, &bare_binding())
            .await
            .is_err()
    );
    assert_eq!(fake.live_sessions(&key("b")), 1);
    fake.script_reattach(Ok(Reattached {
        launch: b,
        session_gen: 2,
    }));
    assert_eq!(
        fake.reattach(&key("b"), &bare_binding()).await,
        Err(ReattachRefused::NotReconnectable)
    );
    assert_eq!(fake.calls().len(), 6);
}

#[tokio::test]
async fn fake_multiplexed_reattach_verifies_the_live_binding() {
    let fake = FakeAdapter::new("codex", RuntimeClass::Multiplexed);
    let spec = LaunchSpec::default();
    let prepared = fake.prepare(&key("a"), &spec).await.unwrap();
    assert!(prepared.control_channel_uri.is_some());
    let binding = SessionBinding::fresh(prepared);
    let launch = fake.spawn(&key("a"), &spec, &binding).await.unwrap();
    assert_eq!(binding.check(RuntimeClass::Multiplexed, &launch), Ok(()));
    assert_eq!(
        fake.reattach(&key("a"), &binding).await,
        Ok(Reattached {
            launch: launch.clone(),
            session_gen: 1,
        })
    );
    for wrong in [
        SessionBinding {
            session_bind_token: new_bind_token(),
            ..binding.clone()
        },
        SessionBinding {
            session_gen: 2,
            ..binding.clone()
        },
        SessionBinding {
            resume_attempt_id: "other".into(),
            ..binding.clone()
        },
    ] {
        assert_eq!(
            fake.reattach(&key("a"), &wrong).await,
            Err(ReattachRefused::Mismatch)
        );
    }
    fake.script_reattach(Err(ReattachRefused::Mismatch));
    assert_eq!(
        fake.reattach(&key("a"), &binding).await,
        Err(ReattachRefused::Mismatch)
    );
    assert_eq!(fake.live_sessions(&key("a")), 1);
}
