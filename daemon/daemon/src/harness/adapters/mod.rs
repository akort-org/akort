//! Provider runtime adapters behind [`RuntimeAdapter`](super::pool::RuntimeAdapter), one module per lane.

pub mod acp;
pub mod claude;
pub mod codex;
pub mod local_v1;
pub mod opencode;

pub use acp::{AcpConfig, AntigravityAcp};
pub use akort_providers::shared_host;
pub(crate) use akort_providers::{Observed, replay};
pub use claude::{ClaudeCli, ClaudeConfig};
pub use codex::{CodexAppServer, CodexConfig};
pub use local_v1::{LocalOpenAiV1, LocalV1Config};
pub use opencode::{OpenCodeConfig, OpenCodeServe};
