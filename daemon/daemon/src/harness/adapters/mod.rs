//! Provider runtime adapters behind [`RuntimeAdapter`](super::pool::RuntimeAdapter), one module per lane.

pub use akort_provider_antigravity as acp;
pub use akort_provider_claude as claude;
pub use akort_provider_codex as codex;
pub use akort_provider_local_v1 as local_v1;
pub use akort_provider_opencode as opencode;

pub use acp::{AcpConfig, AntigravityAcp};
pub(crate) use akort_providers::Observed;
pub use akort_providers::shared_host;
pub use claude::{ClaudeCli, ClaudeConfig};
pub use codex::{CodexAppServer, CodexConfig};
pub use local_v1::{LocalOpenAiV1, LocalV1Config};
pub use opencode::{OpenCodeConfig, OpenCodeServe};
