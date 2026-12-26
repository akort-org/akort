//! OpenCode has no built-in model list; a one-shot server in each account's own home names the models that account can use.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use akort_daemon_containment::containment::{ContainedChild, ContainmentMode};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::provider_catalog::DiscoveredModel;
use akort_providers::cli_probe::{ended, warn_unlabelled};
use akort_providers::probe::usable_model_text;
use akort_providers::provider::{DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing};
use http::Method;
use serde_json::Value;
use tokio::task::JoinSet;

use crate::{
    ENV_SERVER_PASSWORD, Endpoint, HostPid, OpenCodeHost, authorization, free_port, new_client,
    resolve_program,
};

const PREFERRED: &[&str] = &[
    "anthropic/claude-sonnet-5-5",
    "openai/gpt-6.2-sol",
    "opencode/big-pickle",
];

/// Covers the start, the wait for plugins to load and the answer of one account's server.
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a killed server may take to be reaped.
const REAP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MODELS: usize = 2048;
const STILL_USABLE: &str = "a model typed as provider/model still works";
/// The daemon's own variables the server sees; everything else, keys included, stays out.
const INHERITED_ENV: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "TERM",
    "TZ",
    "TMPDIR",
    "SystemRoot",
    "TEMP",
    "TMP",
];
/// The folders a sign-in in an account home writes to.
const HOME_DIRS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", ".xdg/config"),
    ("XDG_DATA_HOME", ".xdg/data"),
    ("XDG_STATE_HOME", ".xdg/state"),
    ("XDG_CACHE_HOME", ".xdg/cache"),
];

pub(crate) struct OpenCodeModels {
    binary: PathBuf,
    timeout: Duration,
}

/// What one account's server listed, and why that may not be all of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Served {
    pub(crate) models: Vec<DiscoveredModel>,
    pub(crate) problem: Option<String>,
}

/// A foreground server for one listing; dropping it kills its whole process group.
struct OneShot {
    launched: ContainedChild,
    host: OpenCodeHost,
}

impl Drop for OneShot {
    fn drop(&mut self) {
        self.kill();
    }
}

impl OneShot {
    fn start(binary: &Path, home: &Path, timeout: Duration) -> Result<Self, String> {
        let failed = |error: &dyn std::fmt::Display| format!("OpenCode could not start: {error}");
        let binary = resolve_program(binary).map_err(|error| failed(&error))?;
        let port = free_port().map_err(|error| failed(&error))?;
        let password = hex::encode(rand::random::<[u8; 32]>());
        let authorization = authorization(&password).map_err(|error| failed(&error))?;
        let inherited = INHERITED_ENV
            .iter()
            .filter_map(|name| Some((*name, std::env::var_os(name)?)));
        let own = HOME_DIRS.map(|(name, dir)| (name, OsString::from(home.join(dir))));
        let mut command = tokio::process::Command::new(binary);
        command
            .args(["serve", "--hostname", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .current_dir(home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env_clear()
            .envs(inherited)
            .envs(own)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env(ENV_SERVER_PASSWORD, password);
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn().map_err(|error| failed(&error))?;
        Ok(Self {
            launched: ContainedChild {
                child,
                mode: ContainmentMode::UncontainedOverride,
            },
            host: OpenCodeHost {
                endpoint: Endpoint::Tcp(format!("http://127.0.0.1:{port}")),
                authorization,
                dir: home.to_path_buf(),
                pid: HostPid {
                    pid: 0,
                    start_identity: String::new(),
                },
                client: new_client(),
                timeout,
                worktree: None,
                socket_dir: None,
            },
        })
    }

    /// Asks until the server names a model or exits; `waiting` keeps why it has not yet.
    async fn list_or_exit(&mut self, waiting: &mut &'static str) -> Result<Served, String> {
        tokio::select! {
            listed = Self::list(&self.host, waiting) => listed,
            () = ended(&mut self.launched.child) => {
                Err("OpenCode exited before it listed its models".into())
            }
        }
    }

    async fn list(host: &OpenCodeHost, waiting: &mut &'static str) -> Result<Served, String> {
        let mut backoff = Duration::from_millis(50);
        loop {
            if let Ok(reply) = host.call(Method::GET, "/api/model", None).await {
                match reply.status.as_u16() {
                    200 => match parse(&reply.json())? {
                        Some(served) => return Ok(served),
                        None => *waiting = "OpenCode lists no enabled models",
                    },
                    500.. => *waiting = "OpenCode kept answering with a server error",
                    status => return Err(format!("OpenCode answered HTTP {status}")),
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_millis(500));
        }
    }

    /// Does nothing once the server is reaped.
    fn kill(&self) {
        if let Some(pid) = self.launched.child.id()
            && let Err(error) = self.launched.try_kill_process_group()
        {
            tracing::warn!(pid, %error, "opencode_discovery_group_not_killed");
        }
    }

    async fn stop(mut self) {
        self.kill();
        match tokio::time::timeout(REAP_TIMEOUT, self.launched.child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "opencode_discovery_server_unreaped"),
            Err(_) => tracing::warn!(
                limit = ?REAP_TIMEOUT,
                "opencode_discovery_server_unreaped: it did not end in time"
            ),
        }
    }
}

/// `None` while the server names no enabled model, as it does until its plugins are loaded.
pub(crate) fn parse(answer: &Value) -> Result<Option<Served>, String> {
    let rows = answer["data"]
        .as_array()
        .ok_or("OpenCode did not answer with a model list")?;
    let enabled = rows.iter().filter(|row| row["enabled"] != false);
    let (mut models, mut unusable) = (Vec::new(), 0_usize);
    let mut unlabelled = Vec::new();
    for row in enabled {
        let key = row["providerID"]
            .as_str()
            .filter(|provider| !provider.is_empty() && !provider.contains('/'))
            .zip(row["id"].as_str().filter(|id| !id.is_empty()))
            .map(|(provider, id)| format!("{provider}/{id}"))
            .filter(|key| usable_model_text(key));
        let Some(model_key) = key else {
            unusable += 1;
            continue;
        };
        let label = row["name"].as_str().filter(|name| usable_model_text(name));
        if label.is_none() {
            unlabelled.push(model_key.clone());
        }
        models.push(DiscoveredModel {
            label: label.unwrap_or(&model_key).to_owned(),
            model_key,
        });
    }
    if models.is_empty() && unusable > 0 {
        return Err("OpenCode lists no model with a usable id".into());
    }
    if models.is_empty() {
        return Ok(None);
    }
    warn_unlabelled("opencode", &unlabelled);
    let excess = models.len().saturating_sub(MAX_MODELS);
    models.truncate(MAX_MODELS);
    let problem = (unusable + excess > 0).then(|| {
        format!(
            "{unusable} models have no usable id and {excess} beyond {MAX_MODELS} were left out"
        )
    });
    Ok(Some(Served { models, problem }))
}

async fn ask(binary: PathBuf, home: PathBuf, timeout: Duration) -> Result<Served, String> {
    let mut server = OneShot::start(&binary, &home, timeout)?;
    let mut waiting = "OpenCode did not answer";
    let listed = tokio::time::timeout(timeout, server.list_or_exit(&mut waiting)).await;
    server.stop().await;
    listed.unwrap_or_else(|_| Err(format!("{waiting} within {timeout:?}")))
}

impl OpenCodeModels {
    pub(crate) fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            timeout: LIST_TIMEOUT,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn list(&self, request: &DiscoveryRequest) -> Result<ModelListing, DiscoveryError> {
        let mut homes = Vec::new();
        for account in &request.accounts {
            match &account.home {
                Some(home) => homes.push((account.account_key.as_str(), home)),
                None => tracing::warn!(
                    provider = "opencode",
                    account_key = account.account_key,
                    "model_discovery_account_skipped: the account has no home"
                ),
            }
        }
        if homes.is_empty() {
            return Err(DiscoveryError(format!(
                "no OpenCode account has a home to list models from; {STILL_USABLE}"
            )));
        }
        let mut asked = JoinSet::new();
        for (index, (_, home)) in homes.iter().enumerate() {
            let (binary, home) = (self.binary.clone(), home.to_path_buf());
            let answer = ask(binary, home, self.timeout);
            asked.spawn(async move { (index, answer.await) });
        }
        let mut answers: Vec<Result<Served, String>> = Vec::new();
        answers.resize_with(homes.len(), || Err("asking OpenCode was aborted".into()));
        while let Some(joined) = asked.join_next().await {
            if let Ok((index, served)) = joined {
                answers[index] = served;
            }
        }
        let mut seen = BTreeSet::new();
        let (mut models, mut degraded) = (Vec::new(), Vec::new());
        for ((key, _), answer) in homes.iter().zip(answers) {
            let (listed, problem) = match answer {
                Ok(served) => (served.models, served.problem),
                Err(problem) => (Vec::new(), Some(problem)),
            };
            degraded.extend(problem.map(|problem| format!("account {key}: {problem}")));
            models.extend(
                listed
                    .into_iter()
                    .filter(|model| seen.insert(model.model_key.clone())),
            );
        }
        match models.is_empty() {
            true => Err(DiscoveryError(format!(
                "{}; {STILL_USABLE}",
                degraded.join("; ")
            ))),
            false => Ok(ModelListing { models, degraded }),
        }
    }
}

impl ModelCatalog for OpenCodeModels {
    fn preferred(&self) -> &'static [&'static str] {
        PREFERRED
    }

    fn discover<'a>(
        &'a self,
        request: &'a DiscoveryRequest,
    ) -> Io<'a, Result<ModelListing, DiscoveryError>> {
        Box::pin(self.list(request))
    }
}
