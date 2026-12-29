//! Mode 2 on the daemon's full router.

use std::sync::Arc;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::mesh::coord_tunnel::{self, CoordConfig, CoordHttp, CoordTunnel, TunnelConnector};
use crate::mesh::transport::mesh_server;

/// Mode 2 on/off. Off returns `None` and opens nothing; drop the previous handle to turn it off.
pub fn start(
    daemon: &Arc<AkortDaemon>,
    config: CoordConfig,
) -> Result<Option<CoordTunnel>, DaemonError> {
    let router = || crate::router_with(mesh_server(), daemon.clone());
    coord_tunnel::start(daemon, router, config)
}

pub fn start_with<C: TunnelConnector, H: CoordHttp>(
    daemon: &Arc<AkortDaemon>,
    config: &CoordConfig,
    connector: C,
    http: H,
) -> Result<Option<CoordTunnel<H>>, DaemonError> {
    let router = || crate::router_with(mesh_server(), daemon.clone());
    coord_tunnel::start_with(daemon, router, config, connector, http)
}
