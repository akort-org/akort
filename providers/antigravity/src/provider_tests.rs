use std::path::PathBuf;

use akort_daemon_containment::process::ProcfsHost;
use akort_providers::pool::{PoolError, SessionBinding};
use akort_providers::registry::ProviderRegistry;
use akort_providers::shim::McpBridge;
use zeroize::Zeroizing;

use super::*;
use crate::test_support::{ACCOUNT, World, key, write_executable};

const HELD: &str = "Akort cannot yet keep Antigravity away from this computer's keyring, so it could run on another account's login.";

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
fn hooks_follow_the_keyring_proof() {
    for (keyring, import) in [
        (KeyringIsolation::Unproven, false),
        (KeyringIsolation::Proven, true),
    ] {
        let provider = AntigravityProvider::new(&ProviderSettings::default(), keyring);
        let runtime = provider.runtime(&wiring());
        assert_eq!(runtime.adapter_key(), META.harness_key);
        assert_eq!(runtime.seals_agent_bearer(), META.seals_agent_bearer);
        let registry = ProviderRegistry::from_providers(vec![Arc::new(provider)]).unwrap();
        let entry = registry.catalog().by_account("antigravity").unwrap();
        assert_eq!(entry.home, HomeContract::Argument("--gemini-dir"));
        assert_eq!(entry.capabilities.auth_import(), import);
        assert!(entry.capabilities.identity());
        assert!(entry.capabilities.isolated_home());
        assert!(!entry.capabilities.browser_login());
        assert!(!entry.capabilities.endpoint());
        let provider = registry.by_harness("antigravity").unwrap();
        assert!(provider.lifecycle().is_some());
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
fn every_present_file_must_be_usable() {
    let good = r#"{"token":{"refresh_token":"r"}}"#;
    let check = |named: &[_]| LoginAccount.check(&files(named));
    for body in [
        good,
        r#"{"access_token":"a"}"#,
        r#"{"token":7,"refresh_token":"r"}"#,
    ] {
        assert_eq!(check(&[(OAUTH_FILE, body)]), Ok(()));
        assert_eq!(check(&[(ACP_FILE, body)]), Ok(()));
        assert_eq!(check(&[(OAUTH_FILE, good), (ACP_FILE, body)]), Ok(()));
    }
    for body in [
        "",
        "{}",
        "sekret",
        r#"{"access_token":" "}"#,
        r#"{"token":{"id_token":"sekret"}}"#,
        r#"{"access_token":"sekret"} more"#,
    ] {
        for (bad, other) in [(OAUTH_FILE, ACP_FILE), (ACP_FILE, OAUTH_FILE)] {
            let refused = check(&[(other, good), (bad, body)]).unwrap_err();
            assert!(refused.starts_with(bad), "{refused}");
            assert!(!refused.contains("sekret"));
        }
    }
    assert!(check(&[]).is_err());
}

#[tokio::test]
async fn unproven_refuses_before_anything_is_spawned() {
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
        let provider = AntigravityProvider::new(&settings, KeyringIsolation::Unproven);
        let runtime = provider.runtime(&wiring());
        let refused = runtime.prepare(&key("a"), &world.spec()).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason == HELD),
            "{refused:?}"
        );
    }
    assert!(!world.state_dir().join("acp-hosts").exists());
    for name in ["fake-agent.args", "antigravity.args", "agy.args"] {
        assert!(!world.bin().join(name).exists(), "{name} was started");
    }
}

#[tokio::test]
async fn proven_launches_on_the_account_home() {
    let world = World::new();
    let home = world.register(ACCOUNT).await;
    let provider = AntigravityProvider::new(&settings(&world), KeyringIsolation::Proven);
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
    let AntigravityProvider { config, launch, .. } =
        AntigravityProvider::new(&settings, KeyringIsolation::Unproven);
    assert_eq!(config.state_dir, settings.state_dir);
    assert_eq!(config.mcp_bridge, Some(bridge));
    assert_eq!(launch.keyring, KeyringIsolation::Unproven);
    assert_eq!(
        launch.lookup,
        BinaryLookup {
            explicit: Some("/bin/own".into()),
            search_path: settings.search_path,
            user_home: settings.user_home,
        }
    );
}
