//! Daemon kernel: errors, clock, state, SQLite storage and migrations, transcripts, telemetry rows and local IPC.

pub mod activity;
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
#[doc(hidden)]
pub mod imported_threads;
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
pub mod tool_outputs;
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
