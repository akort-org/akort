//! A local endpoint serves whatever its owner loaded, so nothing is preferred and only a live list is true.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::Io;
use akort_daemon_kernel::provider_catalog::DiscoveredModel;
use akort_providers::provider::{
    DiscoveryAccount, DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing,
};
use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION};
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use serde_json::Value;
use tokio::task::JoinSet;

use crate::provider::META;
use crate::{LocalOpenAiV1, LocalV1Config, StaticEndpoints};

const LIST_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const LIST_MAX_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_MODELS: usize = 512;
pub(crate) const MAX_MODEL_ID_BYTES: usize = 256;

pub(crate) struct LocalV1Models {
    config: LocalV1Config,
    timeout: Duration,
}

/// What one server listed, and why that may not be all of it.
struct Served {
    ids: Vec<String>,
    problem: Option<String>,
}

impl LocalV1Models {
    pub(crate) fn new(config: LocalV1Config) -> Self {
        Self {
            config,
            timeout: LIST_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn list(&self, accounts: &[DiscoveryAccount]) -> Result<ModelListing, DiscoveryError> {
        let mut endpoints = StaticEndpoints::default();
        for account in accounts {
            match &account.endpoint {
                Some(endpoint) => {
                    let key = account.account_key.clone();
                    endpoints.0.insert(key, endpoint.clone());
                }
                None => tracing::warn!(
                    provider = META.harness_key,
                    account_key = account.account_key,
                    "model_discovery_account_skipped: the account has no endpoint"
                ),
            }
        }
        if endpoints.0.is_empty() {
            return Err(DiscoveryError(
                "no Local /v1 account has an endpoint to ask for its models".into(),
            ));
        }
        let keys: Vec<String> = endpoints.0.keys().cloned().collect();
        let adapter =
            Arc::new(LocalOpenAiV1::new(self.config.clone()).with_endpoints(Arc::new(endpoints)));
        let mut asked = JoinSet::new();
        for (index, key) in keys.iter().cloned().enumerate() {
            let (adapter, timeout) = (adapter.clone(), self.timeout);
            asked.spawn(async move {
                let served = tokio::time::timeout(timeout, ask(&adapter, &key)).await;
                let late = || Err(format!("its server did not answer within {timeout:?}"));
                (index, served.unwrap_or_else(|_| late()))
            });
        }
        let mut answers: Vec<Result<Served, String>> = Vec::new();
        answers.resize_with(keys.len(), || Err("asking its server was aborted".into()));
        while let Some(joined) = asked.join_next().await {
            if let Ok((index, served)) = joined {
                answers[index] = served;
            }
        }
        merge(&keys, answers)
    }
}

fn merge(
    keys: &[String],
    answers: Vec<Result<Served, String>>,
) -> Result<ModelListing, DiscoveryError> {
    let mut seen = BTreeSet::new();
    let mut listing = ModelListing {
        models: Vec::new(),
        degraded: Vec::new(),
    };
    for (key, answer) in keys.iter().zip(answers) {
        let (ids, problem) = match answer {
            Ok(served) => (served.ids, served.problem),
            Err(problem) => (Vec::new(), Some(problem)),
        };
        let problem = problem.map(|problem| format!("account {key}: {problem}"));
        listing.degraded.extend(problem);
        for id in ids {
            if seen.insert(id.clone()) {
                listing.models.push(DiscoveredModel {
                    label: id.clone(),
                    model_key: id,
                });
            }
        }
    }
    match listing.models.is_empty() {
        true => Err(DiscoveryError(listing.degraded.join("; "))),
        false => Ok(listing),
    }
}

/// One `GET /v1/models` over the route, TLS and key a turn of `account_key` would use; no error names an address or quotes the server.
async fn ask(adapter: &LocalOpenAiV1, account_key: &str) -> Result<Served, String> {
    let (uri, auth) = adapter
        .resolve(account_key, None, "models")
        .map_err(|_| "its endpoint cannot be used")?;
    let mut request = Request::get(uri)
        .header(ACCEPT, "application/json")
        .body(Full::new(Bytes::new()))
        .map_err(|_| "its endpoint cannot be used")?;
    if let Some(value) = auth
        .authorization()
        .await
        .map_err(|_| "its API key could not be read")?
    {
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    let response = adapter
        .client
        .request(request)
        .await
        .map_err(|err| match err.is_connect() {
            true => "its server could not be reached",
            false => "its server broke off the answer",
        })?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(format!(
                "its server refused the API key (HTTP {})",
                response.status().as_u16()
            ));
        }
        status => return Err(format!("its server answered HTTP {}", status.as_u16())),
    }
    let body = Limited::new(response.into_body(), LIST_MAX_BYTES)
        .collect()
        .await
        .map_err(|err| match err.is::<http_body_util::LengthLimitError>() {
            true => "its model list is too large",
            false => "its server broke off the answer",
        })?
        .to_bytes();
    parse(&body)
}

fn parse(body: &[u8]) -> Result<Served, String> {
    let answer: Value =
        serde_json::from_slice(body).map_err(|_| "its server did not answer with JSON")?;
    let rows = answer["data"]
        .as_array()
        .ok_or("its server did not answer with a model list")?;
    if rows.is_empty() {
        return Err("its server lists no models".into());
    }
    let mut ids: Vec<String> = rows
        .iter()
        .filter_map(|row| row["id"].as_str())
        .filter(|id| usable_id(id))
        .map(str::to_owned)
        .collect();
    if ids.is_empty() {
        return Err("its server lists no model with a usable id".into());
    }
    let unusable = rows.len() - ids.len();
    let excess = ids.len().saturating_sub(MAX_MODELS);
    ids.truncate(MAX_MODELS);
    let problem = match (unusable, excess) {
        (0, 0) => None,
        (unusable, 0) => Some(format!("{unusable} listed models have no usable id")),
        (0, excess) => Some(format!("{excess} models beyond {MAX_MODELS} were left out")),
        (unusable, excess) => Some(format!(
            "{unusable} listed models have no usable id and {excess} beyond {MAX_MODELS} were left out"
        )),
    };
    Ok(Served { ids, problem })
}

fn usable_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= MAX_MODEL_ID_BYTES && !id.chars().any(char::is_control)
}

impl ModelCatalog for LocalV1Models {
    fn preferred(&self) -> &'static [&'static str] {
        &[]
    }

    fn discover<'a>(
        &'a self,
        request: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(self.list(&request.accounts))
    }
}
