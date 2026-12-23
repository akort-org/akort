//! The h2 keepalive every mesh endpoint uses, so a silently dead peer fails calls within 30 s: the client's
//! pinned-TLS and Mode 2 channels and the daemon's `transport::mesh_server()` all take these two values.

use std::time::Duration;

/// How long a connection may sit without traffic before an h2 PING is sent.
pub const H2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// How long an unanswered PING may wait before the connection is dropped.
pub const H2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_peer_is_noticed_within_thirty_seconds() {
        assert!(H2_KEEPALIVE_INTERVAL + H2_KEEPALIVE_TIMEOUT <= Duration::from_secs(30));
    }
}
