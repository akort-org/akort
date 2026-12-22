use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use akort_proto::v1;
use prost::Message;
use tokio::sync::{Notify, watch};
use tonic::Status;
use zeroize::Zeroizing;

use crate::authz::{self, ActorKind, CommandAction, ReadScope};
use crate::clock::{Clock, SystemClock};
use crate::error::{DaemonError, unsupported};
use crate::file_lock::HeldFileLock;
use crate::mesh;
use crate::paging::ReadCut;
use crate::state::DaemonState;
use crate::storage::{self, CommandEnvelope, Decision, OpenOptions, Store, Tx};
use crate::{
    docs, fixture, harness, maintenance, mission, plan_engine, process, remote, scheduler, staging,
};

pub const SESSION_TOKEN_FILE: &str = "session.token";
pub const LOCK_FILE: &str = "akortd.lock";
const STATE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
pub const UNIX_SOCKET_FILE: &str = "akortd.sock";
pub const DEFAULT_RAM_HIGH_WATERMARK_PCT: u32 = 75;
pub const DEFAULT_RAM_LOW_WATERMARK_PCT: u32 = 65;
pub const DEFAULT_IDLE_HIBERNATE_SECS: u64 = 600;

pub struct DaemonConfig {
    pub state_dir: PathBuf,
    pub environment_id: Option<String>,
    pub environment_name: String,
    pub seed_atlas: bool,
    pub clock: Arc<dyn Clock>,
    pub trusted_local_device: Option<String>,
    pub owner_session_token: Option<String>,
    pub allow_uncontained_local_workers: bool,
    pub ram_high_watermark_pct: u32,
    pub ram_low_watermark_pct: u32,
    pub idle_hibernate_secs: u64,
    #[cfg(any(test, feature = "dev-insecure-plaintext"))]
    pub allow_insecure_plaintext_remote: bool,
    pub agent_runner: Option<Arc<dyn mission::AgentRunner>>,
    pub title_generator: Arc<dyn mission::title::TitleGenerator>,
    pub verify: plan_engine::verify::VerifyConfig,
    pub maintenance_interval: std::time::Duration,
    /// The OS process this daemon runs in; tests name another to model a daemon in a separate process.
    pub process: Option<DaemonInstance>,
    pub mesh_clock: Arc<dyn mesh::BootClock>,
    pub credentials: mesh::credentials::CredentialConfig,
    /// Pattern A work dirs (quarantine, WIP, mirrors); must sit outside `state_dir`.
    pub mesh_work_root: Option<PathBuf>,
    pub workspaces: Option<Arc<crate::harness::workspace::WorkspaceResolver>>,
    pub akd_bridge: crate::design::akd_bridge::AkortDesignBridgeConfig,
}

mod instance;
pub use instance::{DaemonInstance, instance_gone};

impl DaemonConfig {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            environment_id: None,
            environment_name: "Local".to_owned(),
            seed_atlas: false,
            clock: Arc::new(SystemClock),
            trusted_local_device: Some("desktop-local".to_owned()),
            owner_session_token: None,
            allow_uncontained_local_workers: false,
            ram_high_watermark_pct: DEFAULT_RAM_HIGH_WATERMARK_PCT,
            ram_low_watermark_pct: DEFAULT_RAM_LOW_WATERMARK_PCT,
            idle_hibernate_secs: DEFAULT_IDLE_HIBERNATE_SECS,
            #[cfg(any(test, feature = "dev-insecure-plaintext"))]
            allow_insecure_plaintext_remote: false,
            agent_runner: None,
            title_generator: Arc::new(mission::title::LocalIntentTitleGenerator),
            verify: plan_engine::verify::VerifyConfig::default(),
            maintenance_interval: maintenance::DEFAULT_MAINTENANCE_INTERVAL,
            process: None,
            mesh_clock: Arc::new(mesh::clock::SystemBootClock),
            credentials: Default::default(),
            mesh_work_root: None,
            workspaces: None,
            akd_bridge: crate::design::akd_bridge::AkortDesignBridgeConfig::default(),
        }
    }

    pub fn with_process(mut self, process: DaemonInstance) -> Self {
        self.process = Some(process);
        self
    }

    pub fn with_agent_runner(mut self, runner: Arc<dyn mission::AgentRunner>) -> Self {
        self.agent_runner = Some(runner);
        self
    }

    pub fn with_title_generator(
        mut self,
        generator: Arc<dyn mission::title::TitleGenerator>,
    ) -> Self {
        self.title_generator = generator;
        self
    }

    pub fn with_trusted_local_device(mut self, device: Option<String>) -> Self {
        self.trusted_local_device = device;
        self
    }

    pub fn with_owner_session_token(mut self, token: impl Into<String>) -> Self {
        self.owner_session_token = Some(token.into());
        self
    }

    pub fn with_allow_uncontained_local_workers(mut self, allow: bool) -> Self {
        self.allow_uncontained_local_workers = allow;
        self
    }

    pub fn with_ram_watermarks(mut self, high_pct: u32, low_pct: u32) -> Self {
        self.ram_high_watermark_pct = high_pct;
        self.ram_low_watermark_pct = low_pct;
        self
    }

    pub fn with_idle_hibernate_secs(mut self, secs: u64) -> Self {
        self.idle_hibernate_secs = secs;
        self
    }

    #[cfg(any(test, feature = "dev-insecure-plaintext"))]
    pub fn with_insecure_plaintext_remote(mut self, allow: bool) -> Self {
        self.allow_insecure_plaintext_remote = allow;
        self
    }

    pub fn with_environment(mut self, id: impl Into<String>, name: impl Into<String>) -> Self {
        self.environment_id = Some(id.into());
        self.environment_name = name.into();
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_mesh_clock(mut self, clock: Arc<dyn mesh::BootClock>) -> Self {
        self.mesh_clock = clock;
        self
    }

    pub fn with_credentials(mut self, credentials: mesh::credentials::CredentialConfig) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn with_mesh_work_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.mesh_work_root = Some(root.into());
        self
    }

    pub fn with_workspaces(
        mut self,
        workspaces: Arc<crate::harness::workspace::WorkspaceResolver>,
    ) -> Self {
        self.workspaces = Some(workspaces);
        self
    }

    pub fn with_akd_bridge(
        mut self,
        config: crate::design::akd_bridge::AkortDesignBridgeConfig,
    ) -> Self {
        self.akd_bridge = config;
        self
    }

    pub fn with_atlas_seed(mut self) -> Self {
        self.seed_atlas = true;
        if self.environment_id.is_none() {
            self.environment_id = Some(fixture::ids::ENV_LOCAL.to_owned());
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTransport {
    UnixSocket,
    LoopbackTcp,
    RemoteTcp,
    InProcess,
}

impl PeerTransport {
    pub const fn is_local(self) -> bool {
        matches!(self, Self::UnixSocket | Self::LoopbackTcp | Self::InProcess)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    pub principal: String,
    pub device: String,
    pub kind: ActorKind,
}

impl Default for Actor {
    fn default() -> Self {
        Self::owner()
    }
}

impl Actor {
    pub fn new(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self::owner_with(principal, device)
    }

    pub fn owner() -> Self {
        Self::owner_with("owner", "desktop-local")
    }

    pub fn owner_with(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            device: device.into(),
            kind: ActorKind::Owner,
        }
    }

    pub fn device(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            device: device.into(),
            kind: ActorKind::Device,
        }
    }

    pub fn agent(
        token_id: impl Into<String>,
        agent_id: impl Into<String>,
        role_key: impl Into<String>,
        mission_id: impl Into<String>,
        owner_epoch: u64,
        pin_generation: u64,
    ) -> Self {
        let agent_id = agent_id.into();
        let device = authz::agent_device_id(&agent_id);
        Self {
            principal: agent_id.clone(),
            device,
            kind: ActorKind::Agent {
                token_id: token_id.into(),
                agent_id,
                role_key: role_key.into(),
                mission_id: mission_id.into(),
                owner_epoch,
                pin_generation,
            },
        }
    }

    pub fn bridge(token_id: impl Into<String>, profile_id: impl Into<String>) -> Self {
        let token_id = token_id.into();
        let id = authz::bridge_device_id(&token_id);
        Self {
            principal: id.clone(),
            device: id,
            kind: ActorKind::Bridge {
                token_id,
                profile_id: profile_id.into(),
            },
        }
    }
}

pub struct CommandIdentity {
    pub request_id: String,
    pub target: v1::Target,
    pub device: Option<String>,
}

pub trait Command: Message + Clone + Send + Sync + 'static {
    const METHOD: &'static str;
    fn identity(&self, env: &str) -> Result<CommandIdentity, Status>;
    fn decide(tx: &mut Tx, request: &Self) -> Decision;
    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::OwnerOrDeviceOnly(Self::METHOD)
    }
    /// Vets a fresh mutation after idempotent replay, so pre-upgrade retries still return their receipt; refusals are not recorded.
    fn validate(&self) -> Result<(), Status> {
        Ok(())
    }
    /// Bytes the idempotency digest covers; must stay stable across releases so old receipts replay.
    fn idempotency_bytes(&self) -> Vec<u8> {
        self.encode_to_vec()
    }
    /// Bytes stored in `receipts.request`; never feeds the digest.
    fn ledger_bytes(&self) -> Option<Vec<u8>> {
        None
    }
    /// Slow read-only IO a command needs before the writer lock; only [`AkortDaemon::admit_authorized`] runs it.
    fn admit<'a>(&'a self, _daemon: &'a AkortDaemon, _actor: &'a Actor) -> Option<AdmitFuture<'a>> {
        None
    }
    fn decide_admitted(tx: &mut Tx, request: &Self, _admission: Option<Admission>) -> Decision {
        Self::decide(tx, request)
    }
    /// A non-blocking hook the writer runs with the committed receipt, even when the submitting future is dropped.
    fn settled_hook(&self, _daemon: &AkortDaemon) -> Option<SettledHook> {
        None
    }
}

/// Runs on the writer thread right after a command commits; it must never block.
pub type SettledHook = Box<dyn FnOnce(&v1::Receipt) + Send + 'static>;

/// Wakes the activation dispatcher once an `ApplyUpdate(Daemon)` intent commits.
fn apply_update_settled(
    request: &v1::ApplyUpdateRequest,
    daemon: &AkortDaemon,
) -> Option<SettledHook> {
    if request.apply_target != Some(v1::UpdateApplyTarget::Daemon as i32) {
        return None;
    }
    let notify = daemon.activation_notify();
    Some(Box::new(move |receipt| {
        if receipt_accepted(receipt) {
            notify.notify_one();
        }
    }))
}

fn schedule_command_settled<T>(_request: &T, daemon: &AkortDaemon) -> Option<SettledHook> {
    let notify = daemon.schedule_notify();
    Some(Box::new(move |receipt| {
        if receipt_accepted(receipt) {
            notify.notify_one();
        }
    }))
}

fn send_auto_title_hook(_request: &v1::SendRequest, daemon: &AkortDaemon) -> Option<SettledHook> {
    mission::title::send_auto_title_settled(daemon)
}

fn send_with_attachments_auto_title_hook(
    _request: &v1::SendWithAttachmentsRequest,
    daemon: &AkortDaemon,
) -> Option<SettledHook> {
    mission::title::send_auto_title_settled(daemon)
}

fn receipt_accepted(receipt: &v1::Receipt) -> bool {
    matches!(
        receipt.phase.map(v1::ReceiptPhase::try_from),
        Some(Ok(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed))
    )
}

/// Commands that launch new agent work, refused from every actor while the daemon drains for an update.
const DRAIN_REFUSED_LAUNCHES: &[&str] = &[
    "SpawnRequest",
    "RunReadyRequest",
    "ResumeAgentRequest",
    "RestartAgentRequest",
    "ResumeTreeRequest",
    "OpenWaveRequest",
    "DispatchBranchRequest",
    "RunRemoteCommandRequest",
    "HandoffMissionRequest",
    "RunScheduledTaskNowRequest",
];

/// While draining: agents finish their in-flight turns but launch nothing; other actors may only cancel the update.
pub(crate) fn admitted_while_draining(method: &str, actor: &Actor) -> bool {
    if method == "CancelUpdateRequest" {
        return true;
    }
    matches!(actor.kind, ActorKind::Agent { .. }) && !DRAIN_REFUSED_LAUNCHES.contains(&method)
}

pub(crate) const DRAINING_FOR_UPDATE: &str =
    "akortd is draining for an update and admits no new work; retry after it restarts";

/// A command's admission result, opaque to the writer.
pub type Admission = Box<dyn std::any::Any + Send>;
pub type AdmitFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Admission> + Send + 'a>>;
/// The writer's pre-replay authorization, also run on the reader before any admission IO.
pub(crate) type AuthorizeCheck =
    dyn Fn(&rusqlite::Connection, &DaemonState) -> Result<(), Status> + Send + Sync;

/// Pairing has always digested and stored the verifier, never the raw public key.
fn canonicalize_identity(identity: &mut Option<v1::DeviceIdentity>) {
    if let Some(identity) = identity.as_mut().filter(|i| !i.public_key.is_empty()) {
        identity.public_key = format!(
            "sha256:{}",
            credential_digest(&identity.device_id, &identity.public_key)
        );
    }
}

/// A command field rewritten only in the stored copy of its request bytes.
trait LedgerRedact {
    fn redact(&mut self);
}

impl LedgerRedact for Vec<u8> {
    fn redact(&mut self) {
        *self = staging::digest(self).into_bytes();
    }
}

impl LedgerRedact for v1::ConfigValue {
    fn redact(&mut self) {
        use v1::config_value::Value;
        if let Some(Value::Plain(value) | Value::SecretRef(value)) = &mut self.value {
            *value = staging::digest(value.as_bytes());
        }
    }
}

/// The one scrubber for secret-bearing wire strings; every `redact` impl for them routes here.
/// It drops the whole value: partial URL parsing kept leaking credentials through parser quirks.
pub(crate) mod ledger_scrub {
    pub const REDACTED: &str = "<redacted>";

    pub fn field(value: &mut String) {
        REDACTED.clone_into(value);
    }
}

impl LedgerRedact for String {
    fn redact(&mut self) {
        ledger_scrub::field(self);
    }
}

impl LedgerRedact for Option<String> {
    fn redact(&mut self) {
        if let Some(value) = self.as_mut() {
            ledger_scrub::field(value);
        }
    }
}

impl LedgerRedact for Option<v1::UpdatePolicy> {
    fn redact(&mut self) {
        if let Some(policy) = self.as_mut() {
            policy.manifest_url.redact();
        }
    }
}

impl LedgerRedact for Option<v1::AccountSource> {
    fn redact(&mut self) {
        if let Some(source) = self.as_mut() {
            source.secret_ref.iter_mut().for_each(ledger_scrub::field);
            source.base_url.iter_mut().for_each(ledger_scrub::field);
        }
    }
}

impl LedgerRedact for Option<v1::LaneAttestation> {
    fn redact(&mut self) {
        let Some(attestation) = self.as_mut() else {
            return;
        };
        ledger_scrub::field(&mut attestation.diffstat);
        if let Some(evidence) = attestation.red_before_green.as_mut() {
            ledger_scrub::field(&mut evidence.test_command);
            ledger_scrub::field(&mut evidence.red_excerpt);
            ledger_scrub::field(&mut evidence.green_excerpt);
            evidence.test_ids.iter_mut().for_each(ledger_scrub::field);
        }
    }
}

impl LedgerRedact for Option<v1::attach_design_request::Source> {
    fn redact(&mut self) {
        if let Some(v1::attach_design_request::Source::ExternalRef(external)) = self {
            ledger_scrub::field(external);
        }
    }
}

impl LedgerRedact for Option<v1::McpServerConfig> {
    fn redact(&mut self) {
        use v1::mcp_server_config::Transport;
        match self.as_mut().and_then(|config| config.transport.as_mut()) {
            Some(Transport::Stdio(stdio)) => stdio
                .args
                .iter_mut()
                .chain(stdio.env.values_mut())
                .for_each(LedgerRedact::redact),
            Some(Transport::Http(http)) => http.headers.values_mut().for_each(LedgerRedact::redact),
            None => {}
        }
    }
}

pub(crate) fn meta_identity(
    meta: Option<&v1::CommandMeta>,
    env: &str,
) -> Result<CommandIdentity, Status> {
    let meta = meta.ok_or_else(|| Status::invalid_argument("meta is required"))?;
    akort_proto::parse_request_id("meta.client_request_id", &meta.client_request_id)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    if meta.device_id.is_empty() {
        return Err(Status::invalid_argument("meta.device_id is required"));
    }
    let target = meta
        .target
        .clone()
        .ok_or_else(|| Status::invalid_argument("meta.target is required"))?;
    if target.environment_id != env {
        return Err(Status::not_found(format!(
            "environment {:?} is not served by this host",
            target.environment_id
        )));
    }
    Ok(CommandIdentity {
        request_id: meta.client_request_id.clone(),
        target,
        device: Some(meta.device_id.clone()),
    })
}

/// Retryable refusal for any agent work, built-in or external, while its session is not admitting.
pub(crate) const AGENT_NOT_ADMITTING: &str = "agent session is not admitting work; retry";

/// Wire validators run in `Command::validate`, which refuses before any receipt row is written.
mod admit {
    use akort_proto::ConversionError;
    use tonic::Status;

    use crate::v1;

    fn admitted(result: Result<(), ConversionError>) -> Result<(), Status> {
        result.map_err(|error| Status::invalid_argument(error.to_string()))
    }

    fn present<'a, T>(value: &'a Option<T>, field: &'static str) -> Result<&'a T, ConversionError> {
        value.as_ref().ok_or(ConversionError::Missing { field })
    }

    pub fn add_account_source(request: &v1::AddAccountSourceRequest) -> Result<(), Status> {
        let source = present(&request.source, "source")
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let is_local = source.kind == Some(v1::AccountSourceKind::Local as i32);
        if let Some(raw) = request.import_source_path.as_deref() {
            if raw.trim().is_empty() || raw != raw.trim() {
                return Err(Status::invalid_argument(
                    "import_source_path must not be empty or have leading/trailing whitespace",
                ));
            }
            if !is_local {
                return Err(Status::invalid_argument(
                    "import_source_path is only supported for Local account sources",
                ));
            }
            if !matches!(source.harness_key.as_str(), "claude" | "codex") {
                return Err(Status::invalid_argument(format!(
                    "import_source_path is not supported for provider {:?}",
                    source.harness_key
                )));
            }
            if raw.contains('\0') || raw.len() > akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES {
                return Err(Status::invalid_argument(
                    "import_source_path must not contain NUL bytes or exceed 4096 bytes",
                ));
            }
            let path = std::path::Path::new(raw);
            if !path.is_absolute() {
                return Err(Status::invalid_argument(
                    "import_source_path must be an absolute path",
                ));
            }
            if path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            }) || raw.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
            {
                return Err(Status::invalid_argument(
                    "import_source_path must not contain `.` or `..` components",
                ));
            }
        }
        if is_local && source.home_path.as_deref().is_none_or(str::is_empty) {
            crate::routing::accounts::single_component("harness_key", &source.harness_key)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            if let Some(id) = source
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
            {
                crate::routing::accounts::single_component("account_id", id)
                    .map_err(|error| Status::invalid_argument(error.to_string()))?;
            }
            let mut derived = source.clone();
            derived.home_path = Some(if cfg!(windows) {
                r"C:\akort-derived".into()
            } else {
                "/akort-derived".into()
            });
            return admitted(akort_proto::validate_account_source(&derived));
        }
        admitted(akort_proto::validate_account_source(source))
    }

    pub fn update_account_source(request: &v1::UpdateAccountSourceRequest) -> Result<(), Status> {
        admitted(present(&request.source, "source").and_then(akort_proto::validate_account_source))
    }

    pub fn set_model_approval_policy(
        request: &v1::SetModelApprovalPolicyRequest,
    ) -> Result<(), Status> {
        admitted(
            present(&request.policy, "policy")
                .and_then(akort_proto::validate_model_approval_policy),
        )
    }

    pub fn approve_model(request: &v1::ApproveModelRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_approve_model(request))
    }

    pub fn attach_design(request: &v1::AttachDesignRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_attach_design(request))
    }

    pub fn waive_design_gate(request: &v1::WaiveDesignGateRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_waive_design_gate(request))
    }

    pub fn approve_design(request: &v1::ApproveDesignRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_approve_design(request))
    }

    pub fn revise_design(request: &v1::ReviseDesignRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_revise_design(request))
    }

    pub fn create_thread_read_grant(
        request: &v1::CreateThreadReadGrantRequest,
    ) -> Result<(), Status> {
        admitted(akort_proto::validate_create_thread_read_grant(request))
    }

    pub fn bind_tab(request: &v1::BindTabRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_bind_tab(request))
    }

    pub fn send(request: &v1::SendRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_send_request(request))
    }

    pub fn send_with_attachments(request: &v1::SendWithAttachmentsRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_send_with_attachments_request(request))
    }

    pub fn rename_mission(request: &v1::RenameMissionRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_rename_mission_request(request))
    }

    pub fn regenerate_mission_title(
        request: &v1::RegenerateMissionTitleRequest,
    ) -> Result<(), Status> {
        admitted(akort_proto::validate_regenerate_mission_title_request(
            request,
        ))
    }

    pub fn clear_context(request: &v1::ClearContextRequest) -> Result<(), Status> {
        admitted(akort_proto::validate_clear_context_request(request))
    }
}

fn requires_admission<R>(_tx: &mut Tx, _request: &R) -> Decision {
    Err(unsupported())
}

/// Remediation v1 commands: attachment sends, push token registry and local account login launch.
mod remediation {
    use akort_proto::v1;
    use rusqlite::{OptionalExtension, params};

    use crate::error::{Rejection, invalid, issue, not_found};
    use crate::storage::{Accepted, Decision, Tx};

    const MAX_ID_BYTES: usize = 256;
    const MAX_ENDPOINT_BYTES: usize = 2048;
    const MAX_TOPIC_BYTES: usize = 512;
    const MAX_PUSH_TOKEN_BYTES: usize = 4096;
    const MAX_PROVIDER_KEY_BYTES: usize = 64;
    const MAX_CALLBACK_URI_BYTES: usize = 2048;

    /// A loopback `http` callback whose authority is exactly the loopback host (optional port 1..=65535), or an `akort://` app link.
    pub(super) fn is_valid_callback_uri(uri: &str) -> bool {
        if uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return false;
        }
        if let Some(rest) = ["http://127.0.0.1", "http://localhost"]
            .iter()
            .find_map(|host| uri.strip_prefix(host))
        {
            if rest.is_empty() || rest.starts_with('/') {
                return true;
            }
            let Some(after_colon) = rest.strip_prefix(':') else {
                return false;
            };
            let port = after_colon
                .split_once('/')
                .map_or(after_colon, |(port, _)| port);
            return !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|p| p >= 1);
        }
        let Some(rest) = uri.strip_prefix("akort://") else {
            return false;
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        !authority.is_empty() && !authority.contains('@')
    }

    pub(super) fn bounded_text(value: &str, max: usize) -> bool {
        value.len() <= max && !value.chars().any(char::is_control)
    }

    fn bounded_id(value: &str) -> bool {
        !value.is_empty() && bounded_text(value, MAX_ID_BYTES)
    }

    fn require(ok: bool) -> Result<(), Rejection> {
        if ok { Ok(()) } else { Err(invalid()) }
    }

    fn sql_failed(error: rusqlite::Error) -> Rejection {
        tracing::warn!(%error, "remediation sql failed");
        issue(v1::IssueCode::Unsupported)
    }

    /// The `Attachment` for one artifact ref, refused unless the stored artifact carries a verifiable digest.
    fn resolve_attachment(tx: &Tx, reference: &v1::Ref) -> Result<v1::Attachment, Rejection> {
        require(
            reference.kind == "artifacts"
                && bounded_id(&reference.id)
                && (reference.environment_id.is_empty() || reference.environment_id == tx.env),
        )?;
        let artifact = tx.get::<v1::Artifact>(&reference.id);
        // Agents get one answer for missing and unreadable so the attach path is no existence oracle.
        if tx.device == crate::authz::agent_device_id(tx.actor) {
            let readable = crate::authz::canonical_agent_mission(tx.state(), tx.actor)
                .zip(artifact)
                .is_some_and(|(mission_id, artifact)| {
                    crate::authz::artifact_readable_by_mission(
                        tx.state(),
                        mission_id,
                        tx.actor,
                        artifact,
                    )
                });
            if !readable {
                return Err(issue(v1::IssueCode::PermissionDenied));
            }
        }
        let artifact = artifact.ok_or_else(not_found)?;
        let sha256 = artifact
            .digest
            .strip_prefix("sha256:")
            .unwrap_or(&artifact.digest);
        akort_proto::validate_sha256("artifact.digest", sha256).map_err(|_| invalid())?;
        require(
            bounded_id(&artifact.media_type)
                && bounded_text(&artifact.source_revision, super::MAX_UPLOAD_FILENAME_BYTES),
        )?;
        Ok(v1::Attachment {
            id: reference.id.clone(),
            media_type: artifact.media_type.clone(),
            byte_size: artifact.size_bytes,
            sha256: sha256.to_owned(),
            name: artifact.source_revision.clone(),
            artifact: Some(tx.make_ref(
                "artifacts",
                &reference.id,
                artifact.r#ref.as_ref().map_or(1, |r| r.revision.max(1)),
            )),
            ..Default::default()
        })
    }

    pub(super) fn send_with_attachments(
        tx: &mut Tx,
        request: &v1::SendWithAttachmentsRequest,
    ) -> Decision {
        let send = request.send.as_ref().ok_or_else(invalid)?;
        let outer_target = request.meta.as_ref().and_then(|m| m.target.clone());
        if let Some(inner) = send.meta.as_ref()
            && inner.target.is_some()
            && inner.target != outer_target
        {
            return Err(invalid());
        }
        require(request.attachment_refs.len() <= akort_proto::MAX_ATTACHMENTS_PER_ITEM)?;
        let mut seen = std::collections::HashSet::new();
        require(
            request
                .attachment_refs
                .iter()
                .all(|reference| seen.insert(reference.id.as_str())),
        )?;
        let attachments = request
            .attachment_refs
            .iter()
            .map(|reference| resolve_attachment(tx, reference))
            .collect::<Result<Vec<_>, _>>()?;
        akort_proto::validate_attachments(&attachments).map_err(|_| invalid())?;
        let effective = v1::SendRequest {
            meta: request.meta.clone(),
            message_ref: send.message_ref.clone(),
            citations: send.citations.clone(),
            delivery_mode: send.delivery_mode,
            fresh_context: send.fresh_context,
            expected_turn_id: send.expected_turn_id.clone(),
        };
        crate::mission::send_with_attachments(tx, &effective, attachments)
    }

    /// The owner may register any device's slot; a paired device only its own authenticated `device_id`.
    pub(super) async fn admit_push_token(
        _daemon: &super::AkortDaemon,
        actor: &super::Actor,
        request: &v1::RegisterPushTokenRequest,
    ) -> Result<(), Rejection> {
        match actor.kind {
            crate::authz::ActorKind::Owner => Ok(()),
            crate::authz::ActorKind::Device if request.device_id == actor.device => Ok(()),
            _ => Err(issue(v1::IssueCode::PermissionDenied)),
        }
    }

    pub(super) fn register_push_token(
        tx: &mut Tx,
        request: &v1::RegisterPushTokenRequest,
        admitted: Result<(), Rejection>,
    ) -> Decision {
        admitted?;
        require(bounded_id(&request.device_id))?;
        let endpoint = request.endpoint.as_deref().unwrap_or_default();
        let topic = request.topic.as_deref().unwrap_or_default();
        require(
            bounded_text(endpoint, MAX_ENDPOINT_BYTES) && bounded_text(topic, MAX_TOPIC_BYTES),
        )?;
        let known_platform = matches!(request.platform.as_str(), "ios" | "android");
        let result = Some(tx.make_ref("push_tokens", &request.device_id, 1));
        if request.unregister {
            require(request.platform.is_empty() || known_platform)?;
            tx.sql()
                .execute(
                    "DELETE FROM push_tokens WHERE device_id = ?1",
                    params![request.device_id],
                )
                .map_err(sql_failed)?;
            return Ok(Accepted::completed(1, result));
        }
        require(
            known_platform
                && !request.token.is_empty()
                && bounded_text(&request.token, MAX_PUSH_TOKEN_BYTES),
        )?;
        tx.sql()
            .execute(
                "INSERT INTO push_tokens
                 (device_id, platform, token_ciphertext_or_opaque, endpoint, topic, updated_at, owner_principal)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(device_id) DO UPDATE SET
                   platform = excluded.platform,
                   token_ciphertext_or_opaque = excluded.token_ciphertext_or_opaque,
                   endpoint = excluded.endpoint,
                   topic = excluded.topic,
                   updated_at = excluded.updated_at,
                   owner_principal = excluded.owner_principal",
                params![
                    request.device_id,
                    request.platform,
                    request.token,
                    endpoint,
                    topic,
                    tx.now.timestamp_millis().max(0),
                    tx.actor,
                ],
            )
            .map_err(sql_failed)?;
        Ok(Accepted::completed(1, result))
    }

    pub(super) fn launch_local_account_login(
        tx: &mut Tx,
        request: &v1::LaunchLocalAccountLoginRequest,
    ) -> Decision {
        let profile = request.login_profile.as_deref().unwrap_or_default();
        let callback = request.callback_uri.as_deref().unwrap_or_default();
        require(
            bounded_text(&request.source_id, MAX_ID_BYTES)
                && bounded_text(&request.provider_key, MAX_PROVIDER_KEY_BYTES)
                && bounded_text(profile, MAX_ID_BYTES)
                && bounded_text(callback, MAX_CALLBACK_URI_BYTES),
        )?;
        require(!request.source_id.is_empty() || !request.provider_key.is_empty())?;
        require(
            request.provider_key.is_empty()
                || akort_proto::ACCOUNT_PROVIDERS.contains(&request.provider_key.as_str()),
        )?;
        require(callback.is_empty() || is_valid_callback_uri(callback))?;
        if !request.source_id.is_empty() {
            let (provider, source_kind): (String, String) = tx
                .sql()
                .query_row(
                    "SELECT provider, source_kind FROM account_sources WHERE account_id = ?1",
                    params![request.source_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sql_failed)?
                .ok_or_else(not_found)?;
            require(
                source_kind == "local"
                    && (request.provider_key.is_empty() || provider == request.provider_key),
            )?;
        }
        let session_id = tx.next_id("local-login");
        Ok(Accepted::intent(
            1,
            Some(tx.make_ref("local_account_login", &session_id, 1)),
        ))
    }
}

const MAX_UPLOAD_MEDIA_TYPE_BYTES: usize = 256;
const MAX_UPLOAD_FILENAME_BYTES: usize = 512;
const MAX_UPLOAD_SCOPE_ID_BYTES: usize = 256;

fn validate_upload(request: &v1::UploadArtifactRequest) -> Result<(), Status> {
    if request.data.len() as u64 > crate::artifacts::MAX_FETCH_ARTIFACT_BYTES {
        return Err(Status::resource_exhausted(
            "artifact exceeds the 16 MiB upload cap",
        ));
    }
    let media_type = &request.media_type;
    let token =
        |part: &str| !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control());
    let well_formed = media_type.len() <= MAX_UPLOAD_MEDIA_TYPE_BYTES
        && media_type
            .split_once('/')
            .is_some_and(|(ty, sub)| token(ty) && token(sub) && !sub.contains('/'));
    if !well_formed {
        return Err(Status::invalid_argument(
            "media_type must be a 1..=256 byte type/subtype",
        ));
    }
    if media_type == crate::plan_engine::verify::MANIFEST_MEDIA_TYPE {
        return Err(Status::invalid_argument(
            "media_type is reserved for daemon verify manifests",
        ));
    }
    let filename = &request.filename;
    if !remediation::bounded_text(filename, MAX_UPLOAD_FILENAME_BYTES)
        || filename.contains(['/', '\\'])
        || filename.contains("..")
    {
        return Err(Status::invalid_argument(
            "filename must be a <=512 byte bare name",
        ));
    }
    for scope in [&request.thread_id, &request.mission_id] {
        if scope
            .as_deref()
            .is_some_and(|id| !remediation::bounded_text(id, MAX_UPLOAD_SCOPE_ID_BYTES))
        {
            return Err(Status::invalid_argument(
                "thread_id and mission_id must be <=256 non-control bytes",
            ));
        }
    }
    Ok(())
}

fn pr_change_kind(kind: &str) -> Option<v1::FileChangeKind> {
    match kind {
        "added" => Some(v1::FileChangeKind::Added),
        "modified" => Some(v1::FileChangeKind::Modified),
        "deleted" => Some(v1::FileChangeKind::Deleted),
        "renamed" => Some(v1::FileChangeKind::Renamed),
        _ => None,
    }
}

fn sql_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn sql_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

macro_rules! commands {
    ($($ty:ident => $decide:path $(, auth |$req:ident, $id:ident| $auth:expr)? $(, canonical $canon:ident)? $(, redact $secret:ident)? $(, validate $check:path)? $(, admit $admit:path => $admitted:path)? $(, settled $settled:path)?;)*) => {
        $(
            impl Command for v1::$ty {
                const METHOD: &'static str = stringify!($ty);
                fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
                    meta_identity(self.meta.as_ref(), env)
                }
                fn decide(tx: &mut Tx, request: &Self) -> Decision {
                    $decide(tx, request)
                }
                $(fn auth_action(&self, $id: &CommandIdentity) -> CommandAction {
                    let $req = self;
                    $auth
                })?
                $(fn idempotency_bytes(&self) -> Vec<u8> {
                    let mut canonical = self.clone();
                    canonicalize_identity(&mut canonical.$canon);
                    canonical.encode_to_vec()
                })?
                $(fn ledger_bytes(&self) -> Option<Vec<u8>> {
                    let mut redacted = self.clone();
                    LedgerRedact::redact(&mut redacted.$secret);
                    Some(redacted.encode_to_vec())
                })?
                $(fn validate(&self) -> Result<(), Status> {
                    $check(self)
                })?
                $(fn admit<'a>(&'a self, daemon: &'a AkortDaemon, actor: &'a Actor) -> Option<AdmitFuture<'a>> {
                    Some(Box::pin(async move { Box::new($admit(daemon, actor, self).await) as Admission }))
                }
                fn decide_admitted(tx: &mut Tx, request: &Self, admission: Option<Admission>) -> Decision {
                    match admission.and_then(|admission| admission.downcast().ok()) {
                        Some(admitted) => $admitted(tx, request, *admitted),
                        None => Err(unsupported()),
                    }
                })?
                $(fn settled_hook(&self, daemon: &AkortDaemon) -> Option<SettledHook> {
                    $settled(self, daemon)
                })?
            }
        )*
    };
}

commands! {
    StageBatchRequest => staging::stage_batch, auth |_r, _id| CommandAction::StageBatch, redact chunk;
    CreateProjectRequest => mission::create_project;
    UpsertProjectRequest => requires_admission, auth |r, _id| {
        if r.workspace_ref.is_some() || r.settings.is_some() {
            CommandAction::OwnerOnly("UpsertProjectRequest")
        } else {
            CommandAction::OwnerOrDeviceOnly("UpsertProjectRequest")
        }
    }, admit crate::projects::admit_upsert_project => crate::projects::upsert_project_admitted;
    UpdateProjectRequest => requires_admission, auth |r, _id| {
        if r.set_tracked_folders || !r.tracked_folders.is_empty() {
            CommandAction::OwnerOnly("UpdateProjectRequest")
        } else {
            CommandAction::OwnerOrDeviceOnly("UpdateProjectRequest")
        }
    }, admit crate::projects::admit_update_project => crate::projects::update_project_admitted;
    PreviewImportRequest => requires_admission, admit crate::import::admit_preview => crate::import::preview_import;
    StageImportRequest => requires_admission, admit crate::import::admit_stage => crate::import::stage_import;
    CommitImportRequest => requires_admission, admit crate::import::admit_commit => crate::import::commit_import;
    CancelImportRequest => crate::import::cancel_import;
    RemoveImportRequest => crate::import::remove_import;
    CreateMissionRequest => mission::create_mission, admit mission::admit_create_mission => mission::create_mission_admitted;
    ArchiveMissionRequest => mission::archive_mission;
    RenameMissionRequest => mission::title::rename_mission, validate admit::rename_mission;
    RegenerateMissionTitleRequest => mission::title::regenerate_mission_title, validate admit::regenerate_mission_title, admit mission::title::admit_regenerate_mission_title => mission::title::regenerate_mission_title_admitted;
    ClearContextRequest => mission::delivery::clear_context, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    }, validate admit::clear_context;
    SendRequest => mission::send, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    }, validate admit::send, settled send_auto_title_hook;
    SendWithAttachmentsRequest => remediation::send_with_attachments, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    }, validate admit::send_with_attachments, settled send_with_attachments_auto_title_hook;
    QueueRequest => mission::queue, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    };
    EditQueueRequest => mission::edit_queue, auth |r, _id| CommandAction::AgentControl {
        queue_item_id: Some(r.item_id.clone()),
        allow_thread_fallback: false,
    };
    SteerRequest => mission::steer, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    };
    AnswerRequestRequest => mission::answer_request, auth |r, _id| CommandAction::AnswerRequest {
        request_id: r.request_id.clone(),
    };
    UpdateStageRequest => mission::control::update_stage, auth |r, _id| CommandAction::UpdateStage {
        check_id: r.check_id.clone(),
        waive: r.waive_reason.as_deref().is_some_and(|reason| !reason.trim().is_empty()),
        evidence_ref: r.evidence_ref.clone(),
    };
    UpdateTodoRequest => mission::update_todo, auth |r, _id| CommandAction::UpdateTodo { todo_id: r.todo_id.clone() };
    AskParentRequest => mission::control::ask_parent, auth |r, _id| CommandAction::AskParent {
        context_ref: r.context_ref.clone(),
    };
    EscalateRequest => mission::control::escalate, auth |_r, _id| CommandAction::Escalate;
    SetPermissionsRequest => mission::control::set_permissions, auth |_r, _id| CommandAction::SetPermissions;
    CreateThreadReadGrantRequest => crate::authz::cross_read::create_thread_read_grant, auth |_r, _id| CommandAction::OwnerOnly("CreateThreadReadGrantRequest"), validate admit::create_thread_read_grant;
    RevokeThreadReadGrantRequest => crate::authz::cross_read::revoke_thread_read_grant, auth |_r, _id| CommandAction::OwnerOnly("RevokeThreadReadGrantRequest");

    SpawnRequest => scheduler::spawn, auth |r, _id| CommandAction::Spawn {
        parent_id: r.parent_id.clone(),
        child_role_key: r.role_key.clone(),
        wave_id: r.wave_id.clone(),
        action: r.action,
        task_ref: r.task_ref.clone(),
    };
    StopAgentRequest => mission::stop_agent, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: false,
    };
    StopSubtreeRequest => mission::stop_subtree, auth |r, _id| CommandAction::StopSubtree {
        scope_ref: r.scope_ref.clone(),
    };
    StopAllRequest => mission::stop_all, auth |r, _id| CommandAction::StopAll {
        scope_ref: r.scope_ref.clone(),
    };
    ResumeAgentRequest => mission::resume_agent, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: false,
    };
    RestartAgentRequest => mission::restart_agent, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: false,
    };
    PauseTreeRequest => mission::pause_tree, auth |_r, _id| CommandAction::RootTreeControl;
    ResumeTreeRequest => mission::resume_tree, auth |_r, _id| CommandAction::RootTreeControl;
    SetWatcherRequest => mission::set_watcher, auth |r, _id| CommandAction::SetWatcher {
        rule_ref: r.rule_ref.clone(),
        action: r.action,
    };
    KillProcessRequest => process::kill_process;
    OpenWaveRequest => mission::waves::open_wave, auth |r, _id| CommandAction::OpenWave {
        parent_id: r.parent_id.clone(),
    };
    SealWaveRequest => mission::waves::seal_wave, auth |r, _id| CommandAction::SealWave {
        wave_id: r.wave_id.clone(),
    };
    NotifyWatcherParentRequest => mission::watchers::notify_watcher_parent, auth |r, _id| CommandAction::NotifyWatcherParent {
        watcher_id: r.watcher_id.clone(),
    };

    EditNodeRequest => plan_engine::edit_node, auth |r, _id| CommandAction::PlanEdit {
        patch_ref: r.patch_ref.clone(),
    };
    ReviewDeltaRequest => plan_engine::review_gates::review_delta, auth |_r, _id| CommandAction::ReviewDelta;
    RunReadyRequest => plan_engine::run_ready, auth |r, _id| CommandAction::RunReady {
        selection_ref: r.selection_ref.clone(),
    };
    GrantFilesRequest => plan_engine::grant_files, auth |_r, _id| CommandAction::GrantFiles;
    ReleaseFilesRequest => mesh::interlock::guarded_release_files, auth |r, _id| CommandAction::ReleaseFiles {
        grant_id: r.grant_ref.as_ref().map(|g| g.id.clone()),
    };
    PublishContractRequest => plan_engine::contracts::publish_contract, auth |r, _id| CommandAction::PublishContract {
        signature_ref: r.signature_ref.clone(),
    };
    PlanVerifyLaneRequest => plan_engine::plan_verify_lane, auth |_r, _id| CommandAction::PlanVerifyLane;
    ReviewSubmitRequest => plan_engine::review_submit, auth |r, _id| CommandAction::ReviewSubmit {
        reviewed_sha: r.reviewed_sha.clone(),
        review_slot_id: r.review_slot_id.clone(),
        review_round: r.review_round,
        verdict: r.verdict.clone(),
    };
    TriageFindingRequest => plan_engine::triage_finding, auth |r, _id| CommandAction::TriageFinding {
        disposition: r.disposition,
        assignee: r.assignee.clone(),
        prerequisite: r.prerequisite.clone(),
    };
    UpdateFindingRequest => plan_engine::update_finding, auth |r, _id| CommandAction::UpdateFinding {
        evidence_ref: r.evidence_ref.clone(),
    };
    MarkDoneRequest => plan_engine::mark_done, auth |_r, _id| CommandAction::LaneComplete, redact attestation, admit plan_engine::pipelining::command::admit_mark_done => plan_engine::mark_done_admitted;
    LandLaneRequest => plan_engine::land_lane, auth |_r, _id| CommandAction::LaneComplete;
    RetryLandingRequest => plan_engine::retry_landing, auth |r, _id| CommandAction::RetryLanding {
        stage_receipt: r.stage_receipt.clone(),
    };
    CompactPlanRequest => plan_engine::compact_plan, auth |r, _id| CommandAction::PlanCompact {
        selection: r.selection.clone(),
        selection_ref: r.selection_ref.clone(),
    };
    AdoptAgentRequest => requires_admission, auth |r, _id| CommandAction::PlanEdit {
        patch_ref: Some(v1::Ref {
            kind: "owner".into(),
            id: r.agent_id.clone(),
            ..Default::default()
        }),
    }, admit crate::design::gate::admit_adopt_agent => crate::design::gate::adopt_agent_command;
    AttachDesignRequest => requires_admission, redact source, validate admit::attach_design, admit crate::design::gate::admit_attach_design => crate::design::gate::attach_design_command;
    ApproveDesignRequest => crate::design::gate::approve_design_command, auth |_r, _id| CommandAction::OwnerOnly("ApproveDesignRequest"), validate admit::approve_design;
    ReviseDesignRequest => crate::design::gate::revise_design_command, auth |_r, _id| CommandAction::OwnerOnly("ReviseDesignRequest"), redact feedback, validate admit::revise_design;
    WaiveDesignGateRequest => crate::design::gate::waive_design_gate_command, auth |_r, _id| CommandAction::OwnerOnly("WaiveDesignGateRequest"), redact reason, validate admit::waive_design_gate;
    UpdateScopeRequest => plan_engine::scope::update_scope, auth |r, _id| CommandAction::UpdateScope {
        criteria: r.patch.as_ref().map(|p| p.criteria.clone()).unwrap_or_default(),
    };

    DocsUpsertRequest => docs::upsert, auth |_r, _id| CommandAction::DocsWrite;
    DocsMarkVerifiedRequest => docs::mark_verified, auth |_r, _id| CommandAction::DocsWrite;
    DocsRebuildIndexRequest => docs::rebuild_index, auth |_r, _id| CommandAction::DocsWrite;
    SetProjectRepoRequest => docs::set_project_repo, auth |_r, _id| CommandAction::OwnerOnly("SetProjectRepoRequest");

    LinkPrRequest => mission::link_pr;
    UnlinkPrRequest => mission::unlink_pr, auth |r, _id| CommandAction::PrMutate {
        pr_id: r.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.entity_id.clone()),
        thread_id: None,
    };
    WatchPrRequest => plan_engine::watch_pr;
    GenerateGuideRequest => mission::generate_guide, auth |r, _id| CommandAction::PrMutate {
        pr_id: r.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.entity_id.clone()),
        thread_id: None,
    };
    ReplyRequest => plan_engine::reply, auth |r, _id| CommandAction::PrMutate {
        pr_id: None,
        thread_id: Some(r.thread_id.clone()),
    };
    ResolveThreadRequest => plan_engine::resolve_thread, auth |r, _id| CommandAction::PrMutate {
        pr_id: None,
        thread_id: Some(r.thread_id.clone()),
    };
    ApprovePrRequest => plan_engine::approve_pr;
    WithdrawMergeRequest => mission::withdraw_merge, auth |r, _id| CommandAction::PrMutate {
        pr_id: r.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.entity_id.clone()),
        thread_id: None,
    };

    RegisterHarnessRequest => harness::register_harness;
    DiscoverModelsRequest => harness::discover_models;
    ConnectAccountRequest => scheduler::connect_account;
    SetFallbackPolicyRequest => scheduler::set_fallback_policy;
    FailbackRequest => scheduler::failback;
    UpdateRoleRequest => harness::update_role, auth |_r, _id| CommandAction::OwnerOnly("UpdateRoleRequest");
    SetMcpServerRequest => harness::set_mcp_server, redact config, validate harness::admit_set_mcp_server;
    SetAgentRouteRequest => scheduler::set_agent_route;
    SetModelApprovalPolicyRequest => crate::routing::governance::set_model_approval_policy, auth |_r, _id| CommandAction::OwnerOnly("SetModelApprovalPolicyRequest"), validate admit::set_model_approval_policy;
    ApproveModelRequest => crate::routing::governance::approve_model, auth |_r, _id| CommandAction::OwnerOnly("ApproveModelRequest"), validate admit::approve_model;
    DenyModelRequest => crate::routing::governance::deny_model, auth |_r, _id| CommandAction::OwnerOnly("DenyModelRequest");
    AddAccountSourceRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("AddAccountSourceRequest"), redact source, validate admit::add_account_source, admit crate::routing::accounts::admit_add_account_source => crate::routing::accounts::add_account_source;
    UpdateAccountSourceRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("UpdateAccountSourceRequest"), redact source, validate admit::update_account_source, admit crate::routing::accounts::admit_update_account_source => crate::routing::accounts::update_account_source;
    RemoveAccountSourceRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("RemoveAccountSourceRequest"), admit crate::routing::accounts::admit_remove_account_source => crate::routing::accounts::remove_account_source;
    ReorderAccountSourcesRequest => crate::routing::accounts::reorder_account_sources, auth |_r, _id| CommandAction::OwnerOnly("ReorderAccountSourcesRequest");
    BindTabRequest => requires_admission, auth |_r, _id| CommandAction::BrowserBinding("BindTabRequest"), validate admit::bind_tab, admit crate::browser::admit_bind_tab => crate::browser::bind_tab;
    UnbindTabRequest => requires_admission, auth |_r, _id| CommandAction::BrowserBinding("UnbindTabRequest"), admit crate::browser::admit_unbind_tab => crate::browser::unbind_tab;
    RevokeBridgeTokenRequest => crate::ipc::revoke_bridge_token, auth |_r, _id| CommandAction::OwnerOnly("RevokeBridgeTokenRequest");
    MintBridgeTokenRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("MintBridgeTokenRequest"), validate crate::ipc::validate_mint_bridge_token, admit crate::ipc::admit_mint_bridge_token => crate::ipc::mint_bridge_token_tx;

    CheckForUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("CheckForUpdateRequest"), redact manifest_url, admit crate::updater::control::admit_check_for_update => crate::updater::control::check_for_update;
    StageUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("StageUpdateRequest"), admit crate::updater::control::admit_stage_update => crate::updater::control::stage_update;
    ApplyUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("ApplyUpdateRequest"), admit crate::updater::control::admit_apply_update => crate::updater::control::apply_update, settled apply_update_settled;
    CancelUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("CancelUpdateRequest"), admit crate::updater::control::admit_cancel_update => crate::updater::control::cancel_update;
    SetUpdatePolicyRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("SetUpdatePolicyRequest"), redact policy, admit crate::updater::control::admit_set_update_policy => crate::updater::control::set_update_policy;

    BeginPairingRequest => remote::begin_pairing, auth |_r, _id| CommandAction::OwnerOnly("BeginPairingRequest"), canonical identity;
    PairDeviceRequest => remote::pair_device, auth |_r, _id| CommandAction::OwnerOnly("PairDeviceRequest"), canonical identity;
    RevokeDeviceRequest => remote::revoke_device, auth |_r, _id| CommandAction::OwnerOnly("RevokeDeviceRequest");
    LaunchLocalAccountLoginRequest => remediation::launch_local_account_login, auth |_r, _id| CommandAction::OwnerOnly("LaunchLocalAccountLoginRequest"), settled crate::routing::accounts::local_login_settled;
    LinkEnvironmentRequest => remote::link_environment;
    UnlinkEnvironmentRequest => remote::unlink_environment;
    DispatchBranchRequest => mesh::service::dispatch_branch;
    RunRemoteCommandRequest => mesh::remote_command::reserve_exec;
    HandoffMissionRequest => remote::handoff_mission;
    PrepareTransferRequest => remote::prepare_transfer;
    DeliverPeerMessageRequest => remote::deliver_peer_message;
    AcquireLeaseRequest => process::acquire_lease, auth |r, _id| CommandAction::LeaseAcquire {
        holder_id: r.holder_id.clone(),
    };
    ReleaseLeaseRequest => process::release_lease, auth |r, _id| CommandAction::LeaseRelease {
        lease_id: r.lease_id.clone(),
    };
    CancelWaitRequest => process::cancel_wait, auth |r, _id| CommandAction::LeaseCancelWait {
        waiter_id: r.waiter_id.clone(),
    };
    ForceReleaseRequest => process::force_release, auth |r, _id| if r.confirm_quiesced { CommandAction::OwnerOnly("ForceReleaseRequest") } else { CommandAction::OwnerOrDeviceOnly("ForceReleaseRequest") };
    DeclareResourceRequest => process::declare_resource, auth |_r, _id| CommandAction::DeclareResource;

    UpsertScheduledTaskRequest => crate::scheduled_tasks::decide_upsert, auth |r, _id| CommandAction::UpsertScheduledTask {
        scheduled_task_id: r.scheduled_task_id.clone(),
        project_id: r.project_id.clone(),
        bound_mission_id: r.bound_mission_id.clone(),
        clear_bound_mission: r.clear_bound_mission,
    }, settled schedule_command_settled;
    DeleteScheduledTaskRequest => crate::scheduled_tasks::decide_delete, auth |r, _id| CommandAction::DeleteScheduledTask {
        scheduled_task_id: r.scheduled_task_id.clone(),
    }, settled schedule_command_settled;
    RunScheduledTaskNowRequest => crate::scheduled_tasks::decide_run_now, auth |r, _id| CommandAction::RunScheduledTaskNow {
        scheduled_task_id: r.scheduled_task_id.clone(),
    }, settled schedule_command_settled;
}

impl Command for v1::RegisterPushTokenRequest {
    const METHOD: &'static str = "RegisterPushTokenRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        meta_identity(self.meta.as_ref(), env)
    }

    fn decide(_tx: &mut Tx, _request: &Self) -> Decision {
        Err(unsupported())
    }

    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::OwnerOrDeviceOnly(Self::METHOD)
    }

    /// Relay endpoints can carry capability paths, so they are scrubbed alongside the token.
    fn ledger_bytes(&self) -> Option<Vec<u8>> {
        let mut redacted = self.clone();
        LedgerRedact::redact(&mut redacted.token);
        LedgerRedact::redact(&mut redacted.endpoint);
        Some(redacted.encode_to_vec())
    }

    fn admit<'a>(&'a self, daemon: &'a AkortDaemon, actor: &'a Actor) -> Option<AdmitFuture<'a>> {
        Some(Box::pin(async move {
            Box::new(remediation::admit_push_token(daemon, actor, self).await) as Admission
        }))
    }

    fn decide_admitted(tx: &mut Tx, request: &Self, admission: Option<Admission>) -> Decision {
        match admission.and_then(|admission| admission.downcast().ok()) {
            Some(admitted) => remediation::register_push_token(tx, request, *admitted),
            None => Err(unsupported()),
        }
    }
}

impl Command for v1::SetAccountStatusRequest {
    const METHOD: &'static str = "SetAccountStatusRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        akort_proto::parse_request_id("idempotency_key", &self.idempotency_key)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        Ok(CommandIdentity {
            request_id: self.idempotency_key.clone(),
            target: v1::Target {
                environment_id: env.to_owned(),
                entity_id: Some(self.account_id.clone()),
                ..Default::default()
            },
            device: None,
        })
    }

    fn decide(tx: &mut Tx, request: &Self) -> Decision {
        scheduler::set_account_status(tx, request)
    }
}

/// The read viewer for `actor`, resolving an agent's effective role class and allowlist from `sql`.
fn read_viewer<'a>(sql: &rusqlite::Connection, actor: &'a Actor) -> authz::Viewer<'a> {
    let (role, allow) = match &actor.kind {
        ActorKind::Agent { role_key, .. } => (
            authz::effective_role_class(sql, role_key),
            authz::role_allowlist(sql, role_key),
        ),
        _ => (None, None),
    };
    authz::Viewer::new(actor, role, allow)
}

/// Normalizes `target`'s node selector (`node_id` / `entity_id`, which must agree) in place and
/// returns the `ReadScope::Browser` bound to exactly that selector, so authz and query never diverge.
pub(crate) fn canonical_browser_read_scope(target: &mut v1::Target) -> Result<ReadScope, Status> {
    let node = target.node_id.as_deref().filter(|id| !id.is_empty());
    let entity = target.entity_id.as_deref().filter(|id| !id.is_empty());
    let node_id = match (node, entity) {
        (Some(a), Some(b)) if a != b => {
            return Err(Status::invalid_argument(
                "target.node_id and target.entity_id disagree",
            ));
        }
        (Some(id), _) | (_, Some(id)) => Some(id.to_owned()),
        (None, None) => None,
    };
    target.mission_id = target.mission_id.take().filter(|id| !id.is_empty());
    target.node_id.clone_from(&node_id);
    target.entity_id.clone_from(&node_id);
    Ok(ReadScope::Browser {
        mission_id: target.mission_id.clone(),
        node_id,
    })
}

pub struct AkortDaemon {
    pub(crate) store: Store,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) outbox_notify: Arc<Notify>,
    /// Signalled each time the outbox worker blocks (parked or in backoff) with no `outbox_notify` wake pending.
    pub(crate) outbox_parked: Arc<Notify>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) active_outbox_workers: Arc<AtomicUsize>,
    pub(crate) agent_runner: Option<Arc<dyn mission::AgentRunner>>,
    title_generator: Arc<dyn mission::title::TitleGenerator>,
    active_title_jobs: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    self_weak: std::sync::OnceLock<std::sync::Weak<AkortDaemon>>,
    state_dir: PathBuf,
    state_lock: parking_lot::Mutex<Option<HeldFileLock>>,
    /// This daemon's process, stamped on every attempt it reserves.
    instance: String,
    /// Earlier daemon processes of this store not yet proven gone when this one took the lock.
    predecessors: Vec<DaemonInstance>,
    trusted_local_device: Option<String>,
    owner_session_token: Zeroizing<String>,
    allow_uncontained_local_workers: bool,
    ram_high_watermark_pct: u32,
    ram_low_watermark_pct: u32,
    idle_hibernate_secs: u64,
    #[cfg(any(test, feature = "dev-insecure-plaintext"))]
    allow_insecure_plaintext_remote: bool,
    mesh: mesh::MeshRuntime,
    mesh_work_root: Option<PathBuf>,
    workspaces: Option<Arc<crate::harness::workspace::WorkspaceResolver>>,
    verify: plan_engine::verify::VerifyConfig,
    akd_bridge: crate::design::akd_bridge::AkortDesignBridge,
    /// Serializes bridge mints so `reconcile_bridge_token_files` never sweeps a concurrent mint's pending secret.
    bridge_mint: Arc<tokio::sync::Mutex<()>>,
    /// Signalled after an `ApplyUpdate(Daemon)` intent commits; the activation dispatcher waits on it.
    activation_notify: Arc<Notify>,
    /// Signalled after a schedule mutation commits or on shutdown; the scheduled tasks loop waits on it.
    schedule_notify: Arc<Notify>,
    /// Set once an activation closes admission; external work is refused until the process restarts or rolls back.
    draining_for_update: Arc<AtomicBool>,
    /// Keeps the verified state directory pinned for the daemon's lifetime.
    _state_dir_pin: Option<crate::ipc::VerifiedDir>,
    #[cfg(test)]
    enqueue_probe: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

/// Holds the bridge-mint lock until `bridge.token` is reconciled, even when the minting future is dropped.
struct BridgeMintLock {
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    state_dir: PathBuf,
    db_path: PathBuf,
}

impl BridgeMintLock {
    fn reconcile(mut self) -> Result<(), DaemonError> {
        let result = reconcile_bridge_files_at(&self.state_dir, &self.db_path);
        self.guard = None;
        result
    }
}

impl Drop for BridgeMintLock {
    fn drop(&mut self) {
        if self.guard.is_some()
            && let Err(error) = reconcile_bridge_files_at(&self.state_dir, &self.db_path)
        {
            tracing::warn!(%error, "bridge token reconcile after an abandoned mint failed");
        }
    }
}

/// Promotes the ledger's active bridge token file and sweeps every other pending secret.
fn reconcile_bridge_files_at(state_dir: &Path, db_path: &Path) -> Result<(), DaemonError> {
    let reader = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let active_token_id = crate::ipc::current_active_bridge_token_id(&reader)?;
    drop(reader);
    crate::ipc::reconcile_bridge_token_files(state_dir, active_token_id.as_deref())
}

/// Contained git refuses sandbox paths that overlap the state dir, so the work root never may.
fn check_mesh_work_root(state_dir: &Path, root: &Path) -> Result<PathBuf, DaemonError> {
    std::fs::create_dir_all(root)?;
    let root = std::fs::canonicalize(root)?;
    let state = std::fs::canonicalize(state_dir)?;
    if root.starts_with(&state) || state.starts_with(&root) {
        return Err(DaemonError::Containment(format!(
            "mesh work root {} overlaps the state dir {}",
            root.display(),
            state.display()
        )));
    }
    Ok(root)
}

/// Plaintext gRPC is served only on loopback unless the dev override explicitly allows a remote bind.
pub fn validate_plaintext_listener(
    addr: std::net::SocketAddr,
    allow_plaintext: bool,
) -> Result<(), DaemonError> {
    if addr.ip().to_canonical().is_loopback() || allow_plaintext {
        return Ok(());
    }
    Err(DaemonError::InsecureListener(addr))
}

pub fn credential_digest(device_id: &str, credential: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-auth-v1:");
    hasher.update(device_id.as_bytes());
    hasher.update(b":");
    hasher.update(credential.as_bytes());
    hex::encode(hasher.finalize())
}

fn credential_matches(stored_digest: &str, device_id: &str, presented: &str) -> bool {
    let presented = credential_digest(device_id, presented);
    authz::constant_time_str_eq(stored_digest, &presented)
}

fn mint_session_token() -> Result<Zeroizing<String>, DaemonError> {
    use rand::TryRngCore;
    let mut bytes = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng
        .try_fill_bytes(bytes.as_mut())
        .map_err(|error| DaemonError::Invalid(format!("os csprng failed: {error}")))?;
    Ok(Zeroizing::new(hex::encode(*bytes)))
}

fn acquire_state_lock(state_dir: &Path) -> Result<HeldFileLock, DaemonError> {
    let mut file = crate::ipc::open_private_lock_file(state_dir, LOCK_FILE)?;
    // A holder killed before it could unlock leaves the lock to any child it forked until that child execs.
    let deadline = std::time::Instant::now() + STATE_LOCK_WAIT;
    let mut backoff = std::time::Duration::from_millis(5);
    let lock = loop {
        file = match HeldFileLock::try_exclusive(file)? {
            Ok(lock) => break lock,
            Err(busy) => busy,
        };
        if std::time::Instant::now() >= deadline {
            return Err(DaemonError::Invalid(format!(
                "state directory {} is already locked by another akortd instance",
                state_dir.display()
            )));
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(std::time::Duration::from_millis(100));
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        lock.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(lock)
}

/// A session a multiplexed host keeps alive across a daemon restart, reattached through its channel and bind token.
fn is_multiplexed_host(handle: &crate::harness::session_store::SessionHandle) -> bool {
    handle.control_channel_uri.is_some() && handle.session_bind_token.is_some()
}

fn is_live_session(state: crate::harness::session_store::HandleState) -> bool {
    use crate::harness::session_store::HandleState;
    matches!(
        state,
        HandleState::Warm | HandleState::Hibernating | HandleState::Resuming
    )
}

/// The sessions live when an update drain starts, split by how each survives the restart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateResumeCandidates {
    /// Per-session runtimes the drain must hibernate so each has a checkpoint before the restart.
    pub per_session: Vec<crate::harness::pool::SessionKey>,
    /// Multiplexed-host sessions that stay alive and resume through their persisted channel.
    pub hosted: Vec<crate::harness::pool::SessionKey>,
}

impl UpdateResumeCandidates {
    pub fn of(handles: &[crate::harness::session_store::SessionHandle]) -> Self {
        let mut candidates = Self::default();
        for handle in handles
            .iter()
            .filter(|handle| is_live_session(handle.state))
        {
            if is_multiplexed_host(handle) {
                candidates.hosted.push(handle.key.clone());
            } else {
                candidates.per_session.push(handle.key.clone());
            }
        }
        candidates
    }

    pub fn agent_ids(&self) -> std::collections::BTreeSet<String> {
        self.per_session
            .iter()
            .chain(&self.hosted)
            .map(|key| key.agent_id.clone())
            .collect()
    }

    fn live_in<'a>(
        &'a self,
        handles: &'a [crate::harness::session_store::SessionHandle],
    ) -> impl Iterator<Item = &'a crate::harness::session_store::SessionHandle> {
        handles.iter().filter(|handle| {
            self.per_session.contains(&handle.key) || self.hosted.contains(&handle.key)
        })
    }

    /// Candidates the drain hibernated, plus hosted sessions still live; anything else did not survive.
    fn after_drain<'a>(
        &'a self,
        handles: &'a [crate::harness::session_store::SessionHandle],
    ) -> impl Iterator<Item = &'a crate::harness::session_store::SessionHandle> {
        use crate::harness::session_store::HandleState;
        handles.iter().filter(|handle| {
            (self.per_session.contains(&handle.key) && handle.state == HandleState::Hibernated)
                || (self.hosted.contains(&handle.key)
                    && handle.state == HandleState::Warm
                    && is_multiplexed_host(handle))
        })
    }
}

/// Holds `akortd.lock` for `akortd --update-preflight`, so a preflight never shares the state directory with a daemon or a recovery.
pub fn acquire_preflight_state_lock(state_dir: &Path) -> Result<HeldFileLock, DaemonError> {
    crate::updater::activate::acquire_daemon_state_lock(state_dir)
}

/// Refuses an open while an activation holds the update lock or an interrupted one still awaits rollback.
fn check_update_admits_open(state_dir: &Path) -> Result<(), DaemonError> {
    use crate::updater::activate::{UpdateLaunchAction, check_update_lock_for_launch};
    match check_update_lock_for_launch(state_dir)? {
        UpdateLaunchAction::NormalBoot | UpdateLaunchAction::RecoverForward(_) => Ok(()),
        UpdateLaunchAction::RecoverRollback(_) => Err(DaemonError::Invalid(
            "an interrupted update must be rolled back before akortd opens the state directory"
                .into(),
        )),
    }
}

/// Takes `akortd.lock` between two update-lock checks, so an activation that began while this open waited still wins.
fn lock_state_dir_for_open(
    state_dir: &Path,
    acquire: impl FnOnce(&Path) -> Result<HeldFileLock, DaemonError>,
) -> Result<HeldFileLock, DaemonError> {
    check_update_admits_open(state_dir)?;
    let lock = acquire(state_dir)?;
    check_update_admits_open(state_dir)?;
    Ok(lock)
}

/// Swaps the lock file's record of live daemon processes for `current` plus every predecessor not yet proven gone;
/// the lock is released before its process exits, so the next holder must verify each one.
fn record_store_owner(
    mut file: &std::fs::File,
    current: Option<&DaemonInstance>,
) -> Result<Vec<DaemonInstance>, DaemonError> {
    use std::io::{Read, Seek, Write};
    let mut recorded = String::new();
    file.read_to_string(&mut recorded)?;
    let mut predecessors: Vec<DaemonInstance> = recorded
        .lines()
        .filter_map(DaemonInstance::parse)
        .filter(|instance| !instance.verifiably_gone(&process::ProcfsHost))
        .collect();
    predecessors.dedup();
    let mut owners = predecessors.clone();
    owners.extend(
        current
            .filter(|current| !predecessors.contains(current))
            .cloned(),
    );
    let record: String = owners
        .iter()
        .map(|owner| format!("{}\n", owner.encode()))
        .collect();
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(record.as_bytes())?;
    file.sync_data()?;
    Ok(predecessors)
}

impl AkortDaemon {
    pub fn open(config: DaemonConfig) -> Result<Arc<Self>, DaemonError> {
        let owner_session_token = match config.owner_session_token {
            Some(token) => {
                let trimmed = token.trim();
                if trimmed.is_empty() {
                    return Err(DaemonError::Invalid(
                        "owner_session_token cannot be empty".into(),
                    ));
                }
                Zeroizing::new(trimmed.to_owned())
            }
            None => mint_session_token()?,
        };
        let state_dir = config.state_dir.clone();
        let name = config.environment_name.clone();
        let seed = config.seed_atlas;
        let allow_uncontained = config.allow_uncontained_local_workers;
        let outbox_notify = Arc::new(Notify::new());
        let (shutdown_tx, _) = watch::channel(false);
        let mesh = mesh::MeshRuntime::new(config.mesh_clock.clone());
        let mesh_boot = mesh.clone();
        let (state_dir_pin, state_lock) = if !state_dir.as_os_str().is_empty() {
            let pin = crate::ipc::open_verified_state_dir(&state_dir)?;
            (
                Some(pin),
                Some(lock_state_dir_for_open(&state_dir, acquire_state_lock)?),
            )
        } else {
            (None, None)
        };
        let process = config.process.clone().or_else(DaemonInstance::current);
        let predecessors = match &state_lock {
            Some(file) => record_store_owner(file, process.as_ref())?,
            None => Vec::new(),
        };
        let instance = process
            .as_ref()
            .map_or_else(|| uuid::Uuid::now_v7().to_string(), DaemonInstance::encode);
        let mesh_work_root = config
            .mesh_work_root
            .as_deref()
            .map(|root| check_mesh_work_root(&state_dir, root))
            .transpose()?;
        let (boot_state_dir, boot_work_root) = (state_dir.clone(), mesh_work_root.clone());
        mesh::host_keys::load_or_create_and_install(&state_dir, &mesh)?;
        mesh::credentials::install_at_boot(&state_dir, &mesh, &config.credentials)?;
        let store = Store::open(
            OpenOptions {
                state_dir: &state_dir,
                environment_id: config.environment_id.as_deref(),
                clock: config.clock.clone(),
                outbox_notify: outbox_notify.clone(),
                mesh: mesh.clone(),
            },
            move |writer| {
                writer
                    .internal(|tx| {
                        remote::register_self(tx, &name)?;
                        storage::scrub_legacy_pairing_credentials(tx)?;
                        plan_engine::backfill_outbox_targets(tx)?;
                        remote::backfill_reservations(tx)?;
                        let report = mesh::boot_reconcile(tx, &mesh_boot)?;
                        mesh::host_keys::converge_rotation(tx, &mesh_boot)?;
                        // Sync local/fence phase; the async CLIProxy probe + transactional settle runs in akortd boot before Mode 2 / live refreshes.
                        crate::routing::accounts::recover_moves_at_boot(tx)?;
                        mesh::credentials::settle_interrupted_refreshes(tx)?;
                        mesh::dispatch::record_roots(tx, &boot_state_dir, boot_work_root.as_deref())?;
                        tracing::info!(device_grants = report.device_grants, reserved_promotions = ?report.reserved_promotions, "mesh boot reconcile");
                        if allow_uncontained {
                            storage::set_meta(
                                tx.sql,
                                "audit.uncontained_local_workers_enabled_at",
                                &tx.now.to_rfc3339(),
                            )
                            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                        }
                        Ok(())
                    })?
                    .map_err(|issue| DaemonError::Invalid(format!("boot rejected: {issue:?}")))?;
                if writer.credential_scrub_pending()? {
                    writer.compact_after_scrub()?;
                }
                if seed {
                    writer.internal(fixture::seed)?.map_err(|issue| {
                        DaemonError::Invalid(format!("seed rejected: {issue:?}"))
                    })?;
                }
                Ok(())
            },
        )?;
        if !state_dir.as_os_str().is_empty() {
            crate::ipc::write_private_file(
                &state_dir,
                SESSION_TOKEN_FILE,
                owner_session_token.as_bytes(),
            )?;
            // A crash between the mint commit and its rename strands the active secret in a pending file.
            reconcile_bridge_files_at(&state_dir, &store.path)?;
        }
        if allow_uncontained {
            tracing::warn!(
                audit = true,
                environment = %store.env,
                "allow_uncontained_local_workers is enabled; local harness and MCP child processes bypass OS containment"
            );
        }
        tracing::info!(environment = %store.env, path = %store.path.display(), "akortd state opened");
        let daemon = Arc::new(Self {
            store,
            clock: config.clock,
            outbox_notify,
            outbox_parked: Arc::new(Notify::new()),
            shutdown_tx,
            active_outbox_workers: Arc::new(AtomicUsize::new(0)),
            agent_runner: config.agent_runner,
            title_generator: config.title_generator,
            active_title_jobs: Arc::new(parking_lot::Mutex::new(std::collections::HashSet::new())),
            self_weak: std::sync::OnceLock::new(),
            state_dir,
            state_lock: parking_lot::Mutex::new(state_lock),
            instance,
            predecessors,
            trusted_local_device: config.trusted_local_device,
            owner_session_token,
            allow_uncontained_local_workers: allow_uncontained,
            ram_high_watermark_pct: config.ram_high_watermark_pct,
            ram_low_watermark_pct: config.ram_low_watermark_pct,
            idle_hibernate_secs: config.idle_hibernate_secs,
            #[cfg(any(test, feature = "dev-insecure-plaintext"))]
            allow_insecure_plaintext_remote: config.allow_insecure_plaintext_remote,
            mesh,
            mesh_work_root,
            workspaces: config.workspaces,
            verify: config.verify,
            akd_bridge: crate::design::akd_bridge::AkortDesignBridge::new(config.akd_bridge),
            bridge_mint: Arc::new(tokio::sync::Mutex::new(())),
            activation_notify: Arc::new(Notify::new()),
            schedule_notify: Arc::new(Notify::new()),
            draining_for_update: Arc::new(AtomicBool::new(false)),
            _state_dir_pin: state_dir_pin,
            #[cfg(test)]
            enqueue_probe: parking_lot::Mutex::new(None),
        });
        let _ = daemon.self_weak.set(Arc::downgrade(&daemon));
        mission::title::recover_pending_auto_titles(&daemon);
        Ok(daemon)
    }

    pub fn title_generator(&self) -> Arc<dyn mission::title::TitleGenerator> {
        Arc::clone(&self.title_generator)
    }

    pub(crate) fn active_title_jobs(
        &self,
    ) -> Arc<parking_lot::Mutex<std::collections::HashSet<String>>> {
        Arc::clone(&self.active_title_jobs)
    }

    pub(crate) fn self_weak(&self) -> Option<std::sync::Weak<AkortDaemon>> {
        self.self_weak.get().cloned()
    }

    /// This daemon's OS process (`pid@start identity`): an in-process runtime outlives a store reopen, never the process.
    pub(crate) fn instance_id(&self) -> &str {
        &self.instance
    }

    /// Earlier daemon processes of this store, the current one included on a same-process reopen, not proven gone at open.
    pub(crate) fn predecessors(&self) -> &[DaemonInstance] {
        &self.predecessors
    }

    pub fn mesh(&self) -> &mesh::MeshRuntime {
        &self.mesh
    }

    pub fn workspaces(&self) -> Option<&Arc<crate::harness::workspace::WorkspaceResolver>> {
        self.workspaces.as_ref()
    }

    pub fn owner_session_token(&self) -> &str {
        self.owner_session_token.as_str()
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Pattern A work dirs; dispatch refuses with `Containment` when akortd has no `--mesh-work-root`.
    pub fn mesh_work_root(&self) -> Result<&Path, DaemonError> {
        self.mesh_work_root.as_deref().ok_or_else(|| {
            DaemonError::Containment(
                "mesh lanes need a work root: start akortd with --mesh-work-root".into(),
            )
        })
    }

    pub fn trusted_local_device(&self) -> Option<&str> {
        self.trusted_local_device.as_deref()
    }

    pub fn allow_uncontained_local_workers(&self) -> bool {
        self.allow_uncontained_local_workers
    }

    pub fn ram_high_watermark_pct(&self) -> u32 {
        self.ram_high_watermark_pct
    }

    pub fn ram_low_watermark_pct(&self) -> u32 {
        self.ram_low_watermark_pct
    }

    pub fn idle_hibernate_secs(&self) -> u64 {
        self.idle_hibernate_secs
    }

    pub fn check_plaintext_listener(&self, addr: std::net::SocketAddr) -> Result<(), DaemonError> {
        #[cfg(any(test, feature = "dev-insecure-plaintext"))]
        let allow = self.allow_insecure_plaintext_remote;
        #[cfg(not(any(test, feature = "dev-insecure-plaintext")))]
        let allow = false;
        validate_plaintext_listener(addr, allow)
    }

    pub fn is_device_revoked(&self, device_id: &str) -> bool {
        self.read(|state| {
            state
                .get::<v1::Device>(device_id)
                .is_some_and(|device| device.revoked)
        })
    }

    pub fn authenticate(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        credential_header: Option<&str>,
        is_loopback: bool,
    ) -> Result<Actor, Status> {
        let actor_header = actor_header.filter(|v| !v.is_empty());
        let device_header = device_header.filter(|v| !v.is_empty());
        let presented = credential_header
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Status::unauthenticated("credentials required"))?;
        if presented.starts_with(authz::AGENT_TOKEN_PREFIX) {
            return Err(Status::unauthenticated(
                "agent bearer tokens require authenticate_request",
            ));
        }
        if presented.starts_with(authz::BRIDGE_TOKEN_PREFIX) {
            return Err(Status::unauthenticated(
                "bridge bearer tokens require authenticate_request",
            ));
        }
        let local_device = self.trusted_local_device.as_deref();
        if is_loopback && authz::constant_time_str_eq(presented, self.owner_session_token.as_str())
        {
            let device_id = match (device_header, local_device) {
                (Some(claimed), Some(configured)) if claimed == configured => configured,
                (None, Some(configured)) => configured,
                (Some(_), Some(_)) => {
                    return Err(Status::unauthenticated(
                        "device header does not match local owner device",
                    ));
                }
                (_, None) => {
                    return Err(Status::unauthenticated("local owner device disabled"));
                }
            };
            if self.is_device_revoked(device_id) {
                return Err(Status::permission_denied("device revoked"));
            }
            if actor_header.is_some_and(|claimed| claimed != "owner") {
                return Err(Status::unauthenticated(
                    "actor does not match local owner principal",
                ));
            }
            return Ok(Actor::owner_with("owner", device_id));
        }
        let device_id =
            device_header.ok_or_else(|| Status::unauthenticated("device credentials required"))?;
        let (device, stored, requires_repair) = self.read(|s| {
            (
                s.get::<v1::Device>(device_id).cloned(),
                s.internal.device_credentials.get(device_id).cloned(),
                s.internal.devices_requiring_repair.contains(device_id),
            )
        });
        let Some(device) = device else {
            return Err(Status::unauthenticated("unknown device"));
        };
        let Some(stored) = stored else {
            if requires_repair {
                return Err(Status::unauthenticated(
                    "device credential requires re-pairing",
                ));
            }
            return Err(Status::unauthenticated("unknown device"));
        };
        if !credential_matches(&stored, device_id, presented) {
            return Err(Status::unauthenticated("device credential rejected"));
        }
        if device.revoked {
            return Err(Status::permission_denied("device revoked"));
        }
        let principal = if device.principal_id.is_empty() {
            "owner".to_owned()
        } else {
            device.principal_id.clone()
        };
        if actor_header.is_some_and(|claimed| claimed != principal) {
            return Err(Status::unauthenticated(
                "actor does not match registered device principal",
            ));
        }
        Ok(Actor::device(principal, device_id))
    }

    pub async fn authenticate_request(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        credential_header: Option<&str>,
        peer: PeerTransport,
    ) -> Result<Actor, Status> {
        let actor_header = actor_header.filter(|v| !v.is_empty());
        let device_header = device_header.filter(|v| !v.is_empty());
        let presented = credential_header
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Status::unauthenticated("credentials required"))?;
        if presented.starts_with(authz::AGENT_TOKEN_PREFIX) {
            if !peer.is_local() {
                return Err(Status::unauthenticated(
                    "agent bearer tokens are accepted only on local transport",
                ));
            }
            return self
                .authenticate_agent_token(actor_header, device_header, presented)
                .await;
        }
        if presented.starts_with(authz::BRIDGE_TOKEN_PREFIX) {
            // Loopback TCP is local but not owner-private; only the 0600 UDS / SID-scoped pipe carries bridge bearers.
            if peer != PeerTransport::UnixSocket {
                return Err(Status::permission_denied(
                    "bridge credentials require local IPC",
                ));
            }
            return self
                .authenticate_bridge_token(actor_header, device_header, presented)
                .await;
        }
        self.authenticate(
            actor_header,
            device_header,
            Some(presented),
            peer.is_local(),
        )
    }

    async fn authenticate_agent_token(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        bearer_token: &str,
    ) -> Result<Actor, Status> {
        let (token_id, _mac_hex) = authz::parse_agent_bearer(bearer_token)
            .ok_or_else(|| Status::unauthenticated("malformed agent bearer token"))?;
        let token_id = token_id.to_owned();
        let query_token_id = token_id.clone();
        let presented_digest = authz::token_digest_hex(bearer_token);
        type TokenRow = (String, String, String, i64, i64, String, i64);
        let row: Option<(TokenRow, Option<authz::CanonicalRole>)> = self
            .store
            .read_sql(move |conn| {
                use rusqlite::{OptionalExtension, params};
                let row: Option<TokenRow> = conn.query_row(
                    "SELECT agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked
                     FROM agent_tokens
                     WHERE token_id = ?1",
                    params![query_token_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(DaemonError::from)?;
                Ok(row.map(|row| {
                    let role = authz::effective_role_class(conn, &row.1);
                    (row, role)
                }))
            })
            .await?;
        let Some((
            (agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked),
            role,
        )) = row
        else {
            return Err(Status::unauthenticated("unknown agent token"));
        };
        if !authz::constant_time_str_eq(&secret_digest, &presented_digest) {
            return Err(Status::unauthenticated("agent token rejected"));
        }
        if revoked != 0 {
            return Err(Status::permission_denied("agent token revoked"));
        }
        if owner_epoch < 0 || pin_generation < 0 {
            return Err(Status::permission_denied("invalid agent token fences"));
        }
        let owner_epoch = owner_epoch as u64;
        let pin_generation = pin_generation as u64;
        let expected_device = authz::agent_device_id(&agent_id);
        if actor_header.is_some_and(|claimed| claimed != agent_id) {
            return Err(Status::unauthenticated(
                "actor header does not match agent token",
            ));
        }
        if device_header.is_some_and(|claimed| claimed != expected_device) {
            return Err(Status::unauthenticated(
                "device header does not match agent token",
            ));
        }
        self.read(|state| {
            authz::verify_agent_state_fences(
                state,
                &agent_id,
                &role_key,
                role,
                &mission_id,
                owner_epoch,
                pin_generation,
            )
        })?;
        Ok(Actor::agent(
            token_id,
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
        ))
    }

    async fn authenticate_bridge_token(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        bearer_token: &str,
    ) -> Result<Actor, Status> {
        let (token_id, _secret) = authz::parse_bridge_bearer(bearer_token)
            .ok_or_else(|| Status::unauthenticated("malformed bridge bearer token"))?;
        let record = self.live_bridge_token(token_id.to_owned()).await?;
        if !authz::constant_time_str_eq(&authz::token_digest_hex(bearer_token), &record.digest_hex)
        {
            return Err(Status::unauthenticated("bridge token rejected"));
        }
        authz::check_bridge_token_live(&record, self.now().timestamp_millis())?;
        let expected = authz::bridge_device_id(&record.token_id);
        if actor_header.is_some_and(|claimed| claimed != expected) {
            return Err(Status::unauthenticated(
                "actor header does not match bridge token",
            ));
        }
        if device_header.is_some_and(|claimed| claimed != expected) {
            return Err(Status::unauthenticated(
                "device header does not match bridge token",
            ));
        }
        Ok(Actor::bridge(record.token_id, record.profile_id))
    }

    async fn live_bridge_token(
        &self,
        token_id: String,
    ) -> Result<crate::ipc::BridgeTokenRecord, Status> {
        self.store
            .read_sql(move |conn| crate::ipc::lookup_bridge_token(conn, &token_id))
            .await?
            .ok_or_else(|| Status::unauthenticated("unknown bridge token"))
    }

    async fn verify_actor_active(&self, actor: &Actor) -> Result<(), Status> {
        if self.is_device_revoked(&actor.device) {
            return Err(Status::permission_denied("device revoked"));
        }
        if let ActorKind::Agent {
            token_id,
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
        } = &actor.kind
        {
            let tid = token_id.clone();
            let aid = agent_id.clone();
            let rk = role_key.clone();
            let mid = mission_id.clone();
            let oe = *owner_epoch;
            let pg = *pin_generation;
            let (active, role) = self
                .store
                .read_sql(move |conn| {
                    let active = authz::check_agent_token_unrevoked_sql(
                        conn, &tid, &aid, &rk, &mid, oe, pg,
                    )?;
                    Ok((active, authz::effective_role_class(conn, &rk)))
                })
                .await?;
            if !active {
                return Err(Status::permission_denied("agent token revoked or inactive"));
            }
            self.read(|state| {
                authz::verify_agent_state_fences(
                    state,
                    agent_id,
                    role_key,
                    role,
                    mission_id,
                    *owner_epoch,
                    *pin_generation,
                )
            })?;
        }
        if let ActorKind::Bridge { token_id, .. } = &actor.kind {
            let record = self.live_bridge_token(token_id.clone()).await?;
            authz::check_bridge_token_live(&record, self.now().timestamp_millis())?;
        }
        Ok(())
    }

    pub fn environment_id(&self) -> &str {
        &self.store.env
    }

    pub fn stream_epoch(&self) -> &str {
        &self.store.epoch
    }

    pub fn database_path(&self) -> &Path {
        &self.store.path
    }

    pub fn head(&self) -> u64 {
        self.store.head()
    }

    pub fn now(&self) -> chrono::DateTime<chrono::Utc> {
        self.clock.now()
    }

    /// Fired after a commit that enqueues a `lease_revocation` or `kill_process` intent.
    pub(crate) fn process_effects_notify(&self) -> &Arc<Notify> {
        &self.store.process_effects_notify
    }

    pub fn verify_config(&self) -> &plan_engine::verify::VerifyConfig {
        &self.verify
    }

    pub(crate) fn cut(&self) -> ReadCut {
        ReadCut {
            env: self.store.env.clone(),
            epoch: self.store.epoch.clone(),
            head: self.store.head(),
        }
    }

    /// Runs a short host-internal read against the live projection. Never await inside `read`.
    pub fn read<R>(&self, read: impl FnOnce(&DaemonState) -> R) -> R {
        read(&self.store.state.read())
    }

    pub async fn read_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState) -> R + Send + 'static,
    ) -> Result<R, Status> {
        self.read_visible(actor, scope, move |state, _| read(state))
            .await
    }

    /// `read_authorized` that also hands the read the caller's effective caps for row visibility.
    pub async fn read_visible<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState, &authz::Viewer<'_>) -> R + Send + 'static,
    ) -> Result<R, Status> {
        self.verify_actor_active(actor).await?;
        let (role, allow) = match &actor.kind {
            ActorKind::Agent { role_key, .. } => {
                let role_key = role_key.clone();
                self.store
                    .read_sql(move |conn| {
                        Ok((
                            authz::effective_role_class(conn, &role_key),
                            authz::role_allowlist(conn, &role_key),
                        ))
                    })
                    .await?
            }
            _ => (None, None),
        };
        let viewer = authz::Viewer::new(actor, role, allow);
        let state = self.store.state.read();
        authz::authorize_read(&state, &viewer, &scope)?;
        Ok(read(&state, &viewer))
    }

    /// Authorizes `scope` against the projection, then runs `read` on the ledger reader.
    pub async fn read_sql_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&rusqlite::Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, Status> {
        self.read_authorized(actor, scope, |_| ()).await?;
        self.query_ledger(read).await
    }

    /// Authorizes `scope` and runs `read` against a single coherent `(DaemonState, &Connection)`
    /// snapshot under the projection read lock and one SQLite read transaction.
    pub async fn read_state_and_sql_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState, &rusqlite::Connection) -> Result<R, DaemonError>
        + Send
        + 'static,
    ) -> Result<R, Status> {
        self.read_state_and_sql_visible(actor, scope, move |state, sql, _| read(state, sql))
            .await
    }

    /// `read_state_and_sql_authorized` that also hands the read the caller's effective caps for row visibility.
    pub async fn read_state_and_sql_visible<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(
            &DaemonState,
            &rusqlite::Connection,
            &authz::Viewer<'_>,
        ) -> Result<R, DaemonError>
        + Send
        + 'static,
    ) -> Result<R, Status> {
        let state_arc = self.store.state.clone();
        let actor = actor.clone();
        let clock = self.clock.clone();
        self.store
            .read_sql(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let state = state_arc.read();
                let now_ms = clock.now().timestamp_millis();
                let result = authz::verify_actor_active_in_tx_at(&tx, &state, &actor, now_ms)
                    .and_then(|()| {
                        let viewer = read_viewer(&tx, &actor);
                        authz::authorize_read(&state, &viewer, &scope)?;
                        read(&state, &tx, &viewer).map_err(Status::from)
                    });
                tx.rollback()?;
                Ok(result)
            })
            .await?
    }

    pub async fn get_project_favicon(
        &self,
        actor: &Actor,
        request: v1::GetProjectFaviconRequest,
    ) -> Result<v1::GetProjectFaviconResponse, Status> {
        let project_id = request
            .target
            .as_ref()
            .and_then(|t| t.project_id.as_deref())
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let workspaces = self.workspaces().cloned();
        let state_dir = self.state_dir().to_path_buf();
        let (root, explicit_path) = self
            .read_state_and_sql_authorized(actor, ReadScope::HostAdmin, move |state, sql| {
                let Some(project_id) = project_id else {
                    return Ok(Err(Status::invalid_argument(
                        "target.project_id is required",
                    )));
                };
                let Some(project) = state.get::<v1::Project>(&project_id) else {
                    return Ok(Err(Status::not_found("project")));
                };
                let explicit_path = project
                    .settings
                    .as_ref()
                    .map(|s| s.favicon_path.clone())
                    .or_else(|| {
                        crate::projects::read_project_settings(sql, &project_id)
                            .ok()
                            .flatten()
                            .map(|s| s.favicon_path)
                    })
                    .unwrap_or_default();
                let root = crate::projects::resolve_project_root_with_workspaces(
                    state,
                    Some(sql),
                    workspaces.as_deref(),
                    &state_dir,
                    &project_id,
                );
                Ok(Ok((root, explicit_path)))
            })
            .await??;
        let Some(root) = root else {
            return Ok(v1::GetProjectFaviconResponse {
                found: false,
                ..Default::default()
            });
        };
        tokio::task::spawn_blocking(move || {
            crate::projects::favicon::resolve_project_favicon(&root, &explicit_path)
        })
        .await
        .map_err(|err| Status::internal(format!("favicon resolution task failed: {err}")))?
        .map_err(Status::invalid_argument)
    }

    pub async fn read_thread_read_grants(
        &self,
        actor: &Actor,
        request: v1::ListThreadReadGrantsRequest,
    ) -> Result<v1::ListThreadReadGrantsResponse, Status> {
        crate::authz::cross_read::normalize_grant_thread_selector(&request)
            .map_err(Status::from)?;
        let state_arc = self.store.state.clone();
        let actor = actor.clone();
        let clock = self.clock.clone();
        self.store
            .read_sql(move |conn| {
                let tx = conn.unchecked_transaction()?;
                // Pin the WAL snapshot and authorize under the projection lock, then scan grants without it.
                let authorized = {
                    let state = state_arc.read();
                    crate::authz::cross_read::read_cut_from_sql(&tx)
                        .map_err(Status::from)
                        .and_then(|_| {
                            authz::verify_actor_active_in_tx_at(
                                &tx,
                                &state,
                                &actor,
                                clock.now().timestamp_millis(),
                            )
                        })
                        .and_then(|()| {
                            let viewer = read_viewer(&tx, &actor);
                            authz::authorize_read(
                                &state,
                                &viewer,
                                &ReadScope::Thread { thread_id: None },
                            )
                        })
                };
                let result = authorized.and_then(|()| {
                    crate::authz::cross_read::list_thread_read_grants(&tx, &actor, &request)
                        .map_err(Status::from)
                });
                tx.rollback()?;
                Ok(result)
            })
            .await?
    }

    pub async fn read_design_gate(
        &self,
        actor: &Actor,
        target: v1::Target,
    ) -> Result<v1::DesignGate, Status> {
        // Same selector rule as `get_design_gate`: `entity_id` is required and must agree with `node_id`.
        if target.entity_id.as_deref().is_none_or(str::is_empty) {
            return Err(Status::invalid_argument(
                "target.entity_id is required for DesignGate reads",
            ));
        }
        let target = crate::design::gate::canonical_design_gate_target(&target)?;
        let scope = crate::design::gate::design_gate_read_scope(&target)?;
        self.read_state_and_sql_authorized(actor, scope, move |state, sql| {
            crate::design::gate::get_design_gate(state, sql, &target)
        })
        .await
    }

    pub async fn read_model_approval_policy(
        &self,
        actor: &Actor,
        request: v1::GetModelApprovalPolicyRequest,
    ) -> Result<v1::ModelApprovalPolicy, Status> {
        self.read_sql_authorized(actor, authz::ReadScope::HostAdmin, move |sql| {
            crate::routing::governance::get_model_approval_policy(sql, &request)
        })
        .await
    }

    pub async fn read_update_status(
        &self,
        actor: &Actor,
        request: v1::GetUpdateStatusRequest,
    ) -> Result<v1::UpdateStatus, Status> {
        self.read_sql_authorized(actor, authz::ReadScope::OwnerOnly, |_| Ok(()))
            .await?;
        crate::updater::control::get_update_status(self, actor, &request)
            .await
            .map_err(Status::from)
    }

    pub async fn mint_bridge_token(
        &self,
        actor: &Actor,
        request: v1::MintBridgeTokenRequest,
    ) -> Result<v1::MintBridgeTokenResponse, Status> {
        let local = mesh::ConnCtx::from_peer_transport(PeerTransport::InProcess);
        self.mint_bridge_token_from(actor, &local, request).await
    }

    /// Owner-only, serialized mint: submits, then reconciles `bridge.token` against the ledger's active token.
    pub async fn mint_bridge_token_from(
        &self,
        actor: &Actor,
        ctx: &mesh::ConnCtx,
        request: v1::MintBridgeTokenRequest,
    ) -> Result<v1::MintBridgeTokenResponse, Status> {
        if actor.kind != ActorKind::Owner {
            return Err(Status::permission_denied(
                "MintBridgeToken is restricted to the owner",
            ));
        }
        let state_dir = self.state_dir();
        let lock = BridgeMintLock {
            guard: Some(self.bridge_mint.clone().lock_owned().await),
            state_dir: state_dir.to_path_buf(),
            db_path: self.store.path.clone(),
        };
        let receipt = self
            .submit_then(actor, ctx, request, move || lock.reconcile())
            .await?;
        let accepted = (receipt.phase == Some(v1::ReceiptPhase::Completed as i32))
            .then(|| receipt.result.as_ref().map(|r| r.id.clone()))
            .flatten();
        let Some(token_id) = accepted else {
            return Ok(v1::MintBridgeTokenResponse {
                token_id: String::new(),
                token_path: String::new(),
                expires_at: None,
                receipt: Some(receipt),
            });
        };
        let record = self
            .live_bridge_token(token_id.clone())
            .await
            .map_err(|_| Status::internal("accepted bridge token missing from ledger"))?;
        let expires_at =
            chrono::DateTime::from_timestamp_millis(record.expires_at_ms).map(crate::clock::ts);
        Ok(v1::MintBridgeTokenResponse {
            token_id,
            token_path: crate::ipc::bridge_token_path(state_dir)
                .display()
                .to_string(),
            expires_at,
            receipt: Some(receipt),
        })
    }

    pub async fn read_account_sources(
        &self,
        actor: &Actor,
        request: v1::ListAccountSourcesRequest,
    ) -> Result<v1::ListAccountSourcesResponse, Status> {
        self.read_sql_authorized(actor, authz::ReadScope::OwnerOnly, move |sql| {
            crate::routing::accounts::list_account_sources(sql, &request)
        })
        .await
    }

    pub async fn read_tab_bindings(
        &self,
        actor: &Actor,
        mut request: v1::ListTabBindingsRequest,
    ) -> Result<v1::ListTabBindingsResponse, Status> {
        let scope = match request
            .window
            .as_mut()
            .and_then(|window| window.target.as_mut())
        {
            Some(target) => canonical_browser_read_scope(target)?,
            None => ReadScope::Browser {
                mission_id: None,
                node_id: None,
            },
        };
        let actor_for_read = actor.clone();
        self.read_state_and_sql_authorized(actor, scope, move |_state, sql| {
            crate::browser::list_tab_bindings(sql, &actor_for_read, &request)
        })
        .await
    }

    /// `fetch_artifact_with_verify_config` binds `ReadScope::Artifacts` to the validated `artifact_id` and `target.mission_id`.
    pub async fn read_artifact(
        &self,
        actor: &Actor,
        request: &v1::FetchArtifactRequest,
    ) -> Result<crate::artifacts::ArtifactChunkStream, Status> {
        crate::artifacts::fetch_artifact_with_verify_config(self, actor, request, &self.verify)
            .await
    }

    /// Persists bounded bytes content-addressed, then commits the `Artifact` row `FetchArtifact` serves.
    pub async fn upload_artifact(
        &self,
        actor: &Actor,
        request: v1::UploadArtifactRequest,
    ) -> Result<v1::UploadArtifactResponse, Status> {
        use sha2::{Digest, Sha256};

        self.refuse_while_updating()?;
        if matches!(actor.kind, ActorKind::Bridge { .. }) {
            return Err(Status::permission_denied(
                "UploadArtifact is not available to browser bridges",
            ));
        }
        let non_empty = |id: Option<&String>| id.filter(|id| !id.is_empty()).cloned();
        let target = request.target.as_ref();
        let mission_id = match (
            non_empty(request.mission_id.as_ref()),
            non_empty(target.and_then(|t| t.mission_id.as_ref())),
        ) {
            (Some(a), Some(b)) if a != b => {
                return Err(Status::invalid_argument(
                    "mission_id disagrees with target.mission_id",
                ));
            }
            (a, b) => a.or(b),
        };
        let thread_id = match (
            non_empty(request.thread_id.as_ref()),
            non_empty(target.and_then(|t| t.thread_id.as_ref())),
        ) {
            (Some(a), Some(b)) if a != b => {
                return Err(Status::invalid_argument(
                    "thread_id disagrees with target.thread_id",
                ));
            }
            (a, b) => a.or(b),
        };
        self.read_authorized(
            actor,
            ReadScope::Artifacts {
                artifact_id: None,
                mission_id,
            },
            |_| (),
        )
        .await?;
        if let Some(thread_id) = thread_id {
            self.read_authorized(
                actor,
                ReadScope::Thread {
                    thread_id: Some(thread_id),
                },
                |_| (),
            )
            .await?;
        }
        validate_upload(&request)?;
        let v1::UploadArtifactRequest {
            media_type,
            filename,
            data,
            ..
        } = request;
        let sha256 = hex::encode(Sha256::digest(&data));
        let size_bytes = data.len() as u64;
        #[cfg(unix)]
        let chunks: Vec<Vec<u8>> = {
            let state_dir = self.state_dir().to_path_buf();
            let stored = tokio::task::spawn_blocking(move || {
                crate::artifacts::store_artifact_blob(&state_dir, &data)
            })
            .await
            .map_err(|_| Status::internal("artifact write worker aborted"))?
            .map_err(|error| {
                tracing::warn!(%error, "artifact upload write failed");
                Status::internal("artifact write failed")
            })?;
            if stored != sha256 {
                return Err(Status::data_loss("stored artifact digest mismatch"));
            }
            Vec::new()
        };
        #[cfg(not(unix))]
        let chunks: Vec<Vec<u8>> = if data.is_empty() {
            // One empty ordinal-0 chunk, or FetchArtifact would fall through to the (absent) disk store.
            vec![Vec::new()]
        } else {
            data.chunks(akort_proto::MAX_ARTIFACT_CHUNK_BYTES)
                .map(<[u8]>::to_vec)
                .collect()
        };
        let author_id = actor.principal.clone();
        let digest = format!("sha256:{sha256}");
        let artifact_ref = self
            .host(move |tx| {
                let artifact_id = tx.next_id("artifact");
                let artifact_ref = tx.make_ref("artifacts", &artifact_id, 1);
                for (ordinal, bytes) in chunks.into_iter().enumerate() {
                    let chunk_id = format!("{artifact_id}/{ordinal}");
                    tx.put(v1::Chunk {
                        r#ref: Some(tx.make_ref("chunks", &chunk_id, 1)),
                        ordinal: ordinal as u64,
                        digest: hex::encode(Sha256::digest(&bytes)),
                        data: bytes,
                    });
                }
                tx.put(v1::Artifact {
                    r#ref: Some(artifact_ref.clone()),
                    source_revision: filename,
                    digest,
                    media_type,
                    size_bytes,
                    author_id,
                });
                Ok(artifact_ref)
            })
            .await?
            .map_err(crate::error::issue_status)?;
        Ok(v1::UploadArtifactResponse {
            artifact_ref: Some(artifact_ref),
            sha256,
            size_bytes,
        })
    }

    pub async fn render_design_preview(
        &self,
        actor: &Actor,
        request: v1::RenderDesignPreviewRequest,
    ) -> Result<v1::RenderDesignPreviewResponse, Status> {
        self.akd_bridge.render_preview(self, actor, request).await
    }

    /// `ListChanges` from the `pr_changes` projection, filtered to PRs the caller may see.
    pub async fn read_pr_changes(
        &self,
        actor: &Actor,
        request: v1::ListChangesRequest,
    ) -> Result<v1::ListChangesResponse, Status> {
        let cut = self.cut();
        let at = cut.cursor();
        let scope = ReadScope::PullRequests {
            pr_id: (!request.pr_id.is_empty()).then(|| request.pr_id.clone()),
        };
        let actor_for_read = actor.clone();
        let (rows, page) = self
            .read_state_and_sql_authorized(actor, scope, move |state, sql| {
                let viewer = read_viewer(sql, &actor_for_read);
                let mut stmt = sql.prepare(
                    "SELECT file_id, pr_id, path, old_path, change_kind, additions, deletions, hunk_count, revision
                     FROM pr_changes WHERE (?1 = '' OR pr_id = ?1) ORDER BY pr_id, path, file_id",
                )?;
                let files = stmt
                    .query_map(rusqlite::params![request.pr_id], |row| {
                        Ok(v1::ChangedFile {
                            r#ref: Some(v1::Ref {
                                kind: "pr_changes".to_owned(),
                                id: row.get(0)?,
                                revision: sql_u64(row.get(8)?),
                                environment_id: cut.env.clone(),
                            }),
                            pr_id: row.get(1)?,
                            path: row.get(2)?,
                            old_path: row.get(3)?,
                            change: pr_change_kind(&row.get::<_, String>(4)?).map(|k| k as i32),
                            additions: sql_u64(row.get(5)?),
                            deletions: sql_u64(row.get(6)?),
                            hunk_count: sql_u64(row.get(7)?),
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut visible: Vec<(String, &v1::ChangedFile)> = files
                    .iter()
                    .filter(|file| authz::agent_can_see_pr_id(state, &viewer, &file.pr_id))
                    .map(|file| {
                        let id = file.r#ref.as_ref().map_or("", |r| r.id.as_str());
                        (format!("{}\0{}\0{id}", file.pr_id, file.path), file)
                    })
                    .collect();
                visible.sort_by(|a, b| a.0.cmp(&b.0));
                let scope = format!("changes:{}", request.pr_id);
                Ok(crate::paging::page(&cut, request.window.as_ref(), &scope, visible))
            })
            .await??;
        Ok(v1::ListChangesResponse {
            rows,
            page: Some(page),
            at: Some(at),
        })
    }

    /// `ListHunks` from the `pr_hunks` projection, filtered to PRs the caller may see.
    pub async fn read_pr_hunks(
        &self,
        actor: &Actor,
        request: v1::ListHunksRequest,
    ) -> Result<v1::ListHunksResponse, Status> {
        let cut = self.cut();
        let at = cut.cursor();
        let actor_for_read = actor.clone();
        let scope = ReadScope::PullRequests { pr_id: None };
        let (rows, page) = self
            .read_state_and_sql_authorized(actor, scope, move |state, sql| {
                let viewer = read_viewer(sql, &actor_for_read);
                let mut stmt = sql.prepare(
                    "SELECT hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines,
                            body_ref_kind, body_ref_id, revision
                     FROM pr_hunks WHERE (?1 = '' OR file_id = ?1) ORDER BY file_id, ordinal, hunk_id",
                )?;
                let hunks = stmt
                    .query_map(rusqlite::params![request.file_id], |row| {
                        let pr_id: String = row.get(2)?;
                        let body_ref_kind: String = row.get(8)?;
                        let body_ref_id: String = row.get(9)?;
                        let hunk = v1::Hunk {
                            r#ref: Some(v1::Ref {
                                kind: "pr_hunks".to_owned(),
                                id: row.get(0)?,
                                revision: sql_u64(row.get(10)?),
                                environment_id: cut.env.clone(),
                            }),
                            file_id: row.get(1)?,
                            ordinal: sql_u64(row.get(3)?),
                            old_start: sql_u32(row.get(4)?),
                            old_lines: sql_u32(row.get(5)?),
                            new_start: sql_u32(row.get(6)?),
                            new_lines: sql_u32(row.get(7)?),
                            body_ref: (!body_ref_id.is_empty()).then(|| v1::Ref {
                                kind: body_ref_kind,
                                id: body_ref_id,
                                revision: 0,
                                environment_id: cut.env.clone(),
                            }),
                        };
                        Ok((pr_id, hunk))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut visible: Vec<(String, &v1::Hunk)> = hunks
                    .iter()
                    .filter(|(pr_id, _)| authz::agent_can_see_pr_id(state, &viewer, pr_id))
                    .map(|(_, hunk)| {
                        let id = hunk.r#ref.as_ref().map_or("", |r| r.id.as_str());
                        (format!("{}\0{:020}\0{id}", hunk.file_id, hunk.ordinal), hunk)
                    })
                    .collect();
                visible.sort_by(|a, b| a.0.cmp(&b.0));
                let scope = format!("hunks:{}", request.file_id);
                Ok(crate::paging::page(&cut, request.window.as_ref(), &scope, visible))
            })
            .await??;
        Ok(v1::ListHunksResponse {
            rows,
            page: Some(page),
            at: Some(at),
        })
    }

    pub async fn invoke_browser_tool(
        &self,
        actor: &Actor,
        mut request: v1::BrowserToolRequest,
    ) -> Result<v1::BrowserToolResponse, Status> {
        let scope = canonical_browser_read_scope(request.target.get_or_insert_default())?;
        self.read_authorized(actor, scope, |_| ()).await?;
        crate::browser::invoke_browser_tool(self, actor, request).await
    }

    pub async fn submit<C: Command>(
        &self,
        actor: &Actor,
        request: C,
    ) -> Result<v1::Receipt, Status> {
        let local = mesh::ConnCtx::from_peer_transport(PeerTransport::InProcess);
        self.submit_from(actor, &local, request).await
    }

    /// `ctx` carries the verified connection identity (S1) that peer admission re-checks in the writer.
    pub async fn submit_from<C: Command>(
        &self,
        actor: &Actor,
        ctx: &mesh::ConnCtx,
        request: C,
    ) -> Result<v1::Receipt, Status> {
        self.submit_then(actor, ctx, request, || Ok(())).await
    }

    /// Runs `after_commit` on the writer right after the command settles, even if this future is dropped once queued.
    async fn submit_then<C: Command>(
        &self,
        actor: &Actor,
        ctx: &mesh::ConnCtx,
        request: C,
        after_commit: impl FnOnce() -> Result<(), DaemonError> + Send + 'static,
    ) -> Result<v1::Receipt, Status> {
        if actor.device.is_empty() {
            return Err(Status::unauthenticated(
                "authenticated device_id is required",
            ));
        }
        if self.is_draining_for_update() && !admitted_while_draining(C::METHOD, actor) {
            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
        }
        self.verify_actor_active(actor).await?;
        let identity = request.identity(&self.store.env)?;
        if identity
            .device
            .as_deref()
            .is_some_and(|device| device != actor.device)
        {
            return Err(Status::permission_denied(
                "meta.device_id does not match the authenticated device",
            ));
        }
        let action = request.auth_action(&identity);
        let replay_request_id = identity.request_id.clone();
        let replay_request_bytes = request.idempotency_bytes();
        let peer_command = mesh::policy::PeerCommand::extract(actor, ctx, &request);
        let fresh_peer_command = peer_command.clone();
        let drain_admitted = admitted_while_draining(C::METHOD, actor);
        let draining = self.draining_for_update.clone();
        let actor_for_guard = actor.clone();
        let target_for_guard = identity.target.clone();
        let clock = self.clock.clone();
        let envelope = CommandEnvelope {
            method: C::METHOD,
            actor: actor.principal.clone(),
            device: actor.device.clone(),
            request_id: identity.request_id,
            target: Some(identity.target),
            request: replay_request_bytes.clone(),
            redacted_request: request.ledger_bytes(),
        };
        let authorize: Arc<AuthorizeCheck> = Arc::new(move |sql, state| {
            if mesh::policy::pre_replay(sql, &actor_for_guard, peer_command.as_ref())?
                == mesh::policy::PreReplay::Settled
            {
                return Ok(());
            }
            authz::verify_actor_active_in_tx_at(
                sql,
                state,
                &actor_for_guard,
                clock.now().timestamp_millis(),
            )?;
            authz::authorize_command_with_replay(
                Some(sql),
                state,
                &actor_for_guard,
                &action,
                &target_for_guard,
                Some(authz::ReplayContext {
                    method: C::METHOD,
                    client_request_id: &replay_request_id,
                    request_bytes: &replay_request_bytes,
                }),
            )?;
            // Runs inside the writer's IMMEDIATE tx before replay: retryable, never recorded.
            if let ActorKind::Agent { agent_id, .. } = &actor_for_guard.kind
                && crate::harness::session_store::admission_for(sql, agent_id)
                    != crate::harness::session_store::Admission::Admit
            {
                return Err(Status::unavailable(AGENT_NOT_ADMITTING));
            }
            Ok(())
        });
        let admission = self
            .admit_authorized(&request, actor, authorize.clone())
            .await?;
        let guard: storage::PreReplayGuard = Box::new(move |sql, state| authorize(sql, state));
        let settled = request.settled_hook(self);
        #[cfg(test)]
        if let Some(probe) = self.enqueue_probe.lock().take() {
            let _ = probe.send(());
        }
        let (result, after) = self
            .store
            .run(move |writer| {
                let commit_fence = admission
                    .as_ref()
                    .and_then(|a| a.downcast_ref::<crate::design::gate::AdmittedAdopt>())
                    .and_then(crate::design::gate::AdmittedAdopt::commit_fence);
                let result = writer.command_checked(
                    &envelope,
                    Some(guard),
                    |sql, state| {
                        // Re-checked under the writer: a command admitted before the drain began must not commit after it.
                        if !drain_admitted && draining.load(Ordering::Acquire) {
                            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
                        }
                        request.validate()?;
                        mesh::policy::fresh_peer(sql, state, fresh_peer_command.as_ref())
                    },
                    |tx| C::decide_admitted(tx, &request, admission),
                );
                drop(commit_fence);
                if let (Some(settled), Ok(Ok(receipt))) = (settled, &result) {
                    settled(receipt);
                }
                (result, after_commit())
            })
            .await?;
        after?;
        result?
    }

    /// Runs `request`'s admission IO only once `authorize` passes on the ledger reader; the writer re-runs it.
    pub(crate) async fn admit_authorized<C: Command>(
        &self,
        request: &C,
        actor: &Actor,
        authorize: Arc<AuthorizeCheck>,
    ) -> Result<Option<Admission>, Status> {
        let Some(admit) = request.admit(self, actor) else {
            return Ok(None);
        };
        let state = self.store.state.clone();
        self.store
            .read_sql(move |sql| Ok(authorize(sql, &state.read())))
            .await??;
        Ok(Some(admit.await))
    }

    /// Evaluates (`dry_run`) or atomically commits a plan DAG through `Writer::command_checked_with_post_receipt`.
    pub async fn commit_dag(
        &self,
        actor: &Actor,
        input: plan_engine::commit_dag::CommitDagInput,
    ) -> Result<plan_engine::commit_dag::CommitDagOutcome, DaemonError> {
        use plan_engine::commit_dag::{
            COMMIT_DAG_METHOD, CommitDagCommitted, CommitDagOutcome, CommitDagRejected,
            authorize_commit_dag, canonical_request_bytes, evaluate_dry_run, execute_commit_dag,
        };
        if input.dry_run {
            let state_arc = self.store.state.clone();
            let actor = actor.clone();
            let clock = self.clock.clone();
            return self
                .store
                .read_sql(move |conn| {
                    let tx = conn.unchecked_transaction()?;
                    let state = state_arc.read();
                    let now_ms = clock.now().timestamp_millis();
                    let outcome = evaluate_dry_run(Some(&tx), &state, &actor, &input, now_ms);
                    tx.rollback()?;
                    Ok(outcome)
                })
                .await;
        }
        if actor.device.is_empty() {
            return Ok(CommitDagOutcome::Rejected(CommitDagRejected::simple(
                &input,
                v1::IssueCode::PermissionDenied,
                None,
                "authenticated device_id is required",
            )));
        }
        if input.client_request_id.is_empty() {
            return Ok(CommitDagOutcome::Rejected(CommitDagRejected::simple(
                &input,
                v1::IssueCode::InvalidArgument,
                None,
                "client_request_id is required",
            )));
        }
        if self.is_draining_for_update() && !admitted_while_draining(COMMIT_DAG_METHOD, actor) {
            return Err(DaemonError::Invalid(DRAINING_FOR_UPDATE.into()));
        }
        let request_bytes = canonical_request_bytes(&input)?;
        let owner_epoch = match &actor.kind {
            ActorKind::Agent { owner_epoch, .. } => *owner_epoch,
            _ => 0,
        };
        let target = v1::Target {
            environment_id: self.store.env.clone(),
            mission_id: Some(input.mission_id.clone()),
            owner_epoch,
            ..Default::default()
        };
        let envelope = CommandEnvelope {
            method: COMMIT_DAG_METHOD,
            actor: actor.principal.clone(),
            device: actor.device.clone(),
            request_id: input.client_request_id.clone(),
            target: Some(target),
            request: request_bytes,
            redacted_request: None,
        };
        let actor_for_guard = actor.clone();
        let mission_for_guard = input.mission_id.clone();
        let clock_for_guard = self.clock.clone();
        let guard: storage::PreReplayGuard = Box::new(move |sql, state| {
            authorize_commit_dag(
                Some(sql),
                state,
                &actor_for_guard,
                &mission_for_guard,
                clock_for_guard.now().timestamp_millis(),
            )
            .map_err(|(_, msg)| Status::permission_denied(msg))?;
            if let ActorKind::Agent { agent_id, .. } = &actor_for_guard.kind
                && crate::harness::session_store::admission_for(sql, agent_id)
                    != crate::harness::session_store::Admission::Admit
            {
                return Err(Status::unavailable(AGENT_NOT_ADMITTING));
            }
            Ok(())
        });
        let drain_admitted = admitted_while_draining(COMMIT_DAG_METHOD, actor);
        let draining = self.draining_for_update.clone();
        let actor_for_decide = actor.clone();
        let clock_for_decide = self.clock.clone();
        let env_for_outcome = self.store.env.clone();
        self.store
            .run(move |writer| {
                let outcome_slot = std::cell::RefCell::new(None::<CommitDagOutcome>);
                let result = writer.command_checked_with_post_receipt(
                    &envelope,
                    Some(guard),
                    |_sql, _state| {
                        if !drain_admitted && draining.load(Ordering::Acquire) {
                            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
                        }
                        Ok(())
                    },
                    |tx| match execute_commit_dag(
                        tx,
                        &actor_for_decide,
                        &input,
                        clock_for_decide.now().timestamp_millis(),
                    ) {
                        Ok((accepted, committed)) => {
                            *outcome_slot.borrow_mut() =
                                Some(CommitDagOutcome::Accepted(committed));
                            Ok(accepted)
                        }
                        Err((rejection, rejected)) => {
                            *outcome_slot.borrow_mut() =
                                Some(CommitDagOutcome::Rejected(*rejected));
                            Err(rejection)
                        }
                    },
                    |sql, receipt| {
                        let rejected_phase =
                            receipt.phase == Some(v1::ReceiptPhase::Rejected as i32);
                        let mut slot = outcome_slot.borrow_mut();
                        if rejected_phase
                            && matches!(slot.as_ref(), Some(CommitDagOutcome::Accepted(_)))
                        {
                            *slot = Some(CommitDagOutcome::Rejected(
                                CommitDagRejected::from_replayed_receipt(&input, receipt),
                            ));
                        }
                        if let Some(outcome) = slot.as_ref() {
                            let encoded = serde_json::to_string(outcome)?;
                            storage::write_commit_dag_outcome(
                                sql,
                                &envelope.actor,
                                &env_for_outcome,
                                &envelope.request_id,
                                &envelope.device,
                                &encoded,
                            )?;
                        }
                        Ok(())
                    },
                )?;
                match result {
                    Err(status) if status.code() == tonic::Code::PermissionDenied => {
                        Ok(CommitDagOutcome::Rejected(CommitDagRejected::simple(
                            &input,
                            v1::IssueCode::PermissionDenied,
                            None,
                            status.message(),
                        )))
                    }
                    Err(status) => Err(DaemonError::Invalid(status.message().to_owned())),
                    Ok(receipt) => {
                        if let Some(outcome) = outcome_slot.into_inner() {
                            return Ok(outcome);
                        }
                        if receipt.committed_at.is_none() {
                            return Ok(CommitDagOutcome::Rejected(
                                CommitDagRejected::from_replayed_receipt(&input, &receipt),
                            ));
                        }
                        if let Some(encoded) = storage::read_commit_dag_outcome(
                            writer.conn(),
                            &envelope.actor,
                            writer.env(),
                            &envelope.request_id,
                            &envelope.device,
                        )? && let Ok(stored) = serde_json::from_str::<CommitDagOutcome>(&encoded)
                        {
                            return Ok(match stored {
                                CommitDagOutcome::Accepted(mut committed) => {
                                    committed.replayed = true;
                                    CommitDagOutcome::Accepted(committed)
                                }
                                CommitDagOutcome::Rejected(rejected) => {
                                    CommitDagOutcome::Rejected(rejected)
                                }
                            });
                        }
                        let rejected_phase =
                            receipt.phase == Some(v1::ReceiptPhase::Rejected as i32);
                        if rejected_phase || receipt.issue.is_some() {
                            return Ok(CommitDagOutcome::Rejected(
                                CommitDagRejected::from_replayed_receipt(&input, &receipt),
                            ));
                        }
                        Ok(CommitDagOutcome::Accepted(
                            CommitDagCommitted::fallback_replay(&input, receipt.revision),
                        ))
                    }
                }
            })
            .await?
    }

    pub async fn host<R: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection> + Send + 'static,
    ) -> Result<Result<R, crate::error::Rejection>, Status> {
        Ok(self
            .store
            .run(move |writer| writer.internal(decide))
            .await??)
    }

    /// Runs a host transaction while retaining `commit_fence` inside the writer job strictly past SQLite COMMIT,
    /// even if the caller's outer async future is cancelled after enqueueing.
    pub async fn host_with_fence<R: Send + 'static>(
        &self,
        commit_fence: Arc<dyn Send + Sync>,
        decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection> + Send + 'static,
    ) -> Result<Result<R, crate::error::Rejection>, Status> {
        Ok(self
            .store
            .run(move |writer| {
                let result = writer.internal(decide);
                drop(commit_fence);
                result
            })
            .await??)
    }

    pub async fn get_receipt(
        &self,
        actor: &Actor,
        query: v1::ReceiptQuery,
    ) -> Result<v1::ReceiptLookup, Status> {
        if matches!(actor.kind, ActorKind::Bridge { .. }) {
            return Err(Status::permission_denied(
                "bridge credential is limited to local browser RPCs",
            ));
        }
        if actor.device.is_empty() {
            return Err(Status::unauthenticated(
                "authenticated device_id is required",
            ));
        }
        self.verify_actor_active(actor).await?;
        if query.device_id.is_empty() {
            return Err(Status::invalid_argument("device_id is required"));
        }
        if query.device_id != actor.device {
            return Err(Status::permission_denied(
                "cross-device receipt access denied",
            ));
        }
        if self.is_device_revoked(&query.device_id) {
            return Err(Status::permission_denied("device revoked"));
        }
        if query.environment_id != self.store.env {
            return Err(Status::not_found("environment is not served by this host"));
        }
        let env = self.store.env.clone();
        let principal = actor.principal.clone();
        let device = actor.device.clone();
        let request_id = query.client_request_id.clone();
        let actor_for_sql = actor.clone();
        let (found, role) = self
            .store
            .read_sql(move |conn| {
                let mut role = None;
                if let ActorKind::Agent {
                    token_id,
                    agent_id,
                    role_key,
                    mission_id,
                    owner_epoch,
                    pin_generation,
                } = &actor_for_sql.kind
                {
                    let active = authz::check_agent_token_unrevoked_sql(
                        conn,
                        token_id,
                        agent_id,
                        role_key,
                        mission_id,
                        *owner_epoch,
                        *pin_generation,
                    )?;
                    if !active {
                        return Ok(Err(Status::permission_denied(
                            "agent token revoked or inactive",
                        )));
                    }
                    role = authz::effective_role_class(conn, role_key);
                }
                Ok(Ok((
                    storage::lookup_receipt(conn, &principal, &device, &env, &request_id)?,
                    role,
                )))
            })
            .await??;
        self.read(|state| {
            if let ActorKind::Agent {
                agent_id,
                role_key,
                mission_id,
                owner_epoch,
                pin_generation,
                ..
            } = &actor.kind
            {
                authz::verify_agent_state_fences(
                    state,
                    agent_id,
                    role_key,
                    role,
                    mission_id,
                    *owner_epoch,
                    *pin_generation,
                )?;
            }
            Ok::<_, Status>(())
        })?;
        Ok(v1::ReceiptLookup {
            lookup: Some(match found {
                Some(receipt) => v1::receipt_lookup::Lookup::Receipt(receipt),
                None => v1::receipt_lookup::Lookup::Absent(v1::ReceiptAbsent {
                    client_request_id: query.client_request_id,
                }),
            }),
        })
    }

    /// True when `actor` already holds a receipt for `client_request_id`, so a replay skips admission IO.
    pub(crate) async fn has_receipt_for_request(
        &self,
        actor: &Actor,
        client_request_id: &str,
    ) -> Result<bool, DaemonError> {
        let (principal, device) = (actor.principal.clone(), actor.device.clone());
        let (env, request_id) = (self.store.env.clone(), client_request_id.to_owned());
        self.store
            .read_sql(move |conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM receipts WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3 AND (provenance_unknown = 1 OR device_id = ?4) LIMIT 1",
                        rusqlite::params![principal, env, request_id, device],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })
            .await
    }

    pub async fn query_ledger<R: Send + 'static>(
        &self,
        read: impl FnOnce(&rusqlite::Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, Status> {
        Ok(self.store.read_sql(read).await?)
    }

    pub fn activation_notify(&self) -> Arc<Notify> {
        self.activation_notify.clone()
    }

    pub fn schedule_notify(&self) -> Arc<Notify> {
        self.schedule_notify.clone()
    }

    pub fn is_draining_for_update(&self) -> bool {
        self.draining_for_update.load(Ordering::Acquire)
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    pub(crate) fn draining_flag(&self) -> Arc<AtomicBool> {
        self.draining_for_update.clone()
    }

    pub(crate) fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn set_draining_for_update(&self, draining: bool) {
        self.draining_for_update.store(draining, Ordering::Release);
        self.schedule_notify.notify_waiters();
    }

    /// `Unavailable` while this daemon drains for an update or any activation owns its state directory.
    pub fn refuse_while_updating(&self) -> Result<(), Status> {
        let locked = !self.state_dir.as_os_str().is_empty()
            && crate::updater::activate::is_activation_locked(&self.state_dir);
        if self.is_draining_for_update() || locked {
            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
        }
        Ok(())
    }

    /// The desktop's attach probe; it fails closed while an update owns the daemon so no UI attaches mid-activation.
    pub async fn list_environments(
        &self,
        actor: &Actor,
        request: v1::ListEnvironmentsRequest,
    ) -> Result<v1::ListEnvironmentsResponse, Status> {
        self.refuse_while_updating()?;
        let cut = self.cut();
        let cut_for_read = cut.clone();
        let (rows, page) = self
            .read_visible(actor, ReadScope::HostAdmin, move |state, _| {
                let rows = state
                    .rows::<v1::Environment>()
                    .iter()
                    .map(|(key, row)| (key.clone(), row))
                    .collect();
                crate::paging::page(&cut_for_read, request.window.as_ref(), "environments", rows)
            })
            .await??;
        Ok(v1::ListEnvironmentsResponse {
            rows,
            page: Some(page),
            at: Some(cut.cursor()),
        })
    }

    /// Waits for every agent in `agent_ids` to leave its running turn; false when `deadline` passed first.
    pub async fn wait_turns_settled(
        &self,
        agent_ids: &std::collections::BTreeSet<String>,
        deadline: tokio::time::Instant,
    ) -> bool {
        let mut commits = self.store.events.subscribe();
        loop {
            if !self.any_in_turn(agent_ids) {
                return true;
            }
            match tokio::time::timeout_at(deadline, commits.recv()).await {
                Err(_) => return false,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    return !self.any_in_turn(agent_ids);
                }
                Ok(_) => {}
            }
        }
    }

    fn any_in_turn(&self, agent_ids: &std::collections::BTreeSet<String>) -> bool {
        self.read(|state| {
            agent_ids.iter().any(|agent_id| {
                state
                    .get::<v1::Agent>(agent_id)
                    .and_then(crate::state::agent_state)
                    == Some(v1::AgentState::Running)
            })
        })
    }

    /// One host transaction around an update storage call that reports `DaemonError`.
    async fn host_update<R: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Tx) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, DaemonError> {
        match self
            .store
            .run(move |writer| writer.internal(move |tx| Ok(op(tx))))
            .await??
        {
            Ok(result) => result,
            Err(rejection) => Err(DaemonError::Rejected(rejection)),
        }
    }

    /// Records the resume list and one resume intent per agent before the predecessor fences its writes.
    pub async fn record_update_resume_entries(
        &self,
        update_id: &str,
        entries: &[storage::UpdateResumeEntry],
    ) -> Result<(), DaemonError> {
        let (update_id, entries) = (update_id.to_owned(), entries.to_vec());
        self.host_update(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            storage::put_update_resume_entries(tx, &update_id, entries, now_ms)
        })
        .await
    }

    /// Imports a resume handoff file; returns how many agents still wait for their resume.
    pub async fn import_update_resume_handoff(
        &self,
        update_id: &str,
        entries: &[storage::UpdateResumeEntry],
        committed_at_ms: Option<i64>,
    ) -> Result<usize, DaemonError> {
        let (update_id, entries) = (update_id.to_owned(), entries.to_vec());
        self.host_update(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            storage::import_update_resume_handoff(tx, &update_id, &entries, committed_at_ms, now_ms)
        })
        .await
    }

    pub async fn list_pending_update_resume_agents(
        &self,
        update_id: &str,
    ) -> Result<Vec<storage::UpdateResumeEntry>, DaemonError> {
        let update_id = update_id.to_owned();
        self.store
            .read_sql(move |sql| storage::list_pending_update_resume_agents(sql, &update_id))
            .await
    }

    /// True only for the agent's first recorded resume.
    pub async fn complete_update_agent_resume(
        &self,
        update_id: &str,
        agent_id: &str,
    ) -> Result<bool, DaemonError> {
        let (update_id, agent_id) = (update_id.to_owned(), agent_id.to_owned());
        self.host_update(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            storage::complete_update_agent_resume(tx.sql, &update_id, &agent_id, now_ms)
        })
        .await
    }

    /// False when `update_id` is no longer the active update.
    pub async fn record_daemon_activation_outcome(
        &self,
        update_id: &str,
        outcome: crate::updater::control::DaemonActivationOutcome,
        error: Option<String>,
    ) -> Result<bool, DaemonError> {
        let update_id = update_id.to_owned();
        self.host_update(move |tx| {
            crate::updater::control::record_daemon_activation_outcome(
                tx.sql,
                &update_id,
                outcome,
                error.as_deref(),
            )
        })
        .await
    }

    /// Commits `update_id`'s activation in the open Store; false when the database predates the activation tables.
    pub async fn ensure_update_activation_committed(
        &self,
        update_id: &str,
    ) -> Result<bool, DaemonError> {
        let update_id = update_id.to_owned();
        self.host_update(move |tx| {
            if !storage::has_update_activation_tables(tx.sql)? {
                return Ok(false);
            }
            let now_ms = tx.now.timestamp_millis();
            storage::ensure_update_activation_committed(tx.sql, &update_id, now_ms)?;
            Ok(true)
        })
        .await
    }

    async fn session_handles(
        &self,
    ) -> Result<Vec<crate::harness::session_store::SessionHandle>, DaemonError> {
        self.store
            .read_sql(|sql| {
                crate::harness::session_store::list(sql, None)
                    .map_err(|error| DaemonError::Invalid(error.to_string()))
            })
            .await
    }

    /// The sessions live as an update drain starts; a session hibernated before it is no update's to resume.
    pub async fn collect_update_resume_candidates(
        &self,
    ) -> Result<UpdateResumeCandidates, DaemonError> {
        Ok(UpdateResumeCandidates::of(&self.session_handles().await?))
    }

    /// After the drain: agents this update hibernated plus multiplexed-host sessions still live behind their bind token.
    pub async fn resume_entries_after_drain(
        &self,
        candidates: &UpdateResumeCandidates,
    ) -> Result<Vec<storage::UpdateResumeEntry>, DaemonError> {
        let handles = self.session_handles().await?;
        Ok(self.resume_entries(candidates.after_drain(&handles)))
    }

    /// Every agent with a live (not already hibernated) session, as it stands before any drain.
    pub async fn collect_active_resume_entries(
        &self,
    ) -> Result<Vec<storage::UpdateResumeEntry>, DaemonError> {
        let handles = self.session_handles().await?;
        let candidates = UpdateResumeCandidates::of(&handles);
        Ok(self.resume_entries(candidates.live_in(&handles)))
    }

    fn resume_entries<'a>(
        &self,
        survivors: impl IntoIterator<Item = &'a crate::harness::session_store::SessionHandle>,
    ) -> Vec<storage::UpdateResumeEntry> {
        use crate::harness::session_store::HandleState;
        let mut entries: std::collections::BTreeMap<String, storage::UpdateResumeEntry> =
            std::collections::BTreeMap::new();
        for handle in survivors {
            let agent_id = handle.key.agent_id.clone();
            let entry = entries.entry(agent_id.clone()).or_insert_with(|| {
                let mission_id = self.read(|state| {
                    state
                        .internal
                        .agents
                        .get(&agent_id)
                        .map(|meta| meta.mission_id.clone())
                });
                storage::UpdateResumeEntry {
                    agent_id,
                    mission_id,
                    thread_id: None,
                    runtime_kind: Some(handle.key.harness_key.clone()),
                    control_channel_uri: None,
                    session_bind_token: None,
                    hibernated: false,
                    resumed_at_ms: None,
                }
            });
            if handle.state == HandleState::Hibernated {
                entry.hibernated = true;
            } else if is_multiplexed_host(handle) && entry.control_channel_uri.is_none() {
                entry.control_channel_uri = handle.control_channel_uri.clone();
                entry.session_bind_token = handle.session_bind_token.clone();
            }
        }
        entries.into_values().collect()
    }

    /// Dispatches any committed activation once at boot, then again on each `ApplyUpdate(Daemon)` commit until `shutdown`.
    pub fn spawn_activation_dispatcher(
        self: &Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let daemon = self.clone();
        let notify = self.activation_notify();
        tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    return;
                }
                match crate::updater::control::dispatch_pending_activation(&daemon).await {
                    Ok(Some(update_id)) => {
                        tracing::info!(%update_id, "daemon activation dispatched")
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error, "daemon activation dispatch failed"),
                }
                tokio::select! {
                    () = notify.notified() => {}
                    _ = shutdown.wait_for(|stop| *stop) => return,
                }
            }
        })
    }

    /// Tells every worker to stop; the writer and the state lock stay held so that they can finish what they began.
    pub fn signal_shutdown(&self) {
        self.shutdown_tx.send_replace(true);
        self.outbox_notify.notify_waiters();
        self.schedule_notify.notify_waiters();
    }

    /// Closes the writer and lets a successor in; join whatever may still move a worktree first.
    pub fn shutdown(&self) {
        self.signal_shutdown();
        if let Some(credentials) = self.mesh.credentials() {
            credentials.drain();
        }
        self.store.shutdown();
        self.state_lock.lock().take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    #[cfg(unix)]
    mod update_lock_release;

    #[test]
    fn design_feedback_and_waiver_ledger_bytes_drop_free_text() {
        let revise = v1::ReviseDesignRequest {
            artifact_revision: 1,
            feedback: "token sk-revise-secret".into(),
            ..Default::default()
        };
        let waive = v1::WaiveDesignGateRequest {
            reason: "token sk-waiver-secret".into(),
            ..Default::default()
        };
        for (bytes, secret) in [
            (revise.ledger_bytes(), "sk-revise-secret"),
            (waive.ledger_bytes(), "sk-waiver-secret"),
        ] {
            let bytes = bytes.expect("design commands store redacted bytes");
            assert!(!String::from_utf8_lossy(&bytes).contains(secret));
        }
    }

    #[test]
    fn mark_done_ledger_bytes_drop_attestation_free_text() {
        let request = v1::MarkDoneRequest {
            attestation: Some(v1::LaneAttestation {
                red_before_green: Some(v1::RedBeforeGreen {
                    test_command: "API_KEY=sk-cmd-secret cargo test".into(),
                    red_excerpt: "token sk-red-secret".into(),
                    green_excerpt: "token sk-green-secret".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let bytes = request
            .ledger_bytes()
            .expect("MarkDone stores redacted bytes");
        let text = String::from_utf8_lossy(&bytes);
        for secret in ["sk-cmd-secret", "sk-red-secret", "sk-green-secret"] {
            assert!(!text.contains(secret), "{secret} reached the receipt");
        }
    }

    #[test]
    fn updater_ledger_bytes_redact_manifest_url_while_idempotency_keeps_it() {
        let url = "https://user:secret@example.com/release.json?sig=abc";
        let check = v1::CheckForUpdateRequest {
            manifest_url: Some(url.into()),
            ..Default::default()
        };
        let policy = v1::SetUpdatePolicyRequest {
            policy: Some(v1::UpdatePolicy {
                manifest_url: Some(url.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        for ledger in [check.ledger_bytes(), policy.ledger_bytes()] {
            let bytes = ledger.expect("updater commands store redacted bytes");
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("secret"), "{text}");
            assert!(!text.contains("sig=abc"), "{text}");
            assert!(!text.contains("example.com"), "{text}");
        }
        assert!(
            String::from_utf8_lossy(&check.idempotency_bytes()).contains(url),
            "CheckForUpdate idempotency bytes must keep the original manifest_url"
        );
        assert!(
            String::from_utf8_lossy(&policy.idempotency_bytes()).contains(url),
            "SetUpdatePolicy idempotency bytes must keep the original manifest_url"
        );
    }

    #[test]
    fn ledger_scrub_persists_no_part_of_a_secret_bearing_field() {
        for input in [
            "https://llm.example.test:8443",
            "https://u:sk-key@llm.example.test",
            "https://alice:sk-test-secret",
            "https://llm.example.test\\sk-key",
            "https://h%2Fsk-key",
            "sk-test-secret:metadata",
            "vault:llm/key",
            "pasted-key",
        ] {
            let mut value = input.to_owned();
            ledger_scrub::field(&mut value);
            assert_eq!(value, ledger_scrub::REDACTED, "{input}");
        }
    }
    use crate::fixture::{at, ids};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("akort-daemon-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn drain_admission_lets_agents_finish_turns_but_launches_nothing() {
        let owner = Actor::owner();
        let agent = Actor::agent("tok", "agent-1", "worker", "m-1", 1, 1);
        assert!(admitted_while_draining("CancelUpdateRequest", &owner));
        assert!(!admitted_while_draining("CreateMissionRequest", &owner));
        assert!(!admitted_while_draining("ApplyUpdateRequest", &owner));
        assert!(admitted_while_draining("MarkDoneRequest", &agent));
        assert_eq!(<v1::SpawnRequest as Command>::METHOD, "SpawnRequest");
        assert!(
            DRAIN_REFUSED_LAUNCHES.contains(&<v1::RunScheduledTaskNowRequest as Command>::METHOD)
        );
        for launch in DRAIN_REFUSED_LAUNCHES {
            assert!(!admitted_while_draining(launch, &agent), "{launch}");
        }
    }

    #[tokio::test]
    async fn schedule_commands_wake_schedule_notify_and_shutdown_wakes_waiters() {
        let dir = TempDir::new("sched-notify");
        let daemon = open_seeded(&dir);
        let notify = daemon.schedule_notify();
        let env = daemon.environment_id().to_owned();
        let meta = || {
            Some(v1::CommandMeta {
                client_request_id: uuid::Uuid::now_v7().to_string(),
                device_id: "desktop-local".to_owned(),
                target: Some(v1::Target {
                    environment_id: env.clone(),
                    ..Default::default()
                }),
                expected_revision: 0,
            })
        };

        let wake = notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        let created = daemon
            .submit(
                &Actor::owner(),
                v1::UpsertScheduledTaskRequest {
                    meta: meta(),
                    project_id: Some(fixture::ids::PROJECT_ATLAS.to_owned()),
                    title: Some("Hourly check".to_owned()),
                    prompt: Some("Check status".to_owned()),
                    trigger: Some(v1::ScheduledTaskTrigger {
                        kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                            v1::IntervalTrigger { every_ms: 60_000 },
                        )),
                    }),
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("upsert");
        assert!(receipt_accepted(&created));
        tokio::time::timeout(std::time::Duration::from_secs(2), wake)
            .await
            .expect("upsert wakes schedule_notify");
        let task_id = created.result.expect("ref").id;

        let wake = notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        let ran = daemon
            .submit(
                &Actor::owner(),
                v1::RunScheduledTaskNowRequest {
                    meta: meta(),
                    scheduled_task_id: task_id.clone(),
                },
            )
            .await
            .expect("run now");
        assert!(receipt_accepted(&ran));
        tokio::time::timeout(std::time::Duration::from_secs(2), wake)
            .await
            .expect("run_now wakes schedule_notify");

        let wake = notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        let deleted = daemon
            .submit(
                &Actor::owner(),
                v1::DeleteScheduledTaskRequest {
                    meta: meta(),
                    scheduled_task_id: task_id,
                },
            )
            .await
            .expect("delete");
        assert!(receipt_accepted(&deleted));
        tokio::time::timeout(std::time::Duration::from_secs(2), wake)
            .await
            .expect("delete wakes schedule_notify");

        let wake = notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        daemon.shutdown();
        tokio::time::timeout(std::time::Duration::from_secs(2), wake)
            .await
            .expect("shutdown wakes schedule_notify");
    }

    #[tokio::test]
    async fn a_draining_daemon_refuses_new_work_but_still_takes_cancel_update() {
        let dir = TempDir::new("draining");
        let daemon = open_seeded(&dir);
        daemon.set_draining_for_update(true);
        let refused = daemon
            .submit(&Actor::owner(), v1::CreateProjectRequest::default())
            .await
            .expect_err("draining refuses new work");
        assert_eq!(refused.code(), tonic::Code::Unavailable);
        assert_eq!(refused.message(), DRAINING_FOR_UPDATE);
        let cancel = daemon
            .submit(&Actor::owner(), v1::CancelUpdateRequest::default())
            .await
            .expect_err("an empty cancel is invalid");
        assert_ne!(
            cancel.message(),
            DRAINING_FOR_UPDATE,
            "cancel reaches validation"
        );
        daemon.set_draining_for_update(false);
        let reopened = daemon
            .submit(&Actor::owner(), v1::CreateProjectRequest::default())
            .await
            .expect_err("an empty request is still invalid");
        assert_ne!(reopened.message(), DRAINING_FOR_UPDATE);
        daemon.shutdown();
    }

    #[tokio::test]
    async fn only_an_accepted_daemon_apply_wakes_the_activation_dispatcher() {
        let dir = TempDir::new("apply-notify");
        let daemon = open_seeded(&dir);
        let receipt = |phase: v1::ReceiptPhase| v1::Receipt {
            phase: Some(phase as i32),
            ..Default::default()
        };
        let desktop = v1::ApplyUpdateRequest {
            apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
            ..Default::default()
        };
        assert!(desktop.settled_hook(&daemon).is_none());
        assert!(
            v1::ApplyUpdateRequest::default()
                .settled_hook(&daemon)
                .is_none()
        );
        let to_daemon = v1::ApplyUpdateRequest {
            apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
            ..Default::default()
        };
        let woke = || async {
            tokio::time::timeout(
                std::time::Duration::ZERO,
                daemon.activation_notify().notified(),
            )
            .await
            .is_ok()
        };
        to_daemon.settled_hook(&daemon).expect("daemon target")(&receipt(
            v1::ReceiptPhase::Rejected,
        ));
        assert!(!woke().await, "a rejected apply never dispatches");
        to_daemon.settled_hook(&daemon).expect("daemon target")(&receipt(
            v1::ReceiptPhase::Accepted,
        ));
        assert!(woke().await, "an accepted intent wakes the dispatcher");
        daemon.shutdown();
    }

    #[test]
    fn plaintext_listeners_stay_on_loopback_unless_explicitly_allowed() {
        let addr = |raw: &str| raw.parse::<std::net::SocketAddr>().unwrap();
        assert!(validate_plaintext_listener(addr("127.0.0.1:1"), false).is_ok());
        assert!(validate_plaintext_listener(addr("[::ffff:127.0.0.1]:1"), false).is_ok());
        assert!(matches!(
            validate_plaintext_listener(addr("0.0.0.0:1"), false),
            Err(DaemonError::InsecureListener(_))
        ));
        assert!(validate_plaintext_listener(addr("0.0.0.0:1"), true).is_ok());
    }

    #[test]
    fn a_held_update_lock_keeps_every_other_open_out() {
        let dir = TempDir::new("update-lock");
        let file = crate::ipc::open_private_lock_file(
            &dir.0,
            crate::updater::activate::UPDATE_LOCK_GUARD_FILE,
        )
        .unwrap();
        let lock = HeldFileLock::try_exclusive(file)
            .unwrap()
            .expect("the update lock is free");
        let refused = AkortDaemon::open(DaemonConfig::new(&dir.0));
        assert!(
            refused.as_ref().is_err_and(|error| error
                .to_string()
                .contains("update activation is in progress")),
            "{:?}",
            refused.err()
        );
        assert!(
            !dir.0.join(storage::DATABASE_FILE).exists(),
            "nothing opened"
        );
        drop(lock);
        AkortDaemon::open(DaemonConfig::new(&dir.0))
            .expect("a released lock opens normally")
            .shutdown();
    }

    fn open_seeded(dir: &TempDir) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon")
    }

    async fn insert_agent_token(
        daemon: &AkortDaemon,
        token_id: &str,
        agent_id: &str,
        role_key: &str,
        mission_id: &str,
        owner_epoch: u64,
        pin_generation: u64,
    ) -> String {
        let bearer = format!("akort-agent:{token_id}:a1b2c3d4e5f60718293a4b5c6d7e8f90");
        let digest = authz::token_digest_hex(&bearer);
        let token_id = token_id.to_owned();
        let agent_id = agent_id.to_owned();
        let role_key = role_key.to_owned();
        let mission_id = mission_id.to_owned();
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                        rusqlite::params![
                            token_id,
                            agent_id,
                            role_key,
                            mission_id,
                            owner_epoch as i64,
                            pin_generation as i64,
                            digest
                        ],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("insert token");
        bearer
    }

    #[tokio::test]
    async fn session_token_persists_0600_and_removes_loopback_owner_bypass() {
        let dir = TempDir::new("session-token");
        let daemon = open_seeded(&dir);
        let token = daemon.owner_session_token().to_owned();
        assert_eq!(token.len(), 64);
        assert!(
            token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );

        let token_path = dir.0.join(SESSION_TOKEN_FILE);
        let on_disk = std::fs::read_to_string(&token_path).expect("read session.token");
        assert_eq!(on_disk, token);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert_eq!(
            daemon
                .authenticate(None, None, None, true)
                .expect_err("loopback without credential must fail")
                .code(),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            daemon
                .authenticate(Some("owner"), Some("desktop-local"), None, true)
                .expect_err("loopback with device only must fail")
                .code(),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            daemon
                .authenticate(Some("owner"), Some("desktop-local"), Some(&token), false)
                .expect_err("remote TCP cannot use local session token")
                .code(),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            daemon
                .authenticate(None, Some(ids::DEVICE_PHONE), Some(&token), true)
                .expect_err("paired device cannot use owner session token")
                .code(),
            tonic::Code::Unauthenticated
        );

        let owner_actor = daemon
            .authenticate(Some("owner"), Some("desktop-local"), Some(&token), true)
            .expect("owner session token authenticates on loopback");
        assert_eq!(owner_actor.kind, ActorKind::Owner);
        assert_eq!(owner_actor.principal, "owner");
        assert_eq!(owner_actor.device, "desktop-local");

        let device_actor = daemon
            .authenticate(
                None,
                Some(ids::DEVICE_PHONE),
                Some(ids::DEVICE_PHONE_CREDENTIAL),
                false,
            )
            .expect("paired device authenticates remotely");
        assert_eq!(device_actor.kind, ActorKind::Device);
        assert_eq!(device_actor.device, ids::DEVICE_PHONE);

        daemon.shutdown();
    }

    #[tokio::test]
    async fn agent_token_auth_scoping_and_revocation() {
        let dir = TempDir::new("agent-authz");
        let daemon = open_seeded(&dir);

        let worker_bearer = insert_agent_token(
            &daemon,
            "tok-w001",
            "agent-w001",
            "implementer",
            ids::MISSION_LIVE,
            1,
            1,
        )
        .await;
        let lead_bearer = insert_agent_token(
            &daemon,
            "tok-map-view",
            ids::AGENT_MAP_VIEW,
            "lead",
            ids::MISSION_LIVE,
            1,
            2,
        )
        .await;

        assert_eq!(
            daemon
                .authenticate_request(None, None, Some(&worker_bearer), PeerTransport::RemoteTcp)
                .await
                .expect_err("agent token rejected on remote TCP")
                .code(),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            daemon
                .authenticate_request(
                    None,
                    None,
                    Some("akort-agent:tok-w001:0000000000000000"),
                    PeerTransport::UnixSocket,
                )
                .await
                .expect_err("wrong mac rejected")
                .code(),
            tonic::Code::Unauthenticated
        );

        let worker = daemon
            .authenticate_request(None, None, Some(&worker_bearer), PeerTransport::UnixSocket)
            .await
            .expect("worker agent authenticates");
        assert!(matches!(
            worker.kind,
            ActorKind::Agent { ref agent_id, .. } if agent_id == "agent-w001"
        ));

        let lead = daemon
            .authenticate_request(None, None, Some(&lead_bearer), PeerTransport::UnixSocket)
            .await
            .expect("lead agent authenticates");

        assert_eq!(
            daemon
                .read_authorized(&worker, ReadScope::HostAdmin, |_| ())
                .await
                .expect_err("worker cannot read HostAdmin")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .read_authorized(
                    &worker,
                    ReadScope::Subtree {
                        root_id: ids::AGENT_COORDINATOR.into(),
                    },
                    |_| ()
                )
                .await
                .expect_err("implementer lacks subtree_read")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .read_authorized(
                    &worker,
                    ReadScope::Plan {
                        mission_id: Some(ids::MISSION_SEARCH.into()),
                        node_id: None,
                    },
                    |_| ()
                )
                .await
                .expect_err("cross-mission plan read denied")
                .code(),
            tonic::Code::PermissionDenied
        );
        daemon
            .read_authorized(
                &worker,
                ReadScope::Plan {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    node_id: None,
                },
                |s| s.tables.plan_nodes.len(),
            )
            .await
            .expect("same-mission plan read allowed");

        daemon
            .read_authorized(
                &lead,
                ReadScope::Subtree {
                    root_id: ids::AGENT_ROUTE_REPLAY.into(),
                },
                |_| (),
            )
            .await
            .expect("lead can read own descendant subtree");
        assert_eq!(
            daemon
                .read_authorized(
                    &lead,
                    ReadScope::Subtree {
                        root_id: ids::AGENT_EVENTS.into(),
                    },
                    |_| ()
                )
                .await
                .expect_err("lead cannot read sibling subtree")
                .code(),
            tonic::Code::PermissionDenied
        );

        let meta_for = |actor: &Actor| {
            Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                target: Some(v1::Target {
                    environment_id: ids::ENV_LOCAL.into(),
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: actor.device.clone(),
            })
        };

        assert_eq!(
            daemon
                .submit(
                    &worker,
                    v1::StopAllRequest {
                        meta: meta_for(&worker),
                        scope_ref: None,
                    },
                )
                .await
                .expect_err("worker cannot StopAll")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &lead,
                    v1::SetWatcherRequest {
                        meta: meta_for(&lead),
                        rule_ref: None,
                        action: Some(v1::WatcherAction::Disable as i32),
                    },
                )
                .await
                .expect_err("lead cannot SetWatcher")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &worker,
                    v1::AcquireLeaseRequest {
                        meta: meta_for(&worker),
                        resource_key: "compile".into(),
                        holder_id: ids::AGENT_COORDINATOR.into(),
                        slots: 1,
                        phase: None,
                        plan_node_id: String::new(),
                    },
                )
                .await
                .expect_err("worker cannot acquire lease for another holder")
                .code(),
            tonic::Code::PermissionDenied
        );
        let lease_receipt = daemon
            .submit(
                &worker,
                v1::AcquireLeaseRequest {
                    meta: meta_for(&worker),
                    resource_key: "compile".into(),
                    holder_id: "agent-w001".into(),
                    slots: 1,
                    phase: None,
                    plan_node_id: String::new(),
                },
            )
            .await
            .expect("worker can acquire lease for itself");
        assert_eq!(
            lease_receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );

        daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "UPDATE agent_tokens SET revoked = 1 WHERE token_id = 'tok-w001'",
                        [],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("revoke");

        assert_eq!(
            daemon
                .authenticate_request(None, None, Some(&worker_bearer), PeerTransport::UnixSocket)
                .await
                .expect_err("revoked token rejected on auth")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .read_authorized(
                    &worker,
                    ReadScope::Plan {
                        mission_id: Some(ids::MISSION_LIVE.into()),
                        node_id: None,
                    },
                    |_| ()
                )
                .await
                .expect_err("revoked token rejected on read_authorized")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &worker,
                    v1::AcquireLeaseRequest {
                        meta: meta_for(&worker),
                        resource_key: "compile".into(),
                        holder_id: "agent-w001".into(),
                        slots: 1,
                        phase: None,
                        plan_node_id: String::new(),
                    },
                )
                .await
                .expect_err("revoked token rejected on submit")
                .code(),
            tonic::Code::PermissionDenied
        );

        daemon.shutdown();
    }

    #[tokio::test]
    async fn get_receipt_rejects_cross_device_access() {
        let dir = TempDir::new("receipt-cross-device");
        let daemon = open_seeded(&dir);

        let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
        let pixel = Actor::device("principal-owner", "device-pixel");
        let req_id = akort_proto::new_request_id();
        let receipt = daemon
            .submit(
                &phone,
                v1::AcquireLeaseRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: req_id.clone(),
                        target: Some(v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            ..Default::default()
                        }),
                        expected_revision: 0,
                        device_id: ids::DEVICE_PHONE.into(),
                    }),
                    resource_key: "compile".into(),
                    holder_id: "holder-phone".into(),
                    slots: 1,
                    phase: None,
                    plan_node_id: String::new(),
                },
            )
            .await
            .expect("phone submit");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));

        let own = daemon
            .get_receipt(
                &phone,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: ids::DEVICE_PHONE.into(),
                    client_request_id: req_id.clone(),
                },
            )
            .await
            .expect("phone reads own receipt");
        assert!(matches!(
            own.lookup,
            Some(v1::receipt_lookup::Lookup::Receipt(_))
        ));

        let cross = daemon
            .get_receipt(
                &pixel,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: ids::DEVICE_PHONE.into(),
                    client_request_id: req_id.clone(),
                },
            )
            .await
            .expect_err("pixel cannot query phone device_id");
        assert_eq!(cross.code(), tonic::Code::PermissionDenied);

        let absent = daemon
            .get_receipt(
                &pixel,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: "device-pixel".into(),
                    client_request_id: req_id,
                },
            )
            .await
            .expect("pixel gets absent for phone's request_id");
        assert!(matches!(
            absent.lookup,
            Some(v1::receipt_lookup::Lookup::Absent(_))
        ));

        daemon.shutdown();
    }

    async fn auth_agent(
        daemon: &AkortDaemon,
        token_id: &str,
        agent_id: &str,
        role_key: &str,
        mission_id: &str,
    ) -> (Actor, String) {
        let pin_agent = agent_id.to_owned();
        let pin_generation = daemon
            .host(move |tx| {
                if let Some(pin) = tx.get::<v1::Pin>(&pin_agent) {
                    return Ok(pin.generation);
                }
                let generation = crate::mcp::auth::next_pin_generation(tx, &pin_agent, 1)?;
                let pin_ref = tx.make_ref("pins", &pin_agent, generation);
                tx.put(v1::Pin {
                    r#ref: Some(pin_ref.clone()),
                    agent_id: pin_agent.clone(),
                    generation,
                    ..Default::default()
                });
                if let Some(mut agent) = tx.get::<v1::Agent>(&pin_agent).cloned() {
                    agent.pin_ref = Some(pin_ref);
                    tx.put(agent);
                }
                Ok(generation)
            })
            .await
            .expect("host")
            .expect("seed live pin");
        let owner_epoch = daemon.read(|s| {
            s.internal
                .missions
                .get(mission_id)
                .map(|m| m.owner_epoch)
                .unwrap_or(1)
        });
        let bearer = insert_agent_token(
            daemon,
            token_id,
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
        )
        .await;
        let actor = daemon
            .authenticate_request(None, None, Some(&bearer), PeerTransport::UnixSocket)
            .await
            .expect("authenticate agent");
        (actor, bearer)
    }

    /// Stands in for the `request_review` spawn tx, which writes this binding in production.
    async fn bind_reviewer(
        daemon: &AkortDaemon,
        agent_id: &str,
        lane_id: &str,
        head_sha: &str,
        review_slot_id: &str,
    ) {
        let (agent_id, lane_id, head_sha, review_slot_id) = (
            agent_id.to_owned(),
            lane_id.to_owned(),
            head_sha.to_owned(),
            review_slot_id.to_owned(),
        );
        daemon
            .host(move |tx| {
                let node = tx.get::<v1::PlanNode>(&lane_id).cloned().expect("lane");
                // These tests exercise binding authz, not the round budget the fixture's review history would seed.
                tx.internal()
                    .nodes
                    .entry(lane_id.clone())
                    .or_default()
                    .review_rounds_seeded = true;
                let meta = tx
                    .internal()
                    .agents
                    .get_mut(&agent_id)
                    .expect("reviewer agent meta");
                meta.review_binding = Some(crate::state::ReviewBinding {
                    lane_id,
                    head_sha,
                    review_slot_id,
                    round: 1,
                    structural_revision: node.structural_revision,
                    review_generation: node.review_generation,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("bind reviewer");
    }

    fn cmd_meta(
        actor: &Actor,
        target: v1::Target,
        expected_revision: u64,
    ) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(target),
            expected_revision,
            device_id: actor.device.clone(),
        })
    }

    fn live_target() -> v1::Target {
        v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_LIVE.into()),
            ..Default::default()
        }
    }

    async fn stage_for_actor(
        daemon: &AkortDaemon,
        actor: &Actor,
        target: v1::Target,
        purpose: v1::StagePurpose,
        bytes: Vec<u8>,
    ) -> v1::Ref {
        let receipt = daemon
            .submit(
                actor,
                v1::StageBatchRequest {
                    meta: cmd_meta(actor, target, 0),
                    batch_id: akort_proto::new_request_id(),
                    purpose: Some(purpose as i32),
                    ordinal: 0,
                    digest: crate::staging::digest(&bytes),
                    chunk: bytes,
                    final_chunk: true,
                },
            )
            .await
            .expect("stage batch submit");
        assert_eq!(
            receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "stage batch completed: {receipt:?}"
        );
        receipt.result.expect("staged ref")
    }

    #[tokio::test]
    async fn canonical_target_resolution_blocks_mismatches_and_cross_scope() {
        let dir = TempDir::new("canonical-targets");
        let daemon = open_seeded(&dir);

        let (root_live, _) = auth_agent(
            &daemon,
            "tok-coord",
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
        )
        .await;
        let (lead_map, _) = auth_agent(
            &daemon,
            "tok-lead-map",
            ids::AGENT_MAP_VIEW,
            "lead",
            ids::MISSION_LIVE,
        )
        .await;

        daemon
            .host(|tx| {
                tx.put(v1::Watcher {
                    r#ref: Some(tx.make_ref("watchers", "watcher-search", 1)),
                    rule_ref: Some(tx.make_ref("watch_rules", "rule-search-watcher", 1)),
                    root_id: "agent-sr-1".into(),
                    enabled: true,
                    last_run_at: None,
                    generation: 1,
                });
                tx.put(v1::ReviewThread {
                    r#ref: Some(tx.make_ref("review_threads", "thread-92-1", 1)),
                    pr_id: ids::PR_92.into(),
                    quote: None,
                    resolved: false,
                    comment_count: 1,
                    comments_ref: None,
                });
                tx.put(v1::LandingStage {
                    r#ref: Some(tx.make_ref("landing_stages", "land-loc-0", 1)),
                    lane_id: ids::NODE_LOCATION_STREAM.into(),
                    repo_id: "atlas-app".into(),
                    kind: Some(v1::LandingStageKind::Verify as i32),
                    state: Some(v1::LandingStageState::Failed as i32),
                    head_sha: "4e7a913".into(),
                    receipt_ref: None,
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed extra records");

        let bad_stop_subtree = daemon
            .submit(
                &lead_map,
                v1::StopSubtreeRequest {
                    meta: cmd_meta(
                        &lead_map,
                        v1::Target {
                            entity_id: Some(ids::AGENT_ROUTE_REPLAY.into()),
                            ..live_target()
                        },
                        0,
                    ),
                    scope_ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: ids::AGENT_EVENTS.into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("lead cannot smuggle sibling scope_ref on StopSubtree");
        assert_eq!(bad_stop_subtree.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            daemon.read(|s| s.get::<v1::Agent>(ids::AGENT_EVENTS).and_then(|a| a.state)),
            Some(v1::AgentState::Running as i32)
        );

        let cross_mission_stop_subtree = daemon
            .submit(
                &lead_map,
                v1::StopSubtreeRequest {
                    meta: cmd_meta(&lead_map, live_target(), 0),
                    scope_ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: "agent-sr-root".into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("lead cannot StopSubtree across missions");
        assert_eq!(
            cross_mission_stop_subtree.code(),
            tonic::Code::PermissionDenied
        );

        let ok_stop_subtree = daemon
            .submit(
                &lead_map,
                v1::StopSubtreeRequest {
                    meta: cmd_meta(
                        &lead_map,
                        v1::Target {
                            entity_id: Some(ids::AGENT_ROUTE_REPLAY.into()),
                            ..live_target()
                        },
                        0,
                    ),
                    scope_ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: ids::AGENT_ROUTE_REPLAY.into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect("lead may StopSubtree on own descendant");
        assert_eq!(
            ok_stop_subtree.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );

        let cross_mission_stop_all = daemon
            .submit(
                &root_live,
                v1::StopAllRequest {
                    meta: cmd_meta(&root_live, live_target(), 0),
                    scope_ref: Some(v1::Ref {
                        kind: "mission".into(),
                        id: ids::MISSION_SEARCH.into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("root cannot StopAll another mission via scope_ref");
        assert_eq!(cross_mission_stop_all.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            daemon.read(|s| s.get::<v1::Agent>("agent-sr-1").and_then(|a| a.state)),
            Some(v1::AgentState::Running as i32)
        );

        let smuggled_pr_resolve = daemon
            .submit(
                &lead_map,
                v1::ResolveThreadRequest {
                    meta: cmd_meta(
                        &lead_map,
                        v1::Target {
                            entity_id: Some(ids::PR_248.into()),
                            ..live_target()
                        },
                        0,
                    ),
                    thread_id: "thread-193-1".into(),
                    resolved: true,
                },
            )
            .await
            .expect_err("lead cannot authorize own PR while resolving sibling thread_id");
        assert_eq!(smuggled_pr_resolve.code(), tonic::Code::PermissionDenied);

        let direct_sibling_thread = daemon
            .submit(
                &lead_map,
                v1::ResolveThreadRequest {
                    meta: cmd_meta(
                        &lead_map,
                        v1::Target {
                            entity_id: Some("thread-193-1".into()),
                            ..live_target()
                        },
                        0,
                    ),
                    thread_id: "thread-193-1".into(),
                    resolved: true,
                },
            )
            .await
            .expect_err("lead cannot resolve sibling PR thread addressed by thread_id");
        assert_eq!(direct_sibling_thread.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            daemon.read(|s| s
                .get::<v1::ReviewThread>("thread-193-1")
                .map(|t| t.resolved)),
            Some(false)
        );

        let unlinked_pr_thread = daemon
            .submit(
                &root_live,
                v1::ResolveThreadRequest {
                    meta: cmd_meta(
                        &root_live,
                        v1::Target {
                            entity_id: Some("thread-92-1".into()),
                            ..live_target()
                        },
                        0,
                    ),
                    thread_id: "thread-92-1".into(),
                    resolved: true,
                },
            )
            .await
            .expect_err("root cannot mutate unlinked PR thread without mission scope");
        assert_eq!(unlinked_pr_thread.code(), tonic::Code::PermissionDenied);

        let own_thread_resolve = daemon
            .submit(
                &lead_map,
                v1::ResolveThreadRequest {
                    meta: cmd_meta(
                        &lead_map,
                        v1::Target {
                            entity_id: Some("thread-248-1".into()),
                            ..live_target()
                        },
                        0,
                    ),
                    thread_id: "thread-248-1".into(),
                    resolved: false,
                },
            )
            .await
            .expect("lead resolves thread on own subtree PR");
        assert_eq!(
            own_thread_resolve.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );

        let watcher_by_root = daemon
            .submit(
                &root_live,
                v1::SetWatcherRequest {
                    meta: cmd_meta(
                        &root_live,
                        v1::Target {
                            entity_id: Some("agent-sr-1".into()),
                            ..live_target()
                        },
                        0,
                    ),
                    rule_ref: None,
                    action: Some(v1::WatcherAction::Disable as i32),
                },
            )
            .await
            .expect_err("root cannot SetWatcher on another mission via root_id");
        assert_eq!(watcher_by_root.code(), tonic::Code::PermissionDenied);

        let watcher_by_rule = daemon
            .submit(
                &root_live,
                v1::SetWatcherRequest {
                    meta: cmd_meta(&root_live, live_target(), 0),
                    rule_ref: Some(v1::Ref {
                        kind: "watch_rules".into(),
                        id: "rule-search-watcher".into(),
                        ..Default::default()
                    }),
                    action: Some(v1::WatcherAction::Disable as i32),
                },
            )
            .await
            .expect_err("root cannot SetWatcher on another mission via rule_ref");
        assert_eq!(watcher_by_rule.code(), tonic::Code::PermissionDenied);

        let watcher_conflict = daemon
            .submit(
                &root_live,
                v1::SetWatcherRequest {
                    meta: cmd_meta(
                        &root_live,
                        v1::Target {
                            entity_id: Some(ids::WATCHER_PRS.into()),
                            ..live_target()
                        },
                        0,
                    ),
                    rule_ref: Some(v1::Ref {
                        kind: "watch_rules".into(),
                        id: "rule-search-watcher".into(),
                        ..Default::default()
                    }),
                    action: Some(v1::WatcherAction::Disable as i32),
                },
            )
            .await
            .expect_err("root cannot SetWatcher with conflicting entity_id and rule_ref");
        assert_eq!(watcher_conflict.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            daemon.read(|s| s.get::<v1::Watcher>("watcher-search").map(|w| w.enabled)),
            Some(true)
        );

        let own_watcher_ok = daemon
            .submit(
                &root_live,
                v1::SetWatcherRequest {
                    meta: cmd_meta(&root_live, live_target(), 0),
                    rule_ref: Some(v1::Ref {
                        kind: "watch_rules".into(),
                        id: "rule-3-prs-every-30m".into(),
                        ..Default::default()
                    }),
                    action: Some(v1::WatcherAction::Disable as i32),
                },
            )
            .await
            .expect("root can SetWatcher in own mission via rule_ref");
        assert_eq!(
            own_watcher_ok.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );

        let bad_retry_landing = daemon
            .submit(
                &lead_map,
                v1::RetryLandingRequest {
                    meta: cmd_meta(
                        &lead_map,
                        v1::Target {
                            node_id: Some(ids::NODE_MAP_VIEW.into()),
                            ..live_target()
                        },
                        0,
                    ),
                    stage_receipt: Some(v1::Ref {
                        kind: "landing_stages".into(),
                        id: "land-loc-0".into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("lead cannot RetryLanding on sibling lane via stage_receipt");
        assert_eq!(bad_retry_landing.code(), tonic::Code::PermissionDenied);

        daemon.shutdown();
    }

    #[tokio::test]
    async fn plan_writes_authorize_all_secondary_entities_inline_and_staged() {
        let dir = TempDir::new("plan-secondary-authz");
        let daemon = open_seeded(&dir);

        daemon
            .host(|tx| {
                plan_engine::add_node(
                    tx,
                    ids::MISSION_SEARCH,
                    "atlas-api",
                    v1::PlanNode {
                        id: "node-search-1".into(),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        owner: "agent-sr-1".into(),
                        ..Default::default()
                    },
                )?;
                tx.internal()
                    .nodes
                    .entry("node-search-1".into())
                    .or_default()
                    .done = true;

                plan_engine::add_node(
                    tx,
                    ids::MISSION_LIVE,
                    "atlas-app",
                    v1::PlanNode {
                        id: "node-own-ready".into(),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        owner: ids::AGENT_ROUTE_REPLAY.into(),
                        ..Default::default()
                    },
                )?;
                plan_engine::add_node(
                    tx,
                    ids::MISSION_LIVE,
                    "atlas-app",
                    v1::PlanNode {
                        id: "node-sibling-ready".into(),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        owner: ids::AGENT_EVENTS.into(),
                        ..Default::default()
                    },
                )?;
                plan_engine::add_node(
                    tx,
                    ids::MISSION_LIVE,
                    "atlas-app",
                    v1::PlanNode {
                        id: "node-live-done".into(),
                        kind: Some(v1::PlanNodeKind::Lane as i32),
                        owner: ids::AGENT_MAP_VIEW.into(),
                        ..Default::default()
                    },
                )?;
                tx.internal()
                    .nodes
                    .entry("node-live-done".into())
                    .or_default()
                    .done = true;

                tx.put(v1::Finding {
                    r#ref: Some(tx.make_ref("findings", "finding-cross-source", 1)),
                    lane_id: ids::NODE_MAP_VIEW.into(),
                    source_lane_id: ids::NODE_LOCATION_STREAM.into(),
                    review_id: "review-cross".into(),
                    reviewed_sha: ids::HEAD_248.into(),
                    kind: Some(v1::FollowUpKind::Invariant as i32),
                    summary: "Cross-subtree source lane".into(),
                    state: Some(v1::FindingState::Open as i32),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed plan nodes");

        let (root_live, _) = auth_agent(
            &daemon,
            "tok-root-plan",
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
        )
        .await;
        let (lead_map, _) = auth_agent(
            &daemon,
            "tok-lead-plan",
            ids::AGENT_MAP_VIEW,
            "lead",
            ids::MISSION_LIVE,
        )
        .await;
        let (reviewer, _) = auth_agent(
            &daemon,
            "tok-rev-plan",
            ids::AGENT_ROUTE_REPLAY,
            "reviewer",
            ids::MISSION_LIVE,
        )
        .await;
        bind_reviewer(
            &daemon,
            ids::AGENT_ROUTE_REPLAY,
            ids::NODE_MAP_VIEW,
            ids::HEAD_248,
            "slot-rev-staged-ok",
        )
        .await;

        assert_eq!(
            daemon
                .submit(
                    &lead_map,
                    v1::RunReadyRequest {
                        meta: cmd_meta(&lead_map, live_target(), 0),
                        selection_ref: None,
                    },
                )
                .await
                .expect_err("lead cannot run unfiltered mission-wide RunReady")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &lead_map,
                    v1::RunReadyRequest {
                        meta: cmd_meta(&lead_map, live_target(), 0),
                        selection_ref: Some(v1::Ref {
                            kind: "plan_nodes".into(),
                            id: "node-sibling-ready".into(),
                            ..Default::default()
                        }),
                    },
                )
                .await
                .expect_err("lead cannot RunReady sibling lane inline")
                .code(),
            tonic::Code::PermissionDenied
        );

        let mixed_run_batch = stage_for_actor(
            &daemon,
            &lead_map,
            live_target(),
            v1::StagePurpose::RunSelection,
            b"node-own-ready\nnode-sibling-ready\n".to_vec(),
        )
        .await;
        assert_eq!(
            daemon
                .submit(
                    &lead_map,
                    v1::RunReadyRequest {
                        meta: cmd_meta(&lead_map, live_target(), 0),
                        selection_ref: Some(mixed_run_batch),
                    },
                )
                .await
                .expect_err("lead cannot RunReady staged batch containing sibling lane")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert!(!daemon.read(|s| s.internal.nodes["node-own-ready"].running));
        assert!(!daemon.read(|s| s.internal.nodes["node-sibling-ready"].running));

        let own_run_batch = stage_for_actor(
            &daemon,
            &lead_map,
            live_target(),
            v1::StagePurpose::RunSelection,
            b"node-own-ready\n".to_vec(),
        )
        .await;
        let ran_own = daemon
            .submit(
                &lead_map,
                v1::RunReadyRequest {
                    meta: cmd_meta(&lead_map, live_target(), 0),
                    selection_ref: Some(own_run_batch),
                },
            )
            .await
            .expect("lead RunReady own subtree staged batch succeeds");
        assert_eq!(ran_own.revision, 1);

        let search_rev = daemon.read(|s| s.get::<v1::PlanNode>("node-search-1").unwrap().revision);
        assert_eq!(
            daemon
                .submit(
                    &root_live,
                    v1::CompactPlanRequest {
                        meta: cmd_meta(
                            &root_live,
                            v1::Target {
                                environment_id: ids::ENV_LOCAL.into(),
                                ..Default::default()
                            },
                            0,
                        ),
                        milestone_id: "ms-cross-inline".into(),
                        selection: vec![v1::NodeRevisionPrecondition {
                            node_id: "node-search-1".into(),
                            expected_revision: search_rev,
                        }],
                        selection_ref: None,
                    },
                )
                .await
                .expect_err("root cannot CompactPlan cross-mission node inline")
                .code(),
            tonic::Code::PermissionDenied
        );

        let mut cross_compact_bytes = Vec::new();
        v1::NodeRevisionPrecondition {
            node_id: "node-search-1".into(),
            expected_revision: search_rev,
        }
        .encode_length_delimited(&mut cross_compact_bytes)
        .expect("encode precondition");
        let compact_target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_LIVE.into()),
            entity_id: Some("ms-cross-staged".into()),
            ..Default::default()
        };
        let cross_compact_ref = stage_for_actor(
            &daemon,
            &root_live,
            compact_target.clone(),
            v1::StagePurpose::PlanCompactSelection,
            cross_compact_bytes,
        )
        .await;
        assert_eq!(
            daemon
                .submit(
                    &root_live,
                    v1::CompactPlanRequest {
                        meta: cmd_meta(&root_live, compact_target, 0),
                        milestone_id: "ms-cross-staged".into(),
                        selection: vec![],
                        selection_ref: Some(cross_compact_ref),
                    },
                )
                .await
                .expect_err("root cannot CompactPlan cross-mission node via staged batch")
                .code(),
            tonic::Code::PermissionDenied
        );

        let live_done_rev =
            daemon.read(|s| s.get::<v1::PlanNode>("node-live-done").unwrap().revision);
        let compact_own_req = v1::CompactPlanRequest {
            meta: cmd_meta(&root_live, live_target(), 0),
            milestone_id: "ms-live-own".into(),
            selection: vec![v1::NodeRevisionPrecondition {
                node_id: "node-live-done".into(),
                expected_revision: live_done_rev,
            }],
            selection_ref: None,
        };
        let compacted = daemon
            .submit(&root_live, compact_own_req.clone())
            .await
            .expect("root compacts own-mission node");
        assert_eq!(compacted.phase, Some(v1::ReceiptPhase::Completed as i32));
        let replayed_compact = daemon
            .submit(&root_live, compact_own_req)
            .await
            .expect("valid root replays own-mission compact receipt");
        assert_eq!(replayed_compact, compacted);

        let map_rev = daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).unwrap().revision);
        let map_target = v1::Target {
            node_id: Some(ids::NODE_MAP_VIEW.into()),
            ..live_target()
        };
        assert_eq!(
            daemon
                .submit(
                    &reviewer,
                    v1::ReviewSubmitRequest {
                        meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                        reviewed_sha: ids::HEAD_248.into(),
                        review_slot_id: "slot-rev-inline".into(),
                        review_generation: 2,
                        review_round: 1,
                        verdict: Some(v1::ReviewVerdict {
                            verdict: Some(v1::Verdict::RequestChanges as i32),
                            blocking_findings: vec![v1::FindingInput {
                                severity: Some(v1::Severity::P1 as i32),
                                summary: "Cross-mission finding".into(),
                                affected_node_id: "node-search-1".into(),
                                evidence_ref: None,
                                anchors: vec![],
                                code_kind: None,
                                silent_false_pass: false,
                            }],
                            follow_ups: vec![],
                            batch_ref: None,
                        }),
                    },
                )
                .await
                .expect_err("reviewer cannot attach inline finding on cross-mission affected_node")
                .code(),
            tonic::Code::PermissionDenied
        );

        let staged_bad_verdict = v1::ReviewVerdict {
            verdict: Some(v1::Verdict::RequestChanges as i32),
            blocking_findings: vec![],
            follow_ups: vec![v1::FollowUp {
                kind: Some(v1::FollowUpKind::Invariant as i32),
                summary: "Staged cross-mission follow-up".into(),
                affected_node_id: "node-search-1".into(),
                evidence_ref: None,
                anchors: vec![],
                code_kind: None,
                silent_false_pass: false,
            }],
            batch_ref: None,
        }
        .encode_to_vec();
        let bad_verdict_ref = stage_for_actor(
            &daemon,
            &reviewer,
            map_target.clone(),
            v1::StagePurpose::ReviewVerdict,
            staged_bad_verdict,
        )
        .await;
        assert_eq!(
            daemon
                .submit(
                    &reviewer,
                    v1::ReviewSubmitRequest {
                        meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                        reviewed_sha: ids::HEAD_248.into(),
                        review_slot_id: "slot-rev-staged".into(),
                        review_generation: 2,
                        review_round: 1,
                        verdict: Some(v1::ReviewVerdict {
                            verdict: Some(v1::Verdict::RequestChanges as i32),
                            blocking_findings: vec![],
                            follow_ups: vec![],
                            batch_ref: Some(bad_verdict_ref),
                        }),
                    },
                )
                .await
                .expect_err("reviewer cannot attach cross-mission finding via staged verdict batch")
                .code(),
            tonic::Code::PermissionDenied
        );

        let staged_ok_verdict = v1::ReviewVerdict {
            verdict: Some(v1::Verdict::RequestChanges as i32),
            blocking_findings: vec![],
            follow_ups: vec![v1::FollowUp {
                kind: Some(v1::FollowUpKind::Invariant as i32),
                summary: "Staged same-mission follow-up".into(),
                affected_node_id: ids::NODE_MAP_VIEW.into(),
                evidence_ref: None,
                anchors: vec![],
                code_kind: None,
                silent_false_pass: false,
            }],
            batch_ref: None,
        }
        .encode_to_vec();
        let ok_verdict_ref = stage_for_actor(
            &daemon,
            &reviewer,
            map_target.clone(),
            v1::StagePurpose::ReviewVerdict,
            staged_ok_verdict,
        )
        .await;
        let ok_staged_review = daemon
            .submit(
                &reviewer,
                v1::ReviewSubmitRequest {
                    meta: cmd_meta(&reviewer, map_target, map_rev),
                    reviewed_sha: ids::HEAD_248.into(),
                    review_slot_id: "slot-rev-staged-ok".into(),
                    review_generation: 2,
                    review_round: 1,
                    verdict: Some(v1::ReviewVerdict {
                        verdict: Some(v1::Verdict::RequestChanges as i32),
                        blocking_findings: vec![],
                        follow_ups: vec![],
                        batch_ref: Some(ok_verdict_ref),
                    }),
                },
            )
            .await
            .expect("reviewer submits same-mission staged verdict batch");
        assert_eq!(
            ok_staged_review.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );

        let fu_rev = daemon.read(|s| {
            s.get::<v1::Finding>(ids::FOLLOW_UP_RECONNECT_TIMER)
                .and_then(|f| f.r#ref.as_ref().map(|r| r.revision))
                .unwrap()
        });
        let fu_target = v1::Target {
            entity_id: Some(ids::FOLLOW_UP_RECONNECT_TIMER.into()),
            ..live_target()
        };
        assert_eq!(
            daemon
                .submit(
                    &lead_map,
                    v1::TriageFindingRequest {
                        meta: cmd_meta(&lead_map, fu_target.clone(), fu_rev),
                        disposition: Some(v1::TriageDisposition::BoundLane as i32),
                        reason: None,
                        revisit_when: None,
                        assignee: None,
                        prerequisite: Some(v1::Ref {
                            kind: "plan_nodes".into(),
                            id: "node-sibling-ready".into(),
                            ..Default::default()
                        }),
                    },
                )
                .await
                .expect_err("lead cannot bind prerequisite outside own subtree")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &lead_map,
                    v1::TriageFindingRequest {
                        meta: cmd_meta(&lead_map, fu_target.clone(), fu_rev),
                        disposition: Some(v1::TriageDisposition::FixNow as i32),
                        reason: None,
                        revisit_when: None,
                        assignee: Some(ids::AGENT_EVENTS.into()),
                        prerequisite: None,
                    },
                )
                .await
                .expect_err("lead cannot assign finding outside own subtree")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &lead_map,
                    v1::TriageFindingRequest {
                        meta: cmd_meta(&lead_map, fu_target.clone(), fu_rev),
                        disposition: Some(v1::TriageDisposition::HotfixSpawned as i32),
                        reason: None,
                        revisit_when: None,
                        assignee: Some("agent-sr-1".into()),
                        prerequisite: None,
                    },
                )
                .await
                .expect_err("lead cannot spawn hotfix assigned to cross-mission agent")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &lead_map,
                    v1::TriageFindingRequest {
                        meta: cmd_meta(
                            &lead_map,
                            v1::Target {
                                entity_id: Some("finding-cross-source".into()),
                                ..live_target()
                            },
                            1,
                        ),
                        disposition: Some(v1::TriageDisposition::Deferred as i32),
                        reason: Some("later".into()),
                        revisit_when: Some("v2".into()),
                        assignee: None,
                        prerequisite: None,
                    },
                )
                .await
                .expect_err("lead cannot triage finding whose source_lane is outside own subtree")
                .code(),
            tonic::Code::PermissionDenied
        );
        let ok_triage = daemon
            .submit(
                &lead_map,
                v1::TriageFindingRequest {
                    meta: cmd_meta(&lead_map, fu_target, fu_rev),
                    disposition: Some(v1::TriageDisposition::FixNow as i32),
                    reason: None,
                    revisit_when: None,
                    assignee: Some(ids::AGENT_ROUTE_REPLAY.into()),
                    prerequisite: None,
                },
            )
            .await
            .expect("lead triages own subtree finding to own descendant");
        assert_eq!(ok_triage.phase, Some(v1::ReceiptPhase::Completed as i32));

        daemon.shutdown();
    }

    #[tokio::test]
    async fn fail_closed_reads_filter_leases_waiters_artifacts_and_chunks() {
        use akort_proto::v1::environment_service_server::EnvironmentService;
        use akort_proto::v1::mission_service_server::MissionService;
        use tonic::metadata::MetadataValue;

        let dir = TempDir::new("fail-closed-reads");
        let daemon = open_seeded(&dir);

        let (_worker, worker_bearer) = auth_agent(
            &daemon,
            "tok-read-w1",
            "agent-w001",
            "implementer",
            ids::MISSION_LIVE,
        )
        .await;
        // Spec 07: lead holds no lease_manage; fanout is the subtree-scoped role that does.
        daemon
            .host(|tx| {
                let mut agent = tx
                    .get::<v1::Agent>(ids::AGENT_MAP_VIEW)
                    .cloned()
                    .expect("map view");
                agent.role_key = "fanout".into();
                tx.put(agent);
                Ok(())
            })
            .await
            .expect("host")
            .expect("make map view a fanout");
        let (_fanout, fanout_bearer) = auth_agent(
            &daemon,
            "tok-read-fanout",
            ids::AGENT_MAP_VIEW,
            "fanout",
            ids::MISSION_LIVE,
        )
        .await;

        let owner = Actor::owner();
        for (resource, holder) in [
            ("compile", "agent-w001"),
            ("compile", ids::AGENT_MAP_VIEW),
            ("compile", ids::AGENT_EVENTS),
            ("compile", "agent-sr-1"),
            ("compile", "holder-unresolvable"),
            ("gpu", ids::AGENT_ROUTE_REPLAY),
            ("gpu", "holder-unresolvable-waiter"),
            ("gpu", "agent-w001"),
        ] {
            let r = daemon
                .submit(
                    &owner,
                    v1::AcquireLeaseRequest {
                        meta: cmd_meta(&owner, live_target(), 0),
                        resource_key: resource.into(),
                        holder_id: holder.into(),
                        slots: 1,
                        phase: None,
                        plan_node_id: String::new(),
                    },
                )
                .await
                .expect("acquire lease/waiter");
            assert!(matches!(
                r.phase.and_then(|p| v1::ReceiptPhase::try_from(p).ok()),
                Some(v1::ReceiptPhase::Completed | v1::ReceiptPhase::Accepted)
            ));
        }

        daemon
            .host(|tx| {
                let put_art = |tx: &mut Tx, id: &str, author: &str| {
                    tx.put(v1::Artifact {
                        r#ref: Some(tx.make_ref("artifacts", id, 1)),
                        author_id: author.into(),
                        media_type: "text/plain".into(),
                        ..Default::default()
                    });
                    tx.put(v1::Chunk {
                        r#ref: Some(tx.make_ref("chunks", &format!("{id}/0"), 1)),
                        ordinal: 0,
                        data: format!("body:{id}").into_bytes(),
                        digest: format!("digest:{id}"),
                    });
                };
                put_art(tx, "art-empty", "");
                put_art(tx, "art-owner-unscoped", "owner");
                put_art(tx, "art-host-unscoped", "host");
                put_art(tx, "art-owner-live-linked", "owner");
                put_art(tx, "art-owner-finding-only", "owner");
                put_art(tx, "art-host-contract-only", "host");
                put_art(tx, "art-host-check-only", "host");
                put_art(tx, "art-host-search-linked", "host");
                put_art(tx, "art-live-agent", "agent-w001");
                put_art(tx, "art-search-agent", "agent-sr-1");

                if let Some(mut meta) = tx.internal().nodes.get_mut(ids::NODE_MAP_VIEW) {
                    meta.attestation = Some(crate::state::Attestation {
                        artifact_ref: Some("art-owner-live-linked".into()),
                        ..meta.attestation.clone().unwrap_or_default()
                    });
                }
                if let Some(mut finding) =
                    tx.get::<v1::Finding>(ids::FOLLOW_UP_REPLAY_TEST).cloned()
                {
                    finding.evidence_ref =
                        Some(tx.make_ref("artifacts", "art-owner-finding-only", 1));
                    tx.put(finding);
                }
                tx.put(v1::Contract {
                    r#ref: Some(tx.make_ref("contracts", "contract-live-1", 1)),
                    mission_id: ids::MISSION_LIVE.into(),
                    name: "LiveContract".into(),
                    version: 1,
                    signature_ref: Some(tx.make_ref("artifacts", "art-host-contract-only", 1)),
                    ..Default::default()
                });
                tx.put(v1::Stage {
                    r#ref: Some(tx.make_ref("stages", "stage-live-art-test", 1)),
                    owner: Some(tx.make_ref("missions", ids::MISSION_LIVE, 1)),
                    ordinal: 99,
                    name: "LiveStage".into(),
                    ..Default::default()
                });
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", "check-live-art-test", 1)),
                    stage_id: "stage-live-art-test".into(),
                    ordinal: 1,
                    name: "Check".into(),
                    evidence_ref: Some(tx.make_ref("artifacts", "art-host-check-only", 1)),
                    ..Default::default()
                });
                tx.put(v1::Handoff {
                    r#ref: Some(tx.make_ref("handoffs", "handoff-search-1", 1)),
                    mission_id: ids::MISSION_SEARCH.into(),
                    checkpoint_ref: Some(tx.make_ref("artifacts", "art-host-search-linked", 1)),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed artifacts");

        let svc = crate::server::AkortService::new(daemon.clone());
        fn with_bearer<T>(req_body: T, bearer: &str) -> tonic::Request<T> {
            let mut req = tonic::Request::new(req_body);
            req.metadata_mut().insert(
                crate::server::CREDENTIAL_HEADER,
                MetadataValue::try_from(bearer).expect("meta"),
            );
            req
        }

        let worker_leases = svc
            .list_leases(with_bearer(
                v1::ListLeasesRequest::default(),
                &worker_bearer,
            ))
            .await
            .expect("worker list_leases")
            .into_inner()
            .rows;
        let worker_lease_holders: Vec<&str> =
            worker_leases.iter().map(|l| l.holder_id.as_str()).collect();
        assert_eq!(worker_lease_holders, vec!["agent-w001"]);

        let worker_waiters = svc
            .list_waiters(with_bearer(
                v1::ListWaitersRequest::default(),
                &worker_bearer,
            ))
            .await
            .expect("worker list_waiters")
            .into_inner()
            .rows;
        let worker_waiter_holders: Vec<&str> = worker_waiters
            .iter()
            .map(|w| w.holder_id.as_str())
            .collect();
        assert_eq!(worker_waiter_holders, vec!["agent-w001"]);

        let fanout_leases = svc
            .list_leases(with_bearer(
                v1::ListLeasesRequest::default(),
                &fanout_bearer,
            ))
            .await
            .expect("fanout list_leases")
            .into_inner()
            .rows;
        let mut fanout_lease_holders: Vec<&str> =
            fanout_leases.iter().map(|l| l.holder_id.as_str()).collect();
        fanout_lease_holders.sort();
        assert_eq!(
            fanout_lease_holders,
            vec![ids::AGENT_MAP_VIEW, ids::AGENT_ROUTE_REPLAY]
        );

        let fanout_waiters = svc
            .list_waiters(with_bearer(
                v1::ListWaitersRequest::default(),
                &fanout_bearer,
            ))
            .await
            .expect("fanout list_waiters")
            .into_inner()
            .rows;
        assert!(
            fanout_waiters.is_empty(),
            "fanout must not see sibling, cross-mission, or unresolvable waiters: {fanout_waiters:?}"
        );

        let worker_artifacts = svc
            .list_artifacts(with_bearer(
                v1::ListArtifactsRequest::default(),
                &worker_bearer,
            ))
            .await
            .expect("worker list_artifacts")
            .into_inner()
            .rows;
        let mut art_ids: Vec<String> = worker_artifacts
            .iter()
            .map(|a| crate::state::ref_id(&a.r#ref))
            .collect();
        art_ids.sort();
        assert_eq!(art_ids, vec!["art-live-agent", "art-owner-live-linked"]);

        let worker_chunks = svc
            .list_chunks(with_bearer(
                v1::ListChunksRequest::default(),
                &worker_bearer,
            ))
            .await
            .expect("worker list_chunks")
            .into_inner()
            .rows;
        let mut chunk_ids: Vec<String> = worker_chunks
            .iter()
            .map(|c| crate::state::ref_id(&c.r#ref))
            .collect();
        chunk_ids.sort();
        assert_eq!(
            chunk_ids,
            vec!["art-live-agent/0", "art-owner-live-linked/0"]
        );

        assert_eq!(
            svc.list_chunks(with_bearer(
                v1::ListChunksRequest {
                    window: None,
                    source: Some(v1::Ref {
                        kind: "artifacts".into(),
                        id: "art-owner-unscoped".into(),
                        ..Default::default()
                    }),
                },
                &worker_bearer,
            ))
            .await
            .expect_err("direct chunk read on unscoped owner artifact denied")
            .code(),
            tonic::Code::PermissionDenied
        );

        daemon.shutdown();
    }

    #[tokio::test]
    async fn exact_token_id_revalidated_before_replay_and_on_get_receipt() {
        let dir = TempDir::new("exact-token-replay");
        let daemon = open_seeded(&dir);

        let (worker_a, _) = auth_agent(
            &daemon,
            "tok-same-a",
            "agent-w001",
            "implementer",
            ids::MISSION_LIVE,
        )
        .await;
        let (worker_b, _) = auth_agent(
            &daemon,
            "tok-same-b",
            "agent-w001",
            "implementer",
            ids::MISSION_LIVE,
        )
        .await;
        assert!(matches!(
            worker_a.kind,
            ActorKind::Agent { ref token_id, .. } if token_id == "tok-same-a"
        ));

        let req_a = v1::AcquireLeaseRequest {
            meta: cmd_meta(&worker_a, live_target(), 0),
            resource_key: "compile".into(),
            holder_id: "agent-w001".into(),
            slots: 1,
            phase: None,
            plan_node_id: String::new(),
        };
        let rid_a = req_a.meta.as_ref().unwrap().client_request_id.clone();
        let receipt_a = daemon
            .submit(&worker_a, req_a.clone())
            .await
            .expect("worker_a initial submit");
        assert_eq!(receipt_a.phase, Some(v1::ReceiptPhase::Completed as i32));

        let replayed_while_active = daemon
            .submit(&worker_a, req_a.clone())
            .await
            .expect("active worker_a replays own receipt");
        assert_eq!(replayed_while_active, receipt_a);

        daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "UPDATE agent_tokens SET revoked = 1 WHERE token_id = 'tok-same-a'",
                        [],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("revoke tok-same-a only");

        assert_eq!(
            daemon
                .submit(&worker_a, req_a)
                .await
                .expect_err("revoked tok-same-a blocked BEFORE receipt replay even with active sibling tok-same-b")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .get_receipt(
                    &worker_a,
                    v1::ReceiptQuery {
                        environment_id: ids::ENV_LOCAL.into(),
                        device_id: worker_a.device.clone(),
                        client_request_id: rid_a.clone(),
                    },
                )
                .await
                .expect_err("revoked tok-same-a blocked on get_receipt")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .read_authorized(
                    &worker_a,
                    ReadScope::Plan {
                        mission_id: Some(ids::MISSION_LIVE.into()),
                        node_id: None,
                    },
                    |_| (),
                )
                .await
                .expect_err("revoked tok-same-a blocked on read_authorized")
                .code(),
            tonic::Code::PermissionDenied
        );

        let req_b = v1::AcquireLeaseRequest {
            meta: cmd_meta(&worker_b, live_target(), 0),
            resource_key: "compile".into(),
            holder_id: "agent-w001".into(),
            slots: 1,
            phase: None,
            plan_node_id: String::new(),
        };
        let rid_b = req_b.meta.as_ref().unwrap().client_request_id.clone();
        daemon
            .submit(&worker_b, req_b.clone())
            .await
            .expect("active sibling tok-same-b still works");
        daemon
            .get_receipt(
                &worker_b,
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: worker_b.device.clone(),
                    client_request_id: rid_b.clone(),
                },
            )
            .await
            .expect("active sibling tok-same-b reads receipt");

        daemon
            .host(|tx| {
                tx.internal()
                    .missions
                    .get_mut(ids::MISSION_LIVE)
                    .expect("mission")
                    .owner_epoch = 2;
                Ok(())
            })
            .await
            .expect("host")
            .expect("bump owner_epoch");

        assert_eq!(
            daemon
                .get_receipt(
                    &worker_b,
                    v1::ReceiptQuery {
                        environment_id: ids::ENV_LOCAL.into(),
                        device_id: worker_b.device.clone(),
                        client_request_id: rid_b.clone(),
                    },
                )
                .await
                .expect_err("stale owner_epoch blocked on get_receipt")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(&worker_b, req_b.clone())
                .await
                .expect_err("stale owner_epoch blocked before receipt replay")
                .code(),
            tonic::Code::PermissionDenied
        );

        daemon
            .host(|tx| {
                tx.internal()
                    .missions
                    .get_mut(ids::MISSION_LIVE)
                    .expect("mission")
                    .owner_epoch = 1;
                let mut pin = tx.get::<v1::Pin>("agent-w001").cloned().expect("pin");
                pin.generation += 1;
                tx.put(pin);
                Ok(())
            })
            .await
            .expect("host")
            .expect("bump pin_generation");

        assert_eq!(
            daemon
                .get_receipt(
                    &worker_b,
                    v1::ReceiptQuery {
                        environment_id: ids::ENV_LOCAL.into(),
                        device_id: worker_b.device.clone(),
                        client_request_id: rid_b,
                    },
                )
                .await
                .expect_err("stale pin_generation blocked on get_receipt")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(&worker_b, req_b)
                .await
                .expect_err("stale pin_generation blocked before receipt replay")
                .code(),
            tonic::Code::PermissionDenied
        );

        daemon.shutdown();
    }

    #[tokio::test]
    async fn pairing_requires_owner_protects_active_devices_and_rejects_reserved_ids() {
        let dir = TempDir::new("pairing-authz");
        let daemon = open_seeded(&dir);

        let owner = Actor::owner();
        let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
        let env_target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        };
        let identity = |device_id: &str, secret: &str| {
            Some(v1::DeviceIdentity {
                device_id: device_id.into(),
                label: "Test Device".into(),
                public_key: secret.into(),
                platform_key: "ios".into(),
                ..Default::default()
            })
        };

        assert_eq!(
            daemon
                .submit(
                    &phone,
                    v1::BeginPairingRequest {
                        meta: cmd_meta(&phone, env_target.clone(), 0),
                        identity: identity("device-new", "sec-1"),
                    },
                )
                .await
                .expect_err("paired device cannot BeginPairing")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &phone,
                    v1::PairDeviceRequest {
                        meta: cmd_meta(&phone, env_target.clone(), 0),
                        code_ref: Some(v1::Ref {
                            kind: "pairing_codes".into(),
                            id: "pair-000001".into(),
                            ..Default::default()
                        }),
                        identity: identity("device-new", "sec-1"),
                    },
                )
                .await
                .expect_err("paired device cannot PairDevice")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &phone,
                    v1::RevokeDeviceRequest {
                        meta: cmd_meta(&phone, env_target.clone(), 0),
                        device_id: "device-pixel".into(),
                    },
                )
                .await
                .expect_err("paired device cannot RevokeDevice")
                .code(),
            tonic::Code::PermissionDenied
        );

        for reserved in [
            "",
            "   ",
            "desktop-local",
            "local",
            "owner",
            "host",
            "agent-w001",
            "agent:agent-w001",
        ] {
            let receipt = daemon
                .submit(
                    &owner,
                    v1::BeginPairingRequest {
                        meta: cmd_meta(&owner, env_target.clone(), 0),
                        identity: identity(reserved, "sec-1"),
                    },
                )
                .await
                .expect("owner submit reserved device_id");
            assert_eq!(
                receipt.phase,
                Some(v1::ReceiptPhase::Rejected as i32),
                "reserved device_id {reserved:?} must be rejected"
            );
            assert_eq!(
                receipt.issue.and_then(|i| i.code),
                Some(v1::IssueCode::InvalidArgument as i32)
            );
        }

        let overwrite_active = daemon
            .submit(
                &owner,
                v1::BeginPairingRequest {
                    meta: cmd_meta(&owner, env_target.clone(), 0),
                    identity: identity(ids::DEVICE_PHONE, "hijack-secret"),
                },
            )
            .await
            .expect("owner overwrite attempt");
        assert_eq!(
            overwrite_active.phase,
            Some(v1::ReceiptPhase::Rejected as i32)
        );
        assert_eq!(
            overwrite_active.issue.and_then(|i| i.code),
            Some(v1::IssueCode::RevisionConflict as i32)
        );
        daemon
            .authenticate(
                None,
                Some(ids::DEVICE_PHONE),
                Some(ids::DEVICE_PHONE_CREDENTIAL),
                false,
            )
            .expect("original active device credential stays intact");

        let revoked = daemon
            .submit(
                &owner,
                v1::RevokeDeviceRequest {
                    meta: cmd_meta(&owner, env_target.clone(), 0),
                    device_id: ids::DEVICE_PHONE.into(),
                },
            )
            .await
            .expect("owner revokes device");
        assert_eq!(revoked.phase, Some(v1::ReceiptPhase::Completed as i32));

        let begun = daemon
            .submit(
                &owner,
                v1::BeginPairingRequest {
                    meta: cmd_meta(&owner, env_target.clone(), 0),
                    identity: identity(ids::DEVICE_PHONE, "clean-repaired-secret"),
                },
            )
            .await
            .expect("owner begins clean re-pair after revoke");
        assert_eq!(begun.phase, Some(v1::ReceiptPhase::Completed as i32));
        let repaired = daemon
            .submit(
                &owner,
                v1::PairDeviceRequest {
                    meta: cmd_meta(&owner, env_target, 0),
                    code_ref: begun.result,
                    identity: identity(ids::DEVICE_PHONE, "clean-repaired-secret"),
                },
            )
            .await
            .expect("owner completes clean re-pair");
        assert_eq!(repaired.phase, Some(v1::ReceiptPhase::Completed as i32));
        daemon
            .authenticate(
                None,
                Some(ids::DEVICE_PHONE),
                Some("clean-repaired-secret"),
                false,
            )
            .expect("re-paired credential authenticates");

        daemon.shutdown();
    }

    #[tokio::test]
    async fn empty_device_id_rejected_on_submit_and_get_receipt() {
        let dir = TempDir::new("empty-device-id");
        let daemon = open_seeded(&dir);

        let owner = Actor::owner();
        let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
        let (worker, _) = auth_agent(
            &daemon,
            "tok-empty-dev",
            "agent-w001",
            "implementer",
            ids::MISSION_LIVE,
        )
        .await;

        for actor in [&owner, &phone, &worker] {
            let submit_err = daemon
                .submit(
                    actor,
                    v1::AcquireLeaseRequest {
                        meta: Some(v1::CommandMeta {
                            client_request_id: akort_proto::new_request_id(),
                            target: Some(live_target()),
                            expected_revision: 0,
                            device_id: String::new(),
                        }),
                        resource_key: "compile".into(),
                        holder_id: "agent-w001".into(),
                        slots: 1,
                        phase: None,
                        plan_node_id: String::new(),
                    },
                )
                .await
                .expect_err("empty meta.device_id rejected on submit");
            assert_eq!(submit_err.code(), tonic::Code::InvalidArgument);

            let receipt_err = daemon
                .get_receipt(
                    actor,
                    v1::ReceiptQuery {
                        environment_id: ids::ENV_LOCAL.into(),
                        device_id: String::new(),
                        client_request_id: akort_proto::new_request_id(),
                    },
                )
                .await
                .expect_err("empty query.device_id rejected on get_receipt");
            assert_eq!(receipt_err.code(), tonic::Code::InvalidArgument);
        }

        daemon.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reopen_waits_out_a_child_still_holding_the_released_lock_fd() {
        let dir = TempDir::new("lock-child-holder");
        let daemon = open_seeded(&dir);
        daemon.shutdown();
        drop(daemon);

        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.0.join(LOCK_FILE))
            .expect("open lock file");
        held.try_lock().expect("lock is free after shutdown");
        let mut child = std::process::Command::new("sleep")
            .arg("0.3")
            .stdin(std::process::Stdio::from(held))
            .spawn()
            .expect("spawn lock-holding child");

        let reopened = AkortDaemon::open(
            DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(11, 0)))),
        )
        .expect("reopen must wait out a transient inherited lock fd");
        child.wait().expect("child exits");
        reopened.shutdown();
    }

    #[tokio::test]
    async fn state_dir_0700_and_exclusive_lock_blocks_second_daemon() {
        let base = if std::env::temp_dir().as_os_str().len() > 50 {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let suffix = &uuid::Uuid::now_v7().simple().to_string()[..12];
        let path = base.join(format!("akort-lock-{suffix}"));
        std::fs::create_dir_all(&path).expect("create short temp dir");
        let dir = TempDir(path);
        let daemon1 = open_seeded(&dir);
        let token1 = daemon1.owner_session_token().to_owned();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir.0)
                .expect("dir metadata")
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
            let lock_mode = std::fs::metadata(dir.0.join(LOCK_FILE))
                .expect("lock metadata")
                .permissions()
                .mode();
            assert_eq!(lock_mode & 0o777, 0o600);
        }

        let err = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .err()
        .expect("second daemon in same state_dir must fail fast");
        assert!(
            err.to_string().contains("already locked"),
            "unexpected lock error: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.0.join(SESSION_TOKEN_FILE)).expect("session token"),
            token1,
            "failed second daemon must not overwrite active session.token"
        );

        #[cfg(unix)]
        {
            let sock_path = dir.0.join(UNIX_SOCKET_FILE);
            let listener = crate::server::bind_uds(&sock_path)
                .await
                .expect("first bind_uds");
            let second_bind = crate::server::bind_uds(&sock_path)
                .await
                .expect_err("second bind_uds must refuse active socket");
            assert!(
                second_bind.to_string().contains("already active"),
                "unexpected bind_uds error: {second_bind}"
            );
            drop(listener);
            let _ = std::fs::remove_file(&sock_path);
        }

        daemon1.shutdown();
        let daemon3 = open_seeded(&dir);
        daemon3.shutdown();
    }

    #[tokio::test]
    async fn finding_evidence_ref_cannot_smuggle_or_grant_foreign_artifact_access() {
        use akort_proto::v1::mission_service_server::MissionService;
        use tonic::metadata::MetadataValue;

        let dir = TempDir::new("artifact-ref-smuggling");
        let daemon = open_seeded(&dir);

        let (reviewer, reviewer_bearer) = auth_agent(
            &daemon,
            "tok-art-reviewer",
            ids::AGENT_ROUTE_REPLAY,
            "reviewer",
            ids::MISSION_LIVE,
        )
        .await;
        bind_reviewer(
            &daemon,
            ids::AGENT_ROUTE_REPLAY,
            ids::NODE_MAP_VIEW,
            ids::HEAD_248,
            "slot-legit-art",
        )
        .await;
        let (root_live, _) = auth_agent(
            &daemon,
            "tok-art-root-live",
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
        )
        .await;
        let (worker, _) = auth_agent(
            &daemon,
            "tok-art-worker",
            "agent-w001",
            "implementer",
            ids::MISSION_LIVE,
        )
        .await;

        daemon
            .host(|tx| {
                let put_art = |tx: &mut Tx, id: &str, author: &str| {
                    tx.put(v1::Artifact {
                        r#ref: Some(tx.make_ref("artifacts", id, 1)),
                        author_id: author.into(),
                        media_type: "text/plain".into(),
                        ..Default::default()
                    });
                    tx.put(v1::Chunk {
                        r#ref: Some(tx.make_ref("chunks", &format!("{id}/0"), 1)),
                        ordinal: 0,
                        data: format!("secret:{id}").into_bytes(),
                        digest: format!("digest:{id}"),
                    });
                };
                put_art(tx, "art-search-secret", "agent-sr-1");
                put_art(tx, "art-owner-unscoped", "owner");
                put_art(tx, "art-host-search-att", "host");
                put_art(tx, "art-live-agent", "agent-w001");
                put_art(tx, "art-owner-live-att", "owner");

                tx.internal().nodes.insert(
                    "node-search-att".into(),
                    crate::state::NodeMeta {
                        mission_id: ids::MISSION_SEARCH.into(),
                        repo_id: "atlas-search".into(),
                        attestation: Some(crate::state::Attestation {
                            artifact_ref: Some("art-host-search-att".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
                if let Some(mut meta) = tx.internal().nodes.get_mut(ids::NODE_MAP_VIEW) {
                    meta.attestation = Some(crate::state::Attestation {
                        artifact_ref: Some("art-owner-live-att".into()),
                        ..meta.attestation.clone().unwrap_or_default()
                    });
                }
                tx.put(v1::Stage {
                    r#ref: Some(tx.make_ref("stages", "stage-live-check", 1)),
                    owner: Some(tx.make_ref("missions", ids::MISSION_LIVE, 1)),
                    ordinal: 1,
                    name: "LiveCheckStage".into(),
                    ..Default::default()
                });
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", "check-live-1", 1)),
                    stage_id: "stage-live-check".into(),
                    ordinal: 1,
                    name: "Tests".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed artifacts");

        let map_rev = daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).unwrap().revision);
        let map_target = v1::Target {
            node_id: Some(ids::NODE_MAP_VIEW.into()),
            ..live_target()
        };

        for bad_ref in [
            v1::Ref {
                kind: "artifacts".into(),
                id: "art-search-secret".into(),
                ..Default::default()
            },
            v1::Ref {
                kind: "evidence".into(),
                id: "art-search-secret".into(),
                ..Default::default()
            },
            v1::Ref {
                kind: "chunks".into(),
                id: "art-search-secret/0".into(),
                ..Default::default()
            },
            v1::Ref {
                kind: "artifacts".into(),
                id: "art-owner-unscoped".into(),
                ..Default::default()
            },
            v1::Ref {
                kind: "artifacts".into(),
                id: "art-host-search-att".into(),
                ..Default::default()
            },
        ] {
            assert_eq!(
                daemon
                    .submit(
                        &reviewer,
                        v1::ReviewSubmitRequest {
                            meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                            reviewed_sha: ids::HEAD_248.into(),
                            review_slot_id: "slot-smuggle-inline".into(),
                            review_generation: 2,
                            review_round: 1,
                            verdict: Some(v1::ReviewVerdict {
                                verdict: Some(v1::Verdict::RequestChanges as i32),
                                blocking_findings: vec![v1::FindingInput {
                                    severity: Some(v1::Severity::P1 as i32),
                                    summary: "Smuggled evidence".into(),
                                    affected_node_id: ids::NODE_MAP_VIEW.into(),
                                    evidence_ref: Some(bad_ref.clone()),
                                    anchors: vec![],
                                    code_kind: None,
                                    silent_false_pass: false,
                                }],
                                follow_ups: vec![],
                                batch_ref: None,
                            }),
                        },
                    )
                    .await
                    .expect_err("ReviewSubmit inline foreign evidence_ref must be denied")
                    .code(),
                tonic::Code::PermissionDenied
            );

            let finding_rev = daemon.read(|s| {
                s.get::<v1::Finding>(ids::FOLLOW_UP_REPLAY_TEST)
                    .and_then(|f| f.r#ref.as_ref())
                    .map(|r| r.revision)
                    .unwrap()
            });
            assert_eq!(
                daemon
                    .submit(
                        &reviewer,
                        v1::UpdateFindingRequest {
                            meta: cmd_meta(
                                &reviewer,
                                v1::Target {
                                    entity_id: Some(ids::FOLLOW_UP_REPLAY_TEST.into()),
                                    ..live_target()
                                },
                                finding_rev,
                            ),
                            state: Some(v1::FindingState::Open as i32),
                            evidence_ref: Some(bad_ref.clone()),
                        },
                    )
                    .await
                    .expect_err("UpdateFinding foreign evidence_ref must be denied")
                    .code(),
                tonic::Code::PermissionDenied
            );
        }

        let staged_smuggle = v1::ReviewVerdict {
            verdict: Some(v1::Verdict::RequestChanges as i32),
            blocking_findings: vec![],
            follow_ups: vec![v1::FollowUp {
                kind: Some(v1::FollowUpKind::Invariant as i32),
                summary: "Staged foreign artifact ref".into(),
                affected_node_id: ids::NODE_MAP_VIEW.into(),
                evidence_ref: Some(v1::Ref {
                    kind: "artifacts".into(),
                    id: "art-search-secret".into(),
                    ..Default::default()
                }),
                anchors: vec![],
                code_kind: None,
                silent_false_pass: false,
            }],
            batch_ref: None,
        }
        .encode_to_vec();
        let smuggle_batch_ref = stage_for_actor(
            &daemon,
            &reviewer,
            map_target.clone(),
            v1::StagePurpose::ReviewVerdict,
            staged_smuggle,
        )
        .await;
        assert_eq!(
            daemon
                .submit(
                    &reviewer,
                    v1::ReviewSubmitRequest {
                        meta: cmd_meta(&reviewer, map_target.clone(), map_rev),
                        reviewed_sha: ids::HEAD_248.into(),
                        review_slot_id: "slot-smuggle-staged".into(),
                        review_generation: 2,
                        review_round: 1,
                        verdict: Some(v1::ReviewVerdict {
                            verdict: Some(v1::Verdict::RequestChanges as i32),
                            blocking_findings: vec![],
                            follow_ups: vec![],
                            batch_ref: Some(smuggle_batch_ref),
                        }),
                    },
                )
                .await
                .expect_err("ReviewSubmit staged foreign evidence_ref must be denied")
                .code(),
            tonic::Code::PermissionDenied
        );

        let foreign_ref = v1::Ref {
            kind: "artifacts".into(),
            id: "art-search-secret".into(),
            ..Default::default()
        };
        assert_eq!(
            daemon
                .submit(
                    &root_live,
                    v1::PublishContractRequest {
                        meta: cmd_meta(&root_live, map_target.clone(), 0),
                        signature_ref: Some(foreign_ref.clone()),
                        name: "LeakedContract".into(),
                        expected_version: 0,
                    },
                )
                .await
                .expect_err("PublishContract foreign signature_ref must be denied")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &worker,
                    v1::UpdateStageRequest {
                        meta: cmd_meta(&worker, live_target(), 0),
                        check_id: "check-live-1".into(),
                        evidence_ref: Some(foreign_ref.clone()),
                        waive_reason: None,
                    },
                )
                .await
                .expect_err("UpdateStage foreign evidence_ref must be denied")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &worker,
                    v1::AskParentRequest {
                        meta: cmd_meta(
                            &worker,
                            v1::Target {
                                entity_id: Some("agent-w001".into()),
                                ..live_target()
                            },
                            0,
                        ),
                        context_ref: Some(foreign_ref),
                    },
                )
                .await
                .expect_err("AskParent foreign context_ref must be denied")
                .code(),
            tonic::Code::PermissionDenied
        );

        let ok_review = daemon
            .submit(
                &reviewer,
                v1::ReviewSubmitRequest {
                    meta: cmd_meta(&reviewer, map_target, map_rev),
                    reviewed_sha: ids::HEAD_248.into(),
                    review_slot_id: "slot-legit-art".into(),
                    review_generation: 2,
                    review_round: 1,
                    verdict: Some(v1::ReviewVerdict {
                        verdict: Some(v1::Verdict::RequestChanges as i32),
                        blocking_findings: vec![v1::FindingInput {
                            severity: Some(v1::Severity::P1 as i32),
                            summary: "Legit own-mission evidence".into(),
                            affected_node_id: ids::NODE_MAP_VIEW.into(),
                            evidence_ref: Some(v1::Ref {
                                kind: "artifacts".into(),
                                id: "art-live-agent".into(),
                                ..Default::default()
                            }),
                            anchors: vec![],
                            code_kind: None,
                            silent_false_pass: false,
                        }],
                        follow_ups: vec![],
                        batch_ref: None,
                    }),
                },
            )
            .await
            .expect("ReviewSubmit with own-mission artifact succeeds");
        assert_eq!(ok_review.phase, Some(v1::ReceiptPhase::Completed as i32));

        let finding_rev = daemon.read(|s| {
            s.get::<v1::Finding>(ids::FOLLOW_UP_REPLAY_TEST)
                .and_then(|f| f.r#ref.as_ref())
                .map(|r| r.revision)
                .unwrap()
        });
        let ok_update = daemon
            .submit(
                &reviewer,
                v1::UpdateFindingRequest {
                    meta: cmd_meta(
                        &reviewer,
                        v1::Target {
                            entity_id: Some(ids::FOLLOW_UP_REPLAY_TEST.into()),
                            ..live_target()
                        },
                        finding_rev,
                    ),
                    state: Some(v1::FindingState::Open as i32),
                    evidence_ref: Some(v1::Ref {
                        kind: "artifacts".into(),
                        id: "art-owner-live-att".into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect("UpdateFinding with trusted mission-linked artifact succeeds");
        assert_eq!(ok_update.phase, Some(v1::ReceiptPhase::Completed as i32));

        // Even if a persisted finding already carries a foreign or unscoped evidence_ref, reads still deny it.
        daemon
            .host(|tx| {
                tx.put(v1::Finding {
                    r#ref: Some(tx.make_ref("findings", "finding-preexisting-foreign", 1)),
                    lane_id: ids::NODE_MAP_VIEW.into(),
                    summary: "Preexisting foreign ref".into(),
                    evidence_ref: Some(tx.make_ref("artifacts", "art-search-secret", 1)),
                    state: Some(v1::FindingState::Open as i32),
                    ..Default::default()
                });
                tx.put(v1::Finding {
                    r#ref: Some(tx.make_ref("findings", "finding-preexisting-owner", 1)),
                    lane_id: ids::NODE_MAP_VIEW.into(),
                    summary: "Preexisting unscoped owner ref".into(),
                    evidence_ref: Some(tx.make_ref("artifacts", "art-owner-unscoped", 1)),
                    state: Some(v1::FindingState::Open as i32),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed findings with foreign evidence_ref");

        let svc = crate::server::AkortService::new(daemon.clone());
        fn with_bearer<T>(req_body: T, bearer: &str) -> tonic::Request<T> {
            let mut req = tonic::Request::new(req_body);
            req.metadata_mut().insert(
                crate::server::CREDENTIAL_HEADER,
                MetadataValue::try_from(bearer).expect("meta"),
            );
            req
        }

        let listed = svc
            .list_artifacts(with_bearer(
                v1::ListArtifactsRequest::default(),
                &reviewer_bearer,
            ))
            .await
            .expect("list_artifacts")
            .into_inner()
            .rows;
        let mut art_ids: Vec<String> = listed
            .iter()
            .map(|a| crate::state::ref_id(&a.r#ref))
            .collect();
        art_ids.sort();
        assert_eq!(art_ids, vec!["art-live-agent", "art-owner-live-att"]);

        for denied_id in [
            "art-search-secret",
            "art-owner-unscoped",
            "art-host-search-att",
        ] {
            assert_eq!(
                svc.list_artifacts(with_bearer(
                    v1::ListArtifactsRequest {
                        window: Some(v1::Window {
                            target: Some(v1::Target {
                                entity_id: Some(denied_id.into()),
                                ..live_target()
                            }),
                            ..Default::default()
                        }),
                    },
                    &reviewer_bearer,
                ))
                .await
                .expect_err("direct ListArtifacts on foreign/unscoped finding ref denied")
                .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                svc.list_chunks(with_bearer(
                    v1::ListChunksRequest {
                        window: None,
                        source: Some(v1::Ref {
                            kind: "artifacts".into(),
                            id: denied_id.into(),
                            ..Default::default()
                        }),
                    },
                    &reviewer_bearer,
                ))
                .await
                .expect_err("direct ListChunks on foreign/unscoped finding ref denied")
                .code(),
                tonic::Code::PermissionDenied
            );
        }

        let chunks = svc
            .list_chunks(with_bearer(
                v1::ListChunksRequest::default(),
                &reviewer_bearer,
            ))
            .await
            .expect("list_chunks")
            .into_inner()
            .rows;
        let mut chunk_ids: Vec<String> = chunks
            .iter()
            .map(|c| crate::state::ref_id(&c.r#ref))
            .collect();
        chunk_ids.sort();
        assert_eq!(chunk_ids, vec!["art-live-agent/0", "art-owner-live-att/0"]);

        daemon.shutdown();
    }

    #[tokio::test]
    async fn completed_set_watcher_remove_remains_replayable_across_restart() {
        use akort_proto::v1::tree_service_server::TreeService;
        use tonic::metadata::MetadataValue;

        let dir = TempDir::new("watcher-remove-replay");
        let daemon = open_seeded(&dir);

        let (root_live, root_live_bearer) = auth_agent(
            &daemon,
            "tok-watch-root-live",
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
        )
        .await;
        let (root_search, _) = auth_agent(
            &daemon,
            "tok-watch-root-search",
            "agent-sr-root",
            "coordinator",
            ids::MISSION_SEARCH,
        )
        .await;

        daemon
            .host(|tx| {
                tx.put(v1::Watcher {
                    r#ref: Some(tx.make_ref("watchers", "watcher-live-rule", 1)),
                    rule_ref: Some(tx.make_ref("watch_rules", "rule-live-custom", 1)),
                    root_id: "agent-w001".into(),
                    enabled: true,
                    last_run_at: None,
                    generation: 1,
                });
                tx.put(v1::Watcher {
                    r#ref: Some(tx.make_ref("watchers", "watcher-search", 1)),
                    rule_ref: Some(tx.make_ref("watch_rules", "rule-search-watcher", 1)),
                    root_id: "agent-sr-1".into(),
                    enabled: true,
                    last_run_at: None,
                    generation: 1,
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed watchers");

        let remove_by_id = v1::SetWatcherRequest {
            meta: cmd_meta(
                &root_live,
                v1::Target {
                    entity_id: Some(ids::WATCHER_PRS.into()),
                    ..live_target()
                },
                0,
            ),
            rule_ref: None,
            action: Some(v1::WatcherAction::Remove as i32),
        };
        let removed_id_receipt = daemon
            .submit(&root_live, remove_by_id.clone())
            .await
            .expect("root removes own watcher by id");
        assert_eq!(
            removed_id_receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );
        assert!(daemon.read(|s| s.get::<v1::Watcher>(ids::WATCHER_PRS).is_none()));
        assert_eq!(
            daemon.read(|s| s
                .internal
                .removed_watcher_missions
                .get(ids::WATCHER_PRS)
                .cloned()),
            Some(ids::MISSION_LIVE.to_owned())
        );

        let remove_by_rule = v1::SetWatcherRequest {
            meta: cmd_meta(&root_live, live_target(), 0),
            rule_ref: Some(v1::Ref {
                kind: "watch_rules".into(),
                id: "rule-live-custom".into(),
                ..Default::default()
            }),
            action: Some(v1::WatcherAction::Remove as i32),
        };
        let removed_rule_receipt = daemon
            .submit(&root_live, remove_by_rule.clone())
            .await
            .expect("root removes own watcher by rule_ref");
        assert_eq!(
            removed_rule_receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );
        assert!(daemon.read(|s| s.get::<v1::Watcher>("watcher-live-rule").is_none()));

        assert_eq!(
            daemon
                .submit(&root_live, remove_by_id.clone())
                .await
                .expect("identical SetWatcher(Remove) by id replays before restart"),
            removed_id_receipt
        );
        assert_eq!(
            daemon
                .submit(&root_live, remove_by_rule.clone())
                .await
                .expect("identical SetWatcher(Remove) by rule_ref replays before restart"),
            removed_rule_receipt
        );

        assert_eq!(
            daemon
                .submit(
                    &root_live,
                    v1::SetWatcherRequest {
                        meta: cmd_meta(
                            &root_live,
                            v1::Target {
                                entity_id: Some(ids::WATCHER_PRS.into()),
                                ..live_target()
                            },
                            0,
                        ),
                        rule_ref: None,
                        action: Some(v1::WatcherAction::Disable as i32),
                    },
                )
                .await
                .expect_err("SetWatcher(Disable) on removed watcher stays denied")
                .code(),
            tonic::Code::PermissionDenied
        );

        let search_target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_SEARCH.into()),
            ..Default::default()
        };
        let remove_search = v1::SetWatcherRequest {
            meta: cmd_meta(
                &root_search,
                v1::Target {
                    entity_id: Some("watcher-search".into()),
                    ..search_target.clone()
                },
                0,
            ),
            rule_ref: None,
            action: Some(v1::WatcherAction::Remove as i32),
        };
        let removed_search_receipt = daemon
            .submit(&root_search, remove_search.clone())
            .await
            .expect("search root removes own watcher");
        assert_eq!(
            removed_search_receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );

        assert_eq!(
            daemon
                .submit(
                    &root_live,
                    v1::SetWatcherRequest {
                        meta: cmd_meta(
                            &root_live,
                            v1::Target {
                                entity_id: Some("watcher-search".into()),
                                ..live_target()
                            },
                            0,
                        ),
                        rule_ref: None,
                        action: Some(v1::WatcherAction::Remove as i32),
                    },
                )
                .await
                .expect_err("root cannot remove foreign mission's deleted watcher by id")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &root_live,
                    v1::SetWatcherRequest {
                        meta: cmd_meta(&root_live, live_target(), 0),
                        rule_ref: Some(v1::Ref {
                            kind: "watch_rules".into(),
                            id: "rule-search-watcher".into(),
                            ..Default::default()
                        }),
                        action: Some(v1::WatcherAction::Remove as i32),
                    },
                )
                .await
                .expect_err("root cannot remove foreign mission's deleted watcher by rule_ref")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    &root_search,
                    v1::SetWatcherRequest {
                        meta: cmd_meta(
                            &root_search,
                            v1::Target {
                                entity_id: Some(ids::WATCHER_PRS.into()),
                                ..search_target
                            },
                            0,
                        ),
                        rule_ref: None,
                        action: Some(v1::WatcherAction::Remove as i32),
                    },
                )
                .await
                .expect_err("foreign root cannot remove Mission Live's deleted watcher")
                .code(),
            tonic::Code::PermissionDenied
        );

        daemon.shutdown();
        let daemon = open_seeded(&dir);

        assert_eq!(
            daemon
                .submit(&root_live, remove_by_id.clone())
                .await
                .expect("SetWatcher(Remove) by id replays after restart"),
            removed_id_receipt
        );
        assert_eq!(
            daemon
                .submit(&root_live, remove_by_rule.clone())
                .await
                .expect("SetWatcher(Remove) by rule_ref replays after restart"),
            removed_rule_receipt
        );
        assert_eq!(
            daemon
                .submit(&root_search, remove_search)
                .await
                .expect("search root SetWatcher(Remove) replays after restart"),
            removed_search_receipt
        );

        daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "UPDATE agent_tokens SET revoked = 1 WHERE token_id = 'tok-watch-root-live'",
                        [],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("revoke root_live token");

        assert_eq!(
            daemon
                .submit(&root_live, remove_by_id.clone())
                .await
                .expect_err("revoked token retry of SetWatcher(Remove) rejected before replay")
                .code(),
            tonic::Code::PermissionDenied
        );

        let svc = crate::server::AkortService::new(daemon.clone());
        let mut req = tonic::Request::new(remove_by_id);
        req.metadata_mut().insert(
            crate::server::CREDENTIAL_HEADER,
            MetadataValue::try_from(root_live_bearer.as_str()).expect("meta"),
        );
        assert_eq!(
            svc.set_watcher(req)
                .await
                .expect_err("revoked bearer gRPC retry of SetWatcher(Remove) rejected")
                .code(),
            tonic::Code::PermissionDenied
        );

        daemon.shutdown();
    }

    #[tokio::test]
    async fn agent_claim_is_unavailable_while_its_session_is_not_admitting() {
        use crate::harness::session_store::HandleState;
        let dir = TempDir::new("agent-admission");
        let daemon = open_seeded(&dir);
        let (actor, _) = auth_agent(
            &daemon,
            "tok-admission",
            ids::AGENT_COORDINATOR,
            "root",
            ids::MISSION_LIVE,
        )
        .await;
        let request = v1::StageBatchRequest {
            meta: cmd_meta(&actor, live_target(), 0),
            batch_id: akort_proto::new_request_id(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: crate::staging::digest(b"claim"),
            chunk: b"claim".to_vec(),
            final_chunk: true,
        };
        crate::scheduler::tests::put_session(&daemon, ids::AGENT_COORDINATOR, HandleState::Warm)
            .await;
        let committed = daemon
            .submit(&actor, request.clone())
            .await
            .expect("warm session admits the original request");
        assert_eq!(
            committed.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "{committed:?}"
        );
        for state in [
            HandleState::Hibernating,
            HandleState::Resuming,
            HandleState::RecoveryHold,
        ] {
            crate::scheduler::tests::put_session(&daemon, ids::AGENT_COORDINATOR, state).await;
            let status = daemon
                .submit(&actor, request.clone())
                .await
                .expect_err("held session rejects the retry before replay");
            assert_eq!(status.code(), tonic::Code::Unavailable, "{state:?}");
        }
        crate::scheduler::tests::put_session(&daemon, ids::AGENT_COORDINATOR, HandleState::Warm)
            .await;
        let replayed = daemon
            .submit(&actor, request)
            .await
            .expect("retry after warm replays");
        assert_eq!(replayed, committed);
        daemon.shutdown();
    }

    #[tokio::test]
    async fn update_role_is_owner_only_and_only_narrows_builtin_tools() {
        use crate::harness::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride, read_role_config};
        let dir = TempDir::new("update-role");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            entity_id: Some("implementer".into()),
            ..Default::default()
        };
        let update = |config_ref: v1::Ref| v1::UpdateRoleRequest {
            meta: cmd_meta(&owner, target.clone(), 0),
            config_ref: Some(config_ref),
        };
        let stage = |cfg: &RoleConfigOverride| {
            stage_for_actor(
                &daemon,
                &owner,
                target.clone(),
                v1::StagePurpose::Config,
                serde_json::to_vec(cfg).expect("json"),
            )
        };

        let widen = stage(&RoleConfigOverride {
            allowed_builtin_tools: Some(vec!["plan_compact".into()]),
            ..Default::default()
        })
        .await;
        let rejected = daemon
            .submit(&owner, update(widen))
            .await
            .expect("widening is rejected through the receipt");
        assert_eq!(
            rejected.phase,
            Some(v1::ReceiptPhase::Rejected as i32),
            "{rejected:?}"
        );
        assert_eq!(
            rejected.issue.and_then(|i| i.code),
            Some(v1::IssueCode::PermissionDenied as i32)
        );
        assert!(
            read_role_config(&daemon, "implementer")
                .await
                .expect("read")
                .is_none(),
            "{ROLE_CONFIG_META_PREFIX} row must not be written by a rejected override"
        );

        let narrow_cfg = RoleConfigOverride {
            allowed_builtin_tools: Some(vec!["plan_read".into()]),
            ..Default::default()
        };
        let narrow = stage(&narrow_cfg).await;
        let receipt = daemon
            .submit(&owner, update(narrow.clone()))
            .await
            .expect("owner narrows allowed_builtin_tools");
        assert_eq!(
            receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "{receipt:?}"
        );
        assert_eq!(
            read_role_config(&daemon, "implementer")
                .await
                .expect("read"),
            Some(narrow_cfg)
        );

        let (agent, _) = auth_agent(
            &daemon,
            "tok-update-role",
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
        )
        .await;
        let denied = daemon
            .submit(&agent, update(narrow))
            .await
            .expect_err("agent actor cannot update roles");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        daemon.shutdown();
    }

    #[test]
    fn canonical_browser_read_scope_binds_one_node_selector() {
        let mut agreeing = v1::Target {
            mission_id: Some(String::new()),
            node_id: Some(ids::NODE_MAP_VIEW.into()),
            ..Default::default()
        };
        assert_eq!(
            canonical_browser_read_scope(&mut agreeing).expect("node_id only"),
            ReadScope::Browser {
                mission_id: None,
                node_id: Some(ids::NODE_MAP_VIEW.into()),
            }
        );
        assert_eq!(agreeing.entity_id.as_deref(), Some(ids::NODE_MAP_VIEW));
        let mut conflicting = v1::Target {
            node_id: Some(ids::NODE_MAP_VIEW.into()),
            entity_id: Some(ids::NODE_ROUTE_REPLAY.into()),
            ..Default::default()
        };
        assert_eq!(
            canonical_browser_read_scope(&mut conflicting)
                .expect_err("node_id vs entity_id")
                .code(),
            tonic::Code::InvalidArgument
        );
    }

    #[tokio::test]
    async fn wave4_reads_bind_scope_to_the_normalized_selector() {
        let dir = TempDir::new("wave4-read-selectors");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let (agent, _) = auth_agent(
            &daemon,
            "tok-wave4-selectors",
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
        )
        .await;
        let gate_target = |mission: &str, node: Option<&str>, entity: Option<&str>| v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(mission.into()),
            node_id: node.map(Into::into),
            entity_id: entity.map(Into::into),
            ..Default::default()
        };

        for actor in [&owner, &agent] {
            let disagree = gate_target(
                ids::MISSION_LIVE,
                Some(ids::NODE_MAP_VIEW),
                Some(ids::NODE_ROUTE_REPLAY),
            );
            assert_eq!(
                daemon
                    .read_design_gate(actor, disagree)
                    .await
                    .expect_err("design gate node_id vs entity_id")
                    .code(),
                tonic::Code::InvalidArgument
            );
            let grants = v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some(ids::THREAD_COORDINATOR.into()),
                        entity_id: Some(ids::THREAD_MAP_VIEW.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            };
            assert_eq!(
                daemon
                    .read_thread_read_grants(actor, grants)
                    .await
                    .expect_err("grants thread_id vs entity_id")
                    .code(),
                tonic::Code::InvalidArgument
            );
            let tabs = v1::ListTabBindingsRequest {
                window: Some(v1::Window {
                    target: Some(gate_target(
                        ids::MISSION_LIVE,
                        Some(ids::NODE_MAP_VIEW),
                        Some(ids::NODE_ROUTE_REPLAY),
                    )),
                    ..Default::default()
                }),
            };
            assert_eq!(
                daemon
                    .read_tab_bindings(actor, tabs)
                    .await
                    .expect_err("tab bindings node_id vs entity_id")
                    .code(),
                tonic::Code::InvalidArgument
            );
        }

        let foreign_mission = gate_target(ids::MISSION_SEARCH, None, Some(ids::NODE_MAP_VIEW));
        assert_eq!(
            daemon
                .read_design_gate(&agent, foreign_mission.clone())
                .await
                .expect_err("agent cannot authorize a foreign mission")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .read_design_gate(&owner, foreign_mission)
                .await
                .expect_err("node outside the named mission")
                .code(),
            tonic::Code::FailedPrecondition,
            "get_design_gate rejects a node outside target.mission_id as Rejected(NotFound)"
        );
        assert_eq!(
            daemon
                .read_design_gate(
                    &agent,
                    gate_target(ids::MISSION_LIVE, Some(ids::NODE_MAP_VIEW), None)
                )
                .await
                .expect_err("node_id-only selector is refused like get_design_gate")
                .code(),
            tonic::Code::InvalidArgument
        );
        let canonical = gate_target(
            ids::MISSION_LIVE,
            Some(ids::NODE_MAP_VIEW),
            Some(ids::NODE_MAP_VIEW),
        );
        let gate = daemon
            .read_design_gate(&agent, canonical)
            .await
            .expect("agreeing selector reads the same node it authorized");
        let resolved = gate.target.expect("gate target");
        assert_eq!(resolved.node_id.as_deref(), Some(ids::NODE_MAP_VIEW));
        assert_eq!(resolved.entity_id.as_deref(), Some(ids::NODE_MAP_VIEW));

        daemon.shutdown();
    }

    #[tokio::test]
    async fn updater_and_bridge_token_rpcs_are_owner_only() {
        let dir = TempDir::new("updater-ipc-seam");
        let daemon = open_seeded(&dir);
        let device = Actor::device("principal-owner", ids::DEVICE_PHONE);
        let (agent, _) = auth_agent(
            &daemon,
            "tok-updater-seam",
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
        )
        .await;
        let target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        };

        for non_owner in [&device, &agent] {
            let meta = || cmd_meta(non_owner, target.clone(), 0);
            assert_eq!(
                daemon
                    .read_update_status(
                        non_owner,
                        v1::GetUpdateStatusRequest {
                            target: Some(target.clone()),
                        },
                    )
                    .await
                    .expect_err("non-owner GetUpdateStatus")
                    .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                daemon
                    .submit(
                        non_owner,
                        v1::CheckForUpdateRequest {
                            meta: meta(),
                            manifest_url: None,
                        },
                    )
                    .await
                    .expect_err("non-owner CheckForUpdate")
                    .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                daemon
                    .submit(
                        non_owner,
                        v1::StageUpdateRequest {
                            meta: meta(),
                            version: "1.0.1".into(),
                        },
                    )
                    .await
                    .expect_err("non-owner StageUpdate")
                    .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                daemon
                    .submit(
                        non_owner,
                        v1::ApplyUpdateRequest {
                            meta: meta(),
                            version: "1.0.1".into(),
                            apply_target: None,
                            drain_mode: None,
                            grace_secs: None,
                        },
                    )
                    .await
                    .expect_err("non-owner ApplyUpdate")
                    .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                daemon
                    .submit(
                        non_owner,
                        v1::CancelUpdateRequest {
                            meta: meta(),
                            version: Some("1.0.1".into()),
                        },
                    )
                    .await
                    .expect_err("non-owner CancelUpdate")
                    .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                daemon
                    .submit(
                        non_owner,
                        v1::SetUpdatePolicyRequest {
                            meta: meta(),
                            policy: Some(v1::UpdatePolicy::default()),
                        },
                    )
                    .await
                    .expect_err("non-owner SetUpdatePolicy")
                    .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                daemon
                    .mint_bridge_token(
                        non_owner,
                        v1::MintBridgeTokenRequest {
                            meta: meta(),
                            profile_id: "default".into(),
                            ttl_secs: None,
                        },
                    )
                    .await
                    .expect_err("non-owner MintBridgeToken")
                    .code(),
                tonic::Code::PermissionDenied
            );
            assert_eq!(
                daemon
                    .submit(
                        non_owner,
                        v1::RevokeBridgeTokenRequest {
                            meta: meta(),
                            token_id: "tok-1".into(),
                        },
                    )
                    .await
                    .expect_err("non-owner RevokeBridgeToken")
                    .code(),
                tonic::Code::PermissionDenied
            );
        }
        daemon.shutdown();
    }

    #[tokio::test]
    async fn bridge_tokens_mint_owner_only_and_authenticate_only_over_local_ipc() {
        let dir = TempDir::new("bridge-auth");
        let clock = Arc::new(ManualClock::new(at(10, 50)));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(clock.clone())
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let owner = Actor::owner();
        let target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        };
        let request = v1::MintBridgeTokenRequest {
            meta: cmd_meta(&owner, target.clone(), 0),
            profile_id: "default".into(),
            ttl_secs: Some(60),
        };
        let minted = daemon
            .mint_bridge_token(&owner, request.clone())
            .await
            .expect("owner mints");
        assert!(!minted.token_id.is_empty());
        let token_path = crate::ipc::bridge_token_path(&dir.0);
        assert_eq!(minted.token_path, token_path.display().to_string());
        let expires_at = minted.expires_at.expect("expiry");
        assert_eq!(expires_at.seconds, at(10, 50).timestamp() + 60);
        let replayed = daemon
            .mint_bridge_token(&owner, request)
            .await
            .expect("replay");
        assert_eq!(replayed.token_id, minted.token_id);
        assert_eq!(replayed.expires_at, Some(expires_at));
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .filter(|name| name.starts_with(".bridge.token.pending."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let bearer = std::fs::read_to_string(&token_path).expect("bridge.token");
        assert!(bearer.starts_with(authz::BRIDGE_TOKEN_PREFIX));

        let auth = |peer, device: Option<&str>, bearer: &str| {
            let bearer = bearer.to_owned();
            let device = device.map(str::to_owned);
            let daemon = daemon.clone();
            async move {
                daemon
                    .authenticate_request(None, device.as_deref(), Some(&bearer), peer)
                    .await
            }
        };
        let actor = auth(PeerTransport::UnixSocket, None, &bearer)
            .await
            .expect("bridge over UDS");
        assert_eq!(actor, Actor::bridge(&minted.token_id, "default"));
        let expected_device = authz::bridge_device_id(&minted.token_id);
        auth(PeerTransport::UnixSocket, Some(&expected_device), &bearer)
            .await
            .expect("matching device header");
        let code = |r: Result<Actor, Status>| r.expect_err("refused").code();
        for peer in [
            PeerTransport::LoopbackTcp,
            PeerTransport::RemoteTcp,
            PeerTransport::InProcess,
        ] {
            assert_eq!(
                code(auth(peer, None, &bearer).await),
                tonic::Code::PermissionDenied,
                "{peer:?}"
            );
        }
        assert_eq!(
            code(daemon.authenticate(None, None, Some(&bearer), true)),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            code(auth(PeerTransport::UnixSocket, Some("desktop-local"), &bearer).await),
            tonic::Code::Unauthenticated
        );
        let forged = format!(
            "{}{}:{}",
            authz::BRIDGE_TOKEN_PREFIX,
            minted.token_id,
            "0".repeat(64)
        );
        assert_eq!(
            code(auth(PeerTransport::UnixSocket, None, &forged).await),
            tonic::Code::Unauthenticated
        );
        let bridge_mint = v1::MintBridgeTokenRequest {
            meta: cmd_meta(&actor, target.clone(), 0),
            profile_id: "default".into(),
            ttl_secs: None,
        };
        assert_eq!(
            daemon
                .mint_bridge_token(&actor, bridge_mint)
                .await
                .expect_err("a bridge cannot mint")
                .code(),
            tonic::Code::PermissionDenied
        );

        clock.advance(chrono::Duration::seconds(60));
        assert_eq!(
            code(auth(PeerTransport::UnixSocket, None, &bearer).await),
            tonic::Code::Unauthenticated,
            "expired"
        );
        assert_eq!(
            daemon
                .verify_actor_active(&actor)
                .await
                .expect_err("expired actor")
                .code(),
            tonic::Code::Unauthenticated
        );
        daemon
            .submit(
                &owner,
                v1::RevokeBridgeTokenRequest {
                    meta: cmd_meta(&owner, target, 0),
                    token_id: minted.token_id.clone(),
                },
            )
            .await
            .expect("owner revokes");
        assert_eq!(
            code(auth(PeerTransport::UnixSocket, None, &bearer).await),
            tonic::Code::PermissionDenied,
            "revoked"
        );
        assert_eq!(
            daemon
                .verify_actor_active(&actor)
                .await
                .expect_err("revoked actor")
                .code(),
            tonic::Code::PermissionDenied
        );
        daemon.shutdown();
    }

    fn mint_request(owner: &Actor, profile_id: &str) -> v1::MintBridgeTokenRequest {
        v1::MintBridgeTokenRequest {
            meta: cmd_meta(owner, live_env_target(), 0),
            profile_id: profile_id.into(),
            ttl_secs: Some(60),
        }
    }

    fn live_env_target() -> v1::Target {
        v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        }
    }

    fn pending_bridge_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .filter(|name| name.starts_with(".bridge.token.pending."))
            .collect()
    }

    /// Simulates a crash after the mint committed but before its pending secret was renamed.
    fn strand_bridge_token(dir: &Path, token_id: &str) -> String {
        let token_path = crate::ipc::bridge_token_path(dir);
        let bearer = std::fs::read_to_string(&token_path).expect("bridge.token");
        std::fs::rename(
            &token_path,
            dir.join(format!(".bridge.token.pending.{token_id}")),
        )
        .expect("strand");
        bearer
    }

    #[tokio::test]
    async fn bridge_actor_reaches_only_browser_service_entry_points() {
        let dir = TempDir::new("bridge-entry-points");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let minted = daemon
            .mint_bridge_token(&owner, mint_request(&owner, "default"))
            .await
            .expect("mint");
        let bridge = Actor::bridge(&minted.token_id, "default");
        let denied = |result: Result<(), Status>| result.expect_err("bridge refused").code();
        let gate = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_LIVE.into()),
            entity_id: Some(ids::NODE_MAP_VIEW.into()),
            ..Default::default()
        };
        assert_eq!(
            denied(daemon.read_design_gate(&bridge, gate).await.map(drop)),
            tonic::Code::PermissionDenied
        );
        let receipt = v1::ReceiptQuery {
            environment_id: daemon.environment_id().into(),
            device_id: bridge.device.clone(),
            client_request_id: akort_proto::new_request_id(),
        };
        assert_eq!(
            denied(daemon.get_receipt(&bridge, receipt).await.map(drop)),
            tonic::Code::PermissionDenied
        );
        daemon
            .read_tab_bindings(&bridge, v1::ListTabBindingsRequest::default())
            .await
            .expect("bridge lists tab bindings");
        let tool = daemon
            .invoke_browser_tool(&bridge, v1::BrowserToolRequest::default())
            .await
            .expect_err("empty tool call");
        assert_eq!(tool.code(), tonic::Code::InvalidArgument, "{tool:?}");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn bridge_expiry_and_revocation_are_checked_inside_the_transaction() {
        let dir = TempDir::new("bridge-tx-expiry");
        let clock = Arc::new(ManualClock::new(at(10, 50)));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(clock.clone())
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let owner = Actor::owner();
        let minted = daemon
            .mint_bridge_token(&owner, mint_request(&owner, "default"))
            .await
            .expect("mint");
        let bridge = Actor::bridge(&minted.token_id, "default");
        let in_tx = |now_ms: i64| {
            let state = daemon.store.state.clone();
            let actor = bridge.clone();
            daemon.store.read_sql(move |conn| {
                Ok(authz::verify_actor_active_in_tx_at(
                    conn,
                    &state.read(),
                    &actor,
                    now_ms,
                ))
            })
        };
        assert!(in_tx(clock.now().timestamp_millis()).await.unwrap().is_ok());

        clock.advance(chrono::Duration::seconds(61));
        let expired = in_tx(clock.now().timestamp_millis()).await.unwrap();
        assert_eq!(
            expired.expect_err("expired").code(),
            tonic::Code::Unauthenticated
        );
        let read = daemon
            .read_tab_bindings(&bridge, v1::ListTabBindingsRequest::default())
            .await
            .expect_err("expired read");
        assert_eq!(read.code(), tonic::Code::Unauthenticated, "{read:?}");
        let bind = daemon
            .submit(
                &bridge,
                v1::BindTabRequest {
                    meta: cmd_meta(&bridge, live_env_target(), 0),
                    ..Default::default()
                },
            )
            .await
            .expect_err("expired bind");
        assert_eq!(bind.code(), tonic::Code::Unauthenticated, "{bind:?}");

        daemon
            .submit(
                &owner,
                v1::RevokeBridgeTokenRequest {
                    meta: cmd_meta(&owner, live_env_target(), 0),
                    token_id: minted.token_id.clone(),
                },
            )
            .await
            .expect("revoke");
        let revoked = in_tx(clock.now().timestamp_millis()).await.unwrap();
        assert_eq!(
            revoked.expect_err("revoked").code(),
            tonic::Code::PermissionDenied
        );
        let read = daemon
            .read_tab_bindings(&bridge, v1::ListTabBindingsRequest::default())
            .await
            .expect_err("revoked read");
        assert_eq!(read.code(), tonic::Code::PermissionDenied, "{read:?}");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_rejected_mint_promotes_the_stranded_active_bridge_token() {
        let dir = TempDir::new("bridge-mint-recover");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let minted = daemon
            .mint_bridge_token(&owner, mint_request(&owner, "default"))
            .await
            .expect("mint");
        let bearer = strand_bridge_token(&dir.0, &minted.token_id);
        let _ = daemon
            .mint_bridge_token(&owner, mint_request(&owner, "bad:profile"))
            .await;
        assert_eq!(
            std::fs::read_to_string(crate::ipc::bridge_token_path(&dir.0)).expect("promoted"),
            bearer
        );
        assert!(pending_bridge_files(&dir.0).is_empty());
        daemon.shutdown();
    }

    #[tokio::test]
    async fn open_promotes_a_bridge_token_stranded_by_a_crash() {
        let dir = TempDir::new("bridge-boot-recover");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let minted = daemon
            .mint_bridge_token(&owner, mint_request(&owner, "default"))
            .await
            .expect("mint");
        let bearer = strand_bridge_token(&dir.0, &minted.token_id);
        daemon.shutdown();
        drop(daemon);
        let reopened = open_seeded(&dir);
        assert_eq!(
            std::fs::read_to_string(crate::ipc::bridge_token_path(&dir.0)).expect("promoted"),
            bearer
        );
        assert!(pending_bridge_files(&dir.0).is_empty());
        reopened.shutdown();
    }

    /// Parks the writer thread (without holding the state lock) until the returned sender fires.
    async fn park_writer(
        daemon: &Arc<AkortDaemon>,
    ) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
        let daemon = daemon.clone();
        let parked = tokio::spawn(async move {
            daemon
                .store
                .run(move |_writer| {
                    let _ = parked_tx.send(());
                    let _ = release_rx.recv();
                })
                .await
                .expect("parked writer job");
        });
        parked_rx.await.expect("writer parked");
        (release_tx, parked)
    }

    fn arm_enqueue_probe(daemon: &AkortDaemon) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *daemon.enqueue_probe.lock() = Some(tx);
        rx
    }

    #[tokio::test]
    async fn a_cancelled_mint_holds_the_mint_lock_until_its_queued_commit_reconciles() {
        let dir = TempDir::new("bridge-mint-cancel");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let token_path = crate::ipc::bridge_token_path(&dir.0);
        let (release, parked) = park_writer(&daemon).await;
        let queued = arm_enqueue_probe(&daemon);
        let first_request = mint_request(&owner, "default");
        let first = tokio::spawn({
            let (daemon, owner, request) = (daemon.clone(), owner.clone(), first_request.clone());
            async move { daemon.mint_bridge_token(&owner, request).await }
        });
        queued
            .await
            .expect("mint #1 queued behind the parked writer");
        let pending = pending_bridge_files(&dir.0);
        assert_eq!(pending.len(), 1, "{pending:?}");
        let staged = std::fs::read_to_string(dir.0.join(&pending[0])).expect("staged secret");
        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());
        assert!(
            daemon.bridge_mint.try_lock().is_err(),
            "the queued mint #1 job still owns the mint lock after its caller is gone"
        );

        let metaless = v1::MintBridgeTokenRequest {
            meta: None,
            ..mint_request(&owner, "default")
        };
        let mut second = std::pin::pin!(daemon.mint_bridge_token(&owner, metaless));
        let first_poll = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(second.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(
            first_poll,
            "mint #2 must block on the mint lock before validating"
        );
        assert_eq!(pending_bridge_files(&dir.0), pending);
        assert!(!token_path.exists());

        release.send(()).expect("release writer");
        parked.await.expect("parked job");
        let rejected = second.await;
        assert!(rejected.is_err(), "{rejected:?}");
        assert_eq!(
            std::fs::read_to_string(&token_path).expect("mint #1 promoted"),
            staged
        );
        assert!(pending_bridge_files(&dir.0).is_empty());

        let replayed = daemon
            .mint_bridge_token(&owner, first_request)
            .await
            .expect("replay mint #1");
        assert!(staged.starts_with(&format!(
            "{}{}:",
            authz::BRIDGE_TOKEN_PREFIX,
            replayed.token_id
        )));
        assert_eq!(std::fs::read_to_string(&token_path).unwrap(), staged);
        let actor = daemon
            .authenticate_request(None, None, Some(&staged), PeerTransport::UnixSocket)
            .await
            .expect("mint #1 secret is usable");
        assert_eq!(actor, Actor::bridge(&replayed.token_id, "default"));
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_bridge_token_expiring_while_queued_for_the_writer_is_refused_in_the_transaction() {
        let dir = TempDir::new("bridge-queued-expiry");
        let clock = Arc::new(ManualClock::new(at(10, 50)));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(clock.clone())
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let owner = Actor::owner();
        let minted = daemon
            .mint_bridge_token(&owner, mint_request(&owner, "default"))
            .await
            .expect("mint");
        let bridge = Actor::bridge(&minted.token_id, "default");
        daemon
            .verify_actor_active(&bridge)
            .await
            .expect("live when submitted");
        let (release, parked) = park_writer(&daemon).await;
        let queued = arm_enqueue_probe(&daemon);
        let bind = tokio::spawn({
            let (daemon, bridge) = (daemon.clone(), bridge.clone());
            async move {
                daemon
                    .submit(
                        &bridge,
                        v1::BindTabRequest {
                            meta: cmd_meta(&bridge, live_env_target(), 0),
                            ..Default::default()
                        },
                    )
                    .await
            }
        });
        queued.await.expect("bind queued behind the parked writer");
        clock.advance(chrono::Duration::seconds(61));
        release.send(()).expect("release writer");
        parked.await.expect("parked job");
        let refused = bind
            .await
            .expect("bind task")
            .expect_err("expired in the writer");
        assert_eq!(refused.code(), tonic::Code::Unauthenticated, "{refused:?}");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_historical_mint_replay_keeps_the_newer_active_bridge_token() {
        let dir = TempDir::new("bridge-mint-replay");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let first_request = mint_request(&owner, "default");
        let first = daemon
            .mint_bridge_token(&owner, first_request.clone())
            .await
            .expect("first mint");
        let second = daemon
            .mint_bridge_token(&owner, mint_request(&owner, "default"))
            .await
            .expect("second mint");
        assert_ne!(first.token_id, second.token_id);
        let token_path = crate::ipc::bridge_token_path(&dir.0);
        let active = std::fs::read_to_string(&token_path).expect("bridge.token");
        assert!(active.contains(&second.token_id));
        let replayed = daemon
            .mint_bridge_token(&owner, first_request)
            .await
            .expect("historical replay");
        assert_eq!(replayed.token_id, first.token_id);
        assert_eq!(replayed.expires_at, first.expires_at);
        assert_eq!(std::fs::read_to_string(&token_path).unwrap(), active);
        assert!(pending_bridge_files(&dir.0).is_empty());
        daemon.shutdown();
    }

    fn update_lock_state(dir: &Path) -> crate::updater::activate::UpdateLockState {
        crate::updater::activate::UpdateLockState {
            schema_version: crate::updater::activate::UPDATE_LOCK_SCHEMA_VERSION,
            update_id: "upd-race".into(),
            from_version: "1.0.0".into(),
            to_version: "2.0.0".into(),
            pid: std::process::id(),
            started_at_ms: 0,
            activation_committed: false,
            phase: Default::default(),
            preflight_pid: None,
            pre_update_db_path: dir.join("pre"),
            pre_update_db_sha256: None,
            pre_update_schema_version: None,
            current_binary_path: dir.join("akortd"),
            prev_binary_path: dir.join("akortd.prev"),
            candidate_binary_path: dir.join("candidate"),
            binary_swapped: false,
            prev_binary_sha256: None,
            db_restored: false,
            binary_restored: false,
            handoff_path: dir.join("handoff"),
            handoff_sha256: None,
            last_error: None,
        }
    }

    #[test]
    fn an_activation_that_starts_while_an_open_waits_for_akortd_lock_wins() {
        let dir = TempDir::new("open-race");
        crate::ipc::open_verified_state_dir(&dir.0).expect("state dir");
        let mut racing = None;
        let refused = lock_state_dir_for_open(&dir.0, |state_dir| {
            let lock = acquire_state_lock(state_dir)?;
            racing = Some(crate::updater::activate::acquire_update_lock(
                state_dir,
                update_lock_state(state_dir),
            )?);
            Ok(lock)
        })
        .expect_err("the post-lock check refuses");
        assert!(
            refused
                .to_string()
                .contains("update activation is in progress"),
            "{refused}"
        );
        assert!(
            acquire_state_lock(&dir.0).is_ok(),
            "the refused open released akortd.lock"
        );
        drop(racing);
        let interrupted = AkortDaemon::open(DaemonConfig::new(&dir.0))
            .err()
            .expect("an unrecovered rollback refuses the open");
        assert!(
            interrupted.to_string().contains("must be rolled back"),
            "{interrupted}"
        );
    }

    #[tokio::test]
    async fn the_desktop_attach_probe_and_resume_all_fail_closed_during_an_update() {
        let dir = TempDir::new("attach-fence");
        let daemon = open_seeded(&dir);
        let owner = Actor::owner();
        let listed = daemon
            .list_environments(&owner, v1::ListEnvironmentsRequest::default())
            .await
            .expect("an idle daemon lists environments");
        assert!(!listed.rows.is_empty());

        daemon.set_draining_for_update(true);
        for refused in [
            daemon
                .list_environments(&owner, v1::ListEnvironmentsRequest::default())
                .await
                .map(drop),
            daemon
                .resume_all(&owner, v1::ResumeAllRequest::default())
                .await
                .map(drop),
        ] {
            let refused = refused.expect_err("draining refuses");
            assert_eq!(refused.code(), tonic::Code::Unavailable);
            assert_eq!(refused.message(), DRAINING_FOR_UPDATE);
        }
        daemon
            .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
            .await
            .expect("update status stays readable while draining");
        daemon.set_draining_for_update(false);

        let guard =
            crate::updater::activate::acquire_update_lock(&dir.0, update_lock_state(&dir.0))
                .expect("activation holds the update lock");
        let locked = daemon
            .list_environments(&owner, v1::ListEnvironmentsRequest::default())
            .await
            .expect_err("a held update lock refuses the attach");
        assert_eq!(locked.code(), tonic::Code::Unavailable);
        guard.clear().expect("clear");
        daemon
            .list_environments(&owner, v1::ListEnvironmentsRequest::default())
            .await
            .expect("attach works again once the activation is gone");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_command_admitted_before_the_drain_cannot_commit_after_it() {
        let dir = TempDir::new("drain-in-writer");
        let daemon = open_seeded(&dir);
        let (release, parked) = park_writer(&daemon).await;
        let queued = arm_enqueue_probe(&daemon);
        let submitted = tokio::spawn({
            let (daemon, owner) = (daemon.clone(), Actor::owner());
            async move {
                let request = mint_request(&owner, "default");
                daemon.submit(&owner, request).await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(30), queued)
            .await
            .expect("bounded")
            .expect("the command passed the early drain check and queued");
        daemon.set_draining_for_update(true);
        release.send(()).expect("release writer");
        parked.await.expect("parked job");
        let refused = submitted
            .await
            .expect("join")
            .expect_err("the writer re-checks the drain");
        assert_eq!(refused.code(), tonic::Code::Unavailable);
        assert_eq!(refused.message(), DRAINING_FOR_UPDATE);
        daemon.shutdown();
    }

    #[tokio::test]
    async fn an_update_resumes_only_sessions_it_found_live_and_drained() {
        use crate::harness::session_store::HandleState;
        use crate::harness::session_store::test_support::{handle, key, seed};
        let dir = TempDir::new("resume-candidates");
        let daemon = open_seeded(&dir);
        let warm = key("agent-warm", "claude", "a");
        let parked_before = key("agent-parked", "claude", "b");
        let hosted = key("agent-hosted", "codex", "c");
        let lost = key("agent-lost", "claude", "d");
        seed(&daemon, handle(&warm, HandleState::Warm)).await;
        seed(&daemon, handle(&parked_before, HandleState::Hibernated)).await;
        seed(&daemon, handle(&lost, HandleState::Warm)).await;
        let mut host = handle(&hosted, HandleState::Warm);
        host.control_channel_uri = Some("unix:///host.sock".into());
        host.session_bind_token = Some("bind-1".into());
        seed(&daemon, host).await;

        let before: Vec<String> = daemon
            .collect_active_resume_entries()
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.agent_id)
            .collect();
        assert_eq!(before, ["agent-hosted", "agent-lost", "agent-warm"]);

        let candidates = daemon.collect_update_resume_candidates().await.unwrap();
        assert_eq!(candidates.per_session, [lost.clone(), warm.clone()]);
        assert_eq!(candidates.hosted, std::slice::from_ref(&hosted));
        let mut drained = handle(&warm, HandleState::Hibernated);
        drained.session_gen = 2;
        seed(&daemon, drained).await;
        seed(&daemon, handle(&lost, HandleState::RecoveryHold)).await;

        let entries = daemon
            .resume_entries_after_drain(&candidates)
            .await
            .unwrap();
        let summary: Vec<_> = entries
            .iter()
            .map(|entry| {
                (
                    entry.agent_id.as_str(),
                    entry.hibernated,
                    entry.session_bind_token.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("agent-hosted", false, Some("bind-1")),
                ("agent-warm", true, None),
            ],
            "a session hibernated before the update and one the drain lost are never resumed"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn the_drain_waits_for_running_turns_until_its_deadline() {
        use crate::harness::session_store::test_support::seed_agent;
        let dir = TempDir::new("drain-turns");
        let daemon = open_seeded(&dir);
        seed_agent(&daemon, "agent-busy", v1::AgentState::Running).await;
        let agents: std::collections::BTreeSet<String> = ["agent-busy".to_owned()].into();
        assert!(
            !daemon
                .wait_turns_settled(
                    &agents,
                    tokio::time::Instant::now() + std::time::Duration::from_millis(50)
                )
                .await,
            "a running turn outlives a short grace"
        );
        let settled = tokio::spawn({
            let (daemon, agents) = (daemon.clone(), agents.clone());
            async move {
                daemon
                    .wait_turns_settled(
                        &agents,
                        tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                    )
                    .await
            }
        });
        seed_agent(&daemon, "agent-busy", v1::AgentState::Waiting).await;
        assert!(
            settled.await.expect("join"),
            "the settled turn's commit wakes the drain"
        );
        daemon.shutdown();
    }
}
