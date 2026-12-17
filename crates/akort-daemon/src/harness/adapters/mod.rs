//! Provider runtime adapters behind [`RuntimeAdapter`](super::pool::RuntimeAdapter), one module per lane.

#[cfg_attr(not(unix), allow(dead_code))]
pub mod acp;
pub mod claude;
#[cfg(unix)]
pub mod codex;
#[cfg(not(unix))]
#[path = "codex_unsupported.rs"]
pub mod codex;
pub mod local_v1;
pub mod opencode;
pub(crate) mod replay;
pub mod shared_host;

use std::sync::Arc;

pub use acp::{AcpConfig, AntigravityAcp};
pub use claude::{ClaudeCli, ClaudeConfig};
pub use codex::{CodexAppServer, CodexConfig};
pub use local_v1::{LocalOpenAiV1, LocalV1Config};
pub use opencode::{OpenCodeConfig, OpenCodeServe};

use super::pool::TurnObserver;

/// Lets the registry attach an optional observer to any adapter.
pub(crate) trait Observed: Sized {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self;

    fn observed(self, observer: Option<&Arc<dyn TurnObserver>>) -> Self {
        match observer {
            Some(observer) => self.with_observer(observer.clone()),
            None => self,
        }
    }
}
