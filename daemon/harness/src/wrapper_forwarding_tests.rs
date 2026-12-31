use std::sync::Arc;

use parking_lot::Mutex;

use crate::Io;
use crate::agent_sockets::{AgentSockets, WithAgentSockets};
use crate::mcp::advisories::CommandSample;
use crate::mcp::{ExternalMcpPool, McpGateway, McpTokenAuthority};
use crate::pool::{
    LaunchSpec, PoolError, ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass,
    SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, ToolResultEvent, TurnAttempt,
    TurnObserver,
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
