//! Owner-authorized retirement of legacy OpenCode hosts that lack verified XDG isolation.

use std::path::{Path, PathBuf};
use std::time::Duration;

use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_daemon_kernel::Io;
use akort_providers::pool::{
    PoolError, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, in_process_launch,
    terminate_verified,
};
use akort_providers::provider::Lifecycle;
use bytes::Bytes;
use http::{Method, Request, StatusCode, header::AUTHORIZATION};
use http_body_util::{BodyExt, Full};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::oauth_lease::OAuthLeaseTable;
use crate::{
    BINDINGS_FILE, Endpoint, HOST_FILE, HOST_ISOLATION_VERSION, HostPid, HostRecord,
    MAX_RESPONSE_BYTES, OpenCodeHost, PASSWORD_FILE, StoredBinding, authorization, new_client,
    parse_host_uri, query_escape, write_durably,
};

const LEGACY_INFO_TIMEOUT: Duration = Duration::from_secs(2);
const LEGACY_INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);

fn unverified(msg: impl std::fmt::Display) -> PoolError {
    PoolError::Unverified(format!("opencode: {msg}"))
}

fn mismatch(msg: impl std::fmt::Display) -> PoolError {
    PoolError::BindingMismatch(format!("opencode: {msg}"))
}

/// Retires pre-isolation OpenCode hosts (`isolation_version < HOST_ISOLATION_VERSION`) once reattach refuses them.
pub(crate) struct OpenCodeLegacyHosts {
    state_dir: PathBuf,
    retiring: tokio::sync::Mutex<()>,
    grace: Duration,
}

impl OpenCodeLegacyHosts {
    pub(crate) fn new(state_dir: PathBuf, grace: Duration) -> Self {
        Self { state_dir, retiring: tokio::sync::Mutex::new(()), grace }
    }

    async fn retire(
        &self,
        host: &dyn ProcessHost,
        key: &SessionKey,
        binding: &SessionBinding,
        external_session_id: &str,
    ) -> Result<TerminateOutcome, PoolError> {
        let uri = binding.control_channel_uri.as_deref().ok_or_else(|| unverified("binding has no control channel uri"))?;
        let (endpoint, instance_id) = parse_host_uri(uri).ok_or_else(|| unverified("invalid legacy host control channel uri"))?;
        let _guard = self.retiring.lock().await;
        let dir = open_legacy_dir(&self.state_dir, &instance_id)?;
        let record: HostRecord = read_json_nofollow(&dir, HOST_FILE)?.ok_or_else(|| unverified("legacy host has no record"))?;
        if record.control_channel_uri != uri {
            return Err(mismatch("legacy host record uri differs from binding"));
        }
        if record.isolation_version == HOST_ISOLATION_VERSION && record.runtime_home.is_some() {
            return Err(mismatch("host already has verified XDG isolation; refusing legacy retirement"));
        }
        if record.account_key != key.account_key || record.agent_id.as_deref().is_some_and(|id| id != key.agent_id) {
            return Err(mismatch("legacy host belongs to another account or agent"));
        }
        if external_session_id.trim().is_empty() {
            return Err(mismatch("external session id is empty"));
        }
        let mut bindings: Vec<StoredBinding> = read_json_nofollow(&dir, BINDINGS_FILE)?.unwrap_or_default();
        let stored_idx = bindings
            .iter()
            .position(|b| b.session_bind_token == binding.session_bind_token)
            .ok_or_else(|| unverified("legacy host has no record of this binding"))?;
        if SessionBinding::from(bindings[stored_idx].clone()) != *binding {
            return Err(mismatch("stored legacy binding differs"));
        }
        if bindings[stored_idx].external_session_id.as_deref().is_some_and(|id| id != external_session_id) {
            return Err(mismatch("stored legacy binding names another session"));
        }
        let pid = resolve_legacy_pid(&dir, &endpoint, &record).await?;
        let clear_legacy_oauth = || {
            if let Some(acct_home) = record.account_home.as_deref() {
                OAuthLeaseTable::new(&self.state_dir).clear_dead_legacy_lease_for_account(
                    acct_home,
                    record.runtime_home.as_deref(),
                    Some(&pid),
                );
            }
        };
        match host.inspect(pid.pid, &pid.start_identity) {
            Liveness::Exited | Liveness::Reused => {
                clear_legacy_oauth();
                cleanup_socket_dir(&endpoint);
                return Ok(TerminateOutcome::NotRunning);
            }
            Liveness::Unknown => return Err(unverified(format!("liveness of legacy host pid {} is unknown", pid.pid))),
            Liveness::Alive => {}
        }
        let has_other_active = bindings
            .iter()
            .any(|b| !b.unbound && b.session_bind_token != binding.session_bind_token);
        if has_other_active {
            if !bindings[stored_idx].unbound {
                interrupt_legacy_session(&dir, &endpoint, external_session_id).await?;
                bindings[stored_idx].unbound = true;
                let bytes = serde_json::to_vec(&bindings)
                    .map_err(|e| PoolError::Launch(format!("opencode: encoding bindings: {e}")))?;
                write_durably(&dir, BINDINGS_FILE, &bytes)?;
            }
            return Ok(TerminateOutcome::Unbound);
        }
        stop_legacy_host(host, &pid, binding, self.grace).await?;
        clear_legacy_oauth();
        if !std::mem::replace(&mut bindings[stored_idx].unbound, true) {
            let bytes = serde_json::to_vec(&bindings)
                .map_err(|e| PoolError::Launch(format!("opencode: encoding bindings: {e}")))?;
            let _ = write_durably(&dir, BINDINGS_FILE, &bytes);
        }
        cleanup_socket_dir(&endpoint);
        Ok(TerminateOutcome::NotRunning)
    }
}

async fn interrupt_legacy_session(
    dir: &Path,
    endpoint: &Endpoint,
    external_session_id: &str,
) -> Result<(), PoolError> {
    let refuse = || unverified("legacy host did not confirm session interrupt; refusing partial retirement");
    let pw_bytes = read_bytes_nofollow(dir, PASSWORD_FILE)?.ok_or_else(refuse)?;
    let password = String::from_utf8(pw_bytes).map_err(|_| refuse())?;
    let host = OpenCodeHost::for_endpoint(endpoint.clone(), dir.to_path_buf(), password.trim(), LEGACY_INTERRUPT_TIMEOUT)
        .map_err(|_| refuse())?;
    let path = format!("/api/session/{}/interrupt", query_escape(external_session_id));
    let reply = host.call(Method::POST, &path, None).await.map_err(|_| refuse())?;
    if reply.status.is_success() {
        return Ok(());
    }
    if reply.status == StatusCode::NOT_FOUND {
        let not_confirmed = || unverified("legacy host returned 404 on interrupt without confirming session absence");
        let list = host.call(Method::GET, "/api/session", None).await.map_err(|_| not_confirmed())?;
        if list.status == StatusCode::OK && session_absent_in_list(&list.body, external_session_id) {
            return Ok(());
        }
        return Err(not_confirmed());
    }
    Err(refuse())
}

fn session_absent_in_list(body: &[u8], external_session_id: &str) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let items = match &value {
        Value::Array(items) => items,
        Value::Object(obj) => {
            if obj.get("cursor").and_then(|c| c.get("next")).is_some_and(|n| !n.is_null()) {
                return false;
            }
            let Some(items) = obj.get("data").and_then(Value::as_array) else {
                return false;
            };
            items
        }
        _ => return false,
    };
    items.iter().all(|item| {
        item.as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
            .is_some_and(|id| id != external_session_id)
    })
}

fn cleanup_socket_dir(endpoint: &Endpoint) {
    if let Endpoint::Unix(sock) = endpoint
        && let Some(socket_dir) = sock.parent()
    {
        let _ = std::fs::remove_dir_all(socket_dir);
    }
}

fn open_legacy_dir(state_dir: &Path, instance_id: &str) -> Result<PathBuf, PoolError> {
    let dir = state_dir.join(instance_id);
    let meta = std::fs::symlink_metadata(&dir).map_err(|_| unverified(format!("legacy host dir {instance_id} missing")))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(unverified(format!("legacy host dir {instance_id} must be a real directory")));
    }
    Ok(dir)
}

fn read_bytes_nofollow(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, PoolError> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open, openat};
        use rustix::io::Errno;
        use std::io::Read;
        let dir_fd = open(dir, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(|e| unverified(format!("opening legacy dir: {e}")))?;
        let fd = match openat(&dir_fd, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(unverified(format!("opening legacy {name}: {e}"))),
        };
        let mut bytes = Vec::new();
        std::fs::File::from(fd).read_to_end(&mut bytes).map_err(|e| unverified(format!("reading {name}: {e}")))?;
        Ok(Some(bytes))
    }
    #[cfg(not(unix))]
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(unverified(format!("reading {name}: {e}"))),
    }
}

fn read_json_nofollow<T: DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>, PoolError> {
    let Some(bytes) = read_bytes_nofollow(dir, name)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| unverified(format!("corrupt legacy {name}: {e}")))
}

async fn resolve_legacy_pid(dir: &Path, endpoint: &Endpoint, record: &HostRecord) -> Result<HostPid, PoolError> {
    if let Some(pid) = &record.launcher {
        return Ok(pid.clone());
    }
    let Endpoint::Tcp(base) = endpoint else {
        return Err(unverified("legacy Unix host has no launcher pid"));
    };
    let pw_bytes = read_bytes_nofollow(dir, PASSWORD_FILE)?
        .ok_or_else(|| unverified("legacy TCP host has no verifiable launcher pid"))?;
    let password = String::from_utf8(pw_bytes).map_err(|_| unverified("legacy host password unreadable"))?;
    let auth = authorization(password.trim()).map_err(|_| unverified("invalid legacy host password"))?;
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("{base}/api/info"))
        .header(AUTHORIZATION, auth)
        .body(Full::new(Bytes::new()))
        .map_err(|e| unverified(format!("building info request: {e}")))?;
    let resp = tokio::time::timeout(LEGACY_INFO_TIMEOUT, new_client().request(req))
        .await
        .map_err(|_| unverified("legacy TCP host /api/info timed out"))?
        .map_err(|_| unverified("legacy TCP host has no verifiable launcher pid"))?;
    if !resp.status().is_success() {
        return Err(unverified("legacy TCP host /api/info failed"));
    }
    let body = http_body_util::Limited::new(resp.into_body(), MAX_RESPONSE_BYTES)
        .collect()
        .await
        .map_err(|_| unverified("reading legacy /api/info failed"))?
        .to_bytes();
    let info: Value = serde_json::from_slice(&body).map_err(|_| unverified("legacy /api/info not JSON"))?;
    let pid = info["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).ok_or_else(|| unverified("legacy /api/info has no pid"))?;
    let start_identity = ProcfsHost::start_identity(pid)
        .ok_or_else(|| unverified(format!("legacy host pid {pid} has no start identity")))?;
    Ok(HostPid { pid, start_identity })
}

async fn stop_legacy_host(host: &dyn ProcessHost, pid: &HostPid, binding: &SessionBinding, grace: Duration) -> Result<(), PoolError> {
    let launch = SessionLaunch {
        pid: Some(pid.pid),
        start_identity: Some(pid.start_identity.clone()),
        ..in_process_launch("host".into(), binding)
    };
    if terminate_verified(host, &launch)? == TerminateOutcome::NotRunning || wait_exited(host, pid, grace).await {
        return Ok(());
    }
    Err(unverified(format!("legacy host pid {} did not exit after SIGTERM", pid.pid)))
}

async fn wait_exited(host: &dyn ProcessHost, pid: &HostPid, grace: Duration) -> bool {
    let inspect = || host.inspect(pid.pid, &pid.start_identity);
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        use tokio::io::{Interest, unix::AsyncFd};
        let pidfd = i32::try_from(pid.pid).ok().and_then(Pid::from_raw).and_then(|r| pidfd_open(r, PidfdFlags::empty()).ok());
        if let Some(pidfd) = pidfd && inspect() == Liveness::Alive {
            #[allow(deprecated)]
            let Ok(watch) = AsyncFd::with_interest(pidfd, Interest::READABLE) else { return false; };
            return matches!(tokio::time::timeout(grace, watch.readable()).await, Ok(Ok(_)));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let deadline = tokio::time::Instant::now() + grace;
        while inspect() == Liveness::Alive && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    matches!(inspect(), Liveness::Exited | Liveness::Reused)
}

impl Lifecycle for OpenCodeLegacyHosts {
    fn retire_for_owner<'a>(
        &'a self,
        host: &'a dyn ProcessHost,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
        external_session_id: &'a str,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(self.retire(host, key, binding, external_session_id))
    }
}

#[cfg(all(test, unix))]
#[path = "lifecycle_tests.rs"]
mod tests;
