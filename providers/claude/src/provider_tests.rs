use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::usage::{CommandSample, UsageSample};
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
fn meta_keeps_its_published_values() {
    assert_eq!((META.harness_key, META.account_key), ("claude", "claude"));
    assert_eq!(META.label, "Claude");
    assert_eq!(META.family, AdapterFamily::NativeCli);
    assert_eq!(META.turn_support, [S, S, S, S, S, S, S, S, U]);
    assert_eq!(
        META.turn_notes,
        [(
            "low_memory",
            "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process."
        )]
    );
    assert!(META.seals_agent_bearer);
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
    assert!(entry.capabilities.endpoint());
    let rules = EndpointRules {
        accepts_stored_key: false,
        custom: false,
        cliproxy: true,
    };
    assert_eq!(entry.endpoint, Some(rules));
    assert_eq!(entry.home, HomeContract::Env("CLAUDE_CONFIG_DIR"));
    let provider = registry.by_harness("claude").unwrap();
    assert!(provider.lifecycle().is_none());
}

#[test]
fn the_declared_proxy_rule_agrees_with_routing() {
    let provider = ClaudeProvider::new(&ProviderSettings::default());
    let rules = provider.endpoint().map(EndpointProvider::rules).unwrap();
    let routed = akort_accounts::runs_through_cliproxy(META.account_key);
    assert_eq!(rules.cliproxy, routed);
}

#[test]
fn the_layout_is_one_private_login_file() {
    let names: Vec<_> = LAYOUT.files.iter().map(|file| file.name).collect();
    assert_eq!(names, [".credentials.json"]);
    assert_eq!(LAYOUT.files[0].max_bytes, 1024 * 1024);
    assert!(LAYOUT.folder.is_empty());
}

#[test]
fn the_login_check_keeps_its_verdicts() {
    let mut verdicts = BTreeMap::<_, Vec<usize>>::new();
    for (index, login) in identity::tests::logins().enumerate() {
        let verdict = LoginAccount
            .check(&files(login))
            .err()
            .unwrap_or("accepted");
        verdicts.entry(verdict).or_default().push(index);
    }
    let expected = [
        (
            "accepted",
            vec![
                0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 18, 20, 21,
            ],
        ),
        (
            "claude credentials lack a non-empty OAuth token or API key",
            vec![4, 16, 17, 19, 22, 24, 27, 34],
        ),
        ("credential file contains trailing data", vec![23]),
        (
            "credential file must be a valid JSON object",
            vec![25, 26, 28, 29, 30, 31, 32, 33],
        ),
    ];
    assert_eq!(verdicts, expected.into());
    let empty = LoginFiles::new(Vec::new());
    assert_eq!(LoginAccount.check(&empty), Err(SHAPE.missing));
    assert_eq!(LoginAccount.identify(&empty, None), Ok(Vec::new()));
}

#[test]
fn the_account_file_is_inside_the_folder_and_beside_a_default_one() {
    for (folder, expected) in [
        (
            "/home/me/.claude",
            &["/home/me/.claude/.claude.json", "/home/me/.claude.json"][..],
        ),
        (
            "/home/me/.claude-work",
            &["/home/me/.claude-work/.claude.json"],
        ),
        ("/srv/.claude/work", &["/srv/.claude/work/.claude.json"]),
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
        assert!(paths.iter().eq(expected.iter().map(Path::new)), "{paths:?}");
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
    let ClaudeProvider {
        config,
        login,
        models,
    } = ClaudeProvider::new(&settings());
    assert_eq!(config.binary, PathBuf::from("/bin/own"));
    assert_eq!(login.binary, config.binary);
    assert_eq!(models.cli.binary, config.binary);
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
        permissions: Arc::new(akort_providers::permission::FakeBroker),
    };
    assert!(provider.adapter(&wiring).observer().is_none());
    wiring.observer = Some(Arc::new(Silent));
    assert!(provider.adapter(&wiring).observer().is_some());
    let runtime = provider.runtime(&wiring);
    assert_eq!(runtime.adapter_key(), META.harness_key);
    assert_eq!(runtime.seals_agent_bearer(), META.seals_agent_bearer);
}

#[test]
fn the_sign_in_keeps_the_old_command_and_honours_the_adapter_binary() {
    let own = std::env::current_exe().unwrap();
    let provider = ClaudeProvider::new(&ProviderSettings {
        binaries: [("claude".to_owned(), own.clone())].into(),
        ..ProviderSettings::default()
    });
    let login = provider.browser_login().unwrap();
    assert!(login.available().is_ok());
    let command = login.command(&own).unwrap();
    assert_eq!(command.binary, own);
    assert_eq!(command.args, ["auth", "login"]);
    assert_eq!(META.terminal_command, Some("claude"));
}

#[test]
fn a_missing_binary_is_reported_with_what_to_do() {
    let refused = |search_path| {
        let provider = ClaudeProvider::new(&ProviderSettings {
            search_path,
            ..ProviderSettings::default()
        });
        let refused = provider.browser_login().unwrap().available();
        refused.unwrap_err().to_string()
    };
    let advice = "Install Claude Code, or start akortd with --adapter-bin claude=/path/to/claude.";
    assert_eq!(
        refused(None),
        format!("akortd has no PATH to look for \"claude\" on. {advice}")
    );
    assert_eq!(
        refused(Some("relative".into())),
        format!("No executable \"claude\" is on the PATH of akortd. {advice}")
    );
}
