pub mod artifacts;
pub mod authz;
pub mod browser;
pub mod containment;
pub mod daemon;
pub mod design;
pub mod docs;
pub mod error;
pub mod fixture;
pub mod handoff;
pub mod harness;
pub mod import;
pub mod ipc;
pub mod maintenance;
pub mod mcp;
pub mod mesh;
pub mod mission;
pub mod plan_engine;
pub mod pr_sync;
pub mod process;
pub mod projects;
pub mod remote;
pub mod routing;
pub mod scheduled_tasks;
pub mod scheduler;
pub mod server;
pub mod staging;
pub mod state;
pub mod storage;
pub mod stream;
pub mod telemetry;
pub mod tray_host;
pub mod updater;

use akort_daemon_harness::observers;
pub use akort_daemon_kernel::{Io, failpoint, failpoint_async};
use akort_daemon_mission::usage_record;
use akort_daemon_runtime::bound;
pub use akort_daemon_runtime::{mesh_router, router, router_with};
use akort_daemon_supervisor::{
    cliproxy_refresh, docs_watch, pr_poller, process_effects, rotation_sink, schedule_loop,
    update_check, watchers,
};
pub use akort_proto::v1;
pub use authz::ActorKind;
pub use daemon::{Actor, AkortDaemon, Command, DaemonConfig, PeerTransport};
pub use error::DaemonError;
pub use mission::{AgentRunner, DispatchAck, ReconcileOutcome};
#[cfg(unix)]
pub use server::serve_uds_with_shutdown;
pub use server::{serve, serve_with_shutdown};
pub use state::DaemonState;

pub mod clock {
    pub use akort_daemon_kernel::clock::{
        Clock, ManualClock, SystemClock, digest_hex, fnv64, from_ts, ts,
    };
}

pub mod file_lock {
    pub use akort_daemon_kernel::file_lock::HeldFileLock;
}

pub mod paging {
    pub use akort_daemon_kernel::paging::{
        DEFAULT_PAGE_SIZE, MAX_PAGE_BYTES, MAX_PAGE_SIZE, ReadCut, page, page_plain,
    };
}

pub mod transcript {
    pub use akort_daemon_kernel::transcript::{ImportScope, Listed, Order, ThreadKey, Transcripts};
}
