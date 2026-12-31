//! In-process OpenAI-compatible `/v1` streaming: a session is daemon state, never a child.
//!
//! A session is a message transcript keyed by `external_session_id`. Each turn POSTs the transcript to
//! `{base_url}/v1/chat/completions` (one `/v1` the base already ends in is not repeated) with `stream=true`;
//! HTTP 200 headers are the acceptance point and a spawned task then reports the SSE stream to the [`TurnObserver`].
//!
//! The endpoint and bearer come from the session account's route ([`EndpointSource`], keyed explicitly by
//! account), or from `LocalV1Config` without a source; with neither the launch is refused. Routes speak `https://` over
//! rustls (ring provider, webpki roots plus `extra_root_certs_der`); `http://` is accepted only for a loopback
//! host so a bearer never crosses the network in clear. HTTP/1.1 keep-alive is pooled.
//!
//! With an agent MCP endpoint (`AKORT_MCP_SOCK`, or `state_dir`) and its `AKORT_AGENT_TOKEN`, each request carries the
//! agent's role-scoped gateway tools, and a response that calls them is answered in-turn: the adapter runs each call over
//! the agent's own socket, appends the `tool` results and re-POSTs, for at most `max_tool_rounds` rounds. Without an
//! endpoint, tool results arrive as ordinary user turn text, so an assistant message that made tool calls is followed by
//! placeholder `tool` messages to keep the transcript valid for strict servers.
//!
//! A turn's `replay` (committed transcript the session never saw) is appended ahead of the user text:
//! summary as `system`, agent messages as `assistant`, owner/coordinator messages as role-tagged `user`.
//! Sessions live only in daemon memory, so after a restart `reconcile_turn` reports `Unknown`.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use parking_lot::Mutex;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

use self::mcp_client::{McpBinding, ToolReply, Toolset, error_content};
use self::route::Route;
pub use self::runtime::LocalOpenAiV1;
use self::runtime::{
    InFlightPost, PostFailure, answer_dangling_tool_calls, classify_status, completion_body,
    post_completion, replay_messages,
};
#[cfg(test)]
use self::stream::retry_after_ms;
use self::stream::{SseDecoder, TurnStream, completion_as_chunk, network_signal, rejection_signal};
use self::turn::{ToolLoop, TurnDoneGuard, TurnTask};
use akort_accounts::endpoint_uri::local_v1_uri;
use akort_daemon_containment::containment::{ENV_AGENT_TOKEN, ENV_MCP_SOCK};
use akort_daemon_kernel::Io;
pub(crate) use akort_daemon_kernel::net::tls_client_config;
use akort_daemon_kernel::session::ProviderSignal;
use akort_daemon_kernel::usage::{CallUsage, SampleSession, UsageSample};
use akort_providers::Observed;
use akort_providers::agent_endpoint::agent_mcp_endpoint;
use akort_providers::descriptor::UNUSABLE_RETRY_AFTER_MS;
use akort_providers::pool::{
    HandoffReplay, LaunchSpec, PoolError, ProbeOutcome, ProbeTarget, ReattachRefused, Reattached,
    ReplayRole, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    TerminateOutcome, ToolCallEvent, ToolResultEvent, TurnAccepted, TurnAttempt, TurnObserver,
    TurnOutcome, TurnReconcile, TurnRequest, in_process_launch,
};

mod adapter;
/// An agent's MCP gateway session over its own socket or pipe: JSON-RPC over HTTP/1.1 `POST /mcp`, one connection per call.
mod mcp_client;
mod models;
#[cfg(test)]
mod models_tests;
pub mod provider;
mod route;
mod runtime;
mod stream;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tool_result_tests;
mod turn;

pub mod secret_ref {
    pub use akort_daemon_kernel::secret_ref::{Stat, check_stat, read_file, resolve};
}
use akort_daemon_kernel::state::AccountEndpoint;

const ACCEPTED_INTENTS_KEPT: usize = 256;
const TOOL_RESULT_PLACEHOLDER: &str =
    "The result of this tool call is delivered in the next user message.";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// A probe whose endpoint changed while it ran is stale; one re-probe of the new endpoint, then it fails closed.
const PROBE_ROUNDS: usize = 2;
const DEFAULT_MAX_TOOL_ROUNDS: usize = 16;
/// Caps a non-streaming `application/json` completion body.
const COMPLETION_JSON_MAX_BYTES: usize = 32 * 1024 * 1024;

pub use akort_providers::provider::EndpointSource;

/// A fixed account → endpoint map, such as the one built from the daemon's `--route-endpoint` flags.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaticEndpoints(pub BTreeMap<String, AccountEndpoint>);

impl EndpointSource for StaticEndpoints {
    fn endpoint(&self, account_key: &str) -> Option<AccountEndpoint> {
        self.0.get(account_key).cloned()
    }
}

/// A bearer secret that never prints: `Debug` is redacted and the bytes are zeroed on drop.
#[derive(Clone)]
pub struct ApiKey(Zeroizing<String>);

impl ApiKey {
    pub fn new(secret: impl Into<String>) -> Self {
        Self(Zeroizing::new(secret.into()))
    }
}

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

impl PartialEq for ApiKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_bytes().ct_eq(other.0.as_bytes()).into()
    }
}

impl Eq for ApiKey {}

/// Where the bearer token comes from; `Env` is read at each request so rotation needs no restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeySource {
    Env(String),
    Secret(ApiKey),
}

impl ApiKeySource {
    fn resolve(&self) -> Result<Option<Zeroizing<String>>, String> {
        let secret = match self {
            Self::Secret(key) => key.0.clone(),
            Self::Env(name) => match std::env::var(name) {
                Ok(value) => Zeroizing::new(value),
                Err(_) => return Err(format!("api key env var {name} is not set")),
            },
        };
        Ok((!secret.is_empty()).then_some(secret))
    }
}

/// Endpoint settings for the in-process `/v1` client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalV1Config {
    /// Endpoint used only when no [`EndpointSource`] is installed; there is no default. `https://host[:port]` (or loopback `http://`), optionally with a path prefix; the adapter appends `/v1/chat/completions`.
    pub base_url: Option<String>,
    /// Used when the launch spec names no model.
    pub model: String,
    /// Bearer for the `base_url` endpoint; a route's own `secret` replaces it.
    pub api_key: Option<ApiKeySource>,
    /// Bounds the wait for response headers and each gap between stream frames.
    pub request_timeout: Duration,
    /// DER certificates trusted in addition to the webpki roots, such as a private CA.
    pub extra_root_certs_der: Vec<Vec<u8>>,
    /// Resolves an agent's MCP endpoint when the launch env carries no `AKORT_MCP_SOCK`; `None` leaves such a session tool-less.
    pub state_dir: Option<PathBuf>,
    /// Gateway tool rounds one turn may run before it fails; `0` attaches no tools at all.
    pub max_tool_rounds: usize,
}

impl Default for LocalV1Config {
    fn default() -> Self {
        Self {
            base_url: None,
            model: "default".into(),
            api_key: None,
            request_timeout: Duration::from_secs(120),
            extra_root_certs_der: Vec::new(),
            state_dir: None,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
        }
    }
}

type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

struct SessionState {
    transcript: Vec<Value>,
    accepted: VecDeque<(String, TurnAccepted)>,
    evicted_intents: bool,
    cumulative_input_tokens: u64,
}

/// Stays in `Session::active` until the turn settles so a cancelled turn's partial reply lands before the next turn starts.
struct ActiveTurn {
    attempt: TurnAttempt,
    cancel: Option<oneshot::Sender<()>>,
}

/// Intents whose request may have reached the server without an HTTP reply; never resent, never provably unexecuted.
#[derive(Default)]
struct UncertainIntents {
    keys: VecDeque<String>,
    overflowed: bool,
}

struct Session {
    agent_id: String,
    account_key: String,
    /// The binding the session was last opened under; a turn keeps the one it was delivered under.
    identity: Mutex<SampleSession>,
    session_bind_token: Mutex<String>,
    model: Option<String>,
    started: Instant,
    state: tokio::sync::Mutex<SessionState>,
    uncertain: Mutex<UncertainIntents>,
    active: Mutex<Option<ActiveTurn>>,
    /// Signals `true` via `send_replace(true)` when `terminate` closes this binding, persisting even with 0 subscribers.
    terminated: tokio::sync::watch::Sender<bool>,
    /// Completion receivers for all spawned `TurnTask`s (including earlier tasks still running observer callbacks).
    active_tasks: Mutex<Vec<tokio::sync::watch::Receiver<bool>>>,
    /// The agent's gateway endpoint and bearer from its latest launch; `None` runs the session without MCP tools.
    mcp: Mutex<Option<Arc<McpBinding>>>,
}
