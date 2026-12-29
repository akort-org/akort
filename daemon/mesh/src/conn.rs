//! The connection context and peer address of a request.

use tonic::Request;

use super::{ConnCtx, MeshConnectInfo};
use crate::identity::PeerTransport;

/// Only for a request with no `ConnCtx`: listeners we serve insert one (TLS/Noise) or carry
/// tonic's UDS/TCP connect info, so `InProcess` here means no socket at all.
fn socket_transport<T>(request: &Request<T>) -> PeerTransport {
    #[cfg(unix)]
    if request
        .extensions()
        .get::<tonic::transport::server::UdsConnectInfo>()
        .is_some()
    {
        return PeerTransport::UnixSocket;
    }
    match request.remote_addr() {
        Some(addr) if addr.ip().to_canonical().is_loopback() => PeerTransport::LoopbackTcp,
        Some(_) => PeerTransport::RemoteTcp,
        None => PeerTransport::InProcess,
    }
}

/// The transport-inserted `ConnCtx` extension, else one derived from the accepted socket (S1).
pub fn conn_ctx<T>(request: &Request<T>) -> ConnCtx {
    let extensions = request.extensions();
    extensions
        .get::<ConnCtx>()
        .or_else(|| extensions.get::<MeshConnectInfo>().map(|info| &info.ctx))
        .cloned()
        .unwrap_or_else(|| ConnCtx::from_peer_transport(socket_transport(request)))
}

/// The caller's socket address, including TLS and Noise connections tonic's `remote_addr` misses.
pub fn peer_addr<T>(request: &Request<T>) -> Option<std::net::SocketAddr> {
    request
        .extensions()
        .get::<MeshConnectInfo>()
        .and_then(|info| info.remote_addr)
        .or_else(|| request.remote_addr())
}
