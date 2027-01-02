//! Provider runtime core: the adapter trait, turn types, harness pool and shared-host supervision.

pub mod agent_endpoint;
pub mod cli_login;
pub mod cli_path;
pub mod cli_probe;
#[doc(hidden)]
pub mod failure;
pub mod launch_record;
pub mod listing;
pub mod lowest_version;
pub mod permission;
pub mod pool;
pub mod private_dir;
pub mod probe;
pub mod provider;
pub mod registry;
#[doc(hidden)]
pub mod replay;
pub mod sandbox_launch;
pub mod shared_host;
pub mod shim;

use std::sync::Arc;

pub use akort_provider_types::{descriptor, launch_env};

use crate::pool::TurnObserver;

/// Lets the registry attach an optional observer to any adapter.
#[doc(hidden)]
pub trait Observed: Sized {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self;

    fn observed(self, observer: Option<&Arc<dyn TurnObserver>>) -> Self {
        match observer {
            Some(observer) => self.with_observer(observer.clone()),
            None => self,
        }
    }
}
