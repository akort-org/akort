//! Owner-authorized retirement of a binding its adapter no longer recognises, through the provider's own hook.

use std::sync::Arc;

use akort_providers::registry::ProviderRegistry;

use super::Hibernator;
use crate::harness::pool::{PoolError, TerminateOutcome};
use crate::harness::session_store::SessionHandle;

impl Hibernator {
    /// Without a registry the Owner's recovery of a mismatched shared host is refused.
    pub fn with_providers(mut self, providers: Arc<ProviderRegistry>) -> Self {
        self.providers = Some(providers);
        self
    }

    /// The caller proves the Owner's claim first; every refusal is logged with its reason.
    pub(super) async fn retire_mismatched(
        &self,
        adapter_key: &'static str,
        handle: &SessionHandle,
    ) -> Result<TerminateOutcome, PoolError> {
        let outcome = self.retire_through_provider(adapter_key, handle).await;
        if let Err(error) = &outcome {
            tracing::warn!(
                key = ?handle.key,
                adapter_key,
                %error,
                "owner retirement of a mismatched binding was refused"
            );
        }
        outcome
    }

    async fn retire_through_provider(
        &self,
        adapter_key: &'static str,
        handle: &SessionHandle,
    ) -> Result<TerminateOutcome, PoolError> {
        let providers = self.providers.as_ref().ok_or(PoolError::Unsupported(
            "owner retirement: the hibernator has no provider registry",
        ))?;
        let lifecycle = providers
            .by_harness(adapter_key)
            .and_then(|provider| provider.lifecycle())
            .ok_or(PoolError::NotWired {
                adapter_key,
                operation: "owner retirement of a mismatched binding",
            })?;
        let (Some(binding), Some(external_session_id)) =
            (handle.binding(), handle.external_session_id.as_deref())
        else {
            return Err(PoolError::Unverified(
                "the session has no complete binding".to_owned(),
            ));
        };
        lifecycle
            .retire_for_owner(
                self.host.as_ref(),
                &handle.key,
                &binding,
                external_session_id,
            )
            .await
    }
}

#[cfg(test)]
mod tests;
