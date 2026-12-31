use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_containment::resources::Resources;
use akort_daemon_kernel::mesh::PeerDaemons;
use akort_daemon_mission::mission;
use akort_daemon_routing::routing::provider_port::{AccountProviders, NoAccountProviders};

use super::{
    DEFAULT_IDLE_HIBERNATE_SECS, DEFAULT_RAM_HIGH_WATERMARK_PCT, DEFAULT_RAM_LOW_WATERMARK_PCT,
    DaemonInstance,
};
use crate::clock::{Clock, SystemClock};
use crate::design::preview::DesignPreviewConfig;
pub use crate::identity::PeerTransport;
use crate::storage::WriterFailureHook;
use crate::{fixture, mesh, plan_engine};
use std::time::Duration;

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
    pub account_providers: Arc<dyn AccountProviders>,
    /// Where the login scan looks; `None` scans nothing, so a test never reaches the real home.
    pub user_home: Option<PathBuf>,
    pub verify: plan_engine::verify::VerifyConfig,
    pub maintenance_interval: std::time::Duration,
    /// The OS process this daemon runs in; tests name another to model a daemon in a separate process.
    pub process: Option<DaemonInstance>,
    pub mesh_clock: Arc<dyn mesh::BootClock>,
    pub credentials: mesh::credentials::CredentialConfig,
    /// Pattern A work dirs (quarantine, WIP, mirrors); must sit outside `state_dir`.
    pub mesh_work_root: Option<PathBuf>,
    pub workspaces: Option<Arc<akort_daemon_mission::harness::workspace::WorkspaceResolver>>,
    pub design_preview: DesignPreviewConfig,
    pub peer_daemons: PeerDaemons,
    /// Runs on the writer thread, once, if the writer fails while the daemon is open.
    pub writer_failure_hook: Option<WriterFailureHook>,
    pub resources: Option<Arc<Resources>>,
}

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
            account_providers: Arc::new(NoAccountProviders),
            user_home: None,
            verify: plan_engine::verify::VerifyConfig::default(),
            maintenance_interval: DEFAULT_MAINTENANCE_INTERVAL,
            process: None,
            mesh_clock: Arc::new(mesh::clock::SystemBootClock),
            credentials: Default::default(),
            mesh_work_root: None,
            workspaces: None,
            design_preview: DesignPreviewConfig::default(),
            peer_daemons: PeerDaemons::default(),
            writer_failure_hook: None,
            resources: None,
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

    pub fn with_account_providers(mut self, providers: Arc<dyn AccountProviders>) -> Self {
        self.account_providers = providers;
        self
    }

    pub fn with_user_home(mut self, home: Option<PathBuf>) -> Self {
        self.user_home = home;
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
        workspaces: Arc<akort_daemon_mission::harness::workspace::WorkspaceResolver>,
    ) -> Self {
        self.workspaces = Some(workspaces);
        self
    }

    pub fn with_design_preview(mut self, config: DesignPreviewConfig) -> Self {
        self.design_preview = config;
        self
    }

    pub fn with_peer_daemons(mut self, mode: PeerDaemons) -> Self {
        self.peer_daemons = mode;
        self
    }

    pub fn with_writer_failure_hook(mut self, hook: WriterFailureHook) -> Self {
        self.writer_failure_hook = Some(hook);
        self
    }

    pub fn with_resources(mut self, resources: Arc<Resources>) -> Self {
        self.resources = Some(resources);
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

/// Default `DaemonConfig.maintenance_interval`.
pub const DEFAULT_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(600);
