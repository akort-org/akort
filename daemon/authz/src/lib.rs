//! Service-layer authorization: roles, scopes and tool permissions.

#[doc(hidden)]
pub mod agent_tokens;
pub mod authz;
pub mod mcp {
    pub mod catalog;

    pub(crate) mod preamble {
        pub(crate) use akort_daemon_kernel::tokens::estimate_tokens;
    }
}
#[doc(hidden)]
pub mod mcp_config;
#[doc(hidden)]
pub mod mcp_error;
#[doc(hidden)]
pub mod review_binding;
#[doc(hidden)]
pub mod role_config;
#[doc(hidden)]
pub mod selection;
#[doc(hidden)]
pub mod waiver;

#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::import_scope;
use akort_daemon_kernel::{
    DaemonError, clock, error, identity, ipc, paging, staging, state, storage, transcript,
    transcript_work,
};

// Paths that moved files still name; the modules of these names live in higher crates.
mod daemon {
    pub(crate) use akort_daemon_kernel::identity::Actor;
}
mod docs {
    pub(crate) use akort_daemon_kernel::ledger::project_for_target;
}
mod harness {
    pub(crate) use crate::role_config::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride};
    pub(crate) mod pool {
        pub(crate) use akort_daemon_kernel::redact::{
            bearer_spans, is_bearer_char, redact_bearers,
        };
    }
}
mod import {
    pub(crate) use akort_daemon_kernel::import_scope::ImportedThreadScope;
}
mod mission {
    pub(crate) use akort_daemon_kernel::ledger::descendants;
}
mod plan_engine {
    pub(crate) use crate::selection::{MAX_COMPACT_SELECTION, decode_run_selection_bytes};
    pub(crate) mod review_gates {
        pub(crate) use crate::review_binding::{BindingMismatch, binding_matches};
    }
    pub(crate) mod scope {
        pub(crate) use crate::waiver::deny_waiver;
    }
}
