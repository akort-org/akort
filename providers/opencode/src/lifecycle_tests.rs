use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_providers::pool::{
    LaunchSpec, PoolError, ReattachRefused, RuntimeAdapter, SessionBinding, SessionKey,
    TerminateOutcome,
};
use akort_providers::provider::{Lifecycle, Provider, ProviderSettings};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::lifecycle::OpenCodeLegacyHosts;
use crate::provider::OpenCodeProvider;
use crate::{
    AgentServe, BINDINGS_FILE, HOST_FILE, HOST_ISOLATION_VERSION, HostPid, HostRecord,
    OpenCodeConfig, OpenCodeServe, PASSWORD_FILE, ServeBackend, ServeListener, StoredBinding,
    create_private_dir, write_durably, write_record,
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
    SessionKey { agent_id: agent_id.into(), harness_key: "opencode".into(), provider_key: "opencode".into(), account_key: account_key.into() }
}

fn binding(token: &str, uri: &str) -> SessionBinding {
    SessionBinding { resume_attempt_id: "r1".into(), session_gen: 1, session_bind_token: token.into(), control_channel_uri: Some(uri.into()) }
}

fn write_instance(opencode_dir: &Path, instance_id: &str, record: HostRecord, stored: &[StoredBinding]) -> PathBuf {
    let dir = opencode_dir.join(instance_id);
    create_private_dir(&dir).unwrap();
    write_record(&dir, &record).unwrap();
    write_durably(&dir, BINDINGS_FILE, &serde_json::to_vec(stored).unwrap()).unwrap();
    dir
}

struct LoopbackBackend(AtomicU32);
impl ServeBackend for LoopbackBackend {
    fn start<'a>(&'a self, _: &'a Path, _: u16, _: &'a str, _: &'a BTreeMap<String, String>) -> akort_daemon_kernel::Io<'a, Result<(), PoolError>> {
        Box::pin(async { Ok(()) })
    }
    fn uses_contained_launch(&self) -> bool { true }
    fn start_for_agent<'a>(&'a self, serve: &'a AgentServe<'a>) -> akort_daemon_kernel::Io<'a, Result<ServeListener, PoolError>> {
        let port = serve.port;
        Box::pin(async move {
            let pid = self.0.fetch_add(1, Ordering::SeqCst);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| PoolError::Launch(e.to_string()))?;
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let line = req.lines().next().unwrap_or("");
                        if line.starts_with("GET /api/event ") {
                            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n").await;
                            let mut sink = [0u8; 64];
                            while sock.read(&mut sink).await.unwrap_or(0) > 0 {}
                            return;
                        }
                        let body = if line.starts_with("GET /api/info ") {
                            format!(r#"{{"pid":{pid}}}"#)
                        } else if let Some((_, raw)) = req.split_once("\r\n\r\n") {
                            let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
                            json!({ "data": { "id": v["id"], "metadata": v["metadata"] } }).to_string()
                        } else {
                            "{}".into()
                        };
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            Ok(ServeListener::Tcp { pid: Some(HostPid { pid, start_identity: format!("mock:{pid}") }) })
        })
    }
    fn identify(&self, pid: u32) -> Option<HostPid> { Some(HostPid { pid, start_identity: format!("mock:{pid}") }) }
    fn is_alive(&self, _: &HostPid) -> bool { true }
    fn stop<'a>(&'a self, _: &'a HostPid) -> akort_daemon_kernel::Io<'a, Result<(), PoolError>> { Box::pin(async { Ok(()) }) }
}

struct UnknownHost;
impl ProcessHost for UnknownHost {
    fn inspect(&self, _: u32, _: &str) -> Liveness { Liveness::Unknown }
}

#[tokio::test]
async fn legacy_host_refused_by_reattach_is_retired_and_fresh_v2_launch_succeeds() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-legacy-retire");
    let (state_dir, worktree) = (dir.0.join("state"), dir.0.join("wt"));
    let opencode_dir = state_dir.join("opencode");
    create_private_dir(&opencode_dir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();

    // Both v0 and v1 records are retired as legacy once HOST_ISOLATION_VERSION == 2.
    for (inst, version, port) in [("legacy-v0", 0u32, 4198u16), ("legacy-v1", 1u32, 4199u16)] {
        let mut sleeper = Sleeper::spawn();
        let uri = format!("http://127.0.0.1:{port}#{inst}");
        let b = binding("bind:1", &uri);
        let mut stored = StoredBinding::from(&b);
        stored.external_session_id = Some("ses_legacy_1".into());
        write_instance(&opencode_dir, inst, HostRecord {
            control_channel_uri: uri,
            account_key: "oc-acct".into(),
            agent_id: Some("agent-1".into()),
            worktree: None,
            launcher: Some(sleeper.pid.clone()),
            isolation_version: version,
            runtime_home: (version == 1).then(|| PathBuf::from("/tmp/old-rt")),
            account_home: None,
        }, &[stored]);

        let cfg = OpenCodeConfig { state_dir: opencode_dir.clone(), daemon_state_dir: Some(state_dir.clone()), ..OpenCodeConfig::default() };
        let adapter = OpenCodeServe::with_backend(cfg, Arc::new(LoopbackBackend(AtomicU32::new(60_000))));
        assert_eq!(adapter.reattach(&key("agent-1", "oc-acct"), &b).await.unwrap_err(), ReattachRefused::Mismatch);

        let provider = OpenCodeProvider::new(&ProviderSettings { state_dir: Some(state_dir.clone()), ..ProviderSettings::default() });
        let lifecycle = provider.lifecycle().expect("opencode lifecycle hook");
        assert_eq!(lifecycle.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &b, "ses_legacy_1").await.unwrap(), TerminateOutcome::NotRunning);
        sleeper.wait_reaped().await;
        assert_ne!(ProcfsHost.inspect(sleeper.pid.pid, &sleeper.pid.start_identity), Liveness::Alive);
        assert_eq!(lifecycle.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &b, "ses_legacy_1").await.unwrap(), TerminateOutcome::NotRunning);
    }

    let cfg = OpenCodeConfig { state_dir: opencode_dir.clone(), daemon_state_dir: Some(state_dir), ..OpenCodeConfig::default() };
    let adapter = OpenCodeServe::with_backend(cfg, Arc::new(LoopbackBackend(AtomicU32::new(61_000))));
    let spec = LaunchSpec { cwd: worktree, ..LaunchSpec::default() };
    let prepared = adapter.prepare(&key("agent-1", "oc-acct"), &spec).await.unwrap();
    let fresh_binding = SessionBinding::fresh(prepared);
    let launched = adapter.spawn(&key("agent-1", "oc-acct"), &spec, &fresh_binding).await.unwrap();
    let (_, inst_id) = launched.control_channel_uri.as_deref().unwrap().rsplit_once('#').unwrap();
    let rec: HostRecord = serde_json::from_slice(&std::fs::read(opencode_dir.join(inst_id).join(HOST_FILE)).unwrap()).unwrap();
    assert_eq!(rec.isolation_version, 2);
    assert_eq!(rec.isolation_version, HOST_ISOLATION_VERSION);
}

#[tokio::test]
async fn multi_binding_legacy_host_requires_confirmed_interrupt_before_unbound() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-legacy-multi");
    let opencode_dir = dir.0.join("opencode");
    create_private_dir(&opencode_dir).unwrap();

    // Unreachable multi-binding host refuses partial retirement without setting unbound = true.
    let dead_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let closed_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let sleeper_unreach = Sleeper::spawn();
    let unreach_uri = format!("http://127.0.0.1:{closed_port}#legacy-unreach");
    let (u1, u2) = (binding("bind:u1", &unreach_uri), binding("bind:u2", &unreach_uri));
    let unreach_dir = write_instance(&opencode_dir, "legacy-unreach", HostRecord {
        control_channel_uri: unreach_uri, account_key: "oc-acct".into(), agent_id: None, worktree: None,
        launcher: Some(sleeper_unreach.pid.clone()), isolation_version: 0, runtime_home: None, account_home: None,
    }, &[StoredBinding::from(&u1), StoredBinding::from(&u2)]);
    write_durably(&unreach_dir, PASSWORD_FILE, b"pw-unreach").unwrap();
    let hosts = OpenCodeLegacyHosts::new(opencode_dir.clone(), Duration::from_secs(2));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-a", "oc-acct"), &u1, "ses_u1").await, Err(PoolError::Unverified(_))));
    let stored_unreach: Vec<StoredBinding> = serde_json::from_slice(&std::fs::read(unreach_dir.join(BINDINGS_FILE)).unwrap()).unwrap();
    assert!(stored_unreach.iter().all(|b| !b.unbound));

    // Reachable multi-binding host confirms POST /api/session/{id}/interrupt before returning Unbound.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen_srv = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            seen_srv.lock().push(req);
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await;
        }
    });

    let mut sleeper = Sleeper::spawn();
    let uri = format!("http://127.0.0.1:{port}#legacy-multi");
    let (b1, b2) = (binding("bind:1", &uri), binding("bind:2", &uri));
    let inst_dir = write_instance(&opencode_dir, "legacy-multi", HostRecord {
        control_channel_uri: uri, account_key: "oc-acct".into(), agent_id: None, worktree: None,
        launcher: Some(sleeper.pid.clone()), isolation_version: 0, runtime_home: None, account_home: None,
    }, &[StoredBinding::from(&b1), StoredBinding::from(&b2)]);
    write_durably(&inst_dir, PASSWORD_FILE, b"secret-pw").unwrap();

    assert_eq!(hosts.retire_for_owner(&ProcfsHost, &key("agent-a", "oc-acct"), &b1, "ses_1").await.unwrap(), TerminateOutcome::Unbound);
    assert!(seen.lock().iter().any(|r| r.starts_with("POST /api/session/ses_1/interrupt ")));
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
    write_instance(&opencode_dir, "legacy-guard", HostRecord {
        control_channel_uri: uri.into(), account_key: "oc-acct".into(), agent_id: Some("agent-1".into()), worktree: None,
        launcher: Some(sleeper.pid.clone()), isolation_version: 0, runtime_home: None, account_home: None,
    }, &[stored]);

    let cur_uri = "http://127.0.0.1:4202#current-v2";
    let cur_b = binding("bind:cur", cur_uri);
    write_instance(&opencode_dir, "current-v2", HostRecord {
        control_channel_uri: cur_uri.into(), account_key: "oc-acct".into(), agent_id: Some("agent-1".into()), worktree: None,
        launcher: Some(sleeper.pid.clone()), isolation_version: HOST_ISOLATION_VERSION, runtime_home: Some(PathBuf::from("/tmp/rt")), account_home: None,
    }, &[StoredBinding::from(&cur_b)]);

    let hosts = OpenCodeLegacyHosts::new(opencode_dir, Duration::from_secs(2));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &cur_b, "ses_cur").await, Err(PoolError::BindingMismatch(_))));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "other-acct"), &b, "ses_real").await, Err(PoolError::BindingMismatch(_))));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &b, "ses_wrong").await, Err(PoolError::BindingMismatch(_))));
    assert!(matches!(hosts.retire_for_owner(&ProcfsHost, &key("agent-1", "oc-acct"), &binding("bind:nope", uri), "ses_real").await, Err(PoolError::Unverified(_))));
    assert!(matches!(hosts.retire_for_owner(&UnknownHost, &key("agent-1", "oc-acct"), &b, "ses_real").await, Err(PoolError::Unverified(_))));
    assert_eq!(ProcfsHost.inspect(sleeper.pid.pid, &sleeper.pid.start_identity), Liveness::Alive);
}
