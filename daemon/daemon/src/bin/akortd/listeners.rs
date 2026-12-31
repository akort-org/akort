use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_runtime::daemon::AkortDaemon;

/// The `(dev, ino)` of a socket file this process created.
#[cfg(unix)]
fn socket_identity(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).map(|meta| (meta.dev(), meta.ino()))
}

/// Removes the socket files it created when dropped, never a successor's file that replaced one at the same path.
#[derive(Default)]
pub(super) struct SocketFiles(pub(super) Vec<(PathBuf, (u64, u64))>);

impl SocketFiles {
    /// Records a just-bound socket; without its identity the file is removed now, since no later drop could tell it is ours.
    #[cfg(unix)]
    pub(super) fn track(&mut self, path: PathBuf) -> std::io::Result<()> {
        match socket_identity(&path) {
            Ok(identity) => {
                self.0.push((path, identity));
                Ok(())
            }
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                Err(error)
            }
        }
    }
}

impl Drop for SocketFiles {
    fn drop(&mut self) {
        #[cfg(unix)]
        for (path, created) in &self.0 {
            if socket_identity(path).is_ok_and(|current| current == *created) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Every listener akortd serves; bound before any pre-boot task starts, so a bind failure has nothing to drain.
pub(super) struct Listeners {
    #[cfg(unix)]
    pub(super) uds: (PathBuf, tokio::net::UnixListener),
    #[cfg(unix)]
    pub(super) mcp_uds: (PathBuf, tokio::net::UnixListener),
    #[cfg(windows)]
    pub(super) pipe: akort_daemon_kernel::ipc::NamedPipeListener,
    pub(super) tcp: Option<(tokio::net::TcpListener, SocketAddr)>,
    pub(super) tls: Option<(tokio::net::TcpListener, SocketAddr)>,
    pub(super) sockets: SocketFiles,
}

pub(super) async fn bind_listeners(
    daemon: &AkortDaemon,
    state_dir: &std::path::Path,
    listen: Option<SocketAddr>,
    listen_tls: Option<SocketAddr>,
) -> Result<Listeners, String> {
    // TCP and TLS bind first, so their failure never creates an IPC socket file.
    let tcp = match listen {
        Some(addr) => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|error| format!("cannot listen on {addr}: {error}"))?;
            let bound = listener
                .local_addr()
                .map_err(|error| format!("cannot read listener address: {error}"))?;
            daemon
                .check_plaintext_listener(bound)
                .map_err(|error| error.to_string())?;
            Some((listener, bound))
        }
        None => None,
    };
    let tls = match listen_tls {
        Some(addr) => {
            let bound = async {
                let listener = tokio::net::TcpListener::bind(addr).await?;
                let bound = listener.local_addr()?;
                Ok::<_, std::io::Error>((listener, bound))
            };
            Some(
                bound
                    .await
                    .map_err(|error| format!("cannot listen for TLS on {addr}: {error}"))?,
            )
        }
        None => None,
    };
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut sockets = SocketFiles::default();
    #[cfg(unix)]
    let uds = {
        let path = state_dir.join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE);
        let listener = akort_daemon_kernel::ipc::bind_uds(&path)
            .await
            .map_err(|error| format!("cannot bind unix socket {}: {error}", path.display()))?;
        sockets
            .track(path.clone())
            .map_err(|error| format!("cannot identify unix socket {}: {error}", path.display()))?;
        (path, listener)
    };
    #[cfg(unix)]
    let mcp_uds = {
        let path = state_dir.join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE);
        let listener = akort_daemon_mcp::mcp::bind_mcp_uds(&path)
            .await
            .map_err(|error| format!("cannot bind MCP unix socket {}: {error}", path.display()))?;
        sockets.track(path.clone()).map_err(|error| {
            format!(
                "cannot identify MCP unix socket {}: {error}",
                path.display()
            )
        })?;
        (path, listener)
    };
    #[cfg(windows)]
    let pipe = {
        let _ = state_dir;
        akort_daemon_kernel::ipc::NamedPipeListener::bind_current_user()
            .map_err(|error| format!("cannot bind the owner named pipe: {error}"))?
    };
    #[cfg(not(any(unix, windows)))]
    let _ = state_dir;
    Ok(Listeners {
        #[cfg(unix)]
        uds,
        #[cfg(unix)]
        mcp_uds,
        #[cfg(windows)]
        pipe,
        tcp,
        tls,
        sockets,
    })
}

/// First listener error; recording it stops every sibling listener so they drain before `run` returns it.
pub(super) struct ListenerFailure {
    pub(super) stop: Arc<tokio::sync::watch::Sender<bool>>,
    pub(super) first: std::sync::Mutex<Option<akort_daemon_kernel::error::DaemonError>>,
}

impl ListenerFailure {
    pub(super) async fn guard(
        &self,
        listener: impl Future<Output = Result<(), akort_daemon_kernel::error::DaemonError>>,
    ) {
        if let Err(error) = listener.await {
            self.first
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert(error);
            self.stop.send_replace(true);
        }
    }

    pub(super) fn take(&self) -> Option<akort_daemon_kernel::error::DaemonError> {
        self.first
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}
