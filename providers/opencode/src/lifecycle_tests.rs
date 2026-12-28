use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_providers::pool::{
    PoolError, ReattachRefused, RuntimeAdapter, SessionBinding, SessionKey, TerminateOutcome,
};
use akort_providers::provider::{Lifecycle, Provider, ProviderSettings};

use crate::lifecycle::OpenCodeLegacyHosts;
use crate::provider::OpenCodeProvider;
use crate::{
    BINDINGS_FILE, HOST_ISOLATION_VERSION, HostPid, HostRecord, OpenCodeConfig, OpenCodeServe,
    ServeBackend, StoredBinding, create_private_dir, write_durably, write_record,
};

struct Sleeper {
    pid: HostPid,
    reaped: Option<tokio::task::JoinHandle<()>>,
}

impl Sleeper {
    fn spawn() -> Self {
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn /bin/sleep");
        let pid = child.id().expect("child pid");
        let start_identity = ProcfsHost::start_identity(pid).expect("procfs start identity");
        let reaped = tokio::spawn(async move { let _ = child.wait().await; });
        Self { pid: HostPid { pid, start_identity }, reaped: Some(reaped) }
    }

    async fn wait_reaped(&mut self) {
        if let Some(handle) = self.reaped.take() {
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("retired child should be reaped promptly")
                .expect("reaper task");
        }
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        if ProcfsHost.inspect(self.pid.pid, &self.pid.start_identity) == Liveness::Alive
            && let Ok(raw) = i32::try_from(self.pid.pid)
            && let Some(pid) = rustix::process::Pid::from_raw(raw)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

fn key(agent_id: &str, account_key: &str) -> SessionKey {
    SessionKey {
        agent_id: agent_id.into(),
        harness_key: "opencode".into(),
        provider_key: "opencode".into(),
        account_key: account_key.into(),
    }
}

fn binding(token: &str, uri: &str) -> SessionBinding {
    SessionBinding {
        resume_attempt_id: "r1".into(),
        session_gen: 1,
        session_bind_token: token.into(),
        control_channel_uri: Some(uri.into()),
    }
}

fn write_instance(
    opencode_dir: &Path,
    instance_id: &str,
    record: HostRecord,
    stored: &[StoredBinding],
) {
    let dir = opencode_dir.join(instance_id);
    create_private_dir(&dir).unwrap();
    write_record(&dir, &record).unwrap();
    write_durably(&dir, BINDINGS_FILE, &serde_json::to_vec(stored).unwrap()).unwrap();
}

struct NoopBackend;
impl ServeBackend for NoopBackend {
    fn start<'a>(&'a self, _: &'a Path, _: u16, _: &'a str, _: &'a BTreeMap<String, String>) -> akort_daemon_kernel::Io<'a, Result<(), PoolError>> {
        Box::pin(async { Ok(()) })
    }
    fn uses_contained_launch(&self) -> bool { true }
    fn identify(&self, _: u32) -> Option<HostPid> { None }
    fn is_alive(&self, _: &HostPid) -> bool { false }
    fn stop<'a>(&'a self, _: &'a HostPid) -> akort_daemon_kernel::Io<'a, Result<(), PoolError>> { Box::pin(async { Ok(()) }) }
}

struct UnknownHost;
impl ProcessHost for UnknownHost {
    fn inspect(&self, _: u32, _: &str) -> Liveness { Liveness::Unknown }
}

#[tokio::test]
async fn legacy_host_refused_by_reattach_is_retired_via_provider_lifecycle() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-legacy-retire");
    let state_dir = dir.0.join("state");
    let opencode_dir = state_dir.join("opencode");
    create_private_dir(&opencode_dir).unwrap();

    let mut sleeper = Sleeper::spawn();
    let uri = "http://127.0.0.1:4199#legacy-1";
    let b = binding("bind:1", uri);
    let mut stored = StoredBinding::from(&b);
    stored.external_session_id = Some("ses_legacy_1".into());
    write_instance(
        &opencode_dir,
        "legacy-1",
        HostRecord {
            control_channel_uri: uri.into(),
            account_key: "oc-acct".into(),
            agent_id: Some("agent-1".into()),
            worktree: None,
            launcher: Some(sleeper.pid.clone()),
            isolation_version: 0,
            runtime_home: None,
            account_home: None,
        },
        &[stored],
    );

    let cfg = OpenCodeConfig { state_dir: opencode_dir.clone(), daemon_state_dir: Some(state_dir.clone()), ..OpenCodeConfig::default() };
    let adapter = OpenCodeServe::with_backend(cfg, Arc::new(NoopBackend));
    assert_eq!(adapter.reattach(&key("agent-1", "oc-acct"), &b).await.unwrap_err(), ReattachRefused::Mismatch);

    let provider = OpenCodeProvider::new(&ProviderSettings { state_dir: Some(state_dir), ..ProviderSettings::default() });
    let lifecycle = provider.lifecycle().expect("opencode lifecycle hook");
    let outcome = lifecycle.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &b, "ses_legacy_1").await.unwrap();
    assert_eq!(outcome, TerminateOutcome::NotRunning);
    sleeper.wait_reaped().await;
    assert_ne!(ProcfsHost.inspect(sleeper.pid.pid, &sleeper.pid.start_identity), Liveness::Alive);
    // Repeated retirement is idempotent.
    let again = lifecycle.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &b, "ses_legacy_1").await.unwrap();
    assert_eq!(again, TerminateOutcome::NotRunning);
}

#[tokio::test]
async fn multi_binding_legacy_host_returns_unbound_until_last_binding_retires() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-legacy-multi");
    let opencode_dir = dir.0.join("opencode");
    create_private_dir(&opencode_dir).unwrap();

    let mut sleeper = Sleeper::spawn();
    let uri = "http://127.0.0.1:4200#legacy-multi";
    let (b1, b2) = (binding("bind:1", uri), binding("bind:2", uri));
    write_instance(
        &opencode_dir,
        "legacy-multi",
        HostRecord {
            control_channel_uri: uri.into(),
            account_key: "oc-acct".into(),
            agent_id: None,
            worktree: None,
            launcher: Some(sleeper.pid.clone()),
            isolation_version: 0,
            runtime_home: None,
            account_home: None,
        },
        &[StoredBinding::from(&b1), StoredBinding::from(&b2)],
    );

    let hosts = OpenCodeLegacyHosts::new(opencode_dir, Duration::from_secs(2));
    assert_eq!(hosts.retire_for_owner(&ProcfsHost, &key("agent-a", "oc-acct"), &b1, "ses_1").await.unwrap(), TerminateOutcome::Unbound);
    assert_eq!(ProcfsHost.inspect(sleeper.pid.pid, &sleeper.pid.start_identity), Liveness::Alive);
    assert_eq!(hosts.retire_for_owner(&ProcfsHost, &key("agent-b", "oc-acct"), &b2, "ses_2").await.unwrap(), TerminateOutcome::NotRunning);
    sleeper.wait_reaped().await;
    assert_ne!(ProcfsHost.inspect(sleeper.pid.pid, &sleeper.pid.start_identity), Liveness::Alive);
}

#[tokio::test]
async fn refuses_current_version_wrong_owner_wrong_session_wrong_token_and_unknown_liveness() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-legacy-refusals");
    let opencode_dir = dir.0.join("opencode");
    create_private_dir(&opencode_dir).unwrap();

    let sleeper = Sleeper::spawn();
    let uri = "http://127.0.0.1:4201#legacy-guard";
    let b = binding("bind:1", uri);
    let mut stored = StoredBinding::from(&b);
    stored.external_session_id = Some("ses_real".into());
    write_instance(
        &opencode_dir,
        "legacy-guard",
        HostRecord {
            control_channel_uri: uri.into(),
            account_key: "oc-acct".into(),
            agent_id: Some("agent-1".into()),
            worktree: None,
            launcher: Some(sleeper.pid.clone()),
            isolation_version: 0,
            runtime_home: None,
            account_home: None,
        },
        &[stored],
    );

    let cur_uri = "http://127.0.0.1:4202#current-v1";
    let cur_b = binding("bind:cur", cur_uri);
    write_instance(
        &opencode_dir,
        "current-v1",
        HostRecord {
            control_channel_uri: cur_uri.into(),
            account_key: "oc-acct".into(),
            agent_id: Some("agent-1".into()),
            worktree: None,
            launcher: Some(sleeper.pid.clone()),
            isolation_version: HOST_ISOLATION_VERSION,
            runtime_home: Some(PathBuf::from("/tmp/rt")),
            account_home: None,
        },
        &[StoredBinding::from(&cur_b)],
    );

    let hosts = OpenCodeLegacyHosts::new(opencode_dir, Duration::from_secs(2));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &cur_b, "ses_cur").await, Err(PoolError::BindingMismatch(_))));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "other-acct"), &b, "ses_real").await, Err(PoolError::BindingMismatch(_))));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &b, "ses_wrong").await, Err(PoolError::BindingMismatch(_))));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &binding("bind:nope", uri), "ses_real").await, Err(PoolError::Unverified(_))));
    assert!(matches!(hosts.retire_for_owner(&UnknownHost, &key("agent-1", "oc-acct"), &b, "ses_real").await, Err(PoolError::Unverified(_))));
    assert_eq!(ProcfsHost.inspect(sleeper.pid.pid, &sleeper.pid.start_identity), Liveness::Alive);
}
