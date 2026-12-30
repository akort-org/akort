// SPDX-License-Identifier: AGPL-3.0-only
//! The provider boundary: real CLI-backed, deterministic mock, and recorded replay.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use akort_daemon_kernel::tokens::estimate_tokens;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cases::all_cases;
use crate::redact::Redactor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRequest {
    pub case_id: String,
    pub model: String,
    pub system: String,
    pub prompt: String,
}

/// What a real provider run proves about itself; every field is required for `v1-cert`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// The model key the run asked for.
    pub executed_model: String,
    /// The model id the provider reported serving.
    pub provider_model_id: String,
    pub latency_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub transcript_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub text: String,
    pub evidence: Evidence,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("{0}")]
    Failed(String),
    #[error("no recorded fixture for case {case_id} on model {model}")]
    NoFixture { case_id: String, model: String },
    #[error("fixture for case {case_id} on model {model} is stale: {reason}")]
    StaleFixture {
        case_id: String,
        model: String,
        reason: String,
    },
}

/// True when the provider served `requested`: the same id, the id plus a dated snapshot suffix, or an alias naming one of its segments.
pub fn served_model_matches(requested: &str, served: &str) -> bool {
    if requested.is_empty() || served.is_empty() {
        return false;
    }
    if served == requested {
        return true;
    }
    if let Some(rest) = served
        .strip_prefix(requested)
        .and_then(|r| r.strip_prefix('-'))
    {
        return rest.len() == 8 && rest.bytes().all(|b| b.is_ascii_digit());
    }
    !requested.contains('-') && served.split('-').any(|segment| segment == requested)
}

pub trait Provider {
    fn name(&self) -> &str;
    fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError>;
}

pub(crate) fn sha256_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Digest of the whole exchange: system prompt, user prompt and the answer.
pub fn transcript_digest(req: &ProviderRequest, answer: &str) -> String {
    sha256_hex(&[&req.system, &req.prompt, answer])
}

#[derive(Debug, Clone)]
pub struct MockProvider {
    answers: BTreeMap<String, String>,
    fallback: Option<String>,
}

impl MockProvider {
    /// Answers every case with its known-good `golden` text.
    pub fn golden() -> Self {
        Self {
            answers: all_cases().into_iter().map(|c| (c.id, c.golden)).collect(),
            fallback: None,
        }
    }

    pub fn constant(text: &str) -> Self {
        Self {
            answers: BTreeMap::new(),
            fallback: Some(text.to_owned()),
        }
    }
}

impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError> {
        let text = self
            .answers
            .get(&req.case_id)
            .or(self.fallback.as_ref())
            .ok_or_else(|| ProviderError::Failed(format!("no mock answer for {}", req.case_id)))?
            .clone();
        let evidence = Evidence {
            executed_model: req.model.clone(),
            provider_model_id: req.model.clone(),
            latency_ms: 1,
            input_tokens: estimate_tokens(&format!("{}{}", req.system, req.prompt)) as u64,
            output_tokens: estimate_tokens(&text) as u64,
            transcript_digest: transcript_digest(req, &text),
        };
        Ok(Completion { text, evidence })
    }
}

/// One recorded exchange, keyed by case and model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fixture {
    pub case_id: String,
    pub model: String,
    /// Where the answer came from, e.g. `mock-golden` or `live-recorded`.
    pub source: String,
    pub text: String,
    pub evidence: Evidence,
}

pub fn fixture_file_name(case_id: &str, model: &str) -> String {
    let model: String = model
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{case_id}@{model}.json")
}

impl Fixture {
    pub fn new(req: &ProviderRequest, completion: &Completion, source: &str) -> Self {
        Self {
            case_id: req.case_id.clone(),
            model: req.model.clone(),
            source: source.to_owned(),
            text: completion.text.clone(),
            evidence: completion.evidence.clone(),
        }
    }

    pub fn write_to(&self, dir: &Path) -> std::io::Result<PathBuf> {
        let path = dir.join(fixture_file_name(&self.case_id, &self.model));
        let body = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(&path, format!("{body}\n"))?;
        Ok(path)
    }
}

/// Serves recorded fixtures; the transcript digest covers the system prompt, so a preamble or catalog edit makes a fixture stale.
#[derive(Debug, Clone)]
pub struct ReplayProvider {
    fixtures: BTreeMap<(String, String), Fixture>,
}

impl ReplayProvider {
    pub fn open(dir: &Path) -> Result<Self, ProviderError> {
        let failed = |what: String| ProviderError::Failed(what);
        let mut fixtures = BTreeMap::new();
        let entries = std::fs::read_dir(dir).map_err(|e| failed(format!("read {dir:?}: {e}")))?;
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let text = std::fs::read_to_string(&path)
                .map_err(|e| failed(format!("read {path:?}: {e}")))?;
            let fixture: Fixture =
                serde_json::from_str(&text).map_err(|e| failed(format!("parse {path:?}: {e}")))?;
            fixtures.insert((fixture.case_id.clone(), fixture.model.clone()), fixture);
        }
        Ok(Self { fixtures })
    }
}

impl Provider for ReplayProvider {
    fn name(&self) -> &str {
        "replay"
    }

    fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError> {
        let fixture = self
            .fixtures
            .get(&(req.case_id.clone(), req.model.clone()))
            .ok_or_else(|| ProviderError::NoFixture {
                case_id: req.case_id.clone(),
                model: req.model.clone(),
            })?;
        let stale = |reason: &str| ProviderError::StaleFixture {
            case_id: req.case_id.clone(),
            model: req.model.clone(),
            reason: reason.to_owned(),
        };
        if fixture.evidence.transcript_digest != transcript_digest(req, &fixture.text) {
            return Err(stale(
                "the system prompt, case prompt or recorded answer changed since it was recorded",
            ));
        }
        Ok(Completion {
            text: fixture.text.clone(),
            evidence: fixture.evidence.clone(),
        })
    }
}

/// Wraps a provider and writes each completion, scrubbed, as a replay fixture.
pub struct Recording<P> {
    inner: P,
    dir: PathBuf,
    source: String,
    redactor: Redactor,
}

impl<P: Provider> Recording<P> {
    pub fn new(inner: P, dir: PathBuf, source: &str) -> Self {
        Self {
            inner,
            dir,
            source: source.to_owned(),
            redactor: Redactor::from_env(),
        }
    }

    #[must_use]
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }
}

impl<P: Provider> Provider for Recording<P> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError> {
        let mut completion = self.inner.complete(req)?;
        completion.text = self.redactor.scrub(&completion.text);
        completion.evidence.transcript_digest = transcript_digest(req, &completion.text);
        Fixture::new(req, &completion, &self.source)
            .write_to(&self.dir)
            .map_err(|e| ProviderError::Failed(format!("write fixture: {e}")))?;
        Ok(completion)
    }
}

fn failed(redactor: &Redactor, message: &str) -> ProviderError {
    ProviderError::Failed(redactor.scrub(message))
}

/// Parses `claude -p --output-format json` stdout into a completion with provider evidence.
pub fn parse_claude_output(
    stdout: &str,
    req: &ProviderRequest,
    latency_ms: u64,
) -> Result<Completion, ProviderError> {
    let redactor = Redactor::from_env();
    let fail = |message: &str| failed(&redactor, message);
    let doc: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| fail(&format!("claude output is not JSON: {e}")))?;
    if doc["is_error"].as_bool().unwrap_or(false) {
        let detail = doc["result"].as_str().unwrap_or("no detail");
        return Err(fail(&format!("claude reported an error: {detail}")));
    }
    let text = doc["result"]
        .as_str()
        .ok_or_else(|| fail("claude output has no result text"))?
        .to_owned();
    let usage = &doc["usage"];
    let tokens = |key: &str| usage[key].as_u64().unwrap_or(0);
    let model_usage = doc["modelUsage"]
        .as_object()
        .ok_or_else(|| fail("claude output has no modelUsage; provider model id unknown"))?;
    let provider_model_id = model_usage
        .iter()
        .max_by_key(|(name, entry)| {
            (
                entry["outputTokens"].as_u64().unwrap_or(0),
                std::cmp::Reverse((*name).clone()),
            )
        })
        .map(|(name, _)| name.clone())
        .ok_or_else(|| fail("claude modelUsage is empty; provider model id unknown"))?;
    let evidence = Evidence {
        executed_model: req.model.clone(),
        provider_model_id,
        latency_ms,
        input_tokens: tokens("input_tokens")
            + tokens("cache_creation_input_tokens")
            + tokens("cache_read_input_tokens"),
        output_tokens: tokens("output_tokens"),
        transcript_digest: transcript_digest(req, &text),
    };
    Ok(Completion { text, evidence })
}

/// Drives the installed `claude` CLI in print mode with its own login; no credentials pass through this crate.
pub struct ClaudeCliProvider {
    binary: PathBuf,
}

impl ClaudeCliProvider {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    fn args(req: &ProviderRequest) -> Vec<String> {
        let mut args = claude_print_args(&req.model, &req.system, "json");
        args.extend(["--tools", "", "--no-session-persistence"].map(str::to_owned));
        args
    }
}

/// The print-mode flags every eval run shares: JSON output, the requested model, our system prompt, and no ambient config.
pub(crate) fn claude_print_args(model: &str, system: &str, format: &str) -> Vec<String> {
    [
        "-p",
        "--output-format",
        format,
        "--model",
        model,
        "--system-prompt",
        system,
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--setting-sources",
        "",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Ok when `binary --version` runs and succeeds; the cert blocks before spending otherwise.
pub fn claude_available(binary: &Path) -> Result<(), String> {
    let status = std::process::Command::new(binary)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("claude CLI {binary:?} is not runnable: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("claude CLI {binary:?} --version exited {status}"))
    }
}

/// Spawns `claude` with `args` in `cwd`, feeds `prompt` on stdin, and returns stdout plus wall latency; errors pass through `redactor`.
pub(crate) async fn run_claude(
    binary: &Path,
    args: &[String],
    prompt: &str,
    redactor: &Redactor,
    cwd: Option<&Path>,
) -> Result<(String, u64), ProviderError> {
    use tokio::io::AsyncWriteExt;
    let fail = |message: String| failed(redactor, &message);
    let mut command = tokio::process::Command::new(binary);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| fail(format!("spawn {binary:?}: {e}")))?;
    let mut stdin = child.stdin.take().ok_or_else(|| fail("no stdin".into()))?;
    let prompt = prompt.to_owned();
    let started = Instant::now();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(prompt.as_bytes()).await;
    });
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(300),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| fail("claude timed out after 300s".into()))?
    .map_err(|e| fail(format!("wait for claude: {e}")))?;
    let _ = writer.await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !output.status.success() && output.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(fail(format!(
            "claude exited {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok((
        String::from_utf8_lossy(&output.stdout).into_owned(),
        latency_ms,
    ))
}

impl Provider for ClaudeCliProvider {
    fn name(&self) -> &str {
        "claude-cli"
    }

    fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| ProviderError::Failed(format!("tokio runtime: {e}")))?;
        let (args, redactor) = (Self::args(req), Redactor::from_env());
        let run = run_claude(&self.binary, &args, &req.prompt, &redactor, None);
        let (stdout, latency_ms) = runtime.block_on(run)?;
        parse_claude_output(&stdout, req, latency_ms)
    }
}
