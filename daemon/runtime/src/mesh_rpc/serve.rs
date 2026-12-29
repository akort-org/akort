//! The mesh listener serving the daemon's full router.

use std::future::Future;
use std::sync::Arc;

use tokio::net::TcpListener;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::mesh::transport::{ListenerConfig, check_listener, mesh_server, serve_tls_router};

/// Accepts connections until shutdown, building one `ConnCtx` per connection.
pub async fn serve(daemon: Arc<AkortDaemon>, config: ListenerConfig) -> Result<(), DaemonError> {
    serve_with_shutdown(daemon, config, std::future::pending()).await
}

pub async fn serve_with_shutdown(
    daemon: Arc<AkortDaemon>,
    config: ListenerConfig,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), DaemonError> {
    check_listener(&config)?;
    let listener = TcpListener::bind(config.addr).await?;
    if config.tls {
        serve_tls_listener_with_shutdown(daemon, listener, shutdown).await
    } else {
        crate::server::serve_with_shutdown(listener, daemon, shutdown).await
    }
}

/// Serves pinned TLS on a bound listener: ALPN `h2` gets an exporter binding, `akort-mesh/1` runs IK first.
pub async fn serve_tls_listener_with_shutdown(
    daemon: Arc<AkortDaemon>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), DaemonError> {
    let core = daemon.core().clone();
    let router = crate::router_with(mesh_server(), daemon);
    serve_tls_router(&core, router, listener, shutdown).await
}
