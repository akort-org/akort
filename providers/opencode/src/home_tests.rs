use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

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
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::auth::LOGIN_FILE;
use crate::home::{
    AGENT_RUNTIME_SUBDIR, XDG_HOME_DIRS, account_dir_hash, apply_isolated_env,
    ensure_xdg_home_dirs, prepare_agent_runtime_home, seed_runtime_credentials,
};
use crate::{
    AgentServe, HOST_ISOLATION_VERSION, HostPid, HostRecord, OpenCodeConfig, OpenCodeLauncher,
    OpenCodeServe, ProcessServe, ServeBackend, ServeListener, create_private_dir, write_record,
};

type CapturedLaunch = (Option<PathBuf>, BTreeMap<String, String>);

struct CaptureProxy;
impl ProxyReader for CaptureProxy {
    fn auth_files<'a>(&'a self, _: &'a str, _: &'a str) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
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
    fn start<'a>(&'a self, _: &'a Path, _: u16, _: &'a str, env: &'a BTreeMap<String, String>) -> Io<'a, Result<(), PoolError>> {
        self.captured.lock().push((None, env.clone()));
        Box::pin(async { Err(PoolError::Launch("captured".into())) })
    }
    fn uses_contained_launch(&self) -> bool { self.contained }
    fn start_for_agent<'a>(&'a self, serve: &'a AgentServe<'a>) -> Io<'a, Result<ServeListener, PoolError>> {
        self.captured.lock().push((Some(serve.runtime_home.to_path_buf()), serve.env.clone()));
        Box::pin(async { Err(PoolError::Launch("captured".into())) })
    }
    fn identify(&self, _: u32) -> Option<HostPid> { None }
    fn is_alive(&self, _: &HostPid) -> bool { false }
    fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> { Box::pin(async { Ok(()) }) }
}

/// Minimal loopback mock backend answering `/api/info` so real supervisor/lease flows execute end-to-end.
struct LiveMockBackend {
    next_pid: AtomicU32,
    live: Mutex<BTreeSet<u32>>,
    homes: Mutex<Vec<(String, PathBuf)>>,
}

impl LiveMockBackend {
    fn new() -> Self {
        Self {
            next_pid: AtomicU32::new(50_000),
            live: Mutex::new(BTreeSet::new()),
            homes: Mutex::new(Vec::new()),
        }
    }
    fn kill_pid(&self, pid: u32) { self.live.lock().remove(&pid); }
}

impl ServeBackend for LiveMockBackend {
    fn start<'a>(&'a self, _: &'a Path, _: u16, _: &'a str, _: &'a BTreeMap<String, String>) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Launch("unused".into())) })
    }
    fn uses_contained_launch(&self) -> bool { true }
    fn start_for_agent<'a>(&'a self, serve: &'a AgentServe<'a>) -> Io<'a, Result<ServeListener, PoolError>> {
        let port = serve.port;
        let agent = serve.agent_id.to_owned();
        let home = serve.runtime_home.to_path_buf();
        Box::pin(async move {
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|e| PoolError::Launch(e.to_string()))?;
            self.live.lock().insert(pid);
            self.homes.lock().push((agent, home));
            tokio::spawn(async move {
                let body = format!(r#"{{"pid":{pid}}}"#);
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            Ok(ServeListener::Tcp { pid: Some(HostPid { pid, start_identity: format!("mock:{pid}") }) })
        })
    }
    fn identify(&self, pid: u32) -> Option<HostPid> {
        self.live.lock().contains(&pid).then(|| HostPid { pid, start_identity: format!("mock:{pid}") })
    }
    fn is_alive(&self, pid: &HostPid) -> bool { self.live.lock().contains(&pid.pid) }
    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        self.live.lock().remove(&pid.pid);
        Box::pin(async { Ok(()) })
    }
}

fn opencode_config(state_dir: &Path, env: BTreeMap<String, String>) -> OpenCodeConfig {
    OpenCodeConfig { state_dir: state_dir.join("opencode"), daemon_state_dir: Some(state_dir.to_path_buf()), env, ..OpenCodeConfig::default() }
}

fn session_key(agent_id: &str, account_key: &str) -> SessionKey {
    SessionKey { agent_id: agent_id.into(), harness_key: "opencode".into(), provider_key: "opencode".into(), account_key: account_key.into() }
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

fn agent_serve<'a>(agent_id: &'a str, worktree: &'a Path, workdir: &'a Path, runtime_home: &'a Path, env: &'a BTreeMap<String, String>) -> AgentServe<'a> {
    AgentServe { agent_id, instance_id: "inst-1", worktree, workdir, runtime_home, port: 0, password: "pw", env, mcp_endpoint: None }
}

async fn register_local_opencode(state_dir: &Path, user: &Path, account_id: &str) -> PathBuf {
    std::fs::create_dir_all(state_dir).unwrap();
    let pool = AccountPool::new(state_dir, Some(user), Arc::new(CaptureProxy)).unwrap();
    let home = pool.prepare_local_home("opencode", account_id).unwrap();
    let mut conn = rusqlite::Connection::open(state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE)).unwrap();
    akort_daemon_kernel::storage::migrate_through(&mut conn, i64::MAX).unwrap();
    pool.register(&conn, &NewAccount { account_id: account_id.into(), provider: "opencode".into(), provider_account_id: format!("opencode-key-{account_id}"), priority: 0, binding: Binding::Local { home_path: home.clone() } }, 1).await.unwrap();
    home
}

fn write_opencode_db_cred(home: &Path, rows: &[(i64, &str, &str, i64)]) {
    let conn = rusqlite::Connection::open(home.join(".xdg/data/opencode/opencode.db")).unwrap();
    conn.execute_batch("CREATE TABLE IF NOT EXISTS credential (id INTEGER PRIMARY KEY, integration_id TEXT NOT NULL, value TEXT NOT NULL, active INTEGER NOT NULL); DELETE FROM credential;").unwrap();
    for &(id, integ, val, active) in rows {
        conn.execute("INSERT INTO credential (id, integration_id, value, active) VALUES (?1, ?2, ?3, ?4)", (id, integ, val, active)).unwrap();
    }
}

#[test]
fn sandbox_grants_ro_state_file_and_strips_host_overrides() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-xdg-sandbox");
    let (state_dir, worktree) = (dir.0.join("state"), dir.0.join("wt"));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    let manifest = state_dir.join("launch_context/folders-a1.json");
    let runtime_home = prepare_agent_runtime_home(&state_dir, "a1", "acct-1", &[]).unwrap();
    let socket_dir = ensure_agent_home_dir(&state_dir, "a1").unwrap().join("oc/inst");
    create_private_dir(&socket_dir).unwrap();
    let backend = ProcessServe::with_config(opencode_config(&state_dir, BTreeMap::new()), Arc::new(ProcfsHost));
    let hostile_env = BTreeMap::from([
        (ENV_FOLDERS_MANIFEST.to_owned(), manifest.to_string_lossy().into_owned()),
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
        assert_eq!(sandbox.ro_state_files, vec![manifest.clone()]);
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
    let config_env = BTreeMap::from([("OPENCODE_CONFIG".into(), "/host/escape.json".into()), ("OPENCODE_CONFIG_DIR".into(), "/host/escape".into())]);
    let adapter = OpenCodeServe::with_backend(opencode_config(&state_dir, config_env), backend.clone());
    let mut spec = LaunchSpec { cwd: worktree.clone(), ..LaunchSpec::default() };
    spec.env.insert("HOME".into(), user_home.to_string_lossy().into_owned());
    assert!(adapter.prepare(&session_key("agent-1", "oc-shared"), &spec).await.is_err());
    assert!(adapter.prepare(&session_key("agent-2", "oc-shared"), &spec).await.is_err());

    let captured = backend.captured.lock().clone();
    assert_eq!(captured.len(), 2);
    let (home1, env1) = (captured[0].0.clone().unwrap(), &captured[0].1);
    let (home2, env2) = (captured[1].0.clone().unwrap(), &captured[1].1);
    let acct_hash = account_dir_hash("oc-shared");
    assert_ne!(home1, home2);
    assert!(home1.ends_with(format!("agent-1/{AGENT_RUNTIME_SUBDIR}/{acct_hash}")));
    assert!(home2.ends_with(format!("agent-2/{AGENT_RUNTIME_SUBDIR}/{acct_hash}")));

    let process_serve = ProcessServe::with_config(opencode_config(&state_dir, BTreeMap::new()), Arc::new(ProcfsHost));
    for (runtime_home, env, agent_id) in [(&home1, env1, "agent-1"), (&home2, env2, "agent-2")] {
        assert_isolated_xdg_env(env, runtime_home);
        let seeded_auth = runtime_home.join(".xdg/data/opencode/auth.json");
        assert_eq!(std::fs::read(&seeded_auth).unwrap(), auth_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::symlink_metadata(&seeded_auth).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let sandbox = process_serve.sandbox(&agent_serve(agent_id, &worktree, &dir.0, runtime_home, env), &[], None).unwrap();
        assert!(sandbox.rw_paths.contains(runtime_home) && !sandbox.rw_paths.contains(&account_home));
    }
    std::fs::write(home1.join(".xdg/state/agent1-only.txt"), b"mutated").unwrap();
    assert!(!home2.join(".xdg/state/agent1-only.txt").exists() && !account_home.join(".xdg/state/agent1-only.txt").exists());
}

#[tokio::test]
async fn agent_account_failover_isolates_runtime_homes_and_db() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-failover");
    let (state_dir, worktree, user_home) = (dir.0.join("state"), dir.0.join("wt"), dir.0.join("user"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    let home_acct_a = register_local_opencode(&state_dir, &user_home, "acct-a").await;
    let home_acct_b = register_local_opencode(&state_dir, &user_home, "acct-b").await;
    for (home, key) in [(&home_acct_a, "sk-a"), (&home_acct_b, "sk-b")] {
        ensure_xdg_home_dirs(home).unwrap();
        let body = format!(r#"{{"openai":{{"type":"api","key":"{key}"}}}}"#);
        akort_daemon_kernel::ipc::write_private_file(&home.join(".xdg/data/opencode"), LOGIN_FILE, body.as_bytes()).unwrap();
    }

    let backend = Arc::new(CapturingBackend::new(true));
    let adapter = OpenCodeServe::with_backend(opencode_config(&state_dir, BTreeMap::new()), backend.clone());
    let mut spec = LaunchSpec { cwd: worktree, ..LaunchSpec::default() };
    spec.env.insert("HOME".into(), user_home.to_string_lossy().into_owned());
    assert!(adapter.prepare(&session_key("agent-1", "acct-a"), &spec).await.is_err());
    let rt_a = backend.captured.lock()[0].0.clone().unwrap();
    std::fs::write(rt_a.join(".xdg/data/opencode/opencode.db"), b"acct-a-db").unwrap();

    assert!(adapter.prepare(&session_key("agent-1", "acct-b"), &spec).await.is_err());
    let rt_b = backend.captured.lock()[1].0.clone().unwrap();
    assert_ne!(rt_a, rt_b);
    assert!(rt_a.ends_with(format!("agent-1/{AGENT_RUNTIME_SUBDIR}/{}", account_dir_hash("acct-a"))));
    assert!(rt_b.ends_with(format!("agent-1/{AGENT_RUNTIME_SUBDIR}/{}", account_dir_hash("acct-b"))));
    assert!(!rt_b.join(".xdg/data/opencode/opencode.db").exists());
    assert!(std::fs::read_to_string(rt_a.join(".xdg/data/opencode/auth.json")).unwrap().contains("sk-a"));
    assert!(std::fs::read_to_string(rt_b.join(".xdg/data/opencode/auth.json")).unwrap().contains("sk-b"));
}

#[tokio::test]
async fn launch_refuses_host_home_collision_and_swapped_account_pin() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-pin-check");
    let (state_dir, worktree, user_home) = (dir.0.join("state"), dir.0.join("wt"), dir.0.join("user"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    let registered = register_local_opencode(&state_dir, &user_home, "oc-local").await;
    let adapter = OpenCodeServe::with_backend(opencode_config(&state_dir, BTreeMap::new()), Arc::new(CapturingBackend::new(true)));
    let fallback_key = session_key("agent-1", "oc-unbound");
    let mut spec = LaunchSpec { cwd: worktree, ..LaunchSpec::default() };
    spec.env.insert("HOME".into(), user_home.to_string_lossy().into_owned());
    assert!(adapter.prepare(&fallback_key, &spec).await.is_err());

    let expected_rt = ensure_agent_home_dir(&state_dir, "agent-1").unwrap().join(AGENT_RUNTIME_SUBDIR).join(account_dir_hash("oc-unbound"));
    let mut collision_spec = spec.clone();
    collision_spec.env.insert("HOME".into(), expected_rt.to_string_lossy().into_owned());
    assert!(matches!(adapter.prepare(&fallback_key, &collision_spec).await.unwrap_err(), PoolError::LaunchRefused(_)));

    std::fs::remove_dir_all(&registered).unwrap();
    create_private_dir(&registered).unwrap();
    let swapped = adapter.prepare(&session_key("agent-1", "oc-local"), &spec).await.unwrap_err();
    assert!(matches!(&swapped, PoolError::LaunchRefused(msg) if msg.contains("was replaced")), "{swapped:?}");
}

#[test]
fn credentials_seed_from_opencode_db_and_refuse_symlinked_dirs_and_files() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-db-seed");
    let (acct_home, runtime_home) = (dir.0.join("acct"), dir.0.join("runtime"));
    create_private_dir(&acct_home).unwrap();
    create_private_dir(&runtime_home).unwrap();
    ensure_xdg_home_dirs(&acct_home).unwrap();
    write_opencode_db_cred(&acct_home, &[
        (1, "openai", r#"{"type":"key","key":"sk-from-db"}"#, 1),
        (2, "opencode", r#"{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"accountId":"a1","enterpriseUrl":"https://ent.example"}"#, 1),
        (3, "inactive", r#"{"type":"key","key":"sk-inactive"}"#, 0),
    ]);

    seed_runtime_credentials(Some(&acct_home), &runtime_home).unwrap();
    let seeded: Value = serde_json::from_slice(&std::fs::read(runtime_home.join(".xdg/data/opencode/auth.json")).unwrap()).unwrap();
    assert_eq!(seeded["openai"], json!({"type": "api", "key": "sk-from-db"}));
    assert_eq!(seeded["opencode"]["refresh"], "ref");
    assert!(seeded.get("inactive").is_none());

    #[cfg(unix)]
    {
        let outside = dir.0.join("escape-target");
        create_private_dir(&outside).unwrap();
        std::fs::remove_dir_all(runtime_home.join(".xdg/data/opencode")).unwrap();
        std::os::unix::fs::symlink(&outside, runtime_home.join(".xdg/data/opencode")).unwrap();
        assert!(matches!(seed_runtime_credentials(Some(&acct_home), &runtime_home), Err(PoolError::LaunchRefused(_))));
        assert!(!outside.join(LOGIN_FILE).exists());

        std::fs::remove_dir_all(runtime_home.join(".xdg/data")).unwrap();
        std::os::unix::fs::symlink(&outside, runtime_home.join(".xdg/data")).unwrap();
        assert!(matches!(seed_runtime_credentials(Some(&acct_home), &runtime_home), Err(PoolError::LaunchRefused(_))));
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());

        let rt2 = dir.0.join("runtime2");
        create_private_dir(&rt2).unwrap();
        let secret = dir.0.join("secret.json");
        std::fs::write(&secret, b"{}").unwrap();
        std::os::unix::fs::symlink(&secret, acct_home.join(".xdg/data/opencode/auth.json")).unwrap();
        assert!(matches!(seed_runtime_credentials(Some(&acct_home), &rt2), Err(PoolError::LaunchRefused(_))));
    }
}

#[tokio::test]
async fn shared_backend_isolates_runtime_home_and_strips_config_overrides() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-shared-iso");
    let (state_dir, worktree) = (dir.0.join("state"), dir.0.join("wt"));
    std::fs::create_dir_all(&worktree).unwrap();
    let backend = Arc::new(CapturingBackend::new(false));
    let env = BTreeMap::from([("HOME".into(), "/host/user".into()), ("XDG_CONFIG_HOME".into(), "/host/user/.config".into()), ("OPENCODE_CONFIG".into(), "/host/user/config.json".into()), ("OPENCODE_CONFIG_DIR".into(), "/host/user/configs".into())]);
    let adapter = OpenCodeServe::with_backend(opencode_config(&state_dir, env), backend.clone());
    assert!(adapter.prepare(&session_key("agent-1", "acct-shared"), &LaunchSpec { cwd: worktree, ..LaunchSpec::default() }).await.is_err());
    let launch_env = &backend.captured.lock()[0].1;
    let home = PathBuf::from(launch_env.get("HOME").expect("isolated HOME"));
    assert!(home.starts_with(std::fs::canonicalize(&state_dir).unwrap()));
    assert_isolated_xdg_env(launch_env, &home);
    let mut env_check = BTreeMap::from([("OPENCODE_CONFIG".into(), "/tmp/x".into()), ("OPENCODE_CONFIG_DIR".into(), "/tmp/y".into())]);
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
    let runtime_home = prepare_agent_runtime_home(&state_dir, "agent-1", "oc-acct", &[]).unwrap();

    let cfg = opencode_config(&state_dir, BTreeMap::new());
    let adapter = OpenCodeServe::with_backend(cfg.clone(), Arc::new(CapturingBackend::new(true)));
    let key = session_key("agent-1", "oc-acct");
    let legacy_dir = opencode_dir.join("legacy-inst");
    create_private_dir(&legacy_dir).unwrap();
    let legacy_uri = "http://127.0.0.1:4100#legacy-inst";
    std::fs::write(legacy_dir.join("host.json"), json!({"control_channel_uri": legacy_uri, "account_key": "oc-acct", "agent_id": "agent-1", "worktree": null, "launcher": null}).to_string()).unwrap();
    let binding = SessionBinding { resume_attempt_id: "r1".into(), session_gen: 1, session_bind_token: "bind:1".into(), control_channel_uri: Some(legacy_uri.into()) };
    assert_eq!(adapter.reattach(&key, &binding).await.unwrap_err(), ReattachRefused::Mismatch);
    let launcher = OpenCodeLauncher::new(cfg, Arc::new(CapturingBackend::new(true)));
    let legacy_handle = Arc::new(launcher.host(crate::Endpoint::Tcp("http://127.0.0.1:4100".into()), legacy_dir, "pw").unwrap());
    assert_eq!(launcher.lookup(&legacy_handle, &binding).await.unwrap(), HostLookup::Unknown);

    let mismatch_dir = opencode_dir.join("mismatch-acct");
    create_private_dir(&mismatch_dir).unwrap();
    let mismatch_uri = "http://127.0.0.1:4101#mismatch-acct";
    write_record(&mismatch_dir, &HostRecord { control_channel_uri: mismatch_uri.into(), account_key: "oc-acct".into(), agent_id: Some("agent-1".into()), worktree: None, launcher: None, isolation_version: HOST_ISOLATION_VERSION, runtime_home: Some(runtime_home), account_home: Some(registered.with_file_name("other-account")) }).unwrap();
    assert_eq!(adapter.reattach(&key, &SessionBinding { control_channel_uri: Some(mismatch_uri.into()), ..binding }).await.unwrap_err(), ReattachRefused::Mismatch);
}

#[tokio::test]
async fn oauth_single_owner_lease_and_rotated_token_sync_back() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-oauth-lease");
    let (state_dir, worktree, user_home) = (dir.0.join("state"), dir.0.join("wt"), dir.0.join("user"));
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();

    let static_home = register_local_opencode(&state_dir, &user_home, "acct-static").await;
    ensure_xdg_home_dirs(&static_home).unwrap();
    akort_daemon_kernel::ipc::write_private_file(&static_home.join(".xdg/data/opencode"), LOGIN_FILE, br#"{"openai":{"type":"api","key":"sk-static"}}"#).unwrap();

    let oauth_home = register_local_opencode(&state_dir, &user_home, "acct-oauth").await;
    ensure_xdg_home_dirs(&oauth_home).unwrap();
    let oauth_v1 = br#"{"opencode":{"type":"oauth","access":"access_1","refresh":"refresh_1","expires":1000}}"#;
    akort_daemon_kernel::ipc::write_private_file(&oauth_home.join(".xdg/data/opencode"), LOGIN_FILE, oauth_v1).unwrap();

    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(opencode_config(&state_dir, BTreeMap::new()), backend.clone());
    let mut spec = LaunchSpec { cwd: worktree.clone(), ..LaunchSpec::default() };
    spec.env.insert("HOME".into(), user_home.to_string_lossy().into_owned());

    // 1. Static API-key accounts still launch concurrently across isolated agents.
    adapter.prepare(&session_key("agent-1", "acct-static"), &spec).await.unwrap();
    adapter.prepare(&session_key("agent-2", "acct-static"), &spec).await.unwrap();

    // 2. Agent 1 acquires the OAuth refresh lease; Agent 2 is refused while Agent 1 is alive.
    let p1 = adapter.prepare(&session_key("agent-1", "acct-oauth"), &spec).await.unwrap();
    let refused = adapter.prepare(&session_key("agent-2", "acct-oauth"), &spec).await.unwrap_err();
    assert!(matches!(refused, PoolError::LaunchRefused(_)), "{refused:?}");

    // 3. Agent 1 rotates token in auth.json, then stops -> synced back to account_home (0600) and handed to Agent 2.
    let rt1 = prepare_agent_runtime_home(&state_dir, "agent-1", "acct-oauth", &[]).unwrap();
    let oauth_v2 = br#"{"opencode":{"type":"oauth","access":"access_2","refresh":"refresh_2","expires":2000}}"#;
    akort_daemon_kernel::ipc::write_private_file(&rt1.join(".xdg/data/opencode"), LOGIN_FILE, oauth_v2).unwrap();
    let host1 = adapter.supervisor().launcher().connect(p1.control_channel_uri.as_deref().unwrap()).await.unwrap();
    adapter.supervisor().launcher().stop(&host1).await.unwrap();

    let acct_auth_path = oauth_home.join(".xdg/data/opencode/auth.json");
    let synced_v2: Value = serde_json::from_slice(&std::fs::read(&acct_auth_path).unwrap()).unwrap();
    assert_eq!(synced_v2["opencode"], json!({"type":"oauth","access":"access_2","refresh":"refresh_2","expires":2000}));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::symlink_metadata(&acct_auth_path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let p2 = adapter.prepare(&session_key("agent-2", "acct-oauth"), &spec).await.unwrap();
    let rt2 = prepare_agent_runtime_home(&state_dir, "agent-2", "acct-oauth", &[]).unwrap();
    let seeded_v2: Value = serde_json::from_slice(&std::fs::read(rt2.join(".xdg/data/opencode/auth.json")).unwrap()).unwrap();
    assert_eq!(seeded_v2["opencode"]["refresh"], "refresh_2");

    // 4. Agent 2 rotates token in opencode.db and exits without stop; fresh OpenCodeServe recovers it on restart!
    write_opencode_db_cred(&rt2, &[(1, "opencode", r#"{"type":"oauth","access":"access_3","refresh":"refresh_3","expires":3000}"#, 1)]);
    let host2 = adapter.supervisor().launcher().connect(p2.control_channel_uri.as_deref().unwrap()).await.unwrap();
    backend.kill_pid(host2.pid.pid);

    let restarted = OpenCodeServe::with_backend(opencode_config(&state_dir, BTreeMap::new()), backend.clone());
    restarted.prepare(&session_key("agent-1", "acct-oauth"), &spec).await.unwrap();
    let synced_v3: Value = serde_json::from_slice(&std::fs::read(&acct_auth_path).unwrap()).unwrap();
    assert_eq!(synced_v3["opencode"], json!({"type":"oauth","access":"access_3","refresh":"refresh_3","expires":3000}));
    let seeded_v3: Value = serde_json::from_slice(&std::fs::read(rt1.join(".xdg/data/opencode/auth.json")).unwrap()).unwrap();
    assert_eq!(seeded_v3["opencode"]["access"], "access_3");
}
