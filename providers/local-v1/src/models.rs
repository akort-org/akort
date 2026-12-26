//! A local endpoint serves whatever its owner loaded, so nothing is preferred and only a live list is true.

use akort_daemon_kernel::Io;
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};

pub(crate) struct LocalV1Models;

impl ModelCatalog for LocalV1Models {
    fn preferred(&self) -> &'static [&'static str] {
        &[]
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
