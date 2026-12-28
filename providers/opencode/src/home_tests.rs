use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_containment::containment::ensure_agent_home_dir;
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::Io;
use akort_daemon_routing::routing::accounts::{AccountPool, Binding, NewAccount};
use akort_daemon_routing::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};
use akort_providers::launch_env::ENV_FOLDERS_MANIFEST;
use akort_providers::pool::{
    LaunchSpec, PoolError, ReattachRefused, RuntimeAdapter, SessionBinding, SessionKey,
};
use akort_providers::shared_host::{HostLauncher, HostLookup};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::auth::LOGIN_FILE;
use crate::home::{
    AGENT_RUNTIME_SUBDIR, XDG_HOME_DIRS, apply_isolated_env, ensure_xdg_home_dirs,
    prepare_agent_runtime_home, seed_runtime_credentials,
};
use crate::{
    AgentServe, HOST_ISOLATION_VERSION, HostPid, HostRecord, OpenCodeConfig, OpenCodeLauncher,
    OpenCodeServe, ProcessServe, ServeBackend, ServeListener, create_private_dir, write_record,
};

type CapturedLaunch = (Option<PathBuf>, BTreeMap<String, String>);

struct CaptureProxy;

impl ProxyReader for CaptureProxy {
    fn auth_files<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct CapturingBackend {
    contained: bool,
    captured: Mutex<Vec<CapturedLaunch>>,
}

impl CapturingBackend {
    fn new(contained: bool) -> Self {
        Self { contained, captured: Mutex::new(Vec::new()) }
    }
}

impl ServeBackend for CapturingBackend {
    fn start<'a>(
        &'a self,
        _: &'a Path,
        _: u16,
        _: &'a str,
        env: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        self.captured.lock().push((None, env.clone()));
        Box::pin(async { Err(PoolError::Launch("captured".into())) })
    }

    fn uses_contained_launch(&self) -> bool {
        self.contained
    }

    fn start_for_agent<'a>(
        &'a self,
        serve: &'a AgentServe<'a>,
    ) -> Io<'a, Result<ServeListener, PoolError>> {
        self.captured
            .lock()
            .push((Some(serve.runtime_home.to_path_buf()), serve.env.clone()));
        Box::pin(async { Err(PoolError::Launch("captured".into())) })
    }

    fn identify(&self, _: u32) -> Option<HostPid> { None }
    fn is_alive(&self, _: &HostPid) -> bool { false }
    fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> { Box::pin(async { Ok(()) }) }
}

fn opencode_config(state_dir: &Path, env: BTreeMap<String, String>) -> OpenCodeConfig {
    OpenCodeConfig {
        state_dir: state_dir.join("opencode"),
        daemon_state_dir: Some(state_dir.to_path_buf()),
        env,
        ..OpenCodeConfig::default()
    }
}

fn session_key(agent_id: &str, account_key: &str) -> SessionKey {
    SessionKey {
        agent_id: agent_id.into(),
        harness_key: "opencode".into(),
        provider_key: "opencode".into(),
        account_key: account_key.into(),
    }
}

fn assert_isolated_xdg_env(env: &BTreeMap<String, String>, runtime_home: &Path) {
    assert!(!env.contains_key("OPENCODE_CONFIG"));
    assert!(!env.contains_key("OPENCODE_CONFIG_DIR"));
    let home_str = runtime_home.to_string_lossy().into_owned();
    assert_eq!(env.get("HOME"), Some(&home_str));
    assert_eq!(env.get("USERPROFILE"), Some(&home_str));
    for (var, subdir) in XDG_HOME_DIRS {
        assert_eq!(env.get(var), Some(&runtime_home.join(subdir).to_string_lossy().into_owned()), "{var}");
    }
}

fn agent_serve<'a>(
    agent_id: &'a str,
    worktree: &'a Path,
    workdir: &'a Path,
    runtime_home: &'a Path,
    env: &'a BTreeMap<String, String>,
) -> AgentServe<'a> {
    AgentServe {
        agent_id,
        instance_id: "inst-1",
        worktree,
        workdir,
        runtime_home,
        port: 0,
        password: "pw",
        env,
        mcp_endpoint: None,
    }
}

async fn register_local_opencode(state_dir: &Path, user: &Path, account_id: &str) -> PathBuf {
    std::fs::create_dir_all(state_dir).unwrap();
    let pool = AccountPool::new(state_dir, Some(user), Arc::new(CaptureProxy)).unwrap();
    let home = pool.prepare_local_home("opencode", account_id).unwrap();
    let mut conn =
        rusqlite::Connection::open(state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE))
            .unwrap();
    akort_daemon_kernel::storage::migrate_through(&mut conn, i64::MAX).unwrap();
    pool.register(
        &conn,
        &NewAccount {
            account_id: account_id.into(),
            provider: "opencode".into(),
            provider_account_id: format!("opencode-key-{account_id}"),
            priority: 0,
            binding: Binding::Local { home_path: home.clone() },
        },
        1,
    )
    .await
    .unwrap();
    home
}

#[test]
fn sandbox_grants_ro_state_file_for_folders_manifest() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-manifest");
    let (state_dir, worktree) = (dir.0.join("state"), dir.0.join("wt"));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    let manifest = state_dir.join("launch_context/folders-a1.json");
    let backend = ProcessServe::with_config(opencode_config(&state_dir, BTreeMap::new()), Arc::new(ProcfsHost));
    let env = BTreeMap::from([(ENV_FOLDERS_MANIFEST.to_owned(), manifest.to_string_lossy().into_owned())]);
    let runtime_home = prepare_agent_runtime_home(&state_dir, "a1", &[]).unwrap();
    let sandbox = backend.sandbox(&agent_serve("a1", &worktree, &dir.0, &runtime_home, &env), &[], None).unwrap();
    assert_eq!(sandbox.ro_state_files, vec![manifest.clone()]);
    assert_eq!(sandbox.extra_env.get(ENV_FOLDERS_MANIFEST).map(String::as_str), Some(manifest.to_string_lossy().as_ref()));
}

#[test]
fn sandbox_mounts_only_runtime_home_and_strips_config_and_host_overrides() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-xdg-sandbox");
    let (state_dir, worktree) = (dir.0.join("state"), dir.0.join("wt"));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    let runtime_home = prepare_agent_runtime_home(&state_dir, "a1", &[]).unwrap();
    let socket_dir = ensure_agent_home_dir(&state_dir, "a1").unwrap().join("oc/inst");
    create_private_dir(&socket_dir).unwrap();
    let backend = ProcessServe::with_config(opencode_config(&state_dir, BTreeMap::new()), Arc::new(ProcfsHost));
    let hostile_env = BTreeMap::from([
        ("HOME".into(), "/host/user".into()),
        ("USERPROFILE".into(), "/host/user".into()),
        ("XDG_DATA_HOME".into(), "/host/user/.local/share".into()),
        ("XDG_CONFIG_HOME".into(), "/host/user/.config".into()),
        ("OPENCODE_CONFIG".into(), "/host/user/evil.json".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/host/user/evil-dir".into()),
    ]);
    let serve = agent_serve("a1", &worktree, &dir.0, &runtime_home, &hostile_env);
    for maybe_sock in [None, Some(socket_dir.as_path())] {
        let sandbox = backend.sandbox(&serve, &[], maybe_sock).unwrap();
        assert!(sandbox.rw_paths.contains(&runtime_home));
        if let Some(sock) = maybe_sock {
            assert!(sandbox.rw_paths.contains(&sock.to_path_buf()));
        }
        assert_isolated_xdg_env(&sandbox.extra_env, &runtime_home);
    }
}

#[tokio::test]
async fn two_agents_sharing_account_get_isolated_runtime_homes_and_seeded_credentials() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-two-agents");
    let (state_dir, worktree, user_home) = (dir.0.join("state"), dir.0.join("wt"), dir.0.join("user"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    let account_home = register_local_opencode(&state_dir, &user_home, "oc-shared").await;
    let auth_bytes = br#"{"openai":{"type":"api","key":"sk-seeded-test"}}"#;
    ensure_xdg_home_dirs(&account_home).unwrap();
    akort_daemon_kernel::ipc::write_private_file(&account_home.join(".xdg/data/opencode"), LOGIN_FILE, auth_bytes).unwrap();

    let backend = Arc::new(CapturingBackend::new(true));
    let config_env = BTreeMap::from([
        ("OPENCODE_CONFIG".into(), "/host/escape.json".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/host/escape".into()),
    ]);
    let adapter = OpenCodeServe::with_backend(opencode_config(&state_dir, config_env), backend.clone());
    let mut spec = LaunchSpec { cwd: worktree.clone(), ..LaunchSpec::default() };
    spec.env.insert("HOME".into(), user_home.to_string_lossy().into_owned());

    assert!(adapter.prepare(&session_key("agent-1", "oc-shared"), &spec).await.is_err());
    assert!(adapter.prepare(&session_key("agent-2", "oc-shared"), &spec).await.is_err());

    let captured = backend.captured.lock().clone();
    assert_eq!(captured.len(), 2);
    let (home1, env1) = (captured[0].0.clone().unwrap(), &captured[0].1);
    let (home2, env2) = (captured[1].0.clone().unwrap(), &captured[1].1);
    assert_ne!(home1, home2);
    assert_ne!(home1, account_home);
    assert_ne!(home2, account_home);
    assert!(home1.ends_with(format!("agent-1/{AGENT_RUNTIME_SUBDIR}")));
    assert!(home2.ends_with(format!("agent-2/{AGENT_RUNTIME_SUBDIR}")));

    let process_serve = ProcessServe::with_config(opencode_config(&state_dir, BTreeMap::new()), Arc::new(ProcfsHost));
    for (runtime_home, env, agent_id) in [(&home1, env1, "agent-1"), (&home2, env2, "agent-2")] {
        assert_isolated_xdg_env(env, runtime_home);
        let seeded_auth = runtime_home.join(".xdg/data/opencode/auth.json");
        assert_eq!(std::fs::read(&seeded_auth).unwrap(), auth_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&seeded_auth).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let sandbox = process_serve
            .sandbox(&agent_serve(agent_id, &worktree, &dir.0, runtime_home, env), &[], None)
            .unwrap();
        assert!(sandbox.rw_paths.contains(runtime_home));
        assert!(!sandbox.rw_paths.contains(&account_home));
    }

    std::fs::write(home1.join(".xdg/state/agent1-only.txt"), b"mutated").unwrap();
    assert!(!home2.join(".xdg/state/agent1-only.txt").exists());
    assert!(!account_home.join(".xdg/state/agent1-only.txt").exists());
    assert_eq!(std::fs::read(account_home.join(".xdg/data/opencode/auth.json")).unwrap(), auth_bytes);
}

#[tokio::test]
async fn launch_refuses_host_home_collision_and_swapped_account_pin() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-pin-check");
    let (state_dir, worktree, user_home) = (dir.0.join("state"), dir.0.join("wt"), dir.0.join("user"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    let registered = register_local_opencode(&state_dir, &user_home, "oc-local").await;
    let adapter = OpenCodeServe::with_backend(
        opencode_config(&state_dir, BTreeMap::new()),
        Arc::new(CapturingBackend::new(true)),
    );
    let fallback_key = session_key("agent-1", "oc-unbound");
    let mut spec = LaunchSpec { cwd: worktree, ..LaunchSpec::default() };
    spec.env.insert("HOME".into(), user_home.to_string_lossy().into_owned());
    assert!(adapter.prepare(&fallback_key, &spec).await.is_err());

    let expected_runtime_home = ensure_agent_home_dir(&state_dir, "agent-1").unwrap().join(AGENT_RUNTIME_SUBDIR);
    let mut collision_spec = spec.clone();
    collision_spec.env.insert("HOME".into(), expected_runtime_home.to_string_lossy().into_owned());
    let refused = adapter.prepare(&fallback_key, &collision_spec).await.unwrap_err();
    assert!(matches!(refused, PoolError::LaunchRefused(_)), "{refused:?}");

    std::fs::remove_dir_all(&registered).unwrap();
    create_private_dir(&registered).unwrap();
    let swapped = adapter.prepare(&session_key("agent-1", "oc-local"), &spec).await.unwrap_err();
    assert!(matches!(&swapped, PoolError::LaunchRefused(msg) if msg.contains("was replaced")), "{swapped:?}");
}

#[test]
fn credentials_seed_from_opencode_db_and_refuse_symlinked_auth_file() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-db-seed");
    let (acct_home, runtime_home) = (dir.0.join("acct"), dir.0.join("runtime"));
    create_private_dir(&acct_home).unwrap();
    create_private_dir(&runtime_home).unwrap();
    ensure_xdg_home_dirs(&acct_home).unwrap();

    let conn = rusqlite::Connection::open(acct_home.join(".xdg/data/opencode/opencode.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE credential (id INTEGER PRIMARY KEY, integration_id TEXT NOT NULL, value TEXT NOT NULL, active INTEGER NOT NULL);",
    )
    .unwrap();
    for (id, integ, val, active) in [
        (1, "openai", r#"{"type":"key","key":"sk-from-db"}"#, 1),
        (
            2,
            "opencode",
            r#"{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"a1","enterpriseUrl":"https://ent.example"}"#,
            1,
        ),
        (3, "inactive", r#"{"type":"key","key":"sk-inactive"}"#, 0),
    ] {
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active) VALUES (?1, ?2, ?3, ?4)",
            (id, integ, val, active),
        )
        .unwrap();
    }
    drop(conn);

    seed_runtime_credentials(Some(&acct_home), &runtime_home).unwrap();
    let seeded: Value = serde_json::from_slice(
        &std::fs::read(runtime_home.join(".xdg/data/opencode/auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(seeded["openai"], json!({"type": "api", "key": "sk-from-db"}));
    assert_eq!(
        seeded["opencode"],
        json!({"type": "oauth", "access": "acc", "refresh": "ref", "expires": 1700000000, "accountId": "a1", "enterpriseUrl": "https://ent.example"})
    );
    assert!(seeded.get("inactive").is_none());

    #[cfg(unix)]
    {
        let outside = dir.0.join("secret.json");
        std::fs::write(&outside, b"{}").unwrap();
        std::os::unix::fs::symlink(&outside, acct_home.join(".xdg/data/opencode/auth.json")).unwrap();
        let err = seed_runtime_credentials(Some(&acct_home), &runtime_home).unwrap_err();
        assert!(matches!(err, PoolError::LaunchRefused(_)), "{err:?}");
    }
}

#[tokio::test]
async fn shared_backend_isolates_runtime_home_and_strips_config_overrides() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-shared-iso");
    let (state_dir, worktree) = (dir.0.join("state"), dir.0.join("wt"));
    std::fs::create_dir_all(&worktree).unwrap();
    let backend = Arc::new(CapturingBackend::new(false));
    let env = BTreeMap::from([
        ("HOME".into(), "/host/user".into()),
        ("XDG_CONFIG_HOME".into(), "/host/user/.config".into()),
        ("OPENCODE_CONFIG".into(), "/host/user/config.json".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/host/user/configs".into()),
    ]);
    let adapter = OpenCodeServe::with_backend(opencode_config(&state_dir, env), backend.clone());
    let spec = LaunchSpec { cwd: worktree, ..LaunchSpec::default() };
    assert!(adapter.prepare(&session_key("agent-1", "acct-shared"), &spec).await.is_err());

    let captured = backend.captured.lock().clone();
    assert_eq!(captured.len(), 1);
    let launch_env = &captured[0].1;
    let home = PathBuf::from(launch_env.get("HOME").expect("isolated HOME"));
    assert_ne!(home, Path::new("/host/user"));
    assert!(home.starts_with(std::fs::canonicalize(&state_dir).unwrap()));
    assert_isolated_xdg_env(launch_env, &home);

    let mut env_check = BTreeMap::from([
        ("OPENCODE_CONFIG".into(), "/tmp/x".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/tmp/y".into()),
    ]);
    apply_isolated_env(&mut env_check, Path::new("/tmp/runtime"));
    assert_isolated_xdg_env(&env_check, Path::new("/tmp/runtime"));
}

#[tokio::test]
async fn reattach_and_lookup_refuse_legacy_or_mismatched_host_records() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-reattach-ver");
    let (state_dir, user_home) = (dir.0.join("state"), dir.0.join("user"));
    let opencode_dir = state_dir.join("opencode");
    std::fs::create_dir_all(&opencode_dir).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    let registered = register_local_opencode(&state_dir, &user_home, "oc-acct").await;
    let runtime_home = prepare_agent_runtime_home(&state_dir, "agent-1", &[]).unwrap();

    let cfg = opencode_config(&state_dir, BTreeMap::new());
    let adapter = OpenCodeServe::with_backend(cfg.clone(), Arc::new(CapturingBackend::new(true)));
    let key = session_key("agent-1", "oc-acct");

    let legacy_dir = opencode_dir.join("legacy-inst");
    create_private_dir(&legacy_dir).unwrap();
    let legacy_uri = "http://127.0.0.1:4100#legacy-inst";
    std::fs::write(
        legacy_dir.join("host.json"),
        json!({"control_channel_uri": legacy_uri, "account_key": "oc-acct", "agent_id": "agent-1", "worktree": null, "launcher": null}).to_string(),
    )
    .unwrap();
    let binding = SessionBinding {
        resume_attempt_id: "r1".into(),
        session_gen: 1,
        session_bind_token: "bind:1".into(),
        control_channel_uri: Some(legacy_uri.into()),
    };
    assert_eq!(adapter.reattach(&key, &binding).await.unwrap_err(), ReattachRefused::Mismatch);
    let launcher = OpenCodeLauncher::new(cfg, Arc::new(CapturingBackend::new(true)));
    let legacy_handle = Arc::new(
        launcher.host(crate::Endpoint::Tcp("http://127.0.0.1:4100".into()), legacy_dir, "pw").unwrap(),
    );
    assert_eq!(launcher.lookup(&legacy_handle, &binding).await.unwrap(), HostLookup::Unknown);

    let mismatched_acct_dir = opencode_dir.join("mismatch-acct");
    create_private_dir(&mismatched_acct_dir).unwrap();
    let mismatch_uri = "http://127.0.0.1:4101#mismatch-acct";
    write_record(
        &mismatched_acct_dir,
        &HostRecord {
            control_channel_uri: mismatch_uri.into(),
            account_key: "oc-acct".into(),
            agent_id: Some("agent-1".into()),
            worktree: None,
            launcher: None,
            isolation_version: HOST_ISOLATION_VERSION,
            runtime_home: Some(runtime_home),
            account_home: Some(registered.with_file_name("other-account")),
        },
    )
    .unwrap();
    let mismatch_binding = SessionBinding { control_channel_uri: Some(mismatch_uri.into()), ..binding };
    assert_eq!(adapter.reattach(&key, &mismatch_binding).await.unwrap_err(), ReattachRefused::Mismatch);
}
