use std::collections::BTreeMap;
use std::path::PathBuf;

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_containment::process::ProcfsHost;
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
fn meta_keeps_its_published_values() {
    assert_eq!((META.harness_key, META.account_key), ("codex", "codex"));
    assert_eq!(META.label, "Codex");
    assert_eq!(META.family, AdapterFamily::NativeCli);
    assert_eq!(META.turn_support, [S, S, S, S, S, S, S, S, S]);
    assert_eq!(
        META.turn_notes,
        [(
            "low_memory",
            "Single shared codex app-server multiplexes concurrent threads in one process."
        )]
    );
    assert!(META.seals_agent_bearer);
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
    assert_eq!(entry.home, HomeContract::Env("CODEX_HOME"));
    let provider = registry.by_harness("codex").unwrap();
    assert!(provider.lifecycle().is_some());
}

#[test]
fn the_layout_is_one_private_login_file() {
    let names: Vec<_> = LAYOUT.files.iter().map(|file| file.name).collect();
    assert_eq!(names, ["auth.json"]);
    assert_eq!(LAYOUT.files[0].max_bytes, 1024 * 1024);
    assert!(LAYOUT.folder.is_empty());
}

#[test]
fn the_login_check_keeps_its_verdicts() {
    let mut verdicts = BTreeMap::<_, Vec<usize>>::new();
    for (index, login) in identity::tests::logins().enumerate() {
        let verdict = LoginAccount
            .check(&files(&login))
            .err()
            .unwrap_or("accepted");
        verdicts.entry(verdict).or_default().push(index);
    }
    let expected = [
        (
            "accepted",
            [0, 3, 4, 5, 6, 12].into_iter().chain(24..46).collect(),
        ),
        (
            "codex auth.json lacks a non-empty OPENAI_API_KEY or complete OAuth tokens",
            vec![1, 2, 7, 8, 9, 10, 11, 13, 17],
        ),
        ("credential file contains trailing data", vec![14]),
        (
            "credential file must be a valid JSON object",
            vec![15, 16, 18, 19, 20, 21, 22, 23],
        ),
    ];
    assert_eq!(verdicts, expected.into());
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
    let CodexProvider {
        config,
        login,
        models,
    } = CodexProvider::new(&settings());
    assert_eq!(config.binary, PathBuf::from("/bin/own"));
    assert_eq!(login.binary, config.binary);
    assert_eq!(models.cli.binary, config.binary);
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

#[test]
fn the_sign_in_keeps_the_old_command_and_honours_the_adapter_binary() {
    let own = std::env::current_exe().unwrap();
    let provider = CodexProvider::new(&ProviderSettings {
        binaries: [("codex".to_owned(), own.clone())].into(),
        ..ProviderSettings::default()
    });
    let login = provider.browser_login().unwrap();
    assert!(login.available().is_ok());
    let command = login.command(&own).unwrap();
    assert_eq!(command.binary, own);
    assert_eq!(command.args, ["login"]);
    assert_eq!(META.terminal_command, Some("codex"));
}

#[test]
fn a_missing_binary_is_reported_with_what_to_do() {
    let refused = |search_path| {
        let provider = CodexProvider::new(&ProviderSettings {
            search_path,
            ..ProviderSettings::default()
        });
        let refused = provider.browser_login().unwrap().available();
        refused.unwrap_err().to_string()
    };
    let advice = "Install Codex, or start akortd with --adapter-bin codex=/path/to/codex.";
    assert_eq!(
        refused(None),
        format!("akortd has no PATH to look for \"codex\" on. {advice}")
    );
    assert_eq!(
        refused(Some("relative".into())),
        format!("No executable \"codex\" is on the PATH of akortd. {advice}")
    );
}
