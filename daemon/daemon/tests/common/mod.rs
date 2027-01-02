#![allow(dead_code)]

pub mod mesh;
pub mod stored;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::daemon::test_support::template;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::{at, ids};
use akort_proto::v1;

/// `tools/list` size per role, in `CanonicalRole::ALL` order.
pub const ROLE_TOOL_COUNTS: [usize; 11] = [24, 23, 28, 12, 12, 11, 8, 12, 9, 11, 7];

/// Isolated state directory removed on drop.
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(name: &str) -> Self {
        Self::within(&std::env::temp_dir(), name)
    }

    /// Beside the test program, outside the temp folder that `scripts/test.sh` measures with `du` during a run.
    pub fn unmeasured(name: &str) -> Self {
        let program = std::env::current_exe().expect("path of the test program");
        Self::within(program.parent().expect("folder of the test program"), name)
    }

    fn within(parent: &Path, name: &str) -> Self {
        let path = parent.join(format!("akortd-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("create test dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes an executable through a shell: a file this process holds open for writing leaks into a concurrent fork and fails with `ETXTBSY`.
pub fn write_program(path: &Path, body: impl AsRef<[u8]>) {
    use std::io::Write as _;
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", r#"cat >"$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the shell that writes a program");
    let mut stdin = shell.stdin.take().expect("shell stdin");
    let written = stdin.write_all(body.as_ref());
    drop(stdin);
    let status = shell.wait().expect("wait for the shell");
    assert!(status.success(), "write {path:?}: {status}");
    written.expect("pipe the program");
}

pub fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(at(10, 50)))
}

pub fn seeded_config(dir: &TestDir, clock: Arc<ManualClock>) -> DaemonConfig {
    DaemonConfig::new(dir.path())
        .with_clock(clock)
        .with_account_providers(akort_daemon_harness::test_support::account_port())
        .with_atlas_seed()
}

pub fn plain_config(dir: &TestDir, env: &str, clock: Arc<ManualClock>) -> DaemonConfig {
    DaemonConfig::new(dir.path())
        .with_environment(env, env)
        .with_account_providers(akort_daemon_harness::test_support::account_port())
        .with_clock(clock)
}

/// On a template; a test of migration, seeding or recovery passes [`seeded_config`] to [`AkortDaemon::open`].
pub fn open_seeded(dir: &TestDir, clock: Arc<ManualClock>) -> Arc<AkortDaemon> {
    template::open(seeded_config(dir, clock)).expect("open seeded daemon")
}

/// On a template; a test of migration, seeding or recovery passes [`plain_config`] to [`AkortDaemon::open`].
pub fn open_plain(dir: &TestDir, env: &str, clock: Arc<ManualClock>) -> Arc<AkortDaemon> {
    template::open(plain_config(dir, env, clock)).expect("open daemon")
}

/// Every transcript row of every agent's thread.
pub fn agent_transcripts(daemon: &AkortDaemon) -> Vec<v1::TranscriptItem> {
    let threads: std::collections::BTreeSet<String> = daemon.read(|s| {
        let agents = s.rows::<v1::Agent>().values();
        agents.map(|agent| agent.thread_id.clone()).collect()
    });
    threads
        .iter()
        .flat_map(|thread| daemon.transcript_rows(thread).expect("transcript rows"))
        .collect()
}

/// The row `id` of some agent's thread.
pub fn transcript_item(daemon: &AkortDaemon, id: &str) -> Option<v1::TranscriptItem> {
    let mut rows = agent_transcripts(daemon).into_iter();
    rows.find(|item| item.r#ref.as_ref().is_some_and(|r| r.id == id))
}

pub fn owner() -> Actor {
    Actor::owner()
}

#[derive(Clone)]
pub struct OwnerAuth {
    credential: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
}

impl tonic::service::Interceptor for OwnerAuth {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        request.metadata_mut().insert(
            akort_daemon_runtime::server::ACTOR_HEADER,
            tonic::metadata::MetadataValue::from_static("owner"),
        );
        request.metadata_mut().insert(
            akort_daemon_runtime::server::DEVICE_HEADER,
            tonic::metadata::MetadataValue::from_static("desktop-local"),
        );
        request.metadata_mut().insert(
            akort_daemon_runtime::server::CREDENTIAL_HEADER,
            self.credential.clone(),
        );
        Ok(request)
    }
}

pub fn owner_auth(daemon: &AkortDaemon) -> OwnerAuth {
    OwnerAuth {
        credential: daemon
            .owner_session_token()
            .parse()
            .expect("owner session token header"),
    }
}

pub fn owner_request<T>(daemon: &AkortDaemon, value: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(value);
    request.metadata_mut().insert(
        akort_daemon_runtime::server::ACTOR_HEADER,
        tonic::metadata::MetadataValue::from_static("owner"),
    );
    request.metadata_mut().insert(
        akort_daemon_runtime::server::DEVICE_HEADER,
        tonic::metadata::MetadataValue::from_static("desktop-local"),
    );
    request.metadata_mut().insert(
        akort_daemon_runtime::server::CREDENTIAL_HEADER,
        daemon
            .owner_session_token()
            .parse()
            .expect("owner session token header"),
    );
    request
}

pub fn rid() -> String {
    akort_proto::new_request_id()
}

pub fn target(env: &str) -> v1::Target {
    v1::Target {
        environment_id: env.to_owned(),
        ..Default::default()
    }
}

pub fn local() -> v1::Target {
    target(ids::ENV_LOCAL)
}

pub fn meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(target),
        expected_revision,
        device_id: owner().device,
    })
}

pub fn node(id: &str) -> v1::Target {
    v1::Target {
        node_id: Some(id.to_owned()),
        ..local()
    }
}

pub fn entity(id: &str) -> v1::Target {
    v1::Target {
        entity_id: Some(id.to_owned()),
        ..local()
    }
}

pub fn mission(id: &str) -> v1::Target {
    v1::Target {
        mission_id: Some(id.to_owned()),
        ..local()
    }
}

/// One sealed message body for `target`; an environment-wide `target` serves any thread.
pub fn stage_message(target: v1::Target, text: &str) -> v1::StageBatchRequest {
    v1::StageBatchRequest {
        meta: meta(target, 0),
        batch_id: rid(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
    }
}

/// Seals `text` as `actor`, the only principal that may then send it.
pub async fn staged_message(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: v1::Target,
    text: &str,
) -> v1::Ref {
    let mut request = stage_message(target, text);
    request.meta.as_mut().expect("meta").device_id = actor.device.clone();
    let sealed = daemon.submit(actor, request).await.expect("stage message");
    assert_accepted(&sealed);
    sealed.result.expect("sealed ref")
}

/// A Send that joins the queue; it stays there while the agent is busy or behind a wave.
pub fn queue_send(target: v1::Target, message: v1::Ref) -> v1::SendRequest {
    v1::SendRequest {
        meta: meta(target, 0),
        message_ref: Some(message),
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        ..Default::default()
    }
}

pub fn phase(receipt: &v1::Receipt) -> v1::ReceiptPhase {
    v1::ReceiptPhase::try_from(receipt.phase.expect("phase")).expect("known phase")
}

pub fn issue(receipt: &v1::Receipt) -> Option<v1::IssueCode> {
    receipt
        .issue
        .as_ref()
        .and_then(|issue| issue.code)
        .and_then(|code| v1::IssueCode::try_from(code).ok())
}

pub fn blocker_count(receipt: &v1::Receipt) -> u64 {
    receipt
        .issue
        .as_ref()
        .and_then(|issue| issue.blocker_count)
        .unwrap_or_default()
}

pub fn assert_accepted(receipt: &v1::Receipt) {
    assert!(
        matches!(
            phase(receipt),
            v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed
        ),
        "expected acceptance, got {receipt:?}"
    );
}

pub fn assert_rejected(receipt: &v1::Receipt, code: v1::IssueCode) {
    assert_eq!(phase(receipt), v1::ReceiptPhase::Rejected, "{receipt:?}");
    assert_eq!(issue(receipt), Some(code), "{receipt:?}");
}

/// Counts rows in the daemon's own SQLite file through a separate read-only connection.
pub fn count(daemon: &AkortDaemon, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    conn.query_row(sql, [], |row| row.get(0))
        .expect("count query")
}

pub fn node_revision(daemon: &AkortDaemon, id: &str) -> u64 {
    daemon.read(|s| {
        s.get::<v1::PlanNode>(id)
            .map(|n| n.revision)
            .expect("live node")
    })
}

pub fn finding_revision(daemon: &AkortDaemon, id: &str) -> u64 {
    daemon.read(|s| {
        s.get::<v1::Finding>(id)
            .and_then(|f| f.r#ref.as_ref().map(|r| r.revision))
            .expect("finding")
    })
}

pub fn shutdown(daemon: Arc<AkortDaemon>) {
    daemon.shutdown();
    drop(daemon);
}

pub const POLICY_PROBE: &str = "policy-probe";

fn local_route(
    env: &str,
    harness: &str,
    model: &str,
    pool: &str,
    mode: v1::RouteExecutionMode,
) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: env.to_owned(),
        harness_key: harness.to_owned(),
        model_key: model.to_owned(),
        pool_key: pool.to_owned(),
        effort_key: None,
        execution_mode: Some(mode as i32),
    }
}

/// The Shadow tier-two scenario's policy: Claude primary, then Codex, Antigravity and Studio Qwen.
pub async fn install_probe_policy(daemon: &AkortDaemon) {
    use v1::RouteExecutionMode::{LocalExecution, RemoteInferenceLocalExecution};
    let policy = v1::FallbackPolicy {
        r#ref: Some(v1::Ref {
            kind: "policies".into(),
            id: POLICY_PROBE.into(),
            ..Default::default()
        }),
        scope: Some(v1::fallback_policy::Scope::RoleKey(ids::ROLE_PROBE.into())),
        primary: Some(local_route(
            ids::ENV_LOCAL,
            ids::HARNESS_CLAUDE,
            ids::MODEL_CLAUDE_OPUS,
            ids::POOL_CLAUDE,
            LocalExecution,
        )),
        chain: None,
        trigger: Some(v1::FallbackTrigger {
            on_macro_quota: true,
            on_provider_outage_after_secs: Some(300),
            on_model_error: true,
            on_offline_use_local: true,
        }),
        failback: Some(v1::FailbackPolicy::FailbackNewAgentsImmediately as i32),
    };
    let receipt = daemon
        .submit(
            &owner(),
            v1::SetFallbackPolicyRequest {
                meta: meta(local(), 0),
                policy: Some(policy),
                entries_ref: None,
            },
        )
        .await
        .expect("set probe policy");
    assert_accepted(&receipt);
    let entries = [
        local_route(
            ids::ENV_LOCAL,
            ids::HARNESS_CODEX,
            ids::MODEL_GPT5,
            ids::POOL_CODEX_ATLAS,
            LocalExecution,
        ),
        local_route(
            ids::ENV_LOCAL,
            ids::HARNESS_ANTIGRAVITY,
            ids::MODEL_NEON,
            ids::POOL_ANTIGRAVITY,
            LocalExecution,
        ),
        local_route(
            ids::ENV_STUDIO,
            ids::HARNESS_LOCAL_V1,
            ids::MODEL_QWEN,
            ids::POOL_STUDIO_GPU,
            RemoteInferenceLocalExecution,
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, route)| v1::FallbackEntry {
        r#ref: None,
        ordinal: index as u64 + 1,
        route: Some(route),
        trigger_override: None,
    })
    .collect();
    daemon
        .set_fallback_chain(POLICY_PROBE, entries)
        .await
        .expect("probe chain");
}

/// Reports the end of the agent's current turn on its current pin, as a live adapter would.
pub async fn end_turn(daemon: &AkortDaemon, agent: &str) -> Result<Option<v1::Pin>, tonic::Status> {
    let (turn, pin_generation) = daemon.active_turn(agent).expect("active turn");
    let turn_generation = daemon
        .active_turn_generation(agent)
        .expect("active turn generation");
    daemon
        .turn_boundary(agent, &turn, turn_generation, pin_generation)
        .await
}

/// Accepts whatever it is given, like a runtime that has started the turn.
pub struct AckRunner;

impl akort_daemon_mission::mission::AgentRunner for AckRunner {
    fn dispatch(
        &self,
        intent: akort_daemon_mission::mission::AgentDispatch,
    ) -> akort_daemon_kernel::Io<
        '_,
        Result<
            akort_daemon_mission::mission::DispatchAck,
            akort_daemon_mission::mission::DispatchError,
        >,
    > {
        Box::pin(async move {
            Ok(akort_daemon_mission::mission::DispatchAck::new(format!(
                "ack:{}",
                intent.intent_key
            )))
        })
    }
}

/// Opens a turn of `agent` with an owner message, claimed and acknowledged as a runtime's turn is.
pub async fn open_turn(daemon: &AkortDaemon, agent: &str) {
    let thread_id = daemon.read(|s| s.get::<v1::Agent>(agent).expect("agent").thread_id.clone());
    let thread = v1::Target {
        thread_id: Some(thread_id),
        ..entity(agent)
    };
    let message = staged_message(daemon, &owner(), thread.clone(), "Start the work.").await;
    let request = v1::SendRequest {
        meta: meta(thread, 0),
        message_ref: Some(message),
        ..Default::default()
    };
    let sent = daemon.submit(&owner(), request).await.expect("send");
    assert_accepted(&sent);
    let report = daemon.drain_agent_outbox(&AckRunner).await.expect("drain");
    let (state, settled) = daemon.read(|s| {
        let state = s.get::<v1::Agent>(agent).expect("agent").state;
        (state, s.internal.agents[agent].turn_settled)
    });
    let running = Some(v1::AgentState::Running as i32);
    assert_eq!((state, settled), (running, false), "{report:?}");
}

/// Starts the turn that a mission's goal left in the outbox.
pub async fn start_goal_turn(daemon: &AkortDaemon, agent: &str) {
    let state = daemon.read(|s| s.get::<v1::Agent>(agent).expect("agent").state);
    assert_eq!(state, Some(v1::AgentState::Waiting as i32));
    start_queued_turn(daemon, agent).await;
}

/// Starts the turn whose Send is in the outbox already, as a review request's is.
pub async fn start_queued_turn(daemon: &AkortDaemon, agent: &str) {
    let report = daemon.drain_agent_outbox(&AckRunner).await.expect("drain");
    assert!(report.settled > 0 && report.failed == 0, "{report:?}");
    let (state, settled) = daemon.read(|s| {
        let state = s.get::<v1::Agent>(agent).expect("agent").state;
        (state, s.internal.agents[agent].turn_settled)
    });
    let running = Some(v1::AgentState::Running as i32);
    assert_eq!((state, settled), (running, false));
}
