use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use akort_daemon_mission::harness::workspace::WorkspaceError;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

use super::config::ExternalPoolConfig;
use super::http_worker::extract_jsonrpc_result;
use super::stdio_launch::spawn_stdio_child;
use super::workspace_root::resolve_workspace_root;
use super::{MAX_EXTERNAL_RESPONSE_BYTES, MCP_PROTOCOL_VERSION};
use crate::mcp::McpError;
use crate::mcp_config::PoolKey;
use crate::process::ProcfsHost;
#[cfg(unix)]
use crate::process::{Liveness, ProcessHost};

pub(super) struct StdioWorker {
    child: Child,
    pub(super) pid: Option<u32>,
    #[cfg_attr(not(unix), allow(dead_code))]
    start_identity: Option<String>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    next_id: AtomicU64,
}

impl Drop for StdioWorker {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        let _ = self.child.start_kill();
    }
}

impl StdioWorker {
    pub(super) async fn spawn(
        key: &PoolKey,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        workspace_root_flag: Option<&str>,
        config: &ExternalPoolConfig,
        bound_roots: &HashMap<String, PathBuf>,
    ) -> Result<Self, McpError> {
        let mut spawn_args = args.to_vec();
        let workspace_path = if let Some(flag) = workspace_root_flag {
            if key.workspace_scope.trim().is_empty() {
                return Err(McpError::InvalidArgument(format!(
                    "external MCP server {:?} requires a non-empty workspace_scope for {flag}",
                    key.server_key
                )));
            }
            let resolved =
                resolve_workspace_root(&key.workspace_scope, &config.workspaces, bound_roots)
                    .map_err(|error| {
                        McpError::Unsupported(format!(
                            "external MCP server {:?} requires a resolvable workspace root for {:?} ({flag}): {error}",
                            key.server_key, key.workspace_scope
                        ))
                    })?;
            let canonical = std::fs::canonicalize(&resolved).map_err(|error| {
                McpError::Unsupported(format!(
                    "external MCP server {:?} workspace root {} is not accessible: {error}",
                    key.server_key,
                    resolved.display()
                ))
            })?;
            if !canonical.is_dir() {
                return Err(McpError::Unsupported(format!(
                    "external MCP server {:?} workspace root {} is not a directory",
                    key.server_key,
                    canonical.display()
                )));
            }
            let root_arg = canonical.to_str().ok_or_else(|| {
                McpError::InvalidArgument(format!(
                    "external MCP server {:?} workspace root is not valid UTF-8",
                    key.server_key
                ))
            })?;
            spawn_args.push(flag.to_owned());
            spawn_args.push(root_arg.to_owned());
            Some(canonical)
        } else {
            match resolve_workspace_root(&key.workspace_scope, &config.workspaces, bound_roots) {
                Ok(path) => Some(path),
                Err(WorkspaceError::Unknown(_)) => None,
                Err(error) => return Err(McpError::Unsupported(error.to_string())),
            }
        };
        let mut child = spawn_stdio_child(
            key,
            command,
            &spawn_args,
            env,
            workspace_path.as_deref(),
            config,
        )?;
        let pid = child.id();
        let start_identity = pid.and_then(ProcfsHost::start_identity);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Internal("stdio worker missing stdin pipe".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Internal("stdio worker missing stdout pipe".into()))?;
        let stderr_task = child.stderr.take().map(|stderr| {
            let server_key = key.server_key.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                tracing::debug!(server_key = %server_key, "external mcp stderr: {trimmed}");
                            }
                        }
                    }
                }
            })
        });
        let mut worker = Self {
            child,
            pid,
            start_identity,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr_task,
            next_id: AtomicU64::new(1),
        };
        if let Err(err) = worker.handshake(config.rpc_timeout).await {
            worker.terminate().await;
            return Err(err);
        }
        Ok(worker)
    }

    async fn handshake(&mut self, timeout: Duration) -> Result<(), McpError> {
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "akortd",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = self.rpc("initialize", init_params, timeout).await?;
        self.notify("notifications/initialized", json!({}), timeout)
            .await?;
        Ok(())
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), McpError> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| McpError::Internal("stdio worker stdin closed".into()))?;
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        tokio::time::timeout(timeout, async {
            stdin.write_all(line.as_bytes()).await.map_err(|err| {
                McpError::Internal(format!("write stdio MCP notification: {err}"))
            })?;
            stdin
                .flush()
                .await
                .map_err(|err| McpError::Internal(format!("flush stdio MCP notification: {err}")))
        })
        .await
        .map_err(|_| McpError::Internal(format!("stdio external MCP timed out on {method}")))?
    }

    pub(super) async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut encoded = serde_json::to_string(&req)?;
        encoded.push('\n');
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| McpError::Internal("stdio worker stdin closed".into()))?;
        let stdout = &mut self.stdout;

        tokio::time::timeout(timeout, async {
            stdin
                .write_all(encoded.as_bytes())
                .await
                .map_err(|err| McpError::Internal(format!("write stdio MCP request: {err}")))?;
            stdin
                .flush()
                .await
                .map_err(|err| McpError::Internal(format!("flush stdio MCP request: {err}")))?;
            let mut raw = Vec::new();
            loop {
                raw.clear();
                let n = read_bounded_line(stdout, &mut raw, MAX_EXTERNAL_RESPONSE_BYTES).await?;
                if n == 0 {
                    return Err(McpError::Internal(
                        "stdio external MCP worker closed stdout before responding".into(),
                    ));
                }
                let text = std::str::from_utf8(&raw).map_err(|err| {
                    McpError::Internal(format!("stdio external MCP returned invalid UTF-8: {err}"))
                })?;
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
                    McpError::Internal(format!("stdio external MCP returned invalid JSON: {err}"))
                })?;
                let Some(resp_id) = parsed.get("id") else {
                    continue;
                };
                if resp_id.as_u64() != Some(id) {
                    continue;
                }
                return extract_jsonrpc_result(parsed);
            }
        })
        .await
        .map_err(|_| McpError::Internal(format!("stdio external MCP timed out on {method}")))?
    }

    pub(super) async fn terminate(&mut self) {
        self.stdin.take();
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(150), self.child.wait()).await
        {
            if let Some(task) = self.stderr_task.take() {
                task.abort();
            }
            return;
        }
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            signal_verified_process_group(
                pid,
                self.start_identity.as_deref(),
                rustix::process::Signal::TERM,
            );
        }
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await
        {
            if let Some(task) = self.stderr_task.take() {
                task.abort();
            }
            return;
        }
        self.kill().await;
    }

    pub(super) async fn kill(&mut self) {
        self.stdin.take();
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            signal_verified_process_group(
                pid,
                self.start_identity.as_deref(),
                rustix::process::Signal::KILL,
            );
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

#[cfg(unix)]
fn signal_verified_process_group(
    pid: u32,
    start_identity: Option<&str>,
    signal: rustix::process::Signal,
) {
    if let Some(expected) = start_identity
        && ProcfsHost.inspect(pid, expected) != Liveness::Alive
    {
        return;
    }
    let Ok(raw_pid) = i32::try_from(pid) else {
        return;
    };
    let Some(typed_pid) = rustix::process::Pid::from_raw(raw_pid) else {
        return;
    };
    if rustix::process::kill_process_group(typed_pid, signal).is_err() {
        let _ = rustix::process::kill_process(typed_pid, signal);
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, McpError> {
    let mut total = 0usize;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|err| McpError::Internal(format!("read stdio MCP stdout: {err}")))?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = pos + 1;
            if total + chunk_len > max_bytes {
                return Err(McpError::Internal(
                    "stdio external MCP response exceeded 16 MiB bound".into(),
                ));
            }
            buf.extend_from_slice(&available[..chunk_len]);
            reader.consume(chunk_len);
            total += chunk_len;
            return Ok(total);
        }
        let chunk_len = available.len();
        if total + chunk_len > max_bytes {
            return Err(McpError::Internal(
                "stdio external MCP response exceeded 16 MiB bound".into(),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
        total += chunk_len;
    }
}
