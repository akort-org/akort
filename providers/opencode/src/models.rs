//! OpenCode has no built-in model list; a one-shot server in each account's own home names the models that account can use.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use akort_daemon_containment::containment::{ContainedChild, ContainmentMode};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::provider_catalog::{AccountModels, DiscoveredModel};
use akort_providers::cli_probe::{ended, warn_unlabelled};
use akort_providers::listing::{Question, Served, ask_accounts};
use akort_providers::pool::{LaunchSpec, PoolError};
use akort_providers::probe::usable_model_text;
use akort_providers::provider::{
    DiscoveryAccount, DiscoveryError, DiscoveryRequest, ModelCatalog, ModelListing,
};
use http::Method;
use serde_json::{Value, json};

use crate::home::{ENV_NO_PROJECT_SETTINGS, XDG_HOME_DIRS, ensure_xdg_home_dirs};
use crate::{
    ENV_SERVER_PASSWORD, Endpoint, HostPid, OpenCodeHost, authorization, free_port, new_client,
    resolve_program,
};

const PREFERRED: &[&str] = &[
    "anthropic/claude-sonnet-5-6",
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

pub(crate) struct OpenCodeModels {
    binary: PathBuf,
    search_path: Option<OsString>,
    timeout: Duration,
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
    fn start(
        binary: &Path,
        search_path: Option<&std::ffi::OsStr>,
        home: &Path,
        timeout: Duration,
    ) -> Result<Self, String> {
        let failed = |error: &dyn std::fmt::Display| format!("OpenCode could not start: {error}");
        #[cfg(target_os = "linux")]
        let (binary, child_path): (PathBuf, Option<String>) = {
            let _ = search_path;
            (
                resolve_program(binary).map_err(|error| failed(&error))?,
                None,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let (binary, child_path) =
            akort_providers::cli_path::resolve_launch_binary("opencode", binary, search_path)
                .map_err(|error| failed(&error))?;
        ensure_xdg_home_dirs(home).map_err(|error| failed(&error))?;
        let port = free_port().map_err(|error| failed(&error))?;
        let password = hex::encode(rand::random::<[u8; 32]>());
        let authorization = authorization(&password).map_err(|error| failed(&error))?;
        let inherited = INHERITED_ENV
            .iter()
            .filter_map(|name| Some((*name, std::env::var_os(name)?)));
        let own = XDG_HOME_DIRS.map(|(name, dir)| (name, OsString::from(home.join(dir))));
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
            .env(ENV_NO_PROJECT_SETTINGS, "1")
            .env(ENV_SERVER_PASSWORD, password);
        if let Some(path) = child_path {
            command.env("PATH", path);
        }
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
                shared_runtime_home: None,
                oauth_lease: None,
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
            efforts: efforts(row),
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

/// The `variants[].id` of a model row, in its order; one that could not be sent back is left out.
fn efforts(row: &Value) -> Vec<String> {
    let variants = row["variants"].as_array().map_or(&[][..], Vec::as_slice);
    let mut efforts: Vec<String> = Vec::new();
    let mut unusable = 0_usize;
    for variant in variants {
        match variant["id"].as_str().filter(|id| usable_model_text(id)) {
            Some(id) if efforts.iter().any(|known| known == id) => {}
            Some(id) => efforts.push(id.to_owned()),
            None => unusable += 1,
        }
    }
    if unusable > 0 {
        tracing::warn!(
            code = "opencode_variant_without_id",
            model = row["id"].as_str(),
            unusable,
            "opencode lists model variants without a usable id; they are not offered"
        );
    }
    efforts
}

/// The model reference a session is to run with, the effort as its `variant`; `current` is what a resumed session has.
pub(crate) fn session_model(
    spec: &LaunchSpec,
    current: &Value,
) -> Result<Option<Value>, PoolError> {
    let (provider, id) = match spec.model.as_deref() {
        Some(model) => model
            .split_once('/')
            .filter(|(provider, id)| !provider.is_empty() && !id.is_empty())
            .ok_or_else(|| {
                PoolError::LaunchRefused(format!("opencode model {model:?} must be provider/model"))
            })?,
        None => match (current["providerID"].as_str(), current["id"].as_str()) {
            (Some(provider), Some(id)) => (provider, id),
            _ if spec.effort.is_some() => {
                return Err(PoolError::LaunchRefused(
                    "opencode takes a reasoning effort only together with a model".into(),
                ));
            }
            _ => return Ok(None),
        },
    };
    let mut model = json!({ "providerID": provider, "id": id });
    if let Some(effort) = &spec.effort {
        model["variant"] = json!(effort);
    }
    Ok(Some(model))
}

async fn ask(
    binary: PathBuf,
    search_path: Option<OsString>,
    home: PathBuf,
    timeout: Duration,
) -> Result<Served, String> {
    let mut server = OneShot::start(&binary, search_path.as_deref(), &home, timeout)?;
    let mut waiting = "OpenCode did not answer";
    let listed = tokio::time::timeout(timeout, server.list_or_exit(&mut waiting)).await;
    server.stop().await;
    listed.unwrap_or_else(|_| Err(format!("{waiting} within {timeout:?}")))
}

impl OpenCodeModels {
    pub(crate) fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            search_path: None,
            timeout: LIST_TIMEOUT,
        }
    }

    pub(crate) fn with_search_path(mut self, search_path: Option<OsString>) -> Self {
        self.search_path = search_path;
        self
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn list(&self, request: &DiscoveryRequest) -> Result<ModelListing, DiscoveryError> {
        if request
            .accounts
            .iter()
            .all(|account| account.home.is_none())
        {
            return Err(DiscoveryError(format!(
                "no OpenCode account has a home to list models from; {STILL_USABLE}"
            )));
        }
        let question = |account: &DiscoveryAccount| {
            let question = match account.home.clone() {
                Some(home) => Question::Ask(ask(
                    self.binary.clone(),
                    self.search_path.clone(),
                    home,
                    self.timeout,
                )),
                // A model typed for it still works, so it is not known to serve none.
                None => {
                    Question::Skip("it has no home to list models from", AccountModels::Unknown)
                }
            };
            (account.account_key.clone(), question)
        };
        let listing = ask_accounts(request.accounts.iter().map(question).collect()).await;
        match listing.models.is_empty() {
            true => Err(DiscoveryError(format!(
                "{}; {STILL_USABLE}",
                listing.degraded.join("; ")
            ))),
            false => Ok(listing),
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
