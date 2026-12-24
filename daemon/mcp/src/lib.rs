//! MCP gateway, tool handlers and agent preambles.

pub mod mcp;

#[cfg(test)]
use akort_daemon_authz::role_config;
use akort_daemon_authz::{agent_tokens, mcp_config, mcp_error};
use akort_daemon_containment::{containment, process};
use akort_daemon_kernel::{
    clock, error, failpoint_async, outbox, staging, state, storage, tokens, transcript, usage,
};
use akort_daemon_mission::{preset_provenance, scheduled_tasks, scheduler, spawn_admission};
#[cfg(test)]
use akort_daemon_runtime::daemon::DaemonConfig;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_runtime::fixture;
#[cfg(test)]
use akort_daemon_runtime::retention;
use akort_daemon_runtime::{browser, daemon, internal, server, stream};
use akort_daemon_workspace::{design, docs};

// Paths that moved files still name: modules of lower crates, plus their items in runtime's `bound`.
mod authz {
    pub(crate) use akort_daemon_authz::authz::*;
    pub(crate) mod cross_read {
        pub(crate) use akort_daemon_authz::authz::cross_read::*;
        pub(crate) use akort_daemon_runtime::bound::transcripts::read_transcript;
    }
}
mod bound {
    pub(crate) use akort_daemon_runtime::bound::harness;
}
mod harness {
    pub(crate) use akort_daemon_mission::harness::*;
    pub(crate) use akort_daemon_runtime::bound::harness::read_role_config;
    #[cfg(test)]
    pub(crate) mod pool {
        pub(crate) use akort_daemon_kernel::session::SessionKey;
    }
}
mod mission {
    pub(crate) use akort_daemon_mission::mission::*;
}
mod mesh {
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    pub(crate) use akort_daemon_kernel::mesh::failpoint;
}
mod plan_engine {
    pub(crate) use akort_daemon_plan_engine::plan_engine::*;
    pub(crate) use akort_daemon_runtime::bound::adopt_evidence::collect_adopt_evidence;
    pub(crate) mod pipelining {
        pub(crate) use akort_daemon_plan_engine::plan_engine::pipelining::*;
        pub(crate) use akort_daemon_runtime::bound::reconcile_wait::{intent_note, wait_intent};
        pub(crate) use akort_daemon_runtime::plan_engine::pipelining::command;
    }
}
mod providers {
    pub(crate) use akort_provider_types as types;
}
