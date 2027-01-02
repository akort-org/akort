use std::path::PathBuf;

use akort_daemon_containment::containment::reaches_programs;
use akort_daemon_kernel::provider_catalog::HomeContract;
use akort_daemon_routing::routing::accounts::{harness_for_provider, provider_for_harness};

use akort_provider_antigravity::KeyringIsolation;

use super::test_support::FakeProvider;
use super::*;

fn no_files() -> LoginFiles {
    LoginFiles::new(Vec::new())
}

fn port(settings: &ProviderSettings) -> AccountPort {
    AccountPort(production(settings).unwrap())
}

#[test]
fn provider_keys_agree_with_the_stored_account_keys() {
    let registry = production(&ProviderSettings::default()).unwrap();
    let entries = registry.catalog().entries();
    let account_keys: Vec<_> = entries.iter().map(|entry| entry.meta.account_key).collect();
    assert_eq!(account_keys, ACCOUNT_PROVIDERS);
    for entry in entries {
        let (harness, account) = (entry.meta.harness_key, entry.meta.account_key);
        assert_eq!(provider_for_harness(harness), account);
        assert_eq!(harness_for_provider(account), harness);
    }
}

#[test]
fn no_provider_finds_its_home_in_akortds_environment() {
    let registry = production(&ProviderSettings::default()).unwrap();
    for entry in registry.catalog().entries() {
        if let HomeContract::Env(name) = entry.home {
            assert!(!reaches_programs(name), "{name}");
        }
    }
}

#[test]
fn every_provider_declares_a_cliproxy_exactly_when_its_agents_can_run_on_one() {
    let registry = production(&ProviderSettings::default()).unwrap();
    for entry in registry.catalog().entries() {
        let account = entry.meta.account_key;
        let declared = entry.endpoint.as_ref().is_some_and(|rules| rules.cliproxy);
        let runs = akort_accounts::runs_through_cliproxy(account);
        assert_eq!(declared, runs, "{account}");
    }
}

#[test]
fn an_adapter_binary_nobody_runs_fails_startup() {
    for key in ["local-v1", "nobody"] {
        let settings = ProviderSettings {
            binaries: [(key.to_owned(), PathBuf::from("/x"))].into(),
            ..ProviderSettings::default()
        };
        let error = production(&settings).err().expect("startup is refused");
        assert_eq!(
            error,
            ProviderWiringError::Build(ProviderBuildError::UnknownBinary(key.to_owned()))
        );
        assert!(error.to_string().contains("--adapter-bin"), "{error}");
    }
}

#[test]
fn an_import_folder_outside_the_live_home_guard_fails_startup() {
    const OUTSIDE: [CandidateFolder; 4] = [
        CandidateFolder::Fixed(&[".quill"]),
        CandidateFolder::Fixed(&[".claude-old"]),
        CandidateFolder::Fixed(&[".config"]),
        CandidateFolder::EachChild {
            parent: &[".t3", "userdata"],
            max_children: 4,
            then: &["providers"],
        },
    ];
    for candidate in OUTSIDE {
        let mut provider = FakeProvider::new("claude", "claude");
        provider.candidates = Some(Vec::leak(vec![candidate.clone()]));
        assert!(
            matches!(
                check_account_rules(&provider.registry()),
                Err(ProviderWiringError::UnguardedCandidate {
                    provider: "claude",
                    ..
                })
            ),
            "{candidate:?}"
        );
    }
}

#[test]
fn antigravity_import_folders_are_guarded_before_the_hook_opens() {
    let antigravity = AntigravityProvider::new(
        &ProviderSettings::default(),
        KeyringIsolation::Bwrap("/nonexistent/bwrap".into()),
    );
    assert!(antigravity.auth_import().is_some());
    let registry = ProviderRegistry::from_providers(vec![Arc::new(antigravity)]).unwrap();
    assert_eq!(check_account_rules(&registry), Ok(()));
}

#[test]
fn an_account_key_the_store_refuses_fails_startup() {
    let registry = FakeProvider::new("quill", "quill").registry();
    assert_eq!(
        check_account_rules(&registry),
        Err(ProviderWiringError::UnknownAccountKey {
            provider: "quill",
            account_key: "quill",
        })
    );
}

#[test]
fn without_a_path_every_cli_sign_in_names_what_is_missing() {
    let port = port(&ProviderSettings::default());
    for provider in ["claude", "codex", "opencode"] {
        let blocker = port.login_blocker(provider).expect("sign-in is refused");
        assert!(blocker.contains("akortd has no PATH"), "{blocker}");
        assert!(blocker.contains(&format!("--adapter-bin {provider}=")));
        assert_eq!(
            port.login_command(provider, Path::new("/nonexistent")),
            Some(Err(blocker))
        );
    }
}

#[test]
fn a_long_blocker_is_cut_between_characters() {
    let long = Some(format!("a{}", "é".repeat(MAX_BLOCKER_BYTES)));
    let mut signs_in = FakeProvider::new("claude", "claude");
    signs_in.blocker = long.clone();
    let mut held = FakeProvider::new("claude", "claude");
    held.held = long;
    for provider in [signs_in, held] {
        let port = AccountPort(provider.registry());
        let blocker = port.login_blocker("claude").unwrap();
        assert_eq!(blocker.len(), MAX_BLOCKER_BYTES - 1);
        assert!(blocker.ends_with('é'));
    }
}

#[test]
fn a_missing_hook_or_provider_is_refused() {
    let held = AntigravityProvider::new(
        &ProviderSettings::default(),
        KeyringIsolation::Unavailable("no bubblewrap here".into()),
    );
    let reason = held.held().map(str::to_owned);
    assert!(reason.is_some());
    let held = AccountPort(Arc::new(
        ProviderRegistry::from_providers(vec![Arc::new(held)]).unwrap(),
    ));
    let installed = port(&ProviderSettings::default());
    for (port, provider) in [
        (&held, "antigravity"),
        (&installed, "local_v1"),
        (&installed, "local-v1"),
        (&installed, "nobody"),
    ] {
        assert!(port.login_style(provider).is_none(), "{provider}");
        assert!(port.login_layout(provider).is_none(), "{provider}");
        assert!(port.login_candidates(provider).is_empty(), "{provider}");
        assert!(port.check_login(provider, &no_files()).is_err());
        assert!(port.login_command(provider, Path::new("/h")).is_none());
        let blocker = reason.clone().filter(|_| provider == "antigravity");
        assert_eq!(port.login_blocker(provider), blocker, "{provider}");
    }
    assert!(installed.identify("nobody", &no_files(), None).is_err());
}

#[test]
fn the_port_answers_from_the_providers_own_hooks() {
    let port = port(&ProviderSettings::default());
    assert_eq!(port.catalog().entries().len(), PRODUCTION.len());
    for (provider, file, side_files) in [
        ("claude", ".credentials.json", 2),
        ("codex", "auth.json", 0),
    ] {
        let layout = port.login_layout(provider).unwrap();
        assert_eq!(layout.files[0].name, file);
        assert_eq!(port.login_candidates(provider).len(), 1);
        assert_eq!(port.side_files(provider).len(), side_files);
        assert!(port.check_login(provider, &no_files()).is_err());
        assert_eq!(port.identify(provider, &no_files(), None), Ok(Vec::new()));
    }
    assert_eq!(
        port.login_style("opencode"),
        Some(LoginStyle::OpensPrintedUrl {
            url_hosts: &["opencode.ai"],
        })
    );
    let oc_layout = port.login_layout("opencode").unwrap();
    assert_eq!(oc_layout.folder, &[".xdg", "data", "opencode"]);
    assert_eq!(oc_layout.files[0].name, "auth.json");
    assert_eq!(port.login_candidates("opencode").len(), 2);
    assert!(port.side_files("opencode").is_empty());
    let oc_invalid = LoginFiles::new(vec![(
        "auth.json",
        zeroize::Zeroizing::new(br#"{"apiKey":"sk-1"}"#.to_vec()),
    )]);
    let oc_valid = LoginFiles::new(vec![(
        "auth.json",
        zeroize::Zeroizing::new(br#"{"openai":{"type":"api","key":"sk-1"}}"#.to_vec()),
    )]);
    assert!(port.check_login("opencode", &no_files()).is_err());
    assert!(port.check_login("opencode", &oc_invalid).is_err());
    assert!(port.check_login("opencode", &oc_valid).is_ok());
    let ids = port.identify("opencode", &oc_valid, None).unwrap();
    assert_eq!(ids.len(), 1);
    assert!(ids[0].key.starts_with("opencode-key:"), "{ids:?}");
    let with_bin = self::port(&ProviderSettings {
        binaries: [("opencode".to_owned(), std::env::current_exe().unwrap())].into(),
        ..ProviderSettings::default()
    });
    assert!(matches!(
        with_bin.login_command("opencode", Path::new("/nonexistent")),
        Some(Ok(_))
    ));
}

#[test]
fn antigravity_stays_held_without_bubblewrap_even_with_local_trust() {
    let settings = ProviderSettings {
        containment: akort_daemon_containment::containment::ContainmentPolicy::new()
            .with_bwrap_binary("/nonexistent/bwrap")
            .with_allow_uncontained_local_workers(true),
        ..ProviderSettings::default()
    };
    let registry = production(&settings).unwrap();
    let antigravity = registry.by_harness("antigravity").unwrap();
    assert!(antigravity.held().is_some());
}
