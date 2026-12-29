//! Which address and bearer an account's requests use.

use akort_accounts::endpoint_uri::local_v1_uri;
use akort_daemon_kernel::state::SecretRef;
use akort_providers::pool::PoolError;
use http::{HeaderValue, Uri};
use zeroize::Zeroizing;

use crate::{ApiKeySource, LocalOpenAiV1, provider, secret_ref};

/// The URL and bearer source one account's turns use.
pub(crate) struct Route {
    pub(crate) completions: Uri,
    pub(crate) auth: RouteAuth,
}

pub(crate) enum RouteAuth {
    Anonymous,
    Config(ApiKeySource),
    Ref(SecretRef),
}

impl RouteAuth {
    /// The bearer, re-read on every call so rotation needs no restart.
    pub(crate) async fn bearer(&self) -> Result<Option<Zeroizing<String>>, String> {
        match self {
            Self::Anonymous => Ok(None),
            Self::Config(source) => source.resolve(),
            Self::Ref(secret @ SecretRef::Env(_)) => secret_ref::resolve(secret).map(Some),
            Self::Ref(secret @ SecretRef::File(_)) => {
                let secret = secret.clone();
                tokio::task::spawn_blocking(move || secret_ref::resolve(&secret).map(Some))
                    .await
                    .map_err(|err| format!("secret read aborted: {err}"))?
            }
        }
    }

    /// The `Authorization` value for one request; `None` for an endpoint without a key.
    pub(crate) async fn authorization(&self) -> Result<Option<HeaderValue>, String> {
        let Some(secret) = self.bearer().await? else {
            return Ok(None);
        };
        let mut line = Zeroizing::new(String::with_capacity(secret.len() + 7));
        line.push_str("Bearer ");
        line.push_str(&secret);
        // hyper keeps its own copy of the header value, which cannot be zeroized.
        let mut value =
            HeaderValue::from_str(&line).map_err(|_| "api key is not a valid header value")?;
        value.set_sensitive(true);
        Ok(Some(value))
    }
}

impl LocalOpenAiV1 {
    /// The address and bearer of `account_key`; for a delivery, only if the dispatch gate admitted `intent_key` to it.
    fn target(
        &self,
        account_key: &str,
        intent_key: Option<&str>,
    ) -> Result<Option<(String, RouteAuth)>, PoolError> {
        let Some(endpoints) = &self.endpoints else {
            return Ok(self.config.base_url.clone().map(|base| {
                let key = self.config.api_key.clone();
                (base, key.map_or(RouteAuth::Anonymous, RouteAuth::Config))
            }));
        };
        let endpoint = match intent_key {
            // Retryable, so the next attempt passes the gate again with the new address.
            Some(intent_key) => endpoints
                .admitted_endpoint(account_key, intent_key)
                .map_err(|moved| {
                    PoolError::Launch(format!("local-v1 account {account_key}: {moved}"))
                })?,
            None => endpoints.endpoint(account_key),
        };
        Ok(endpoint.map(|endpoint| {
            let auth = endpoint.secret.map_or(RouteAuth::Anonymous, RouteAuth::Ref);
            (endpoint.url, auth)
        }))
    }

    fn epoch(&self, account_key: &str) -> u64 {
        let endpoints = self.endpoints.as_ref();
        endpoints.map_or(0, |endpoints| endpoints.route_epoch(account_key))
    }

    pub(crate) fn route(
        &self,
        account_key: &str,
        intent_key: Option<&str>,
    ) -> Result<Route, PoolError> {
        let (completions, auth) = self.resolve(account_key, intent_key, "chat/completions")?;
        Ok(Route { completions, auth })
    }

    /// Where `/v1/{leaf}` of `account_key` answers and the bearer it takes.
    pub(crate) fn resolve(
        &self,
        account_key: &str,
        intent_key: Option<&str>,
        leaf: &str,
    ) -> Result<(Uri, RouteAuth), PoolError> {
        let refused = |message: String| PoolError::LaunchRefused(format!("local-v1 {message}"));
        if let Some(message) = &self.tls_error {
            return Err(refused(message.clone()));
        }
        let (base, auth) = self
            .target(account_key, intent_key)?
            .ok_or_else(|| refused(provider::no_route(self.endpoints.as_deref(), account_key)))?;
        Ok((local_v1_uri(&base, leaf).map_err(&refused)?, auth))
    }

    /// Where a probe asks and the route's epoch; `None` when nothing can be asked, whatever the reason.
    pub(crate) fn probe_route(&self, account_key: &str) -> Option<(Uri, u64)> {
        if self.tls_error.is_some() {
            return None;
        }
        let epoch = self.epoch(account_key);
        let (base, _) = self.target(account_key, None).ok()??;
        Some((local_v1_uri(&base, "models").ok()?, epoch))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use akort_daemon_kernel::state::AccountEndpoint;
    use akort_providers::provider::{EndpointSource, RouteMoved};

    use super::*;
    use crate::LocalV1Config;

    #[derive(Default)]
    struct Moved {
        refusals: AtomicUsize,
    }

    impl EndpointSource for Moved {
        fn endpoint(&self, _account_key: &str) -> Option<AccountEndpoint> {
            None
        }

        fn admitted_endpoint(
            &self,
            _account_key: &str,
            _intent_key: &str,
        ) -> Result<Option<AccountEndpoint>, RouteMoved> {
            Err(RouteMoved)
        }

        fn refusal(&self, _account_key: &str) -> Option<&'static str> {
            self.refusals.fetch_add(1, Ordering::SeqCst);
            None
        }
    }

    #[test]
    fn a_probe_never_asks_why_and_a_moved_route_is_retryable() {
        let source = Arc::new(Moved::default());
        let adapter = LocalOpenAiV1::new(LocalV1Config::default()).with_endpoints(source.clone());
        assert_eq!(adapter.probe_route("acct"), None);
        assert_eq!(source.refusals.load(Ordering::SeqCst), 0);
        let launch = adapter.route("acct", None).map(drop);
        assert!(matches!(launch, Err(PoolError::LaunchRefused(_))));
        assert_eq!(source.refusals.load(Ordering::SeqCst), 1);
        let delivery = adapter.route("acct", Some("intent")).map(drop);
        assert!(
            matches!(delivery, Err(PoolError::Launch(_))),
            "{delivery:?}"
        );
    }
}
