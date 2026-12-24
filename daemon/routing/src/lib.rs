//! Model routing, provider accounts and route decisions.

#[doc(hidden)]
pub mod capacity;
#[doc(hidden)]
pub mod families;
pub mod routing;

use akort_daemon_authz::authz;
use akort_daemon_containment::containment;
#[cfg(any(windows, test))]
use akort_daemon_kernel::fsutil;
use akort_daemon_kernel::{Io, clock, error, paging, state, storage, telemetry, v1};

// Paths that moved files still name; the modules of these names live in higher crates.
mod harness {
    pub(crate) mod adapters {
        pub(crate) mod local_v1 {
            pub(crate) use akort_daemon_kernel::net::{route_uri, tls_client_config};
        }
    }
    pub(crate) mod pool {
        pub(crate) use akort_daemon_kernel::session::{
            QuotaWindowSample, SessionBinding, SessionKey, new_bind_token,
        };
    }
    pub(crate) mod session_store {
        pub(crate) use akort_daemon_kernel::session::{
            HandleState, LaunchMarker, StoreError, list, list_for_agent,
        };
    }
}
mod mesh {
    pub(crate) use akort_daemon_kernel::mesh::SecretVault;
    #[cfg(test)]
    pub(crate) use akort_daemon_kernel::mesh::memory_vault;
    pub(crate) mod credentials {
        pub(crate) use akort_daemon_kernel::mesh::credential_row::{CredentialError, load_account};
    }
    pub(crate) mod refresh {
        pub(crate) use akort_daemon_kernel::mesh::account_locks::AccountLocks;
    }
}
mod mission {
    pub(crate) use akort_daemon_kernel::ledger::bump;
}
mod scheduler {
    pub(crate) use crate::capacity::{
        DEFAULT_ACCOUNT_CAPACITY, account_admits, account_dispatch_eligible,
    };
}
