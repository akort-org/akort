use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::RwLock;
use serde_json::Value;
use tokio::sync::{Mutex, Notify};

use super::config::ExternalPoolConfig;
use super::http_worker::StreamableHttpWorker;
use super::stdio::StdioWorker;
use super::transport::{ResolvedTransport, resolve_transport_secrets};
use crate::mcp::McpError;
use crate::mcp::tools::ToolDefinition;
use crate::mcp_config::{ExternalMcpServerSpec, PoolKey};

pub(super) enum LiveBackend {
    Stdio(Box<StdioWorker>),
    StreamableHttp(StreamableHttpWorker),
}

impl LiveBackend {
    async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        match self {
            Self::Stdio(worker) => worker.rpc(method, params, timeout).await,
            Self::StreamableHttp(worker) => worker.rpc(method, params, timeout).await,
        }
    }

    pub(super) fn pid(&self) -> Option<u32> {
        match self {
            Self::Stdio(worker) => worker.pid,
            Self::StreamableHttp(_) => None,
        }
    }

    async fn terminate(&mut self, timeout: Duration) {
        match self {
            Self::Stdio(worker) => worker.terminate().await,
            Self::StreamableHttp(worker) => worker.terminate(timeout).await,
        }
    }

    async fn kill(&mut self, timeout: Duration) {
        match self {
            Self::Stdio(worker) => worker.kill().await,
            Self::StreamableHttp(worker) => worker.terminate(timeout).await,
        }
    }
}

pub(super) fn shutting_down_error() -> McpError {
    McpError::GateBlocked("external MCP pool is shutting down".into())
}

async fn shutdown_signalled(shutdown: &tokio::sync::watch::Receiver<bool>) {
    let mut shutdown = shutdown.clone();
    if shutdown.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

pub(super) struct PooledWorkerEntry {
    key: PoolKey,
    pub(super) spec: ExternalMcpServerSpec,
    shutdown: tokio::sync::watch::Receiver<bool>,
    pub(super) draining: AtomicBool,
    in_flight: AtomicUsize,
    drained_notify: Notify,
    pub(super) backend: Mutex<Option<LiveBackend>>,
    pub(super) cached_tools: RwLock<Option<Vec<ToolDefinition>>>,
}

impl PooledWorkerEntry {
    pub(super) fn new(
        spec: ExternalMcpServerSpec,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Arc<Self> {
        let key = spec.pool_key();
        Arc::new(Self {
            key,
            spec,
            shutdown,
            draining: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            drained_notify: Notify::new(),
            backend: Mutex::new(None),
            cached_tools: RwLock::new(None),
        })
    }

    pub(super) async fn ensure_and_rpc(
        &self,
        config: &ExternalPoolConfig,
        bound_roots: &HashMap<String, PathBuf>,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        tokio::select! {
            biased;
            () = shutdown_signalled(&self.shutdown) => Err(shutting_down_error()),
            res = self.locked_rpc(config, bound_roots, method, params) => res,
        }
    }

    async fn locked_rpc(
        &self,
        config: &ExternalPoolConfig,
        bound_roots: &HashMap<String, PathBuf>,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        let mut guard = self.backend.lock().await;
        if self.draining.load(Ordering::Acquire) {
            return Err(McpError::GateBlocked(format!(
                "external MCP server {:?} is draining",
                self.key.server_key
            )));
        }
        if guard.is_none() {
            let live = match resolve_transport_secrets(&self.spec.transport)? {
                ResolvedTransport::Stdio { command, args, env } => LiveBackend::Stdio(Box::new(
                    StdioWorker::spawn(
                        &self.key,
                        &command,
                        &args,
                        &env,
                        self.spec.workspace_root_flag.as_deref(),
                        config,
                        bound_roots,
                    )
                    .await?,
                )),
                ResolvedTransport::StreamableHttp { url, headers } => LiveBackend::StreamableHttp(
                    StreamableHttpWorker::connect(&url, &headers, config).await?,
                ),
            };
            *guard = Some(live);
        }
        let backend = guard
            .as_mut()
            .ok_or_else(|| McpError::Internal("external worker backend missing".into()))?;
        let res = backend.rpc(method, params, config.rpc_timeout).await;
        if let Err(McpError::Internal(_)) = &res {
            if let Some(mut dead) = guard.take() {
                dead.terminate(Duration::from_millis(500)).await;
            }
            *self.cached_tools.write() = None;
        }
        res
    }

    pub(super) async fn drain_and_stop(&self, timeout: Duration) {
        self.draining.store(true, Ordering::Release);
        self.wait_drained(tokio::time::Instant::now() + timeout)
            .await;
        let mut guard = self.backend.lock().await;
        if let Some(mut backend) = guard.take() {
            backend.terminate(Duration::from_secs(1)).await;
        }
        *self.cached_tools.write() = None;
    }

    pub(super) async fn wait_drained(&self, deadline: tokio::time::Instant) {
        loop {
            let notified = self.drained_notify.notified();
            if self.in_flight.load(Ordering::Acquire) == 0 {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    pub(super) async fn kill_backend(&self, deadline: tokio::time::Instant) -> bool {
        let Ok(mut guard) = tokio::time::timeout_at(deadline, self.backend.lock()).await else {
            return false;
        };
        *self.cached_tools.write() = None;
        let Some(mut backend) = guard.take() else {
            return false;
        };
        backend
            .kill(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await;
        true
    }
}

pub(super) struct InFlightGuard {
    entry: Arc<PooledWorkerEntry>,
}

impl InFlightGuard {
    pub(super) fn acquire(entry: Arc<PooledWorkerEntry>) -> Result<Self, McpError> {
        entry.in_flight.fetch_add(1, Ordering::AcqRel);
        let guard = Self { entry };
        if guard.entry.draining.load(Ordering::Acquire) {
            return Err(McpError::GateBlocked(format!(
                "external MCP server {:?} is draining",
                guard.entry.key.server_key
            )));
        }
        Ok(guard)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.entry.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.entry.drained_notify.notify_waiters();
        }
    }
}
