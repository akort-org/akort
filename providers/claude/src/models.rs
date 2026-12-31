//! The models Claude Code can be asked for, by full id: an alias would fail the executed-model check.

use std::time::Duration;

use akort_daemon_kernel::Io;
use akort_daemon_kernel::provider_catalog::DiscoveredModel;
use akort_providers::cli_login::CliLogin;
use akort_providers::cli_probe::{CliProbe, DEADLINE, ProbeError, Step, live_or_table};
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};
use serde_json::{Value, json};

use crate::ENV_CLAUDE_CONFIG_DIR;
use crate::provider::META;

const TABLE: &[(&str, &str)] = &[
    ("claude-opus-5-6", "Opus 5.6"),
    ("claude-sonnet-5-6", "Sonnet 5.6"),
    ("claude-opus-5-5", "Opus 5.5"),
    ("claude-sonnet-5-5", "Sonnet 5.5"),
    ("claude-haiku-5-5", "Haiku 5.5"),
    ("claude-fable-5-2", "Fable 5.2"),
];

const PREFERRED: &[&str] = &[
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
];

const ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
];
const REQUEST_ID: &str = "r1";
/// Every level `--effort` takes.
pub(crate) const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// The row that repeats another one as the account's default.
const DEFAULT_ROW: &str = "default";

pub(crate) struct ClaudeModels {
    pub(crate) cli: CliLogin,
    deadline: Duration,
    /// As [`std::env::consts::OS`] names it.
    os: &'static str,
}

impl ClaudeModels {
    pub(crate) fn new(cli: CliLogin) -> Self {
        Self {
            cli,
            deadline: DEADLINE,
            os: std::env::consts::OS,
        }
    }
}

/// Why Claude may not be started just to list models: on macOS it reads the login Keychain whatever its home is.
fn listing_refusal(os: &str) -> Option<&'static str> {
    (os == "macos").then_some(
        "Claude Code is not asked on macOS, where it would read the login Keychain (anthropics/claude-code#70697)",
    )
}

impl ModelCatalog for ClaudeModels {
    fn preferred(&self) -> &'static [&'static str] {
        PREFERRED
    }

    fn discover<'a>(
        &'a self,
        _request: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(async {
            if let Some(reason) = listing_refusal(self.os) {
                let refused = Err(ProbeError::Refused(reason));
                return Ok(live_or_table(META.harness_key, TABLE, refused));
            }
            let probe = CliProbe {
                cli: self.cli.clone(),
                args: ARGS,
                home_env: ENV_CLAUDE_CONFIG_DIR,
                deadline: self.deadline,
            };
            let initialize = json!({
                "type": "control_request",
                "request_id": REQUEST_ID,
                "request": { "subtype": "initialize" },
            });
            let found = probe.run(vec![initialize.to_string()], read_answer).await;
            Ok(live_or_table(META.harness_key, TABLE, found))
        })
    }
}

/// The levels a row offers, without any that a launch would refuse.
fn advertised_efforts(row: &Value) -> Vec<String> {
    let listed = match (
        &row["supportsEffort"],
        row["supportedEffortLevels"].as_array(),
    ) {
        (Value::Bool(false), _) | (_, None) => return Vec::new(),
        (_, Some(listed)) => listed,
    };
    let (known, unknown): (Vec<_>, Vec<_>) = listed.iter().partition(|level| {
        level
            .as_str()
            .is_some_and(|level| EFFORT_LEVELS.contains(&level))
    });
    if !unknown.is_empty() {
        tracing::warn!(
            code = "claude_effort_level_unknown",
            count = unknown.len(),
            "claude advertises effort levels Akort does not know; they are not offered"
        );
    }
    known
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn read_answer(line: &[u8]) -> Step<Vec<DiscoveredModel>> {
    let Ok(message) = serde_json::from_slice::<Value>(line) else {
        return Step::Skip;
    };
    let answer = &message["response"];
    if message["type"] != "control_response" || answer["request_id"] != REQUEST_ID {
        return Step::Skip;
    }
    if answer["subtype"] == "error" {
        return Step::Refused("the command refused to list its models");
    }
    let Some(models) = answer["response"]["models"].as_array() else {
        return Step::Refused("the command answered without a model list");
    };
    let (defaults, named): (Vec<_>, Vec<_>) =
        models.iter().partition(|row| row["value"] == DEFAULT_ROW);
    let text = |row: &Value, field: &str| row[field].as_str().unwrap_or_default().to_owned();
    let model = |row: &Value, label: String| DiscoveredModel {
        model_key: text(row, "resolvedModel"),
        label,
        efforts: advertised_efforts(row),
    };
    // "Default (recommended)" names a role, not a model, so that row comes last and without its label.
    let rows = named
        .into_iter()
        .map(|row| model(row, text(row, "displayName")))
        .chain(defaults.into_iter().map(|row| model(row, String::new())));
    Step::Done(rows.collect())
}

#[cfg(all(test, unix))]
#[path = "models_tests.rs"]
mod tests;
