//! A local endpoint serves whatever its owner loaded, so nothing is preferred and only a live list is true.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::Io;
use akort_daemon_kernel::provider_catalog::{AccountModels, DiscoveredModel};
use akort_providers::listing::{Question, Served, ask_accounts};
use akort_providers::probe::usable_model_text;
use akort_providers::provider::{
    DiscoveryAccount, DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing,
};
use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION};
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use serde_json::Value;

use crate::{LocalOpenAiV1, LocalV1Config, StaticEndpoints};

const LIST_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const LIST_MAX_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_MODELS: usize = 512;

pub(crate) struct LocalV1Models {
    config: LocalV1Config,
    timeout: Duration,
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
        let endpoints: BTreeMap<_, _> = accounts
            .iter()
            .filter_map(|account| Some((account.account_key.clone(), account.endpoint.clone()?)))
            .collect();
        if endpoints.is_empty() {
            return Err(DiscoveryError(
                "no Local /v1 account has an endpoint to ask for its models".into(),
            ));
        }
        let endpoints = Arc::new(StaticEndpoints(endpoints));
        let adapter =
            Arc::new(LocalOpenAiV1::new(self.config.clone()).with_endpoints(endpoints.clone()));
        let question = |DiscoveryAccount { account_key, .. }: &DiscoveryAccount| {
            let key = account_key.clone();
            if !endpoints.0.contains_key(&key) {
                let none = AccountModels::Exactly(BTreeSet::new());
                return (key, Question::Skip("it has no endpoint to ask", none));
            }
            let (adapter, timeout, account) = (adapter.clone(), self.timeout, key.clone());
            let ask = async move {
                let served = tokio::time::timeout(timeout, ask(&adapter, &account)).await;
                let late = || Err(format!("its server did not answer within {timeout:?}"));
                served.unwrap_or_else(|_| late())
            };
            (key, Question::Ask(ask))
        };
        let listing = ask_accounts(accounts.iter().map(question).collect()).await;
        match listing.models.is_empty() {
            true => Err(DiscoveryError(listing.degraded.join("; "))),
            false => Ok(listing),
        }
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
        .filter(|id| usable_model_text(id))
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
    let named = |id: String| DiscoveredModel {
        label: id.clone(),
        model_key: id,
        efforts: Vec::new(),
    };
    Ok(Served {
        models: ids.into_iter().map(named).collect(),
        problem,
    })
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
