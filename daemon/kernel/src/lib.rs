//! Daemon kernel: errors, clock, state, SQLite storage and migrations, transcripts, telemetry rows and local IPC.

pub mod clock;
pub mod error;
#[doc(hidden)]
pub mod event_scope;
pub mod file_lock;
#[doc(hidden)]
pub mod fsutil;
#[doc(hidden)]
pub mod identity;
#[doc(hidden)]
pub mod import_scope;
pub mod ipc;
#[doc(hidden)]
pub mod ledger;
pub mod login_files;
pub mod login_shape;
pub mod mesh;
#[doc(hidden)]
pub mod net;
#[doc(hidden)]
pub mod outbox;
pub mod paging;
#[doc(hidden)]
pub mod pipelining;
pub mod provider_catalog;
#[doc(hidden)]
pub mod redact;
#[doc(hidden)]
pub mod secret_ref;
#[doc(hidden)]
pub mod session;
pub mod staging;
pub mod state;
pub mod storage;
pub mod telemetry;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[doc(hidden)]
pub mod tokens;
pub mod transcript;
#[doc(hidden)]
pub mod transcript_work;
#[doc(hidden)]
pub mod usage;

use std::future::Future;
use std::pin::Pin;

pub use akort_proto::v1;
pub use error::DaemonError;
pub use state::DaemonState;

pub type Io<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// Paths that moved files still name; the modules of these names live in higher crates.
mod authz {
    pub(crate) use crate::identity::{
        AGENT_TOKEN_PREFIX, BRIDGE_TOKEN_PREFIX, agent_device_id, bridge_device_id,
    };
}
mod daemon {
    pub(crate) use crate::identity::{PeerTransport, credential_digest};
    #[cfg(unix)]
    pub(crate) use crate::ipc::UNIX_SOCKET_FILE;
}
mod handoff {
    pub(crate) use crate::session::FRESH_CHECKPOINT_PREFIX;
}
mod import {
    pub(crate) use crate::import_scope::{
        IMPORT_THREAD_PREFIX, ImportedThreadScope, parse_imported_author,
    };
}
mod mcp {
    pub(crate) mod advisories {
        pub(crate) use crate::usage::UsageSample;
    }
}
mod mission {
    pub(crate) use crate::ledger::{enum_field, target};
    pub(crate) use crate::outbox::is_agent_outbox_kind;
}
mod plan_engine {
    pub(crate) mod pipelining {
        pub(crate) use crate::pipelining::PipeliningState;
        pub(crate) mod store {
            pub(crate) use crate::pipelining::load;
        }
    }
}
mod process {
    pub(crate) mod revocation {
        pub(crate) use crate::outbox::is_process_effect_kind;
    }
}
mod stream {
    pub(crate) use crate::event_scope::{EventScope, event_scope, receipt_scope};
}
mod updater {
    pub(crate) mod stage {
        pub(crate) use crate::fsutil::fsync_dir;
    }
}
