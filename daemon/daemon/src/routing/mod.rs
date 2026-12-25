// SPDX-License-Identifier: AGPL-3.0-only
//! Provider routing of the routing crate, plus the account refresh and endpoints that need a daemon.

pub mod accounts;
pub mod governance;

pub mod cliproxy {
    pub use akort_daemon_routing::routing::cliproxy::{
        AuthFile, AuthFileSnapshot, CliProxyClient, CliProxyEndpoint, CliProxyError,
        CliProxyLimits, CliProxySnapshotCache, Cooldown, EpochSecs, MANAGEMENT_AUTH_FILES_PATH,
        MAX_BODY_BYTES, ProxyReader, Quota, QuotaSignal, QuotaSignals, VaultProxyReader,
        build_request, cache_dir_key, parse_auth_files, snapshot_cache,
    };
}

pub mod endpoints {
    pub use akort_daemon_supervisor::routing::endpoint_source::RouteEndpoints;
    pub use akort_daemon_supervisor::routing::endpoints::reconcile_route_endpoints;
}
