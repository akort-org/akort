use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use akort_daemon_containment::containment::ensure_agent_home_dir;
use akort_daemon_containment::process::{Liveness, ProcfsHost};
use akort_daemon_kernel::Io;
use akort_daemon_routing::routing::accounts::{AccountPool, Binding, NewAccount};
use akort_daemon_routing::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};
use akort_providers::launch_env::ENV_FOLDERS_MANIFEST;
use akort_providers::pool::{
    LaunchSpec, PoolError, ReattachRefused, RuntimeAdapter, SessionBinding, SessionKey,
    SessionLaunch,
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
use crate::oauth_lease::OAuthLeaseTable;
use crate::{
    AgentServe, HOST_ISOLATION_VERSION, HostPid, HostRecord, HostStart, OpenCodeConfig,
    OpenCodeServe, ProcessServe, ServeBackend, ServeListener, create_private_dir, opencode_rules,
    write_record,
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
        Self {
            contained,
            captured: Mutex::new(Vec::new()),
        }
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
    fn identify(&self, _: u32) -> Option<HostPid> {
        None
    }
    fn is_alive(&self, _: &HostPid) -> bool {
        false
    }
    fn liveness(&self, _: &HostPid) -> Liveness {
        Liveness::Exited
    }
    fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Loopback mock backend answering `/api/info`, `/api/event`, `/api/session`, and `/interrupt`.
pub(crate) struct LiveMockBackend {
    next_pid: AtomicU32,
    live: Mutex<BTreeSet<u32>>,
    unknown: Mutex<BTreeSet<u32>>,
    fail_stops: Mutex<u32>,
    unsandboxed: AtomicBool,
}
impl LiveMockBackend {
    pub(crate) fn new() -> Self {
        Self {
            next_pid: AtomicU32::new(50_000),
            live: Mutex::new(BTreeSet::new()),
            unknown: Mutex::new(BTreeSet::new()),
            fail_stops: Mutex::new(0),
            unsandboxed: AtomicBool::new(false),
        }
    }
    pub(crate) fn kill_pid(&self, pid: u32) {
        self.live.lock().remove(&pid);
    }
    pub(crate) fn mark_unknown(&self, pid: u32) {
        self.live.lock().remove(&pid);
        self.unknown.lock().insert(pid);
    }
    pub(crate) fn set_unsandboxed(&self) {
        self.unsandboxed.store(true, Ordering::SeqCst);
    }
    pub(crate) fn fail_next_stops(&self, count: u32) {
        *self.fail_stops.lock() = count;
    }
}

pub(crate) async fn read_http_req(sock: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let (mut buf, mut tmp) = (Vec::with_capacity(1024), [0u8; 1024]);
    let end = loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let clen = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < end + clen {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some((
        head.lines().next().unwrap_or_default().to_owned(),
        buf[end..].to_vec(),
    ))
}

impl ServeBackend for LiveMockBackend {
    fn start<'a>(
        &'a self,
        _: &'a Path,
        _: u16,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Launch("unused".into())) })
    }
    fn uses_contained_launch(&self) -> bool {
        true
    }
    fn start_for_agent<'a>(
        &'a self,
        serve: &'a AgentServe<'a>,
    ) -> Io<'a, Result<ServeListener, PoolError>> {
        let port = serve.port;
        Box::pin(async move {
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|e| PoolError::Launch(e.to_string()))?;
            self.live.lock().insert(pid);
            let sessions: Arc<Mutex<Vec<Value>>> = Arc::default();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let sessions = sessions.clone();
                    tokio::spawn(async move {
                        let Some((line, body)) = read_http_req(&mut sock).await else {
                            return;
                        };
                        let mut p = line.split_whitespace();
                        let (method, path) = (p.next().unwrap_or(""), p.next().unwrap_or(""));
                        if method == "GET" && path == "/api/event" {
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                                )
                                .await;
                            let mut sink = [0u8; 64];
                            while sock.read(&mut sink).await.unwrap_or(0) > 0 {}
                            return;
                        }
                        let resp_body = match (method, path) {
                            ("GET", "/api/info") => {
                                format!(r#"{{"version":"2.6.7","pid":{pid}}}"#)
                            }
                            ("POST", "/api/session") => {
                                let req: Value =
                                    serde_json::from_slice(&body).unwrap_or(Value::Null);
                                let ses = json!({ "id": req["id"], "agent": req["agent"], "metadata": req["metadata"] });
                                sessions.lock().push(ses.clone());
                                json!({ "data": ses }).to_string()
                            }
                            ("GET", p) if p.ends_with("/permission") => {
                                json!({ "data": [] }).to_string()
                            }
                            ("GET", p) if p.starts_with("/api/session") => {
                                let all = sessions.lock();
                                let id = p.strip_prefix("/api/session/");
                                let one = all.iter().find(|ses| ses["id"].as_str() == id);
                                let data = one.cloned().unwrap_or_else(|| json!(*all));
                                json!({ "data": data }).to_string()
                            }
                            ("GET", p) if p.starts_with("/api/agent?") => {
                                let build =
                                    json!({ "id": "build", "permissions": opencode_rules(None) });
                                json!({ "data": [build] }).to_string()
                            }
                            _ => "{}".into(),
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            Ok(ServeListener::Tcp {
                pid: Some(HostPid {
                    pid,
                    start_identity: format!("mock:{pid}"),
                }),
            })
        })
    }
    fn unsandboxed(&self) -> bool {
        self.unsandboxed.load(Ordering::SeqCst)
    }
    fn identify(&self, pid: u32) -> Option<HostPid> {
        self.live.lock().contains(&pid).then(|| HostPid {
            pid,
            start_identity: format!("mock:{pid}"),
        })
    }
    fn is_alive(&self, pid: &HostPid) -> bool {
        self.live.lock().contains(&pid.pid)
    }
    fn liveness(&self, pid: &HostPid) -> Liveness {
        if self.unknown.lock().contains(&pid.pid) {
            Liveness::Unknown
        } else if self.live.lock().contains(&pid.pid) {
            Liveness::Alive
        } else {
            Liveness::Exited
        }
    }
    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        let mut fail = self.fail_stops.lock();
        if *fail > 0 {
            *fail -= 1;
            return Box::pin(async { Err(PoolError::Unverified("mock stop failure".into())) });
        }
        drop(fail);
        self.live.lock().remove(&pid.pid);
        Box::pin(async { Ok(()) })
    }
}

pub(crate) struct TestEnv {
    _dir: akort_daemon_kernel::test_support::TempDir,
    pub(crate) root: PathBuf,
    pub(crate) state: PathBuf,
    pub(crate) wt: PathBuf,
    pub(crate) user: PathBuf,
}
impl TestEnv {
    pub(crate) fn new(name: &str) -> Self {
        let dir = akort_daemon_kernel::test_support::TempDir::new(name);
        let (root, state, wt, user) = (
            dir.0.clone(),
            dir.0.join("state"),
            dir.0.join("wt"),
            dir.0.join("user"),
        );
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        Self {
            _dir: dir,
            root,
            state,
            wt,
            user,
        }
    }
    pub(crate) fn spec(&self) -> LaunchSpec {
        let mut spec = LaunchSpec {
            cwd: self.wt.clone(),
            ..LaunchSpec::default()
        };
        spec.env
            .insert("HOME".into(), self.user.to_string_lossy().into_owned());
        spec
    }
    pub(crate) fn cfg(&self, env: BTreeMap<String, String>) -> OpenCodeConfig {
        OpenCodeConfig {
            state_dir: self.state.join("opencode"),
            daemon_state_dir: Some(self.state.clone()),
            env,
            ..OpenCodeConfig::default()
        }
    }
    pub(crate) async fn register_local(&self, account_id: &str) -> PathBuf {
        std::fs::create_dir_all(&self.state).unwrap();
        let pool = AccountPool::new(&self.state, Some(&self.user), Arc::new(CaptureProxy)).unwrap();
        let home = pool.prepare_local_home("opencode", account_id).unwrap();
        let mut conn = rusqlite::Connection::open(
            self.state.join(akort_daemon_kernel::storage::DATABASE_FILE),
        )
        .unwrap();
        akort_daemon_kernel::storage::migrate_schema(&mut conn).unwrap();
        pool.register(
            &conn,
            &NewAccount {
                account_id: account_id.into(),
                provider: "opencode".into(),
                provider_account_id: format!("opencode-key-{account_id}"),
                priority: 0,
                binding: Binding::Local {
                    home_path: home.clone(),
                },
            },
            1,
        )
        .await
        .unwrap();
        home
    }
    pub(crate) async fn register_auth(&self, account_id: &str, body: &[u8]) -> PathBuf {
        let home = self.register_local(account_id).await;
        ensure_xdg_home_dirs(&home).unwrap();
        write_auth(&home, body);
        home
    }
}

pub(crate) fn session_key(agent_id: &str, account_key: &str) -> SessionKey {
    SessionKey {
        agent_id: agent_id.into(),
        harness_key: "opencode".into(),
        provider_key: "opencode".into(),
        account_key: account_key.into(),
    }
}
pub(crate) async fn launch_session(
    adapter: &OpenCodeServe,
    key: &SessionKey,
    spec: &LaunchSpec,
) -> Result<SessionLaunch, PoolError> {
    let prepared = adapter.prepare(key, spec).await?;
    adapter
        .spawn(key, spec, &SessionBinding::fresh(prepared))
        .await
}
pub(crate) fn write_auth(home: &Path, body: &[u8]) {
    akort_daemon_kernel::ipc::write_private_file(
        &home.join(".xdg/data/opencode"),
        LOGIN_FILE,
        body,
    )
    .unwrap();
}
pub(crate) fn read_auth(home: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(home.join(".xdg/data/opencode/auth.json")).unwrap())
        .unwrap()
}
pub(crate) fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}
pub(crate) fn assert_mode(path: &Path, expected: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            expected
        );
    }
    #[cfg(not(unix))]
    {
        let _ = (path, expected);
    }
}
fn assert_isolated_xdg_env(env: &BTreeMap<String, String>, runtime_home: &Path) {
    assert!(!env.contains_key("OPENCODE_CONFIG") && !env.contains_key("OPENCODE_CONFIG_DIR"));
    assert_eq!(env["OPENCODE_DISABLE_PROJECT_CONFIG"], "1");
    assert!(!env.contains_key("OPENCODE_CONFIG_PROJECT_DISABLE"));
    let home_str = runtime_home.to_string_lossy().into_owned();
    assert_eq!(env.get("HOME"), Some(&home_str));
    assert_eq!(env.get("USERPROFILE"), Some(&home_str));
    for (var, subdir) in XDG_HOME_DIRS {
        assert_eq!(
            env.get(var),
            Some(&runtime_home.join(subdir).to_string_lossy().into_owned()),
            "{var}"
        );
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
        checkout_dirs: &[],
    }
}
pub(crate) fn write_opencode_db_cred(home: &Path, rows: &[(i64, &str, &str, i64)]) {
    let conn = rusqlite::Connection::open(home.join(".xdg/data/opencode/opencode.db")).unwrap();
    conn.execute_batch("CREATE TABLE IF NOT EXISTS credential (id TEXT PRIMARY KEY, integration_id TEXT, label TEXT NOT NULL, value TEXT NOT NULL, connector_id TEXT, method_id TEXT, active INTEGER, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL); DELETE FROM credential;").unwrap();
    for &(id, integ, val, active) in rows {
        conn.execute(
            "INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated) VALUES (?1, ?2, 'default', ?3, ?4, ?5, ?5)",
            (format!("cred_{id}"), integ, val, active, id),
        )
        .unwrap();
    }
}

#[test]
fn sandbox_grants_ro_state_file_and_strips_host_overrides() {
    let env = TestEnv::new("opencode-xdg-sandbox");
    std::fs::create_dir_all(&env.state).unwrap();
    let manifest = env.state.join("launch_context/folders-a1.json");
    let runtime_home = prepare_agent_runtime_home(&env.state, "a1", "acct-1", &[]).unwrap();
    let socket_dir = ensure_agent_home_dir(&env.state, "a1")
        .unwrap()
        .join("oc/inst");
    create_private_dir(&socket_dir).unwrap();
    let backend = ProcessServe::with_config(env.cfg(BTreeMap::new()), Arc::new(ProcfsHost));
    let hostile = BTreeMap::from([
        (
            ENV_FOLDERS_MANIFEST.to_owned(),
            manifest.to_string_lossy().into_owned(),
        ),
        ("HOME".into(), "/host/user".into()),
        ("USERPROFILE".into(), "/host/user".into()),
        ("XDG_DATA_HOME".into(), "/host/user/.local/share".into()),
        ("XDG_CONFIG_HOME".into(), "/host/user/.config".into()),
        ("OPENCODE_CONFIG".into(), "/host/user/evil.json".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/host/user/evil-dir".into()),
    ]);
    let serve = agent_serve("a1", &env.wt, &env.root, &runtime_home, &hostile);
    for maybe_sock in [None, Some(socket_dir.as_path())] {
        let sandbox = backend.sandbox(&serve, &[], maybe_sock).unwrap();
        assert_eq!(sandbox.ro_state_files, vec![manifest.clone()]);
        assert!(sandbox.rw_paths.contains(&runtime_home));
        if let Some(sock) = maybe_sock {
            assert!(sandbox.rw_paths.contains(&sock.to_path_buf()));
        }
        assert_isolated_xdg_env(&sandbox.extra_env, &runtime_home);
    }
    println!("variants: 2");
}

#[tokio::test]
async fn two_agents_sharing_account_get_isolated_runtime_homes_and_seeded_credentials() {
    let env = TestEnv::new("opencode-two-agents");
    let auth_bytes = br#"{"openai":{"type":"api","key":"sk-seeded-test"}}"#;
    let account_home = env.register_auth("oc-shared", auth_bytes).await;
    let backend = Arc::new(CapturingBackend::new(true));
    let cfg_env = BTreeMap::from([
        ("OPENCODE_CONFIG".into(), "/host/escape.json".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/host/escape".into()),
    ]);
    let adapter = OpenCodeServe::with_backend(env.cfg(cfg_env), backend.clone());
    let spec = env.spec();
    assert!(
        adapter
            .prepare(&session_key("agent-1", "oc-shared"), &spec)
            .await
            .is_err()
    );
    assert!(
        adapter
            .prepare(&session_key("agent-2", "oc-shared"), &spec)
            .await
            .is_err()
    );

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
        let sandbox = process_serve
            .sandbox(
                &agent_serve(agent_id, &env.wt, &env.root, runtime_home, e),
                &[],
                None,
            )
            .unwrap();
        assert!(
            sandbox.rw_paths.contains(runtime_home) && !sandbox.rw_paths.contains(&account_home)
        );
    }
    std::fs::write(home1.join(".xdg/state/agent1-only.txt"), b"mutated").unwrap();
    assert!(
        !home2.join(".xdg/state/agent1-only.txt").exists()
            && !account_home.join(".xdg/state/agent1-only.txt").exists()
    );
}

#[tokio::test]
async fn agent_account_failover_isolates_runtime_homes_and_db() {
    let env = TestEnv::new("opencode-failover");
    for (acct, key) in [("acct-a", "sk-a"), ("acct-b", "sk-b")] {
        env.register_auth(
            acct,
            format!(r#"{{"openai":{{"type":"api","key":"{key}"}}}}"#).as_bytes(),
        )
        .await;
    }
    let backend = Arc::new(CapturingBackend::new(true));
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    assert!(
        adapter
            .prepare(&session_key("agent-1", "acct-a"), &spec)
            .await
            .is_err()
    );
    let rt_a = backend.captured.lock()[0].0.clone().unwrap();
    std::fs::write(rt_a.join(".xdg/data/opencode/opencode.db"), b"acct-a-db").unwrap();
    assert!(
        adapter
            .prepare(&session_key("agent-1", "acct-b"), &spec)
            .await
            .is_err()
    );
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
    let backend = Arc::new(CapturingBackend::new(true));
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let key = session_key("agent-1", "oc-local");
    let spec = env.spec();
    assert!(adapter.prepare(&key, &spec).await.is_err());
    assert_eq!(
        backend.captured.lock().len(),
        1,
        "without a collision the launch reaches the backend"
    );

    let expected_rt = ensure_agent_home_dir(&env.state, "agent-1")
        .unwrap()
        .join(AGENT_RUNTIME_SUBDIR)
        .join(account_dir_hash("oc-local"));
    let mut collision_spec = spec.clone();
    collision_spec
        .env
        .insert("HOME".into(), expected_rt.to_string_lossy().into_owned());
    let collision = adapter.prepare(&key, &collision_spec).await.unwrap_err();
    let runtime_home = expected_rt.to_string_lossy();
    assert!(
        matches!(&collision, PoolError::LaunchRefused(msg) if msg.contains(runtime_home.as_ref()) && msg.contains("overlaps")),
        "{collision:?}"
    );
    assert_eq!(backend.captured.lock().len(), 1);

    std::fs::remove_dir_all(&registered).unwrap();
    create_private_dir(&registered).unwrap();
    let swapped = adapter.prepare(&key, &spec).await.unwrap_err();
    assert!(
        matches!(&swapped, PoolError::LaunchRefused(msg) if msg.contains("was replaced")),
        "{swapped:?}"
    );
}

#[test]
fn credentials_seed_from_db_allow_0755_leaf_and_refuse_symlinks_or_writable_leaf() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("opencode-db-seed");
    let (acct_home, runtime_home) = (dir.0.join("acct"), dir.0.join("runtime"));
    create_private_dir(&acct_home).unwrap();
    create_private_dir(&runtime_home).unwrap();
    ensure_xdg_home_dirs(&acct_home).unwrap();
    write_opencode_db_cred(
        &acct_home,
        &[
            (1, "openai", r#"{"type":"key","key":"sk-from-db"}"#, 1),
            (
                2,
                "opencode",
                r#"{"type":"oauth","access":"acc","refresh":"ref","expires":1700000000,"metadata":{"accountID":"a1","enterpriseUrl":"https://ent.example"}}"#,
                1,
            ),
            (3, "openai", r#"{"type":"key","key":"sk-inactive"}"#, 0),
        ],
    );
    seed_runtime_credentials(Some(&acct_home), &runtime_home).unwrap();
    let seeded = read_auth(&runtime_home);
    assert_eq!(
        seeded["openai"],
        json!({"type": "api", "key": "sk-from-db"})
    );
    assert_eq!(seeded["opencode"]["refresh"], "ref");
    assert_eq!(seeded["opencode"]["accountId"], "a1");

    #[cfg(unix)]
    {
        let leaf = acct_home.join(".xdg/data/opencode");
        set_mode(&leaf, 0o755);
        seed_runtime_credentials(Some(&acct_home), &runtime_home).unwrap();
        for bad_mode in [0o775, 0o777] {
            set_mode(&leaf, bad_mode);
            assert!(matches!(
                seed_runtime_credentials(Some(&acct_home), &runtime_home),
                Err(PoolError::LaunchRefused(_))
            ));
        }
        set_mode(&leaf, 0o700);

        let outside = dir.0.join("escape-target");
        create_private_dir(&outside).unwrap();
        std::fs::remove_dir_all(runtime_home.join(".xdg/data/opencode")).unwrap();
        std::os::unix::fs::symlink(&outside, runtime_home.join(".xdg/data/opencode")).unwrap();
        assert!(matches!(
            seed_runtime_credentials(Some(&acct_home), &runtime_home),
            Err(PoolError::LaunchRefused(_))
        ));
        assert!(!outside.join(LOGIN_FILE).exists());

        let rt2 = dir.0.join("runtime2");
        create_private_dir(&rt2).unwrap();
        let secret = dir.0.join("secret.json");
        std::fs::write(&secret, b"{}").unwrap();
        std::os::unix::fs::symlink(&secret, acct_home.join(".xdg/data/opencode/auth.json"))
            .unwrap();
        assert!(matches!(
            seed_runtime_credentials(Some(&acct_home), &rt2),
            Err(PoolError::LaunchRefused(_))
        ));
    }
}

#[tokio::test]
async fn shared_backend_isolates_runtime_home_and_strips_config_overrides() {
    let env = TestEnv::new("opencode-shared-iso");
    let backend = Arc::new(CapturingBackend::new(false));
    let cfg_env = BTreeMap::from([
        ("HOME".into(), "/host/user".into()),
        ("XDG_CONFIG_HOME".into(), "/host/user/.config".into()),
        ("OPENCODE_CONFIG".into(), "/host/user/config.json".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/host/user/configs".into()),
    ]);
    let adapter = OpenCodeServe::with_backend(env.cfg(cfg_env), backend.clone());
    assert!(
        adapter
            .prepare(
                &session_key("agent-1", "acct-shared"),
                &LaunchSpec {
                    cwd: env.wt.clone(),
                    ..LaunchSpec::default()
                }
            )
            .await
            .is_err()
    );
    let launch_env = &backend.captured.lock()[0].1;
    let home = PathBuf::from(launch_env.get("HOME").expect("isolated HOME"));
    assert!(home.starts_with(std::fs::canonicalize(&env.state).unwrap()));
    assert_isolated_xdg_env(launch_env, &home);
    let mut env_check = BTreeMap::from([
        ("OPENCODE_CONFIG".into(), "/tmp/x".into()),
        ("OPENCODE_CONFIG_DIR".into(), "/tmp/y".into()),
        ("OPENCODE_CONFIG_PROJECT_DISABLE".into(), "0".into()),
    ]);
    apply_isolated_env(&mut env_check, Path::new("/tmp/runtime"));
    assert_isolated_xdg_env(&env_check, Path::new("/tmp/runtime"));
}

#[tokio::test]
async fn reattach_refuses_a_host_record_naming_another_account_home() {
    let env = TestEnv::new("opencode-reattach-ver");
    let opencode_dir = env.state.join("opencode");
    std::fs::create_dir_all(&opencode_dir).unwrap();
    let registered = env.register_local("oc-acct").await;
    let runtime_home = prepare_agent_runtime_home(&env.state, "agent-1", "oc-acct", &[]).unwrap();

    let cfg = env.cfg(BTreeMap::new());
    let adapter = OpenCodeServe::with_backend(cfg, Arc::new(CapturingBackend::new(true)));
    let key = session_key("agent-1", "oc-acct");
    let binding = SessionBinding {
        resume_attempt_id: "r1".into(),
        session_gen: 1,
        session_bind_token: "bind:1".into(),
        control_channel_uri: None,
    };

    let mismatch_dir = opencode_dir.join("mismatch-acct");
    create_private_dir(&mismatch_dir).unwrap();
    let mismatch_uri = "http://127.0.0.1:4101#mismatch-acct";
    write_record(
        &mismatch_dir,
        &HostRecord {
            control_channel_uri: mismatch_uri.into(),
            account_key: "oc-acct".into(),
            agent_id: Some("agent-1".into()),
            worktree: Some(env.wt.clone()),
            launcher: None,
            isolation_version: HOST_ISOLATION_VERSION,
            runtime_home,
            account_home: Some(registered.with_file_name("other-account")),
            start: HostStart::shared(None, false),
        },
    )
    .unwrap();
    assert_eq!(
        adapter
            .reattach(
                &key,
                &SessionBinding {
                    control_channel_uri: Some(mismatch_uri.into()),
                    ..binding
                }
            )
            .await
            .unwrap_err(),
        ReattachRefused::Mismatch
    );
}

#[tokio::test]
async fn oauth_reattached_session_writes_back_and_hands_off_on_terminate() {
    let env = TestEnv::new("opencode-oauth-reattach-handoff");
    let oauth_home = env.register_auth(
        "acct-handoff",
        br#"{"opencode":{"type":"oauth","access":"access_1","refresh":"refresh_1","expires":1000}}"#,
    ).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    let key1 = session_key("agent-1", "acct-handoff");
    let binding1 = SessionBinding::fresh(adapter.prepare(&key1, &spec).await.unwrap());
    let launch1 = adapter.spawn(&key1, &spec, &binding1).await.unwrap();
    let uri1 = launch1.control_channel_uri.as_deref().unwrap();
    let host1 = adapter.supervisor().launcher().connect(uri1).await.unwrap();
    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-handoff", &[]).unwrap();

    let lease_path = env
        .state
        .join("opencode/oauth-owners")
        .join(format!("{}.json", OAuthLeaseTable::lease_key(&oauth_home)));
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"access_2","refresh":"refresh_2","expires":2000}}"#);

    let restarted = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let reattached = restarted.reattach(&key1, &binding1).await.unwrap();
    restarted.terminate(&reattached.launch).await.unwrap();
    assert!(!backend.is_alive(&host1.pid));
    assert!(!lease_path.exists());
    let synced = read_auth(&oauth_home);
    assert_eq!(
        (
            synced["opencode"]["access"].as_str(),
            synced["opencode"]["refresh"].as_str(),
            synced["opencode"]["expires"].as_i64()
        ),
        (Some("access_2"), Some("refresh_2"), Some(2000))
    );

    launch_session(&restarted, &session_key("agent-2", "acct-handoff"), &spec)
        .await
        .unwrap();
    let rt2 = prepare_agent_runtime_home(&env.state, "agent-2", "acct-handoff", &[]).unwrap();
    let seeded = read_auth(&rt2);
    assert_eq!(
        (
            seeded["opencode"]["access"].as_str(),
            seeded["opencode"]["refresh"].as_str(),
            seeded["opencode"]["expires"].as_i64()
        ),
        (Some("access_2"), Some("refresh_2"), Some(2000))
    );
}

#[tokio::test]
async fn incomplete_or_old_host_record_is_refused_and_its_host_left_running() {
    let env = TestEnv::new("opencode-host-record-refused");
    env.register_auth(
        "acct-rec",
        br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#,
    )
    .await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let (key, spec) = (session_key("agent-1", "acct-rec"), env.spec());
    let binding = SessionBinding::fresh(adapter.prepare(&key, &spec).await.unwrap());
    let launch = adapter.spawn(&key, &spec, &binding).await.unwrap();
    let uri = launch.control_channel_uri.as_deref().unwrap();
    let host = adapter.supervisor().launcher().connect(uri).await.unwrap();
    let host_file = host.dir.join("host.json");
    let good = std::fs::read(&host_file).unwrap();
    let record: Value = serde_json::from_slice(&good).unwrap();

    let without = |field: &str| {
        let mut record = record.clone();
        assert!(
            record.as_object_mut().unwrap().remove(field).is_some(),
            "{field}"
        );
        record
    };
    let mut old_version = record.clone();
    old_version["isolation_version"] = json!(HOST_ISOLATION_VERSION - 1);
    let mut unscoped = record.clone();
    unscoped["worktree"] = Value::Null;
    for (reason, bad) in [
        ("isolation_version", without("isolation_version")),
        ("runtime_home", without("runtime_home")),
        ("account_home", without("account_home")),
        ("agent_id", without("agent_id")),
        ("worktree", without("worktree")),
        ("launcher", without("launcher")),
        ("start", without("start")),
        ("isolation version 3", old_version),
        ("names no worktree", unscoped),
    ] {
        let bytes = serde_json::to_vec(&bad).unwrap();
        std::fs::write(&host_file, &bytes).unwrap();
        let fresh = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
        assert_eq!(
            fresh.reattach(&key, &binding).await.unwrap_err(),
            ReattachRefused::Mismatch,
            "{reason}"
        );
        let launcher = fresh.supervisor().launcher();
        assert_eq!(
            launcher.lookup(&host, &binding).await.unwrap(),
            HostLookup::Unknown,
            "{reason}"
        );
        let Err(PoolError::Launch(refusal)) = launcher.connect(uri).await else {
            panic!("connect must refuse: {reason}");
        };
        assert!(refusal.contains(reason), "{refusal}");
        assert!(
            matches!(
                fresh.terminate(&launch).await,
                Err(PoolError::BindingMismatch(_))
            ),
            "{reason}"
        );
        assert!(backend.is_alive(&host.pid), "{reason}");
        assert_eq!(std::fs::read(&host_file).unwrap(), bytes, "{reason}");
    }

    std::fs::write(&host_file, &good).unwrap();
    let fresh = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend);
    fresh.reattach(&key, &binding).await.unwrap();
}

#[tokio::test]
async fn a_stored_binding_missing_a_key_is_refused() {
    let env = TestEnv::new("opencode-binding-keys");
    env.register_auth(
        "acct-bind",
        br#"{"openai":{"type":"api","key":"sk-static"}}"#,
    )
    .await;
    let adapter =
        OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), Arc::new(LiveMockBackend::new()));
    let (key, spec) = (session_key("agent-1", "acct-bind"), env.spec());
    let binding = SessionBinding::fresh(adapter.prepare(&key, &spec).await.unwrap());
    let launch = adapter.spawn(&key, &spec, &binding).await.unwrap();
    let launcher = adapter.supervisor().launcher();
    let host = launcher
        .connect(launch.control_channel_uri.as_deref().unwrap())
        .await
        .unwrap();
    let path = host.dir.join("bindings.json");
    let whole: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(matches!(
        launcher.lookup(&host, &binding).await,
        Ok(HostLookup::Held(_))
    ));
    for field in [
        "resume_attempt_id",
        "session_gen",
        "session_bind_token",
        "control_channel_uri",
        "unbound",
        "effort",
    ] {
        let mut partial = whole.clone();
        assert!(
            partial[0].as_object_mut().unwrap().remove(field).is_some(),
            "{field}"
        );
        std::fs::write(&path, partial.to_string()).unwrap();
        let Err(PoolError::Launch(reason)) = launcher.lookup(&host, &binding).await else {
            panic!("a binding without {field} must be refused");
        };
        assert!(reason.contains(field), "{reason}");
    }
}

#[tokio::test]
async fn no_settings_of_a_project_count_and_its_instructions_and_skills_are_named() {
    for (there, named) in [
        (&[][..], "AGENTS.md"),
        (&["CLAUDE.md"][..], "CLAUDE.md"),
        (&["CLAUDE.md", "AGENTS.md"][..], "AGENTS.md"),
    ] {
        let env = TestEnv::new("opencode-project-texts");
        for name in there {
            std::fs::write(env.wt.join(name), "text").unwrap();
        }
        env.register_local("oc-acct").await;
        let backend = Arc::new(CapturingBackend::new(true));
        let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
        let (key, spec) = (session_key("agent-1", "oc-acct"), env.spec());
        assert!(adapter.prepare(&key, &spec).await.is_err());
        let captured = backend.captured.lock().clone();
        let launch_env = &captured[0].1;
        assert_eq!(launch_env["OPENCODE_DISABLE_PROJECT_CONFIG"], "1");
        let settings: Value = serde_json::from_str(&launch_env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert_eq!(settings["default_agent"], "build");
        let rules = json!({ "build": { "permissions": opencode_rules(None) } });
        assert_eq!(settings["agents"], rules, "beside the project's texts");
        let project = std::fs::canonicalize(&env.wt).unwrap();
        assert_eq!(settings["instructions"], json!([project.join(named)]));
        let folders = [
            ".opencode/skill",
            ".opencode/skills",
            ".claude/skills",
            ".agents/skills",
        ];
        let paths = json!(folders.map(|folder| project.join(folder)));
        assert_eq!(settings["skills"]["paths"], paths);
    }
    println!("variants: 3");
}
