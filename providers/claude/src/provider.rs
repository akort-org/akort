//! What Claude is: its login files, its sign-in and how its runtime is built.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_containment::exec_path::is_executable_file;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFile, LoginFiles, LoginLayout,
    SideFile, SidePlace,
};
use akort_daemon_kernel::login_shape::{LoginShape, NestedShape};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_proto::upstream_identity::{LoginKeys, UpstreamIdentity};
use akort_proto::v1::CapabilitySupport::{Supported as S, Unavailable as U};
use akort_providers::Observed;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, IdentityExtractor, Lifecycle, Provider,
    ProviderSettings, ProviderUnavailable, RuntimeWiring,
};

use crate::{ClaudeCli, ClaudeConfig, ENV_CLAUDE_CONFIG_DIR};

#[path = "identity.rs"]
mod identity;

const LOGIN_FILE: &str = ".credentials.json";

pub static META: ProviderMeta = ProviderMeta {
    harness_key: "claude",
    account_key: "claude",
    label: "Claude",
    account_label: "Claude",
    subscription: Some("Claude subscription"),
    terminal_command: Some("claude"),
    badge: ProviderBadge {
        letters: "Cl",
        fill: 0x2E2311,
        edge: 0x4D3A1B,
        text: 0xFCD34D,
    },
    family: AdapterFamily::NativeCli,
    turn_support: [S, S, S, S, S, S, S, S, U],
    turn_notes: &[(
        "low_memory",
        "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process.",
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

static CANDIDATES: [CandidateFolder; 1] = [CandidateFolder::Fixed(&[".claude"])];

/// The account file also holds the whole project history, hence its size.
static SIDE_FILES: [SideFile; 2] = [
    SideFile {
        place: SidePlace::InsideFolder,
        name: ".claude.json",
        max_bytes: 16 * 1024 * 1024,
    },
    SideFile {
        place: SidePlace::BesideFolderNamed(".claude"),
        name: ".claude.json",
        max_bytes: 16 * 1024 * 1024,
    },
];

const SHAPE: LoginShape = LoginShape {
    keys: &["accessToken", "apiKey"],
    nested: Some(NestedShape {
        key: "claudeAiOauth",
        keys: &["accessToken", "refreshToken"],
        all: false,
    }),
    missing: "claude credentials lack a non-empty OAuth token or API key",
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
        &SIDE_FILES
    }

    /// Never a [`LoginConflict`]: the side file is only a hint, ignored when it names someone else.
    fn identify(
        &self,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let keys = files
            .get(LOGIN_FILE)
            .and_then(|login| identity::login_keys(login, side));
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
                "{problem}. Install Claude Code, or start akortd with --adapter-bin claude=/path/to/claude."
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
            args: vec!["auth".into(), "login".into()],
        })
    }

    fn available(&self) -> Result<(), ProviderUnavailable> {
        self.resolve().map(drop)
    }
}

pub struct ClaudeProvider {
    config: ClaudeConfig,
    login: CliLogin,
}

impl ClaudeProvider {
    pub fn new(settings: &ProviderSettings) -> Self {
        let mut config = ClaudeConfig {
            state_dir: settings.state_dir.clone(),
            containment: settings.containment.clone(),
            mcp_bridge: settings.mcp_bridge.clone(),
            egress_proxy: settings.egress_proxy,
            bridge_path: settings.bridge_path.clone(),
            shim_binary: settings.shim_binary.clone(),
            ..ClaudeConfig::default()
        };
        if let Some(binary) = settings.binaries.get(META.harness_key) {
            config.binary = binary.clone();
        }
        let login = CliLogin {
            binary: config.binary.clone(),
            search_path: settings.search_path.clone(),
        };
        Self { config, login }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> ClaudeCli {
        ClaudeCli::new(wiring.host.clone(), self.config.clone()).observed(wiring.observer.as_ref())
    }
}

impl Provider for ClaudeProvider {
    fn meta(&self) -> &ProviderMeta {
        &META
    }

    fn home(&self) -> HomeContract {
        HomeContract::Env(ENV_CLAUDE_CONFIG_DIR)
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
        None
    }
}

#[cfg(test)]
mod tests {
    use akort_daemon_containment::containment::ContainmentPolicy;
    use akort_daemon_containment::process::ProcfsHost;
    use akort_daemon_kernel::Io;
    use akort_daemon_kernel::test_support::TempDir;
    use akort_daemon_kernel::usage::{CommandSample, UsageSample};
    use akort_daemon_routing::routing::accounts::{LocalLoginConfig, home_env};
    use akort_daemon_routing::routing::local_import::{
        MAX_CREDENTIAL_FILE_BYTES, provider_credential_allowlist, validate_provider_auth_json,
    };
    use akort_proto::upstream_identity::claude_account_files;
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
                ("claude".to_owned(), PathBuf::from("/bin/own")),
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
        let provider = ClaudeProvider::new(&ProviderSettings::default());
        let registry = ProviderRegistry::from_providers(vec![Arc::new(provider)]).unwrap();
        let entry = registry.catalog().by_account("claude").unwrap();
        assert!(entry.capabilities.auth_import());
        assert!(entry.capabilities.identity());
        assert!(entry.capabilities.browser_login());
        assert!(entry.capabilities.isolated_home());
        assert!(!entry.capabilities.endpoint());
        assert_eq!(
            entry.home,
            HomeContract::Env(home_env(META.account_key).unwrap())
        );
        let provider = registry.by_harness("claude").unwrap();
        assert!(provider.lifecycle().is_none());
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
        for login in identity::tests::LOGINS {
            let verdict = LoginAccount.check(&files(login));
            assert_eq!(
                verdict,
                validate_provider_auth_json(META.account_key, login),
                "{}",
                String::from_utf8_lossy(login)
            );
            verdicts[usize::from(verdict.is_ok())] += 1;
        }
        assert!(verdicts.iter().all(|&count| count > 3), "{verdicts:?}");
        let empty = LoginFiles::new(Vec::new());
        assert_eq!(LoginAccount.check(&empty), Err(SHAPE.missing));
        assert_eq!(LoginAccount.identify(&empty, None), Ok(Vec::new()));
    }

    #[test]
    fn the_side_files_are_the_old_account_files() {
        for folder in [
            "/home/me/.claude",
            "/home/me/.claude-work",
            "/srv/.claude/work",
        ] {
            let folder = Path::new(folder);
            let side = LoginAccount.side_files().iter();
            let paths: Vec<_> = side
                .filter_map(|side| match side.place {
                    SidePlace::InsideFolder => Some(folder.join(side.name)),
                    SidePlace::BesideFolderNamed(name) => {
                        (folder.file_name()? == name).then(|| folder.with_file_name(side.name))
                    }
                })
                .collect();
            assert_eq!(paths, claude_account_files(folder));
        }
    }

    #[test]
    fn an_account_file_left_by_someone_else_adds_nothing() {
        let own = files(br#"{"claudeAiOauth":{"emailAddress":"b@x.test","refreshToken":"r"}}"#);
        let keys = |side: Option<&[u8]>| LoginAccount.identify(&own, side).unwrap();
        let file = |email: &str| {
            format!(
                r#"{{"oauthAccount":{{"accountUuid":"0f6c1a52-93d1-4c7b-8e55-1b2c3d4e5f60","emailAddress":"{email}"}}}}"#
            )
        };
        assert_eq!(keys(None).len(), 2);
        assert_eq!(keys(Some(file("a@x.test").as_bytes())), keys(None));
        assert_eq!(keys(Some(file("B@x.test").as_bytes())).len(), 3);
    }

    #[test]
    fn settings_reach_the_launch_config() {
        let ClaudeProvider { config, login } = ClaudeProvider::new(&settings());
        assert_eq!(config.binary, PathBuf::from("/bin/own"));
        assert_eq!(login.binary, config.binary);
        assert_eq!(config.state_dir, Some(PathBuf::from("/state")));
        assert_eq!(config.mcp_bridge, settings().mcp_bridge);
        assert_eq!(config.bridge_path, Some(PathBuf::from("/bin/bridge")));
        assert_eq!(config.shim_binary, Some(PathBuf::from("/bin/shim")));
        assert!(config.containment.allow_uncontained_local_workers);
        assert!(config.egress_proxy);
    }

    #[test]
    fn default_settings_keep_the_default_binary() {
        let config = ClaudeProvider::new(&ProviderSettings::default()).config;
        assert_eq!(config.binary, ClaudeConfig::default().binary);
        assert_eq!(config.state_dir, ClaudeConfig::default().state_dir);
    }

    #[test]
    fn runtime_answers_to_the_harness_key_and_keeps_the_observer() {
        let provider = ClaudeProvider::new(&settings());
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
        let dir = TempDir::new("claude-login");
        let [plain, first, second] = ["plain", "first", "second"].map(|name| dir.0.join(name));
        put(&plain.join("claude"), 0o600);
        put(&first.join("claude"), 0o700);
        put(&second.join("claude"), 0o700);
        let provider = ClaudeProvider::new(&ProviderSettings {
            search_path: Some(std::env::join_paths([&plain, &first, &second]).unwrap()),
            ..ProviderSettings::default()
        });
        let login = provider.browser_login().unwrap();
        assert!(login.available().is_ok());
        let command = login.command(&dir.0).unwrap();
        assert_eq!(command.binary, first.join("claude"));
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
        let dir = TempDir::new("claude-login");
        let (on_path, own) = (dir.0.join("bin/claude"), dir.0.join("own"));
        put(&on_path, 0o700);
        put(&own, 0o700);
        let provider = ClaudeProvider::new(&ProviderSettings {
            search_path: Some(dir.0.join("bin").into()),
            binaries: [("claude".to_owned(), own.clone())].into(),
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
        let dir = TempDir::new("claude-login");
        for search_path in [None, Some(dir.0.clone().into()), Some("relative".into())] {
            let provider = ClaudeProvider::new(&ProviderSettings {
                search_path,
                ..ProviderSettings::default()
            });
            let refused = provider.browser_login().unwrap().available().unwrap_err();
            let refused = refused.to_string();
            assert!(refused.contains("Install Claude Code"), "{refused}");
            assert!(refused.contains("--adapter-bin claude="), "{refused}");
        }
    }
}
