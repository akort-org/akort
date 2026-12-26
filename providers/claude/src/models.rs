//! The models Claude Code can be asked for, by full id: an alias would fail the executed-model check.

use akort_daemon_kernel::Io;
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};

const TABLE: &[(&str, &str)] = &[
    ("claude-opus-5-5", "Opus 5.5"),
    ("claude-sonnet-5-5", "Sonnet 5.5"),
    ("claude-haiku-5-5", "Haiku 5.5"),
    ("claude-fable-5-2", "Fable 5.2"),
];

const PREFERRED: &[&str] = &["claude-opus-5-5", "claude-sonnet-5-5"];

pub(crate) struct ClaudeModels;

impl ModelCatalog for ClaudeModels {
    fn preferred(&self) -> &'static [&'static str] {
        PREFERRED
    }

    fn discover<'a>(
        &'a self,
        _request: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(async { Ok(ModelListing::from_table(TABLE)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preferred_model_is_in_the_table() {
        for key in ClaudeModels.preferred() {
            assert!(TABLE.iter().any(|(listed, _)| listed == key), "{key}");
        }
    }
}
