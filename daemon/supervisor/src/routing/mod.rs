// SPDX-License-Identifier: AGPL-3.0-only
//! Provider endpoints, beside the routing crate.

pub mod endpoint_source;
pub mod endpoints;

pub(crate) use akort_daemon_routing::routing::{cliproxy, governance};

pub(crate) mod accounts {
    pub(crate) use crate::cliproxy_refresh::record_quota_windows;
    pub(crate) use akort_daemon_routing::routing::accounts::*;
}
