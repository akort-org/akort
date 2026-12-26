//! One row only: the adapter drops the requested model and runs the account's own default.

use akort_daemon_kernel::Io;
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};

const TABLE: &[(&str, &str)] = &[("default", "Account default")];

const PREFERRED: &[&str] = &["default"];

pub(crate) struct AntigravityModels;

impl ModelCatalog for AntigravityModels {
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
        for key in AntigravityModels.preferred() {
            assert!(TABLE.iter().any(|(listed, _)| listed == key), "{key}");
        }
    }
}
