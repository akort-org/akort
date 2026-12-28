use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use akort_daemon_containment::containment::ensure_agent_home_dir;
use akort_daemon_containment::process::{Liveness, ProcfsHost};
use akort_daemon_kernel::Io;
use akort_daemon_routing::routing::accounts::{AccountPool, Binding, NewAccount};
use akort_daemon_routing::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};
use akort_providers::launch_env::ENV_FOLDERS_MANIFEST;
use akort_providers::pool::{
    LaunchSpec, PoolError, ReattachRefused, RuntimeAdapter, SessionBinding, SessionKey,
    SessionLaunch, TerminateOutcome,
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
use crate::oauth_lease::{OAuthLeaseTable, OAuthOwnerRecord};
use crate::{
    AgentServe, HOST_ISOLATION_VERSION, HostPid, HostRecord, OpenCodeConfig, OpenCodeLauncher,
    OpenCodeServe, ProcessServe, ServeBackend, ServeListener, create_private_dir, write_durably,
    write_record,
};

type CapturedLaunch = (Option<PathBuf>, BTreeMap<String, String>);

struct CaptureProxy;
impl ProxyReader for CaptureProxy {
    fn auth_files<'a>(&'a self, _: &'a str, _: &'a str) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct CapturingBackend { contained: bool, captured: Mutex<Vec<CapturedLaunch>> }
impl CapturingBackend {
    fn new(contained: bool) -> Self { Self { contained, captured: Mutex::new(Vec::new()) } }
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

/// Loopback mock backend answering `/api/info`, `/api/event`, `/api/session`, and `/interrupt`.
struct LiveMockBackend { next_pid: AtomicU32, live: Mutex<BTreeSet<u32>>, unknown: Mutex<BTreeSet<u32>> }
impl LiveMockBackend {
    fn new() -> Self { Self { next_pid: AtomicU32::new(50_000), live: Mutex::new(BTreeSet::new()), unknown: Mutex::new(BTreeSet::new()) } }
    fn kill_pid(&self, pid: u32) { self.live.lock().remove(&pid); }
    fn mark_unknown(&self, pid: u32) { self.live.lock().remove(&pid); self.unknown.lock().insert(pid); }
}

async fn read_http_req(sock: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let (mut buf, mut tmp) = (Vec::with_capacity(1024), [0u8; 1024]);
    let end = loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 { return None; }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break pos + 4; }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let clen = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
    }).unwrap_or(0);
    while buf.len() < end + clen {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 { break; }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some((head.lines().next().unwrap_or_default().to_owned(), buf[end..].to_vec()))
}

impl ServeBackend for LiveMockBackend {
    fn start<'a>(&'a self, _: &'a Path, _: u16, _: &'a str, _: &'a BTreeMap<String, String>) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Launch("unused".into())) })
    }
    fn uses_contained_launch(&self) -> bool { true }
    fn start_for_agent<'a>(&'a self, serve: &'a AgentServe<'a>) -> Io<'a, Result<ServeListener, PoolError>> {
        let port = serve.port;
        Box::pin(async move {
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| PoolError::Launch(e.to_string()))?;
            self.live.lock().insert(pid);
            let sessions: Arc<Mutex<Vec<Value>>> = Arc::default();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let sessions = sessions.clone();
                    tokio::spawn(async move {
                        let Some((line, body)) = read_http_req(&mut sock).await else { return; };
                        let mut p = line.split_whitespace();
                        let (method, path) = (p.next().unwrap_or(""), p.next().unwrap_or(""));
                        if method == "GET" && path == "/api/event" {
                            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n").await;
                            let mut sink = [0u8; 64];
                            while sock.read(&mut sink).await.unwrap_or(0) > 0 {}
                            return;
                        }
                        let resp_body = match (method, path) {
                            ("GET", "/api/info") => format!(r#"{{"pid":{pid}}}"#),
                            ("POST", "/api/session") => {
                                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                                let ses = json!({ "id": req["id"], "metadata": req["metadata"] });
                                sessions.lock().push(ses.clone());
                                json!({ "data": ses }).to_string()
                            }
                            ("GET", p) if p.starts_with("/api/session") => json!({ "data": *sessions.lock() }).to_string(),
                            _ => "{}".into(),
                        };
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}", resp_body.len());
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            Ok(ServeListener::Tcp { pid: Some(HostPid { pid, start_identity: format!("mock:{pid}") }) })
        })
    }
    fn identify(&self, pid: u32) -> Option<HostPid> { self.live.lock().contains(&pid).then(|| HostPid { pid, start_identity: format!("mock:{pid}") }) }
    fn is_alive(&self, pid: &HostPid) -> bool { self.live.lock().contains(&pid.pid) }
    fn liveness(&self, pid: &HostPid) -> Liveness {
        if self.unknown.lock().contains(&pid.pid) { Liveness::Unknown }
        else if self.live.lock().contains(&pid.pid) { Liveness::Alive }
        else { Liveness::Exited }
    }
    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>> { self.live.lock().remove(&pid.pid); Box::pin(async { Ok(()) }) }
}

struct TestEnv { _dir: akort_daemon_kernel::test_support::TempDir, root: PathBuf, state: PathBuf, wt: PathBuf, user: PathBuf }
impl TestEnv {
    fn new(name: &str) -> Self {
        let dir = akort_daemon_kernel::test_support::TempDir::new(name);
        let (root, state, wt, user) = (dir.0.clone(), dir.0.join("state"), dir.0.join("wt"), dir.0.join("user"));
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        Self { _dir: dir, root, state, wt, user }
    }
    fn spec(&self) -> LaunchSpec {
        let mut spec = LaunchSpec { cwd: self.wt.clone(), ..LaunchSpec::default() };
        spec.env.insert("HOME".into(), self.user.to_string_lossy().into_owned());
        spec
    }
    fn cfg(&self, env: BTreeMap<String, String>) -> OpenCodeConfig {
        OpenCodeConfig { state_dir: self.state.join("opencode"), daemon_state_dir: Some(self.state.clone()), env, ..OpenCodeConfig::default() }
    }
    async fn register_local(&self, account_id: &str) -> PathBuf {
        std::fs::create_dir_all(&self.state).unwrap();
        let pool = AccountPool::new(&self.state, Some(&self.user), Arc::new(CaptureProxy)).unwrap();
        let home = pool.prepare_local_home("opencode", account_id).unwrap();
        let mut conn = rusqlite::Connection::open(self.state.join(akort_daemon_kernel::storage::DATABASE_FILE)).unwrap();
        akort_daemon_kernel::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        pool.register(&conn, &NewAccount { account_id: account_id.into(), provider: "opencode".into(), provider_account_id: format!("opencode-key-{account_id}"), priority: 0, binding: Binding::Local { home_path: home.clone() } }, 1).await.unwrap();
        home
    }
    async fn register_auth(&self, account_id: &str, body: &[u8]) -> PathBuf {
        let home = self.register_local(account_id).await;
        ensure_xdg_home_dirs(&home).unwrap();
        write_auth(&home, body);
        home
    }
}

fn session_key(agent_id: &str, account_key: &str) -> SessionKey {
    SessionKey { agent_id: agent_id.into(), harness_key: "opencode".into(), provider_key: "opencode".into(), account_key: account_key.into() }
}
async fn launch_session(adapter: &OpenCodeServe, key: &SessionKey, spec: &LaunchSpec) -> Result<SessionLaunch, PoolError> {
    let prepared = adapter.prepare(key, spec).await?;
    adapter.spawn(key, spec, &SessionBinding::fresh(prepared)).await
}
fn write_auth(home: &Path, body: &[u8]) { akort_daemon_kernel::ipc::write_private_file(&home.join(".xdg/data/opencode"), LOGIN_FILE, body).unwrap(); }
fn read_auth(home: &Path) -> Value { serde_json::from_slice(&std::fs::read(home.join(".xdg/data/opencode/auth.json")).unwrap()).unwrap() }
fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap(); }
    #[cfg(not(unix))] { let _ = (path, mode); }
}
fn assert_mode(path: &Path, expected: u32) {
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777, expected); }
    #[cfg(not(unix))] { let _ = (path, expected); }
}
fn assert_isolated_xdg_env(env: &BTreeMap<String, String>, runtime_home: &Path) {
    assert!(!env.contains_key("OPENCODE_CONFIG") && !env.contains_key("OPENCODE_CONFIG_DIR"));
    let home_str = runtime_home.to_string_lossy().into_owned();
    assert_eq!(env.get("HOME"), Some(&home_str));
    assert_eq!(env.get("USERPROFILE"), Some(&home_str));
    for (var, subdir) in XDG_HOME_DIRS { assert_eq!(env.get(var), Some(&runtime_home.join(subdir).to_string_lossy().into_owned()), "{var}"); }
}
fn agent_serve<'a>(agent_id: &'a str, worktree: &'a Path, workdir: &'a Path, runtime_home: &'a Path, env: &'a BTreeMap<String, String>) -> AgentServe<'a> {
    AgentServe { agent_id, instance_id: "inst-1", worktree, workdir, runtime_home, port: 0, password: "pw", env, mcp_endpoint: None }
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
    let env = TestEnv::new("opencode-xdg-sandbox");
    std::fs::create_dir_all(&env.state).unwrap();
    let manifest = env.state.join("launch_context/folders-a1.json");
    let runtime_home = prepare_agent_runtime_home(&env.state, "a1", "acct-1", &[]).unwrap();
    let socket_dir = ensure_agent_home_dir(&env.state, "a1").unwrap().join("oc/inst");
    create_private_dir(&socket_dir).unwrap();
    let backend = ProcessServe::with_config(env.cfg(BTreeMap::new()), Arc::new(ProcfsHost));
    let hostile = BTreeMap::from([
        (ENV_FOLDERS_MANIFEST.to_owned(), manifest.to_string_lossy().into_owned()),
        ("HOME".into(), "/host/user".into()), ("USERPROFILE".into(), "/host/user".into()),
        ("XDG_DATA_HOME".into(), "/host/user/.local/share".into()), ("XDG_CONFIG_HOME".into(), "/host/user/.config".into()),
        ("OPENCODE_CONFIG".into(), "/host/user/evil.json".into()), ("OPENCODE_CONFIG_DIR".into(), "/host/user/evil-dir".into()),
    ]);
    let serve = agent_serve("a1", &env.wt, &env.root, &runtime_home, &hostile);
    for maybe_sock in [None, Some(socket_dir.as_path())] {
        let sandbox = backend.sandbox(&serve, &[], maybe_sock).unwrap();
        assert_eq!(sandbox.ro_state_files, vec![manifest.clone()]);
        assert!(sandbox.rw_paths.contains(&runtime_home));
        if let Some(sock) = maybe_sock { assert!(sandbox.rw_paths.contains(&sock.to_path_buf())); }
        assert_isolated_xdg_env(&sandbox.extra_env, &runtime_home);
    }
}

#[tokio::test]
async fn two_agents_sharing_account_get_isolated_runtime_homes_and_seeded_credentials() {
    let env = TestEnv::new("opencode-two-agents");
    let auth_bytes = br#"{"openai":{"type":"api","key":"sk-seeded-test"}}"#;
    let account_home = env.register_auth("oc-shared", auth_bytes).await;
    let backend = Arc::new(CapturingBackend::new(true));
    let cfg_env = BTreeMap::from([("OPENCODE_CONFIG".into(), "/host/escape.json".into()), ("OPENCODE_CONFIG_DIR".into(), "/host/escape".into())]);
    let adapter = OpenCodeServe::with_backend(env.cfg(cfg_env), backend.clone());
    let spec = env.spec();
    assert!(adapter.prepare(&session_key("agent-1", "oc-shared"), &spec).await.is_err());
    assert!(adapter.prepare(&session_key("agent-2", "oc-shared"), &spec).await.is_err());

    let captured = backend.captured.lock().clone();
    let (home1, env1) = (captured[0].0.clone().unwrap(), &captured[0].1);
    let (home2, env2) = (captured[1].0.clone().unwrap(), &captured[1].1);
    let acct_hash = account_dir_hash("oc-shared");
    assert_ne!(home1, home2);
    assert!(home1.ends_with(format!("agent-1/{AGENT_RUNTIME_SUBDIR}/{acct_hash}")));
    assert!(home2.ends_with(format!("agent-2/{AGENT_RUNTIME_SUBDIR}/{acct_hash}")));

    let process_serve = ProcessServe::with_config(env.cfg(BTreeMap::new()), Arc::new(ProcfsHost));
    for (runtime_home, e, agent_id) in [(&home1, env1, "agent-1"), (&home2, env2, "agent-2")] {
        assert_isolated_xdg_env(e, runtime_home);
        let seeded_auth = runtime_home.join(".xdg/data/opencode/auth.json");
        assert_eq!(std::fs::read(&seeded_auth).unwrap(), auth_bytes);
        assert_mode(&seeded_auth, 0o600);
        let sandbox = process_serve.sandbox(&agent_serve(agent_id, &env.wt, &env.root, runtime_home, e), &[], None).unwrap();
        assert!(sandbox.rw_paths.contains(runtime_home) && !sandbox.rw_paths.contains(&account_home));
    }
    std::fs::write(home1.join(".xdg/state/agent1-only.txt"), b"mutated").unwrap();
    assert!(!home2.join(".xdg/state/agent1-only.txt").exists() && !account_home.join(".xdg/state/agent1-only.txt").exists());
}

#[tokio::test]
async fn agent_account_failover_isolates_runtime_homes_and_db() {
    let env = TestEnv::new("opencode-failover");
    for (acct, key) in [("acct-a", "sk-a"), ("acct-b", "sk-b")] {
        env.register_auth(acct, format!(r#"{{"openai":{{"type":"api","key":"{key}"}}}}"#).as_bytes()).await;
    }
    let backend = Arc::new(CapturingBackend::new(true));
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    assert!(adapter.prepare(&session_key("agent-1", "acct-a"), &spec).await.is_err());
    let rt_a = backend.captured.lock()[0].0.clone().unwrap();
    std::fs::write(rt_a.join(".xdg/data/opencode/opencode.db"), b"acct-a-db").unwrap();
    assert!(adapter.prepare(&session_key("agent-1", "acct-b"), &spec).await.is_err());
    let rt_b = backend.captured.lock()[1].0.clone().unwrap();
    assert_ne!(rt_a, rt_b);
    assert!(!rt_b.join(".xdg/data/opencode/opencode.db").exists());
    assert_eq!(read_auth(&rt_a)["openai"]["key"], "sk-a");
    assert_eq!(read_auth(&rt_b)["openai"]["key"], "sk-b");
}

#[tokio::test]
async fn launch_refuses_host_home_collision_and_swapped_account_pin() {
    let env = TestEnv::new("opencode-pin-check");
    let registered = env.register_local("oc-local").await;
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), Arc::new(CapturingBackend::new(true)));
    let fallback_key = session_key("agent-1", "oc-unbound");
    let spec = env.spec();
    assert!(adapter.prepare(&fallback_key, &spec).await.is_err());

    let expected_rt = ensure_agent_home_dir(&env.state, "agent-1").unwrap().join(AGENT_RUNTIME_SUBDIR).join(account_dir_hash("oc-unbound"));
    let mut collision_spec = spec.clone();
    collision_spec.env.insert("HOME".into(), expected_rt.to_string_lossy().into_owned());
    assert!(matches!(adapter.prepare(&fallback_key, &collision_spec).await.unwrap_err(), PoolError::LaunchRefused(_)));

    std::fs::remove_dir_all(&registered).unwrap();
    create_private_dir(&registered).unwrap();
    let swapped = adapter.prepare(&session_key("agent-1", "oc-local"), &spec).await.unwrap_err();
    assert!(matches!(&swapped, PoolError::LaunchRefused(msg) if msg.contains("was replaced")), "{swapped:?}");
}

#[test]
fn credentials_seed_from_db_allow_0755_leaf_and_refuse_symlinks_or_writable_leaf() {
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
    let seeded = read_auth(&runtime_home);
    assert_eq!(seeded["openai"], json!({"type": "api", "key": "sk-from-db"}));
    assert_eq!(seeded["opencode"]["refresh"], "ref");
    assert!(seeded.get("inactive").is_none());

    #[cfg(unix)]
    {
        let leaf = acct_home.join(".xdg/data/opencode");
        set_mode(&leaf, 0o755);
        seed_runtime_credentials(Some(&acct_home), &runtime_home).unwrap();
        for bad_mode in [0o775, 0o777] {
            set_mode(&leaf, bad_mode);
            assert!(matches!(seed_runtime_credentials(Some(&acct_home), &runtime_home), Err(PoolError::LaunchRefused(_))));
        }
        set_mode(&leaf, 0o700);

        let outside = dir.0.join("escape-target");
        create_private_dir(&outside).unwrap();
        std::fs::remove_dir_all(runtime_home.join(".xdg/data/opencode")).unwrap();
        std::os::unix::fs::symlink(&outside, runtime_home.join(".xdg/data/opencode")).unwrap();
        assert!(matches!(seed_runtime_credentials(Some(&acct_home), &runtime_home), Err(PoolError::LaunchRefused(_))));
        assert!(!outside.join(LOGIN_FILE).exists());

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
    let env = TestEnv::new("opencode-shared-iso");
    let backend = Arc::new(CapturingBackend::new(false));
    let cfg_env = BTreeMap::from([("HOME".into(), "/host/user".into()), ("XDG_CONFIG_HOME".into(), "/host/user/.config".into()), ("OPENCODE_CONFIG".into(), "/host/user/config.json".into()), ("OPENCODE_CONFIG_DIR".into(), "/host/user/configs".into())]);
    let adapter = OpenCodeServe::with_backend(env.cfg(cfg_env), backend.clone());
    assert!(adapter.prepare(&session_key("agent-1", "acct-shared"), &LaunchSpec { cwd: env.wt.clone(), ..LaunchSpec::default() }).await.is_err());
    let launch_env = &backend.captured.lock()[0].1;
    let home = PathBuf::from(launch_env.get("HOME").expect("isolated HOME"));
    assert!(home.starts_with(std::fs::canonicalize(&env.state).unwrap()));
    assert_isolated_xdg_env(launch_env, &home);
    let mut env_check = BTreeMap::from([("OPENCODE_CONFIG".into(), "/tmp/x".into()), ("OPENCODE_CONFIG_DIR".into(), "/tmp/y".into())]);
    apply_isolated_env(&mut env_check, Path::new("/tmp/runtime"));
    assert_isolated_xdg_env(&env_check, Path::new("/tmp/runtime"));
}

#[tokio::test]
async fn reattach_and_lookup_refuse_legacy_or_mismatched_host_records() {
    let env = TestEnv::new("opencode-reattach-ver");
    let opencode_dir = env.state.join("opencode");
    std::fs::create_dir_all(&opencode_dir).unwrap();
    let registered = env.register_local("oc-acct").await;
    let runtime_home = prepare_agent_runtime_home(&env.state, "agent-1", "oc-acct", &[]).unwrap();

    let cfg = env.cfg(BTreeMap::new());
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
async fn oauth_handoff_via_runtime_terminate_and_crash_recovery() {
    let env = TestEnv::new("opencode-oauth-lease");
    env.register_auth("acct-static", br#"{"openai":{"type":"api","key":"sk-static"}}"#).await;
    let oauth_home = env.register_auth("acct-oauth", br#"{"opencode":{"type":"oauth","access":"access_1","refresh":"refresh_1","expires":1000}}"#).await;
    set_mode(&oauth_home.join(".xdg/data/opencode"), 0o755);

    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    launch_session(&adapter, &session_key("agent-1", "acct-static"), &spec).await.unwrap();
    launch_session(&adapter, &session_key("agent-2", "acct-static"), &spec).await.unwrap();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-oauth"), &spec).await.unwrap();
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-oauth"), &spec).await, Err(PoolError::LaunchRefused(_))));

    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-oauth", &[]).unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"access_2","refresh":"refresh_2","expires":2000}}"#);
    let host1 = adapter.supervisor().launcher().connect(l1.control_channel_uri.as_deref().unwrap()).await.unwrap();
    assert_eq!(adapter.terminate(&l1).await.unwrap(), TerminateOutcome::NotRunning);
    assert!(!backend.is_alive(&host1.pid));
    assert_eq!(read_auth(&oauth_home)["opencode"], json!({"type":"oauth","access":"access_2","refresh":"refresh_2","expires":2000}));
    assert_mode(&oauth_home.join(".xdg/data/opencode"), 0o700);
    assert_mode(&oauth_home.join(".xdg/data/opencode/auth.json"), 0o600);

    let l2 = launch_session(&adapter, &session_key("agent-2", "acct-oauth"), &spec).await.unwrap();
    let rt2 = prepare_agent_runtime_home(&env.state, "agent-2", "acct-oauth", &[]).unwrap();
    assert_eq!(read_auth(&rt2)["opencode"]["refresh"], "refresh_2");

    write_opencode_db_cred(&rt2, &[(1, "opencode", r#"{"type":"oauth","access":"access_3","refresh":"refresh_3","expires":3000}"#, 1)]);
    let host2 = adapter.supervisor().launcher().connect(l2.control_channel_uri.as_deref().unwrap()).await.unwrap();
    backend.kill_pid(host2.pid.pid);

    let restarted = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    launch_session(&restarted, &session_key("agent-1", "acct-oauth"), &spec).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"], json!({"type":"oauth","access":"access_3","refresh":"refresh_3","expires":3000}));
    assert_eq!(read_auth(&rt1)["opencode"]["access"], "access_3");
}

#[tokio::test]
async fn oauth_takeover_refuses_unknown_liveness_and_pidless_startup_record() {
    let env = TestEnv::new("opencode-oauth-guards");
    let oauth_home = env.register_auth("acct-guard", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-guard"), &spec).await.unwrap();
    let host1 = adapter.supervisor().launcher().connect(l1.control_channel_uri.as_deref().unwrap()).await.unwrap();
    backend.mark_unknown(host1.pid.pid);
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-guard"), &spec).await, Err(PoolError::LaunchRefused(_))));

    let owners_dir = env.state.join("opencode/oauth-owners");
    let key = OAuthLeaseTable::lease_key(&oauth_home);
    let pidless = OAuthOwnerRecord { lease_id: "pending-lease".into(), slot: "acct-guard\0agent-1".into(), runtime_home: env.root.join("rt"), pid: None, account_auth_sha256: [0; 32] };
    write_durably(&owners_dir, &format!("{key}.json"), &serde_json::to_vec(&pidless).unwrap()).unwrap();
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-guard"), &spec).await, Err(PoolError::LaunchRefused(_))));
}

#[tokio::test]
async fn oauth_writeback_protects_relogin_and_rejects_stale_expires_or_swapped_identity() {
    let env = TestEnv::new("opencode-oauth-writeback");
    let oauth_home = env.register_auth("acct-wb", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000,"accountId":"id-1","enterpriseUrl":"https://ent.a"}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-wb", &[]).unwrap();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-wb"), &spec).await.unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a_old","refresh":"r_diff","expires":1000,"accountId":"id-1","enterpriseUrl":"https://ent.a"}}"#);
    adapter.terminate(&l1).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");

    let l2 = launch_session(&adapter, &session_key("agent-1", "acct-wb"), &spec).await.unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a_swap","refresh":"r_swap","expires":2000,"accountId":"id-other","enterpriseUrl":"https://ent.a"}}"#);
    adapter.terminate(&l2).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");

    let l3 = launch_session(&adapter, &session_key("agent-1", "acct-wb"), &spec).await.unwrap();
    write_auth(&oauth_home, br#"{"opencode":{"type":"oauth","access":"relogin_acc","refresh":"relogin_ref","expires":1500,"accountId":"id-1","enterpriseUrl":"https://ent.a"}}"#);
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a_stale","refresh":"r_stale","expires":2500,"accountId":"id-1","enterpriseUrl":"https://ent.a"}}"#);
    adapter.terminate(&l3).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "relogin_ref");
    launch_session(&adapter, &session_key("agent-2", "acct-wb"), &spec).await.unwrap();
}
