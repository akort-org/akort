//! The models Codex can be asked for, by full id.

use akort_daemon_kernel::Io;
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};

const TABLE: &[(&str, &str)] = &[
    ("gpt-6.3-astra", "GPT-6.3-Astra"),
    ("gpt-6.2-sol", "GPT-6.2-Sol"),
    ("gpt-6.2-astra", "GPT-6.2-Astra"),
    ("gpt-6.1-terra", "GPT-6.1 Terra"),
    ("gpt-6.1-sol", "GPT-6.1-Sol"),
    ("gpt-6-astra", "GPT-6-Astra"),
    ("gpt-6-sol", "GPT-6-Sol"),
    ("gpt-6-luna", "GPT-6-Luna"),
];

const PREFERRED: &[&str] = &["gpt-6.2-sol", "gpt-6.1-sol"];

pub(crate) struct CodexModels;

impl ModelCatalog for CodexModels {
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
        for key in CodexModels.preferred() {
            assert!(TABLE.iter().any(|(listed, _)| listed == key), "{key}");
        }
    }

    #[test]
    fn the_scarce_model_is_listed_but_never_preferred() {
        assert!(TABLE.iter().any(|(key, _)| *key == "gpt-6.3-astra"));
        assert!(!CodexModels.preferred().contains(&"gpt-6.3-astra"));
    }
}
