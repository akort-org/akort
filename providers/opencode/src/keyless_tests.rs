use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_containment::process::ProcfsHost;
use akort_providers::pool::PoolError;
use akort_providers::provider::{
    DiscoveryAccount, DiscoveryRequest, KeylessAccount, ModelCatalog, Provider, ProviderSettings,
};
use serde_json::{Value, json};

use crate::home::{ensure_xdg_home_dirs, prepare_agent_runtime_home, refuse_keyless_with_login};
use crate::home_tests::{
    LiveMockBackend, TestEnv, launch_session, session_key, write_auth, write_opencode_db_cred,
};
use crate::models::OpenCodeModels;
use crate::provider::OpenCodeProvider;
use crate::{AgentServe, OpenCodeConfig, OpenCodeServe, ProcessServe, ServeBackend};

const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/fixtures/fake-opencode-models.py"
);
const FREE: &str = "opencode-free";
const BOUND: Duration = Duration::from_secs(30);
const PROVIDER_KEYS: [&str; 3] = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "OPENCODE_API_KEY"];
const PLANTED: &str = "planted-provider-key";

/// What the fake lists for the account in `home`.
async fn listed(home: &Path) -> Vec<String> {
    let row = json!({ "id": "big-pickle", "providerID": "opencode", "name": "Big Pickle", "enabled": true });
    let answers = json!([[200, { "data": [row] }]]);
    std::fs::write(home.join("answers.json"), answers.to_string()).unwrap();
    let request = DiscoveryRequest {
        host: Arc::new(ProcfsHost),
        accounts: vec![DiscoveryAccount {
            account_key: FREE.into(),
            endpoint: None,
            home: Some(home.to_path_buf()),
        }],
    };
    let models = OpenCodeModels::new(FAKE.into());
    let listing = tokio::time::timeout(BOUND, models.discover(&request))
        .await
        .expect("discovery is bounded")
        .unwrap();
    listing.models.into_iter().map(|m| m.model_key).collect()
}

#[tokio::test]
async fn t19_the_free_account_lists_and_launches_without_a_login() {
    let provider = OpenCodeProvider::new(&ProviderSettings::default());
    let expected = KeylessAccount {
        account_id: FREE,
        label: "OpenCode free models",
    };
    assert_eq!(provider.keyless(), Some(expected));

    let env = TestEnv::new("opencode-free-account");
    let home = env.register_local(FREE).await;
    assert_eq!(listed(&home).await, ["opencode/big-pickle"]);
    refuse_keyless_with_login(FREE, Some(&home)).unwrap();
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend);
    launch_session(&adapter, &session_key("agent-1", FREE), &env.spec())
        .await
        .unwrap();
}

#[tokio::test]
async fn t19_a_free_account_whose_home_has_a_login_is_refused() {
    let env = TestEnv::new("opencode-free-login");
    let home = env.register_auth(FREE, b"{}").await;
    let free = || refuse_keyless_with_login(FREE, Some(&home));
    let refused = || matches!(free(), Err(PoolError::LaunchRefused(_)));
    free().unwrap();
    refuse_keyless_with_login(FREE, None).unwrap();

    write_auth(&home, br#"{"openai":{"type":"api","key":"sk"}}"#);
    let Err(PoolError::LaunchRefused(reason)) = free() else {
        panic!("a login in auth.json must refuse the launch");
    };
    assert!(reason.contains("OpenCode free models"), "{reason}");
    refuse_keyless_with_login("acct-paid", Some(&home)).unwrap();
    write_auth(&home, b"not json");
    assert!(refused(), "an unreadable login is not no login");

    write_opencode_db_cred(&home, &[]);
    free().expect("an empty database signs out, whatever the old file says");
    write_opencode_db_cred(&home, &[(1, "openai", r#"{"type":"key","key":"sk"}"#, 1)]);
    assert!(refused());
    let external = r#"{"type":"external","methodID":"cli"}"#;
    write_opencode_db_cred(&home, &[(1, "copilot", external, 1)]);
    assert!(refused(), "a login kept outside the database is one too");
    write_opencode_db_cred(&home, &[(1, "openai", "not json", 1)]);
    assert!(refused());
}

/// The environment the fake in `home` was started with, once it has written all of it.
async fn started_env(home: PathBuf) -> BTreeMap<String, Value> {
    let read = async {
        loop {
            let bytes = std::fs::read(home.join("started.json")).unwrap_or_default();
            if let Ok(started) = serde_json::from_slice::<Value>(&bytes) {
                return serde_json::from_value(started["env"].clone()).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(BOUND, read)
        .await
        .expect("the fake starts")
}

fn assert_no_key(env: &BTreeMap<String, Value>) {
    assert!(env.contains_key("PATH"), "the environment was recorded");
    for (name, value) in env {
        assert!(!PROVIDER_KEYS.contains(&name.as_str()), "{name}");
        assert_ne!(value, PLANTED, "{name}");
    }
}

/// Runs itself again with provider keys in the environment, since a test may not change its own.
#[tokio::test]
async fn t53_free_models_are_listed_and_launched_without_the_daemons_provider_keys() {
    let planted = |name: &&str| std::env::var(name).is_ok_and(|value| value == PLANTED);
    if !PROVIDER_KEYS.iter().all(planted) {
        let name = "keyless_tests::t53_free_models_are_listed_and_launched_without_the_daemons_provider_keys";
        let mut again = tokio::process::Command::new(std::env::current_exe().unwrap());
        again
            .args(["--exact", name, "--nocapture"])
            .envs(PROVIDER_KEYS.map(|key| (key, PLANTED)))
            .kill_on_drop(true);
        let ran = tokio::time::timeout(BOUND * 3, again.output())
            .await
            .expect("the second run is bounded")
            .unwrap();
        let said = String::from_utf8_lossy(&ran.stdout);
        let errors = String::from_utf8_lossy(&ran.stderr);
        assert!(ran.status.success(), "{said}{errors}");
        assert!(said.contains("1 passed"), "{said}");
        return;
    }

    let env = TestEnv::new("opencode-free-env");
    let home = env.register_local(FREE).await;
    ensure_xdg_home_dirs(&home).unwrap();
    assert_eq!(listed(&home).await, ["opencode/big-pickle"]);
    assert_no_key(&started_env(home).await);

    let runtime_home = prepare_agent_runtime_home(&env.state, "agent-1", FREE, &[]).unwrap();
    std::fs::write(runtime_home.join("answers.json"), r#""exit""#).unwrap();
    let config = OpenCodeConfig {
        binary: FAKE.into(),
        containment: ContainmentPolicy::new()
            .with_bwrap_binary("/nonexistent/bwrap")
            .with_allow_uncontained_local_workers(true),
        ..env.cfg(BTreeMap::new())
    };
    let serve = ProcessServe::with_config(config, Arc::new(ProcfsHost));
    let launch = AgentServe {
        agent_id: "agent-1",
        instance_id: "inst-free",
        worktree: &env.wt,
        workdir: &env.root,
        runtime_home: &runtime_home,
        port: 1,
        password: "pw",
        env: &BTreeMap::new(),
        mcp_endpoint: None,
        checkout_dirs: &[],
    };
    serve.start_for_agent(&launch).await.unwrap();
    assert_no_key(&started_env(runtime_home.clone()).await);
}
