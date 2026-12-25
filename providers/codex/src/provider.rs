//! What Codex is: its login files, its sign-in and how its runtime is built.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_containment::exec_path::is_executable_file;
use akort_daemon_containment::process::ProcessHost;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFile, LoginFiles, LoginLayout, SideFile,
};
use akort_daemon_kernel::login_shape::{LoginShape, NestedShape};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_daemon_kernel::session::{PoolError, SessionBinding, SessionKey};
use akort_proto::upstream_identity::{LoginKeys, UpstreamIdentity};
use akort_proto::v1::CapabilitySupport::Supported as S;
use akort_providers::Observed;
use akort_providers::pool::{RuntimeAdapter, TerminateOutcome};
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, IdentityExtractor, Lifecycle, Provider,
    ProviderSettings, ProviderUnavailable, RuntimeWiring,
};

use crate::{CodexAppServer, CodexConfig, ENV_CODEX_HOME, retire_unverified_binding_for_owner};

#[path = "identity.rs"]
mod identity;

const LOGIN_FILE: &str = "auth.json";

pub static META: ProviderMeta = ProviderMeta {
    harness_key: "codex",
    account_key: "codex",
    label: "Codex",
    account_label: "Codex",
    subscription: Some("ChatGPT subscription"),
    terminal_command: Some("codex"),
    badge: ProviderBadge {
        letters: "Cx",
        fill: 0x11342C,
        edge: 0x1D5245,
        text: 0x6EE7B7,
    },
    family: AdapterFamily::NativeCli,
    turn_support: [S, S, S, S, S, S, S, S, S],
    turn_notes: &[(
        "low_memory",
        "Single shared codex app-server multiplexes concurrent threads in one process.",
    )],
    seals_agent_bearer: true,
    uncopyable_traces: &[],
};

static LAYOUT: LoginLayout = LoginLayout {
    folder: None,
    files: &[LoginFile {
        name: LOGIN_FILE,
        max_bytes: 1024 * 1024,
    }],
};

static CANDIDATES: [CandidateFolder; 1] = [CandidateFolder::Fixed(&[".codex"])];

const SHAPE: LoginShape = LoginShape {
    keys: &["OPENAI_API_KEY"],
    nested: Some(NestedShape {
        key: "tokens",
        keys: &["access_token", "refresh_token", "id_token"],
        all: true,
    }),
    missing: "codex auth.json lacks a non-empty OPENAI_API_KEY or complete OAuth tokens",
};

struct LoginAccount;

impl AuthImport for LoginAccount {
    fn layout(&self) -> &'static LoginLayout {
        &LAYOUT
    }

    fn candidates(&self) -> &'static [CandidateFolder] {
        &CANDIDATES
    }

    fn check(&self, files: &LoginFiles) -> Result<(), &'static str> {
        SHAPE.check(files.get(LOGIN_FILE).ok_or(SHAPE.missing)?)
    }
}

impl IdentityExtractor for LoginAccount {
    fn side_files(&self) -> &'static [SideFile] {
        &[]
    }

    /// Never a [`LoginConflict`]: there is only one file.
    fn identify(
        &self,
        files: &LoginFiles,
        _side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let keys = files.get(LOGIN_FILE).and_then(identity::login_keys);
        Ok(keys.map(LoginKeys::into_vec).unwrap_or_default())
    }
}

struct CliLogin {
    binary: PathBuf,
    search_path: Option<OsString>,
}

impl CliLogin {
    fn resolve(&self) -> Result<PathBuf, ProviderUnavailable> {
        let unavailable = |problem: String| {
            ProviderUnavailable(format!(
                "{problem}. Install Codex, or start akortd with --adapter-bin codex=/path/to/codex."
            ))
        };
        let shown = self.binary.display();
        if self.binary.components().count() != 1 || self.binary.is_absolute() {
            let binary = std::path::absolute(&self.binary)
                .map_err(|error| unavailable(format!("{shown} is not a usable path: {error}")))?;
            is_executable_file(&binary).map_err(unavailable)?;
            return Ok(binary);
        }
        let Some(search_path) = &self.search_path else {
            return Err(unavailable(format!(
                "akortd has no PATH to look for \"{shown}\" on"
            )));
        };
        let name = match self.binary.extension() {
            None => self.binary.with_extension(std::env::consts::EXE_EXTENSION),
            Some(_) => self.binary.clone(),
        };
        // The sign-in runs in another folder, where a relative entry would mean something else.
        std::env::split_paths(search_path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(&name))
            .find(|candidate| is_executable_file(candidate).is_ok())
            .ok_or_else(|| {
                unavailable(format!(
                    "No executable \"{shown}\" is on the PATH of akortd"
                ))
            })
    }
}

impl BrowserLogin for CliLogin {
    fn command(&self, _home: &Path) -> Result<LocalLoginCommand, ProviderUnavailable> {
        Ok(LocalLoginCommand {
            binary: self.resolve()?,
            args: vec!["login".into()],
        })
    }

    fn available(&self) -> Result<(), ProviderUnavailable> {
        self.resolve().map(drop)
    }
}

struct UnverifiedHosts;

impl Lifecycle for UnverifiedHosts {
    fn retire_for_owner<'a>(
        &'a self,
        host: &'a dyn ProcessHost,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
        external_session_id: &'a str,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(retire_unverified_binding_for_owner(
            host,
            key,
            binding,
            external_session_id,
        ))
    }
}

pub struct CodexProvider {
    config: CodexConfig,
    login: CliLogin,
}

impl CodexProvider {
    pub fn new(settings: &ProviderSettings) -> Self {
        let mut config = CodexConfig {
            daemon_state_dir: settings.state_dir.clone(),
            containment: settings.containment.clone(),
            mcp_bridge: settings.mcp_bridge.clone(),
            egress_proxy: settings.egress_proxy,
            bridge_path: settings.bridge_path.clone(),
            shim_binary: settings.shim_binary.clone(),
            ..CodexConfig::default()
        };
        match &settings.state_dir {
            Some(state_dir) => config.state_dir = state_dir.join("codex"),
            None => tracing::warn!(
                provider = META.harness_key,
                state_dir = %config.state_dir.display(),
                "provider_state_dir_missing: using the default state folder"
            ),
        }
        if let Some(binary) = settings.binaries.get(META.harness_key) {
            config.binary = binary.clone();
        }
        let login = CliLogin {
            binary: config.binary.clone(),
            search_path: settings.search_path.clone(),
        };
        Self { config, login }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> CodexAppServer {
        CodexAppServer::new(wiring.host.clone(), self.config.clone())
            .observed(wiring.observer.as_ref())
    }
}

impl Provider for CodexProvider {
    fn meta(&self) -> &ProviderMeta {
        &META
    }

    fn home(&self) -> HomeContract {
        HomeContract::Env(ENV_CODEX_HOME)
    }

    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(self.adapter(wiring))
    }

    fn auth_import(&self) -> Option<&dyn AuthImport> {
        Some(&LoginAccount)
    }

    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        Some(&LoginAccount)
    }

    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        Some(&self.login)
    }

    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        None
    }

    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        Some(&UnverifiedHosts)
    }
}

#[cfg(test)]
mod tests {
    use akort_daemon_containment::containment::ContainmentPolicy;
    use akort_daemon_containment::process::ProcfsHost;
    use akort_daemon_kernel::test_support::TempDir;
    use akort_daemon_kernel::usage::{CommandSample, UsageSample};
    use akort_daemon_routing::routing::accounts::{LocalLoginConfig, home_env};
    use akort_daemon_routing::routing::local_import::{
        MAX_CREDENTIAL_FILE_BYTES, provider_credential_allowlist, validate_provider_auth_json,
    };
    use akort_providers::descriptor::{descriptor, low_memory_reason};
    use akort_providers::pool::TurnObserver;
    use akort_providers::registry::ProviderRegistry;
    use akort_providers::shim::McpBridge;

    use super::*;

    struct Silent;

    impl TurnObserver for Silent {
        fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(
            &'a self,
            _agent_id: &'a str,
            _path: &'a str,
            _changed_loc: u64,
        ) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
            Box::pin(async {})
        }
    }

    fn settings() -> ProviderSettings {
        ProviderSettings {
            state_dir: Some(PathBuf::from("/state")),
            mcp_bridge: Some(McpBridge {
                command: "bridge".into(),
                args: vec!["--stdio".into()],
            }),
            bridge_path: Some(PathBuf::from("/bin/bridge")),
            shim_binary: Some(PathBuf::from("/bin/shim")),
            containment: ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
            egress_proxy: true,
            binaries: [
                ("opencode".to_owned(), PathBuf::from("/bin/other")),
                ("codex".to_owned(), PathBuf::from("/bin/own")),
            ]
            .into(),
            ..ProviderSettings::default()
        }
    }

    fn files(login: &[u8]) -> LoginFiles {
        LoginFiles::new(vec![(LOGIN_FILE, login.to_vec().into())])
    }

    #[test]
    fn meta_matches_the_descriptor_table() {
        let row = descriptor(META.harness_key);
        assert_eq!(row.adapter_key, META.harness_key);
        assert_eq!(row.label, META.label);
        assert_eq!(row.family, META.family);
        assert_eq!(row.capabilities, META.turn_support);
        assert_eq!(
            META.turn_notes,
            [("low_memory", low_memory_reason(META.harness_key))]
        );
    }

    #[test]
    fn the_registry_derives_the_account_hooks() {
        let provider = CodexProvider::new(&ProviderSettings::default());
        let registry = ProviderRegistry::from_providers(vec![Arc::new(provider)]).unwrap();
        let entry = registry.catalog().by_account("codex").unwrap();
        assert!(entry.capabilities.auth_import());
        assert!(entry.capabilities.identity());
        assert!(entry.capabilities.browser_login());
        assert!(entry.capabilities.isolated_home());
        assert!(!entry.capabilities.endpoint());
        assert_eq!(
            entry.home,
            HomeContract::Env(home_env(META.account_key).unwrap())
        );
        let provider = registry.by_harness("codex").unwrap();
        assert!(provider.lifecycle().is_some());
    }

    #[test]
    fn the_layout_is_the_old_allowlist() {
        let names: Vec<_> = LAYOUT.files.iter().map(|file| file.name).collect();
        assert_eq!(
            provider_credential_allowlist(META.account_key),
            Some(&names[..])
        );
        assert_eq!(LAYOUT.files[0].max_bytes, MAX_CREDENTIAL_FILE_BYTES);
        assert_eq!(LAYOUT.folder, None);
    }

    #[test]
    fn the_login_check_equals_the_old_one() {
        let mut verdicts = [0; 2];
        for login in identity::tests::logins() {
            let verdict = LoginAccount.check(&files(&login));
            assert_eq!(
                verdict,
                validate_provider_auth_json(META.account_key, &login),
                "{}",
                String::from_utf8_lossy(&login)
            );
            verdicts[usize::from(verdict.is_ok())] += 1;
        }
        assert!(verdicts.iter().all(|&count| count > 3), "{verdicts:?}");
        let empty = LoginFiles::new(Vec::new());
        assert_eq!(LoginAccount.check(&empty), Err(SHAPE.missing));
        assert_eq!(LoginAccount.identify(&empty, None), Ok(Vec::new()));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_owner_retires_one_exact_binding_of_an_old_host() {
        use crate::test_support as ts;

        let root = ts::short_root();
        let instance = root.0.join("old");
        let mut old = ts::LegacyHost::spawn();
        ts::write_legacy_record(&instance, old.pid(), None);
        let binding = SessionBinding {
            resume_attempt_id: "attempt".into(),
            session_gen: 1,
            session_bind_token: "bind".into(),
            control_channel_uri: Some(ts::channel_uri(&ts::legacy_socket(&instance))),
        };
        ts::write_binding_record(&instance, &binding, "thread");
        old.0.kill().unwrap();
        old.reap();

        let provider = CodexProvider::new(&settings());
        let retire = async |account: &str, thread: &str| {
            let key = akort_daemon_kernel::test_support::key("a1", "codex", account);
            let lifecycle = provider.lifecycle().unwrap();
            lifecycle
                .retire_for_owner(&ProcfsHost, &key, &binding, thread)
                .await
        };
        for (account, thread) in [("other", "thread"), ("acct", "other")] {
            let refused = retire(account, thread).await;
            assert!(
                matches!(refused, Err(PoolError::BindingMismatch(_))),
                "{refused:?}"
            );
        }
        let retired = retire("acct", "thread").await;
        assert!(
            matches!(retired, Ok(TerminateOutcome::NotRunning)),
            "{retired:?}"
        );
    }

    #[test]
    fn settings_reach_the_launch_config() {
        let CodexProvider { config, login } = CodexProvider::new(&settings());
        assert_eq!(config.binary, PathBuf::from("/bin/own"));
        assert_eq!(login.binary, config.binary);
        assert_eq!(config.state_dir, PathBuf::from("/state/codex"));
        assert_eq!(config.daemon_state_dir, Some(PathBuf::from("/state")));
        assert_eq!(config.mcp_bridge, settings().mcp_bridge);
        assert_eq!(config.bridge_path, Some(PathBuf::from("/bin/bridge")));
        assert_eq!(config.shim_binary, Some(PathBuf::from("/bin/shim")));
        assert!(config.containment.allow_uncontained_local_workers);
        assert!(config.egress_proxy);
    }

    #[test]
    fn default_settings_keep_the_default_binary() {
        let config = CodexProvider::new(&ProviderSettings::default()).config;
        assert_eq!(config.binary, CodexConfig::default().binary);
        assert_eq!(config.state_dir, CodexConfig::default().state_dir);
    }

    #[test]
    fn runtime_answers_to_the_harness_key_and_keeps_the_observer() {
        let provider = CodexProvider::new(&settings());
        let mut wiring = RuntimeWiring {
            host: Arc::new(ProcfsHost),
            observer: None,
            endpoints: None,
        };
        assert!(provider.adapter(&wiring).observer().is_none());
        wiring.observer = Some(Arc::new(Silent));
        assert!(provider.adapter(&wiring).observer().is_some());
        let runtime = provider.runtime(&wiring);
        assert_eq!(runtime.adapter_key(), META.harness_key);
        assert_eq!(runtime.seals_agent_bearer(), META.seals_agent_bearer);
    }

    #[cfg(unix)]
    fn put(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_sign_in_runs_the_first_executable_on_the_path() {
        let dir = TempDir::new("codex-login");
        let [plain, first, second] = ["plain", "first", "second"].map(|name| dir.0.join(name));
        put(&plain.join("codex"), 0o600);
        put(&first.join("codex"), 0o700);
        put(&second.join("codex"), 0o700);
        let provider = CodexProvider::new(&ProviderSettings {
            search_path: Some(std::env::join_paths([&plain, &first, &second]).unwrap()),
            ..ProviderSettings::default()
        });
        let login = provider.browser_login().unwrap();
        assert!(login.available().is_ok());
        let command = login.command(&dir.0).unwrap();
        assert_eq!(command.binary, first.join("codex"));
        let old = &LocalLoginConfig::cli_defaults().commands[META.account_key];
        assert_eq!(command.args, old.args);
        assert_eq!(
            META.terminal_command.map(PathBuf::from).as_ref(),
            Some(&old.binary)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_explicit_binary_wins_and_a_broken_one_is_never_replaced() {
        let dir = TempDir::new("codex-login");
        let (on_path, own) = (dir.0.join("bin/codex"), dir.0.join("own"));
        put(&on_path, 0o700);
        put(&own, 0o700);
        let provider = CodexProvider::new(&ProviderSettings {
            search_path: Some(dir.0.join("bin").into()),
            binaries: [("codex".to_owned(), own.clone())].into(),
            ..ProviderSettings::default()
        });
        let login = provider.browser_login().unwrap();
        assert_eq!(login.command(&dir.0).unwrap().binary, own);
        put(&own, 0o600);
        let refused = login.available().unwrap_err().to_string();
        assert!(refused.contains("is not executable"), "{refused}");
        assert_eq!(login.command(&dir.0).unwrap_err().to_string(), refused);
    }

    #[test]
    fn a_missing_binary_is_reported_with_what_to_do() {
        let dir = TempDir::new("codex-login");
        for search_path in [None, Some(dir.0.clone().into()), Some("relative".into())] {
            let provider = CodexProvider::new(&ProviderSettings {
                search_path,
                ..ProviderSettings::default()
            });
            let refused = provider.browser_login().unwrap().available().unwrap_err();
            let refused = refused.to_string();
            assert!(refused.contains("Install Codex"), "{refused}");
            assert!(refused.contains("--adapter-bin codex="), "{refused}");
        }
    }
}
