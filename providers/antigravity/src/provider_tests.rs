use std::path::PathBuf;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::login_files::{CandidateFolder, LoginFiles};
use akort_providers::pool::{PoolError, ReattachRefused, SessionBinding, TerminateOutcome};
use akort_providers::registry::ProviderRegistry;
use akort_providers::shim::McpBridge;
use zeroize::Zeroizing;

use super::*;
use crate::login::{ACP_FILE, CANDIDATES, LAYOUT, OAUTH_FILE};
use crate::test_support::{ACCOUNT, OAUTH_LOGIN, World, has_bwrap, key, write_executable};

fn held() -> KeyringIsolation {
    KeyringIsolation::Unavailable("bubblewrap is missing".into())
}

fn isolated() -> KeyringIsolation {
    KeyringIsolation::Bwrap("/nonexistent/bwrap".into())
}

fn settings(world: &World) -> ProviderSettings {
    ProviderSettings {
        state_dir: Some(world.state_dir()),
        binaries: [("antigravity".to_owned(), world.agent(true))].into(),
        user_home: Some(world.user_home()),
        search_path: Some(world.bin().into_os_string()),
        ..ProviderSettings::default()
    }
}

fn wiring() -> RuntimeWiring {
    RuntimeWiring {
        host: Arc::new(ProcfsHost),
        observer: None,
        endpoints: None,
        permissions: Arc::new(akort_providers::permission::FakeBroker),
    }
}

fn files(named: &[(&'static str, &str)]) -> LoginFiles {
    let bytes = |body: &str| Zeroizing::new(body.as_bytes().to_vec());
    LoginFiles::new(
        named
            .iter()
            .map(|(name, body)| (*name, bytes(body)))
            .collect(),
    )
}

#[test]
fn meta_keeps_its_published_values() {
    assert_eq!(
        (META.harness_key, META.account_key),
        ("antigravity", "antigravity")
    );
    assert_eq!(META.label, "Antigravity");
    assert_eq!(META.family, AdapterFamily::NativeCli);
    assert_eq!(META.turn_support, [S, S, S, S, P, S, S, P, S]);
    assert_eq!(
        META.turn_notes,
        [(
            "low_memory",
            "Single shared ACP server per account multiplexes concurrent sessions."
        )]
    );
    assert!(META.seals_agent_bearer);
}

#[test]
fn the_runtime_asks_the_broker_it_was_wired_to() {
    let world = World::new();
    let provider = AntigravityProvider::new(&settings(&world), isolated());
    let wiring = wiring();
    let runtime = provider.adapter(&wiring);
    let asked = runtime.permissions().unwrap();
    assert!(Arc::ptr_eq(asked, &wiring.permissions));
}

#[test]
fn hooks_follow_the_keyring_proof() {
    for (keyring, isolated) in [(held(), false), (isolated(), true)] {
        let settings = ProviderSettings {
            state_dir: Some("/state".into()),
            ..ProviderSettings::default()
        };
        let provider = AntigravityProvider::new(&settings, keyring);
        assert_eq!(provider.held().is_none(), isolated);
        let runtime = provider.runtime(&wiring());
        assert_eq!(runtime.adapter_key(), META.harness_key);
        assert_eq!(runtime.seals_agent_bearer(), META.seals_agent_bearer);
        let registry = ProviderRegistry::from_providers(vec![Arc::new(provider)]).unwrap();
        let entry = registry.catalog().by_account("antigravity").unwrap();
        assert_eq!(entry.home, HomeContract::Argument("--gemini-dir"));
        assert_eq!(entry.capabilities.auth_import(), isolated);
        assert!(entry.capabilities.identity());
        assert!(entry.capabilities.isolated_home());
        assert_eq!(entry.capabilities.browser_login(), isolated);
        assert!(!entry.capabilities.endpoint());
        let provider = registry.by_harness("antigravity").unwrap();
        assert_eq!(provider.lifecycle().is_none(), isolated);
    }
}

#[test]
fn held_logins_are_still_mentioned_t3_profiles_included() {
    for candidate in LoginAccount.candidates() {
        let trace = META
            .uncopyable_traces
            .iter()
            .find(|trace| trace.folder == *candidate)
            .unwrap_or_else(|| panic!("{candidate:?} is not mentioned"));
        for file in LAYOUT.files {
            assert!(trace.files.contains(&file.name));
        }
    }
    assert!(CANDIDATES.contains(&CandidateFolder::EachChild {
        parent: &[".t3", "userdata", "providers", "antigravity"],
        max_children: 64,
        then: &["antigravity-acp"],
    }));
}

#[test]
fn an_import_needs_the_file_the_cli_reads() {
    let check = |named: &[_]| LoginAccount.check(&files(named));
    let acp = r#"{"token":{"refresh_token":"r"}}"#;
    let refresh_only = r#"{"token":{"refresh_token":"r"},"auth_method":"other"}"#;
    for oauth in [OAUTH_LOGIN, refresh_only] {
        assert_eq!(check(&[(OAUTH_FILE, oauth)]), Ok(()));
        assert_eq!(check(&[(OAUTH_FILE, oauth), (ACP_FILE, acp)]), Ok(()));
    }
    let alone = check(&[(ACP_FILE, acp)]).unwrap_err();
    assert!(alone.starts_with("acp_token.json alone"), "{alone}");
    for unknown in [&[][..], &[("auth.json", OAUTH_LOGIN)]] {
        assert!(check(unknown).unwrap_err().starts_with(OAUTH_FILE));
    }
    for body in [
        "",
        "{}",
        "sekret",
        r#"{"token":{"access_token":"sekret"}}"#,
        r#"{"token":{"access_token":"sekret"},"auth_method":" "}"#,
        r#"{"token":{"id_token":"sekret"},"auth_method":"consumer"}"#,
        r#"{"access_token":"sekret","auth_method":"consumer"}"#,
    ] {
        let refused = check(&[(OAUTH_FILE, body)]).unwrap_err();
        assert!(refused.starts_with(OAUTH_FILE), "{refused}");
        assert!(!refused.contains("sekret"));
    }
    let bad_acp = check(&[(OAUTH_FILE, OAUTH_LOGIN), (ACP_FILE, "{}")]).unwrap_err();
    assert!(bad_acp.starts_with(ACP_FILE), "{bad_acp}");
}

#[tokio::test]
async fn a_held_provider_refuses_before_anything_is_spawned() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let mut settings = settings(&world);
    let agent = world.agent(true);
    for name in ["antigravity", "agy"] {
        write_executable(
            &world.bin().join(name),
            &std::fs::read_to_string(&agent).unwrap(),
        );
    }
    for binaries in [settings.binaries.clone(), Default::default()] {
        settings.binaries = binaries;
        let provider = AntigravityProvider::new(&settings, held());
        let runtime = provider.runtime(&wiring());
        let refused = runtime.prepare(&key("a"), &world.spec()).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(reason)) if provider.held() == Some(reason)),
            "{refused:?}"
        );
    }
    assert!(!world.state_dir().join("acp-hosts").exists());
    for name in ["fake-agent.args", "antigravity.args", "agy.args"] {
        assert!(!world.bin().join(name).exists(), "{name} was started");
    }
}

#[tokio::test]
async fn an_isolated_provider_launches_on_the_account_home() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    let home = world.register(ACCOUNT).await;
    let mut provider = AntigravityProvider::detected(&settings(&world));
    provider.launch.desktop = world.desktop();
    let runtime = provider.runtime(&wiring());
    let prepared = runtime.prepare(&key("a"), &world.spec()).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    runtime
        .spawn(&key("a"), &world.spec(), &binding)
        .await
        .unwrap();
    let args = world.agent_args().unwrap();
    let home = home.to_str().unwrap();
    assert_eq!(
        args,
        [
            "acp",
            "--gemini-dir",
            home,
            "--app-data-dir",
            "antigravity-acp"
        ]
    );
}

#[tokio::test]
async fn a_held_provider_adopts_no_host_but_lets_the_owner_free_it() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    world.register(ACCOUNT).await;
    let first = world.managed(world.agent(true));
    let (binding, session) = world.start(&first, &key("a")).await.unwrap();
    drop(first);

    let provider = AntigravityProvider::new(&settings(&world), held());
    let runtime = provider.runtime(&wiring());
    let refused = runtime.reattach(&key("a"), &binding).await;
    assert!(matches!(refused, Err(ReattachRefused::Mismatch)));
    let usable = AntigravityProvider::new(&settings(&world), isolated());
    let runtime = usable.runtime(&wiring());
    let adopted = runtime.reattach(&key("a"), &binding).await;
    assert!(adopted.is_ok(), "the host itself is fine");

    assert!(usable.lifecycle().is_none(), "its hosts are in use");
    let hook = provider.lifecycle().unwrap();
    let freed = hook
        .retire_for_owner(&ProcfsHost, &key("a"), &binding, &session)
        .await
        .unwrap();
    assert_eq!(freed, TerminateOutcome::NotRunning);
}

#[test]
fn the_sign_in_is_the_isolated_launch_with_one_more_flag() {
    let world = World::new();
    let mut provider = AntigravityProvider::new(&settings(&world), isolated());
    provider.launch.desktop = world.desktop();
    let home = world.root.join("new-account");
    let login = provider.browser_login().unwrap();
    assert!(login.available().is_ok());
    let LoginStyle::PasteCode { url_hosts } = login.style() else {
        panic!("no pasted code");
    };
    assert_eq!(url_hosts, ["accounts.google.com"]);

    let command = login.command(&home).unwrap();
    assert_eq!(command.binary, PathBuf::from("/nonexistent/bwrap"));
    let (isolation, agent) = command
        .args
        .split_at(command.args.iter().position(|arg| arg == "--").unwrap());
    let run_user = world.run_user().display().to_string();
    assert!(
        isolation
            .windows(2)
            .any(|pair| pair == ["--tmpfs", &run_user])
    );
    assert!(isolation.contains(&"DBUS_SESSION_BUS_ADDRESS".to_owned()));
    assert_eq!(
        agent[1..],
        [
            world.agent(true).to_str().unwrap(),
            "acp",
            "--gemini-dir",
            home.to_str().unwrap(),
            "--app-data-dir",
            "antigravity-acp",
            "--login"
        ]
    );

    provider.launch.lookup = BinaryLookup::default();
    let missing = provider.available().unwrap_err().to_string();
    assert!(missing.starts_with("No Antigravity CLI found."));
    provider.launch.keyring = held();
    assert!(provider.browser_login().is_none());
    let refused = provider.available().unwrap_err().to_string();
    assert_eq!(provider.held(), Some(refused.as_str()));
    let refused = provider.command(&home).unwrap_err().to_string();
    assert_eq!(provider.held(), Some(refused.as_str()));
}

#[test]
fn a_sign_in_that_could_not_start_is_blocked_with_the_same_reason() {
    let world = World::new();
    let blocker = |change: &dyn Fn(&mut AntigravityProvider)| {
        let mut provider = AntigravityProvider::new(&settings(&world), isolated());
        provider.launch.desktop = world.desktop();
        change(&mut provider);
        let home = world.root.join("new-account");
        let failed = provider.command(&home).unwrap_err().to_string();
        assert_eq!(provider.available().unwrap_err().to_string(), failed);
        failed
    };
    let relative = blocker(&|p| p.launch.desktop.runtime_dir = Some("own".into()));
    assert!(relative.contains("not an absolute path"), "{relative}");
    let state = blocker(&|p| p.launch.desktop.runtime_dir = Some(world.state_dir()));
    assert!(state.contains("Akort's state folder"), "{state}");
    let binary = blocker(&|p| p.launch.desktop.runtime_dir = Some(world.bin()));
    assert!(binary.contains("the Antigravity CLI"), "{binary}");
    std::fs::write(world.user_home().join(".gemini"), "").unwrap();
    let live = blocker(&|_| {});
    assert!(live.contains("it is not a folder"), "{live}");
}

#[test]
fn settings_reach_the_launch() {
    let bridge = McpBridge {
        command: "bridge".into(),
        args: Vec::new(),
    };
    let settings = ProviderSettings {
        state_dir: Some("/state".into()),
        mcp_bridge: Some(bridge.clone()),
        binaries: [
            ("codex".to_owned(), PathBuf::from("/bin/other")),
            ("antigravity".to_owned(), PathBuf::from("/bin/own")),
        ]
        .into(),
        user_home: Some("/home/x".into()),
        search_path: Some("/bin".into()),
        ..ProviderSettings::default()
    };
    let AntigravityProvider { config, launch, .. } = AntigravityProvider::new(&settings, held());
    assert_eq!(config.state_dir, settings.state_dir);
    assert_eq!(config.mcp_bridge, Some(bridge));
    assert_eq!(launch.keyring, held());
    assert_eq!(
        launch.lookup,
        BinaryLookup {
            explicit: Some("/bin/own".into()),
            search_path: settings.search_path,
            user_home: settings.user_home,
        }
    );
}
