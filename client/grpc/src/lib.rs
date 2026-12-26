//! gRPC client transport: TLS and mesh dialing, relay pairing and backend selection.

mod desktop;
mod grpc;
pub mod mesh;
mod relay_pairing;
mod transport;

use akort_client_core::{
    AkortClient, ClientError, DeviceSigner, PairingFailure, client, identity, pairing, sync, v1,
};
#[cfg(test)]
use akort_client_core::{subscribe_request_digest, subscribe_scope_digest, test_support};
use akort_client_shadow as shadow;

pub use desktop::attach_desktop;
pub use grpc::{GrpcAuth, GrpcTransport, http_uri};
pub use transport::{BackendMode, ConnectedClient, RelayTls, connect, connect_with_auth};
