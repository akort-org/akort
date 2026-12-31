//! The models Codex can be asked for, by full id.

use std::time::Duration;

use akort_daemon_kernel::Io;
use akort_daemon_kernel::provider_catalog::DiscoveredModel;
use akort_providers::cli_login::CliLogin;
use akort_providers::cli_probe::{CliProbe, DEADLINE, Step, live_or_table};
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};
use serde_json::{Value, json};

use crate::ENV_CODEX_HOME;
use crate::provider::META;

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

/// The machine's own config may choose the OS keyring, which a fresh home does not undo.
const ARGS: &[&str] = &[
    "app-server",
    "-c",
    r#"cli_auth_credentials_store="file""#,
    "-c",
    r#"mcp_oauth_credentials_store="file""#,
];
const PAGE_ROWS: u32 = 100;
const MAX_PAGES: usize = 10;
const INITIALIZE_ID: u64 = 1;

pub(crate) struct CodexModels {
    pub(crate) cli: CliLogin,
    deadline: Duration,
}

impl CodexModels {
    pub(crate) fn new(cli: CliLogin) -> Self {
        Self {
            cli,
            deadline: DEADLINE,
        }
    }
}

impl ModelCatalog for CodexModels {
    fn preferred(&self) -> &'static [&'static str] {
        PREFERRED
    }

    fn discover<'a>(
        &'a self,
        _request: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(async {
            let probe = CliProbe {
                cli: self.cli.clone(),
                args: ARGS,
                home_env: ENV_CODEX_HOME,
                deadline: self.deadline,
            };
            let initialize = json!({
                "id": INITIALIZE_ID,
                "method": "initialize",
                "params": {
                    "clientInfo": { "name": "akort", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "experimentalApi": false },
                },
            });
            let mut pages = Pages::default();
            let found = probe
                .run(vec![initialize.to_string()], move |line| pages.read(line))
                .await;
            Ok(live_or_table(META.harness_key, TABLE, found))
        })
    }
}

#[derive(Default)]
struct Pages {
    /// List requests sent so far; each one's id follows [`INITIALIZE_ID`].
    asked: usize,
    rows: Vec<DiscoveredModel>,
}

impl Pages {
    fn awaited_id(&self) -> u64 {
        INITIALIZE_ID + self.asked as u64
    }

    fn ask(&mut self, cursor: Option<&str>) -> String {
        self.asked += 1;
        let mut params = json!({ "limit": PAGE_ROWS });
        if let Some(cursor) = cursor {
            params["cursor"] = cursor.into();
        }
        json!({ "id": self.awaited_id(), "method": "model/list", "params": params }).to_string()
    }

    fn read(&mut self, line: &[u8]) -> Step<Vec<DiscoveredModel>> {
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            return Step::Skip;
        };
        // The server numbers its own requests, which carry a method.
        if message["id"] != self.awaited_id() || message.get("method").is_some() {
            return Step::Skip;
        }
        if message.get("error").is_some() {
            return Step::Refused("the command refused to list its models");
        }
        if self.asked == 0 {
            let initialized = json!({ "method": "initialized" }).to_string();
            return Step::Send(vec![initialized, self.ask(None)]);
        }
        let page = &message["result"];
        let Some(models) = page["data"].as_array() else {
            return Step::Refused("the command answered without a model list");
        };
        let text = |row: &Value, field: &str| row[field].as_str().unwrap_or_default().to_owned();
        self.rows.extend(
            models
                .iter()
                .filter(|row| row["hidden"] != true)
                .map(|row| DiscoveredModel {
                    model_key: text(row, "model"),
                    label: text(row, "displayName"),
                    efforts: efforts(row),
                }),
        );
        match page["nextCursor"].as_str() {
            None => Step::Done(std::mem::take(&mut self.rows)),
            Some(_) if self.asked == MAX_PAGES => {
                Step::Refused("the command's model list has too many pages")
            }
            Some(cursor) => Step::Send(vec![self.ask(Some(cursor))]),
        }
    }
}

/// The efforts a `model/list` row advertises, in its order.
fn efforts(row: &Value) -> Vec<String> {
    let options = row["supportedReasoningEfforts"].as_array();
    options
        .into_iter()
        .flatten()
        .filter_map(|option| option["reasoningEffort"].as_str())
        .map(str::to_owned)
        .collect()
}

#[cfg(all(test, unix))]
#[path = "models_tests.rs"]
mod tests;
