//! Pattern B remote commands: the callers' RPCs around `mesh::remote_command`.

use std::sync::Arc;

use tonic::{Request, Status};

use super::forward::caller;
use crate::daemon::AkortDaemon;
use crate::mesh::conn_ctx;
use crate::mesh::remote_command::{LogStream, check_run, launch_reserved, stream_logs};
use crate::v1;

/// The caller is proven first; `stream_logs` then verifies the read proof and the fence.
pub async fn stream_remote_command_logs(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::RemoteCommandLogRequest>,
) -> Result<LogStream, Status> {
    let ctx = conn_ctx(&request);
    let actor = caller(daemon, &request, &ctx).await?;
    stream_logs(daemon, &ctx, &actor, request.into_inner()).await
}

/// The executor's RPC: reservation first (a retry replays its receipt), then at most one exec, only for an accepted receipt.
pub async fn run_remote_command(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::RunRemoteCommandRequest>,
) -> Result<v1::Receipt, Status> {
    let ctx = conn_ctx(&request);
    let origin = ctx
        .mesh_peer
        .as_ref()
        .map(|peer| peer.env_id.clone())
        .ok_or_else(|| Status::permission_denied("remote commands come only from a mesh peer"))?;
    let actor = caller(daemon, &request, &ctx).await?;
    let request = request.into_inner();
    check_run(daemon, &origin, &request)?;
    let receipt = daemon.submit_from(&actor, &ctx, request.clone()).await?;
    launch_reserved(daemon, request, receipt).await
}
