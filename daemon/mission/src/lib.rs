//! Mission, agent and scheduler domain logic.

#[doc(hidden)]
pub mod dispatch_gate;
#[doc(hidden)]
pub mod effects;
pub mod handoff;
pub mod harness;
pub mod mission;
#[doc(hidden)]
pub mod model_approval;
#[doc(hidden)]
pub mod pr_evidence;
#[doc(hidden)]
pub mod preset_provenance;
pub mod remote;
#[doc(hidden)]
pub mod restart_keys;
pub mod scheduled_tasks;
pub mod scheduler;
#[doc(hidden)]
pub mod spawn_admission;
#[doc(hidden)]
pub mod turns;
#[doc(hidden)]
pub mod usage_record;

use akort_daemon_authz::{authz, mcp_config, role_config};
use akort_daemon_containment::process;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::test_support;
use akort_daemon_kernel::{
    Io, clock, error, ledger, outbox, pipelining, session, staging, state, storage, transcript,
};
use akort_daemon_routing::{capacity, routing};
use akort_daemon_workspace::{design, docs, projects};

use state::DaemonState;

// Paths that moved files still name; the modules of these names live in higher crates.
mod daemon {
    pub(crate) use akort_daemon_containment::daemon::instance::DaemonInstance;
    pub(crate) use akort_daemon_kernel::identity::credential_digest;
}
mod mcp {
    pub(crate) use akort_daemon_authz::mcp::catalog;
    pub(crate) mod advisories {
        pub use akort_daemon_kernel::usage::DirectWorkTelemetry;
        pub(crate) use akort_daemon_kernel::usage::{
            ADVISORY_MARKER_PREFIX, DirectWorkCounts, LeadDelegationNudge, SampleSession,
            UsageSample,
        };
    }
    pub(crate) mod auth {
        pub(crate) use akort_daemon_authz::agent_tokens::{
            next_pin_generation, revoke_agent_tokens_in_tx,
        };
    }
    pub(crate) mod pool {
        pub(crate) use akort_daemon_authz::mcp_config::{
            ConfigFieldError, ExternalMcpServerConfig, MCP_SERVER_CONFIG_META_PREFIX,
            validate_external_segment,
        };
    }
    pub(crate) mod preamble {
        pub(crate) use akort_daemon_kernel::tokens::{
            MAX_DELTA_PREAMBLE_TOKENS, MAX_SECTION_BYTES, estimate_tokens,
        };
    }
    pub(crate) mod presets {
        pub(crate) use crate::preset_provenance::record_builtin_preset_owner_action;
    }
    pub(crate) mod tools {
        pub(crate) use crate::spawn_admission as spawn;
        pub(crate) use akort_daemon_authz::mcp::catalog::{MCP_TOOL_PREFIX, builtin_tool_for_name};
    }
}
mod mesh {
    pub(crate) use akort_daemon_kernel::mesh::{PEER_DEVICE_PREFIX, interlock};
}
mod plan_engine {
    pub(crate) use crate::effects::settle_effect;
    pub(crate) mod pipelining {
        pub(crate) use crate::pr_evidence as gate;
    }
    pub(crate) mod pr_order {
        pub(crate) use crate::pr_evidence::{PrUnknown, current};
    }
    pub(crate) mod review_gates {
        pub(crate) use crate::pr_evidence::{bound_pr, current_pr_unknown};
        pub(crate) use akort_daemon_authz::review_binding::binding_subject;
        pub(crate) use akort_daemon_routing::families::{
            WAITING_ON_CROSS_FAMILY_QUOTA, check_cross_family, context_window_for, family_of,
        };
    }
}
mod providers {
    pub(crate) use akort_provider_types as types;
}
mod telemetry {
    pub(crate) use crate::usage_record::usage_call_for;
    pub(crate) use akort_daemon_kernel::telemetry::{UsageCall, record_usage_call};
}
