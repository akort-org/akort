//! Agent session supervision, hibernation, background workers and the provider adapter registry.

#[doc(hidden)]
pub mod adapter_registry;
#[doc(hidden)]
pub mod cliproxy_refresh;
#[doc(hidden)]
pub mod docs_watch;
#[cfg(test)]
mod domain_tests;
pub mod harness;
pub mod maintenance;
#[doc(hidden)]
pub mod observers;
pub mod plan_engine;
#[doc(hidden)]
pub mod pr_poller;
#[doc(hidden)]
pub mod process_effects;
#[doc(hidden)]
pub mod rotation_sink;
pub mod routing;
#[doc(hidden)]
pub mod schedule_loop;
#[doc(hidden)]
pub mod update_check;
#[doc(hidden)]
pub mod watchers;

#[cfg(test)]
use akort_daemon_authz::mcp_config;
use akort_daemon_containment::containment;
#[cfg(test)]
use akort_daemon_import::import;
#[cfg(any(test, windows))]
use akort_daemon_kernel::ipc;
use akort_daemon_kernel::{Io, clock, error, outbox, session, state, storage, transcript};
#[cfg(test)]
use akort_daemon_kernel::{
    fsutil, ledger, pipelining, test_support, tokens, transcript_work, usage,
};
use akort_daemon_mcp::mcp;
use akort_daemon_mission::{dispatch_gate, handoff, restart_keys, turns, usage_record};
#[cfg(test)]
use akort_daemon_plan_engine::release_files;
use akort_daemon_runtime::{bound, daemon, internal, retention};
#[cfg(test)]
use akort_daemon_runtime::{
    daemon::{AkortDaemon, DaemonConfig},
    fixture, server,
};
#[cfg(test)]
use akort_daemon_workspace::projects;
#[cfg(test)]
use akort_proto::v1;

// Paths that moved files still name: modules of lower crates, plus the items above them.
mod authz {
    pub(crate) use akort_daemon_authz::authz::*;
    #[cfg(test)]
    pub(crate) mod cross_read {
        pub(crate) use akort_daemon_authz::authz::cross_read::*;
        pub(crate) use akort_daemon_runtime::bound::transcripts::read_transcript_page;
    }
}
mod docs {
    pub(crate) use crate::docs_watch::{DocHints, reconcile};
    pub(crate) use akort_daemon_workspace::docs::*;
}
mod mesh {
    #[cfg(test)]
    pub(crate) use akort_daemon_kernel::mesh::{failpoint, interlock};
    pub(crate) use akort_daemon_runtime::mesh::*;
}
mod mission {
    pub(crate) use akort_daemon_mission::mission::*;
    #[cfg(test)]
    pub(crate) use akort_daemon_plan_engine::pr_links::{link_pr, unlink_pr};
    pub(crate) mod rotation {
        pub(crate) use crate::rotation_sink::recover_pending;
        pub(crate) use akort_daemon_mission::mission::rotation::*;
    }
    pub(crate) mod watchers {
        pub(crate) use crate::watchers::{recover_stranded, run_due};
        pub(crate) use akort_daemon_mission::mission::watchers::*;
    }
    pub(crate) mod waves {
        pub(crate) use crate::watchers::rearm_released_wakes;
        pub(crate) use akort_daemon_mission::mission::waves::*;
    }
}
mod pr_sync {
    pub(crate) use crate::pr_poller::forge_credential_status;
    #[cfg(test)]
    pub(crate) use crate::pr_poller::{PrSync, observe_with_files, provision_forge_tokens};
    pub(crate) use akort_daemon_plan_engine::pr_sync::*;
    pub(crate) use akort_daemon_runtime::bound::forge_outbox::host_vault;
    #[cfg(test)]
    pub(crate) use akort_daemon_runtime::bound::forge_outbox::{
        drain_default_github_outbox, drain_forge_outbox,
    };
    pub(crate) mod github {
        #[cfg(test)]
        pub(crate) use crate::pr_poller::credential_status;
        pub(crate) use crate::pr_poller::provision_token;
        pub(crate) use akort_daemon_plan_engine::pr_sync::github::*;
    }
}
mod process {
    pub(crate) use akort_daemon_containment::process::*;
    pub(crate) mod revocation {
        pub(crate) use akort_daemon_containment::process::revocation::*;
    }
}
mod providers {
    pub(crate) use {akort_provider_types as types, akort_providers as core};
}
mod scheduled_tasks {
    #[cfg(test)]
    pub(crate) use crate::schedule_loop::{
        earliest_next_run_ms, run_due, run_due_with_stop, run_scheduled_tasks_loop,
    };
    pub(crate) use akort_daemon_mission::scheduled_tasks::*;
}
mod scheduler {
    pub(crate) use akort_daemon_mission::scheduler::*;
    #[cfg(test)]
    pub(crate) use akort_daemon_routing::capacity::now_ms;
}
mod staging {
    pub(crate) use crate::maintenance::gc_staged;
    pub(crate) use akort_daemon_kernel::staging::*;
}
mod telemetry {
    pub(crate) use crate::usage_record::usage_call_for;
    pub(crate) use akort_daemon_kernel::telemetry::*;
}
mod updater {
    #[cfg(test)]
    pub(crate) use akort_daemon_updater::updater::{activate, stage};
    pub(crate) mod control {
        pub(crate) use akort_daemon_updater::updater::control::*;
    }
}
