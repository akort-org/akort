//! OpenCode has no built-in model list; only a live one can name its models.

use akort_daemon_kernel::Io;
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};

const PREFERRED: &[&str] = &[
    "anthropic/claude-sonnet-5-5",
    "openai/gpt-6.2-sol",
    "opencode/big-pickle",
];

pub(crate) struct OpenCodeModels;

impl ModelCatalog for OpenCodeModels {
    fn preferred(&self) -> &'static [&'static str] {
        PREFERRED
    }

    fn discover<'a>(
        &'a self,
        _request: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(async {
            Err(DiscoveryError(
                "model listing is not implemented yet".into(),
            ))
        })
    }
}
