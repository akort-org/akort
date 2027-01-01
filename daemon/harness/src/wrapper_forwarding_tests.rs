use std::sync::Arc;

use parking_lot::Mutex;

use crate::Io;
use crate::agent_sockets::{AgentSockets, WithAgentSockets};
use crate::mcp::advisories::CommandSample;
use crate::mcp::{ExternalMcpPool, McpGateway, McpTokenAuthority};
use crate::pool::{
    AccountStamp, CancelOutcome, LaunchContract, LaunchSpec, PoolError, ProbeOutcome, ProbeTarget,
    ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey,
    SessionLaunch, TerminateOutcome, ToolResultEvent, TurnAccepted, TurnAttempt, TurnObserver,
    TurnReconcile, TurnRequest,
};
use crate::settle::FanOut;
use crate::usage::UsageSample;

type RecordedResult = (&'static str, String, TurnAttempt, ToolResultEvent);

struct RecordingObserver {
    tag: &'static str,
    seen: Arc<Mutex<Vec<RecordedResult>>>,
}

impl TurnObserver for RecordingObserver {
    fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(
        &'a self,
        _agent_id: &'a str,
        _path: &'a str,
        _changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_tool_result<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.seen
                .lock()
                .push((self.tag, agent_id.to_owned(), attempt.clone(), result));
        })
    }
}

struct RecordingAdapter {
    seen: Mutex<Vec<SessionLaunch>>,
    response: Mutex<Result<(), String>>,
}

impl RecordingAdapter {
    fn new(response: Result<(), String>) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            response: Mutex::new(response),
        }
    }
}

impl RuntimeAdapter for RecordingAdapter {
    fn adapter_key(&self) -> &'static str {
        "recording"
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
        Box::pin(async { Err(PoolError::Launch("recording".into())) })
    }

    fn resume<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        _external_session_id: &'a str,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(PoolError::Launch("recording".into())) })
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

    fn attachments_readable(&self, launch: &SessionLaunch) -> Result<(), String> {
        self.seen.lock().push(launch.clone());
        self.response.lock().clone()
    }
}

#[tokio::test]
async fn fan_out_forwards_on_tool_result_to_every_observer_in_order() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let fan_out = FanOut(vec![
        Arc::new(RecordingObserver {
            tag: "first",
            seen: seen.clone(),
        }),
        Arc::new(RecordingObserver {
            tag: "second",
            seen: seen.clone(),
        }),
    ]);
    let attempt = TurnAttempt {
        intent_key: "intent-1".to_owned(),
        turn_id: "turn-1".to_owned(),
        turn_generation: 3,
    };
    let result = ToolResultEvent {
        id: "call-1".to_owned(),
        succeeded: true,
        output: "ok".to_owned(),
    };

    fan_out
        .on_tool_result("agent-1", &attempt, result.clone())
        .await;

    assert_eq!(
        *seen.lock(),
        vec![
            (
                "first",
                "agent-1".to_owned(),
                attempt.clone(),
                result.clone()
            ),
            ("second", "agent-1".to_owned(), attempt, result),
        ]
    );
}

#[tokio::test]
async fn with_agent_sockets_forwards_attachments_readable_to_inner_adapter() {
    let id = uuid::Uuid::now_v7().to_string();
    let dir = crate::session_store::test_support::TempDir(
        std::env::temp_dir().join(format!("akf-{}", &id[id.len() - 10..])),
    );
    std::fs::create_dir_all(&dir.0).expect("create temp dir");
    let daemon = crate::daemon::AkortDaemon::open(
        crate::daemon::DaemonConfig::new(dir.0.join("state"))
            .with_clock(crate::daemon::test_support::clock()),
    )
    .expect("open daemon");
    let gateway = McpGateway::new(
        daemon.clone(),
        McpTokenAuthority::new().expect("token authority"),
        ExternalMcpPool::new(),
    );
    let sockets = AgentSockets::new(daemon.state_dir().to_path_buf(), gateway, None);
    let inner = Arc::new(RecordingAdapter::new(Ok(())));
    let wrapped = WithAgentSockets::new(inner.clone(), sockets.clone());

    let ok_launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "sess-ok".to_owned(),
        control_channel_uri: None,
        session_bind_token: "bind-ok".to_owned(),
        process_group_token: None,
    };
    assert_eq!(wrapped.attachments_readable(&ok_launch), Ok(()));

    *inner.response.lock() = Err("inner-specific-refusal".to_owned());
    let err_launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "sess-err".to_owned(),
        control_channel_uri: None,
        session_bind_token: "bind-err".to_owned(),
        process_group_token: None,
    };
    assert_eq!(
        wrapped.attachments_readable(&err_launch),
        Err("inner-specific-refusal".to_owned())
    );
    assert_eq!(*inner.seen.lock(), vec![ok_launch, err_launch]);

    sockets.shutdown().await;
    daemon.shutdown();
}

const STAMP: AccountStamp = AccountStamp {
    generation: 5,
    credential_epoch: 6,
};

/// Answers every method with a value that no default gives, and records the arguments it was called with.
#[derive(Default)]
struct Answering {
    calls: Mutex<Vec<String>>,
}

impl Answering {
    fn called(&self, call: String) {
        self.calls.lock().push(call);
    }
}

impl RuntimeAdapter for Answering {
    fn adapter_key(&self) -> &'static str {
        "answering"
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::PerSessionSubprocess
    }

    fn seals_agent_bearer(&self) -> bool {
        false
    }

    fn launch_contract(&self) -> LaunchContract {
        LaunchContract::Contained
    }

    fn reconnectable(&self) -> bool {
        true
    }

    fn spawn<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(PoolError::Launch("unused".into())) })
    }

    fn resume<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        _external_session_id: &'a str,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(PoolError::Launch("unused".into())) })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a SessionKey,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async { Err(ReattachRefused::Absent) })
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.called(format!("terminate {}", launch.external_session_id));
        Box::pin(async { Ok(TerminateOutcome::Unbound) })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        _turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        self.called(format!("deliver_turn {}", launch.external_session_id));
        Box::pin(async { Err(PoolError::TurnRejected("deliver".into())) })
    }

    fn reconcile_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        self.called(format!("reconcile_turn {intent_key}"));
        Box::pin(async { TurnReconcile::NotExecuted })
    }

    fn cancel_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        self.called(format!("cancel_turn {}", attempt.intent_key));
        Box::pin(async { Ok(()) })
    }

    fn steer_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        self.called(format!("steer_turn {} {text}", attempt.intent_key));
        Box::pin(async { Ok(()) })
    }

    fn launched_account(&self, launch: &SessionLaunch) -> Option<AccountStamp> {
        self.called(format!("launched_account {}", launch.external_session_id));
        Some(STAMP)
    }

    fn replays_turn_output(&self) -> bool {
        true
    }

    fn records_launched_account(&self) -> bool {
        true
    }

    fn probe<'a>(&'a self, target: &'a ProbeTarget) -> Io<'a, ProbeOutcome> {
        self.called(format!("probe {}", target.account_key));
        Box::pin(async { ProbeOutcome::Unreachable })
    }

    fn turn_identity<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        self.called(format!("turn_identity {}", attempt.intent_key));
        Box::pin(async { Some("provider-turn".to_owned()) })
    }

    fn resume_tracking<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        self.called(format!("resume_tracking {provider_turn_id:?}"));
        Box::pin(async { Ok(()) })
    }

    fn cancel_provider_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        self.called(format!("cancel_provider_turn {provider_turn_id}"));
        Box::pin(async { CancelOutcome::AlreadyTerminal })
    }
}

#[tokio::test]
async fn with_agent_sockets_forwards_every_other_method_to_the_inner_adapter() {
    let dir = crate::session_store::test_support::TempDir::new("forwarding");
    let daemon = crate::daemon::AkortDaemon::open(
        crate::daemon::DaemonConfig::new(dir.0.join("state"))
            .with_clock(crate::daemon::test_support::clock()),
    )
    .expect("open daemon");
    let gateway = McpGateway::new(
        daemon.clone(),
        McpTokenAuthority::new().expect("token authority"),
        ExternalMcpPool::new(),
    );
    let sockets = AgentSockets::new(daemon.state_dir().to_path_buf(), gateway, None);
    let inner = Arc::new(Answering::default());
    let wrapped = WithAgentSockets::new(inner.clone(), sockets.clone());
    let launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "sess".to_owned(),
        control_channel_uri: None,
        session_bind_token: "bind".to_owned(),
        process_group_token: None,
    };
    let attempt = TurnAttempt {
        intent_key: "intent".to_owned(),
        turn_id: "turn".to_owned(),
        turn_generation: 1,
    };
    let target = ProbeTarget {
        account_key: "acct".to_owned(),
        endpoint: None,
        epoch: 0,
    };

    assert_eq!(wrapped.adapter_key(), "answering");
    assert_eq!(wrapped.runtime_class(), RuntimeClass::PerSessionSubprocess);
    assert!(!wrapped.seals_agent_bearer());
    assert_eq!(wrapped.launch_contract(), LaunchContract::Contained);
    assert!(wrapped.reconnectable());
    assert!(wrapped.records_launched_account());
    assert!(wrapped.replays_turn_output());
    assert_eq!(wrapped.launched_account(&launch), Some(STAMP));
    assert_eq!(
        wrapped.reconcile_turn(&launch, "intent").await,
        TurnReconcile::NotExecuted
    );
    assert_eq!(wrapped.cancel_turn(&launch, &attempt).await, Ok(()));
    assert_eq!(wrapped.steer_turn(&launch, &attempt, "text").await, Ok(()));
    assert_eq!(wrapped.probe(&target).await, ProbeOutcome::Unreachable);
    assert_eq!(
        wrapped.turn_identity(&launch, &attempt).await.as_deref(),
        Some("provider-turn")
    );
    assert_eq!(
        wrapped.resume_tracking(&launch, &attempt, Some("pt")).await,
        Ok(())
    );
    assert_eq!(
        wrapped.cancel_provider_turn(&launch, &attempt, "pt").await,
        CancelOutcome::AlreadyTerminal
    );
    let turn = TurnRequest {
        attempt: attempt.clone(),
        thread_id: "thread".to_owned(),
        text: "hello".to_owned(),
        replay: None,
    };
    assert_eq!(
        wrapped.deliver_turn(&launch, &turn).await,
        Err(PoolError::TurnRejected("deliver".into()))
    );
    assert_eq!(
        wrapped.terminate(&launch).await,
        Ok(TerminateOutcome::Unbound)
    );
    assert_eq!(
        *inner.calls.lock(),
        [
            "launched_account sess",
            "reconcile_turn intent",
            "cancel_turn intent",
            "steer_turn intent text",
            "probe acct",
            "turn_identity intent",
            "resume_tracking Some(\"pt\")",
            "cancel_provider_turn pt",
            "deliver_turn sess",
            "terminate sess",
        ]
    );

    sockets.shutdown().await;
    daemon.shutdown();
}
