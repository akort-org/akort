#![cfg(target_os = "linux")]

//! Codex and OpenCode worker hosts run through `spawn_contained`: fail closed without bwrap, and isolated from daemon secrets under real bwrap.

use crate::common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_daemon_containment::containment::{
    ContainmentMode, ContainmentPolicy, ENV_AGENT_TOKEN, ensure_agent_socket_dir,
    probe_containment_available,
};
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::adapters::claude::McpBridge;
use akort_daemon_harness::adapters::opencode::{OpenCodeConfig, OpenCodeServe};
use akort_daemon_harness::adapters::{CodexAppServer, CodexConfig};
use akort_daemon_kernel::session::{PoolError, SessionBinding, SessionKey};
use akort_providers::pool::{LaunchSpec, RuntimeAdapter, TerminateOutcome};
use serde_json::Value;

const SECRET: &str = "TOP-SECRET-SESSION-TOKEN";
const BEARER: &str = "akort-test-bearer-0123456789abcdef";
const CODEX_AGENT: &str = "agent-cx";
const OPENCODE_AGENT: &str = "agent-oc";
const OTHER_AGENT: &str = "other-agent";
/// What the opencode adapter sets, and where each points below the agent's runtime home.
const XDG_HOMES: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", ".xdg/config"),
    ("XDG_DATA_HOME", ".xdg/data"),
    ("XDG_STATE_HOME", ".xdg/state"),
    ("XDG_CACHE_HOME", ".xdg/cache"),
];
const MOCK_CODEX: &str = include_str!("../provider_adapters_e2e/fixtures/codex/mock-app-server.py");
const FAKE_OPENCODE: &str = concat!(
    "#!/usr/bin/env python3\nANSWERS = r'''",
    include_str!("../provider_adapters_e2e/fixtures/opencode/answers-2.6.7.json"),
    "'''\n",
    include_str!("../provider_adapters_e2e/fixtures/opencode/fake-opencode.py")
);

/// Runs first in the fake host: records what the sandbox shows it into `$PROBE_REPORT`.
const PROBE: &str = r#"#!/usr/bin/env python3
import json as _json
import os as _os


def _probe():
    report = _os.environ.get("PROBE_REPORT")
    if not report:
        return
    state = _os.environ["PROBE_STATE"]

    def readable(path):
        try:
            open(path, "rb").close()
            return True
        except OSError:
            return False

    skip = ("PROBE_", "AKORT_", "CODEX_", "OPENCODE_")
    host_env = [n for n in _os.environ.get("PROBE_HOST_ENV", "").split(",") if n]
    entries = _os.listdir(state) if _os.path.isdir(state) else None
    sockets = _os.path.join(state, "agent-sockets")
    meta_names = ("host.json", "bindings", "bindings.json", "password")
    meta_visible = []
    for root, dirs, files in _os.walk(state):
        meta_visible += [_os.path.join(root, n) for n in dirs + files if n in meta_names]
    private_visible = [
        d for d in ("codex", "opencode") if _os.path.exists(_os.path.join(state, d))
    ]
    data = {
        "meta_visible": meta_visible,
        "private_state_visible": private_visible,
        "token_exists": _os.path.exists(_os.path.join(state, "session.token")),
        "token_readable": readable(_os.path.join(state, "session.token")),
        "daemon_sock_exists": _os.path.exists(_os.path.join(state, "akortd.sock")),
        "state_entries": entries,
        "agent_sockets": _os.listdir(sockets) if _os.path.isdir(sockets) else None,
        "self_mcp_exists": _os.path.exists(_os.environ["PROBE_SELF_MCP"]),
        "other_mcp_exists": _os.path.exists(_os.environ["PROBE_OTHER_MCP"]),
        "env_names": sorted(_os.environ),
        "xdg": {n: v for n, v in _os.environ.items() if n.startswith("XDG_")},
        "leaked_host_env": [n for n in host_env if n in _os.environ and not n.startswith(skip)],
        "host_env_checked": len(host_env),
        "agent_id": _os.environ.get("AKORT_AGENT_ID"),
        "worktree": _os.environ.get("AKORT_WORKTREE"),
    }
    with open(report + ".tmp", "w") as out:
        _json.dump(data, out)
    _os.rename(report + ".tmp", report)


_probe()
"#;

fn canonical(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or_else(|error| panic!("canonicalize {path:?}: {error}"))
}

/// `AKORT_MCP_BRIDGE_BIN` wins; otherwise the executable path comes from cargo's own build artifact.
fn bridge_binary() -> &'static Path {
    static BRIDGE: OnceLock<PathBuf> = OnceLock::new();
    BRIDGE.get_or_init(|| match std::env::var_os("AKORT_MCP_BRIDGE_BIN") {
        Some(path) => {
            let path = PathBuf::from(path);
            assert!(
                path.is_file(),
                "AKORT_MCP_BRIDGE_BIN {path:?} is not a file"
            );
            canonical(path)
        }
        None => {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let output = std::process::Command::new(cargo)
                .args(["build", "-p", "akort-mcp-bridge", "--message-format=json"])
                .stderr(Stdio::inherit())
                .output()
                .expect("run cargo build for akort-mcp-bridge");
            assert!(
                output.status.success(),
                "cargo build -p akort-mcp-bridge failed"
            );
            let built = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|msg| msg["reason"] == "compiler-artifact")
                .filter(|msg| msg["target"]["name"] == "akort-mcp-bridge")
                .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
                .next_back()
                .expect("cargo reported no akort-mcp-bridge executable; set AKORT_MCP_BRIDGE_BIN");
            canonical(built)
        }
    })
}

fn bwrap_policy() -> Option<ContainmentPolicy> {
    let policy = ContainmentPolicy::new();
    match probe_containment_available(&policy) {
        Ok(_) => Some(policy),
        Err(error) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "bwrap containment unavailable: {error}"
            ));
            None
        }
    }
}

fn missing_bwrap() -> ContainmentPolicy {
    ContainmentPolicy::new().with_bwrap_binary("/nonexistent/bwrap")
}

/// A short `/tmp` root so every Unix socket stays under `SUN_PATH_MAX`; its fake hosts are killed on drop.
struct World {
    root: PathBuf,
    state: PathBuf,
    worktree: PathBuf,
    agent: &'static str,
    _listeners: Vec<UnixListener>,
}

impl World {
    fn new(agent: &'static str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akce-{}", &id[id.len() - 10..]));
        let state = root.join("state");
        let worktree = root.join("w");
        std::fs::create_dir_all(&state).expect("state dir");
        std::fs::create_dir_all(&worktree).expect("worktree");
        let (root, state, worktree) = (canonical(root), canonical(state), canonical(worktree));
        let token = state.join("session.token");
        std::fs::write(&token, SECRET).expect("session token");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600))
            .expect("token mode");
        let mut listeners =
            vec![UnixListener::bind(state.join("akortd.sock")).expect("daemon sock")];
        for owner in [agent, OTHER_AGENT] {
            let dir = ensure_agent_socket_dir(&state, owner).expect("agent socket dir");
            listeners.push(UnixListener::bind(dir.join("mcp.sock")).expect("agent mcp sock"));
        }
        Self {
            root,
            state,
            worktree,
            agent,
            _listeners: listeners,
        }
    }

    /// The fake host behind the probe, outside any checkout because containment mounts no worker CLI from one.
    fn host_program(&self, name: &str, fake: &str) -> PathBuf {
        let path = self.root.join(name);
        common::write_program(&path, format!("{PROBE}\n{fake}"));
        path
    }

    fn mcp_sock(&self, agent: &str) -> PathBuf {
        self.state
            .join("agent-sockets")
            .join(agent)
            .join("mcp.sock")
    }

    fn report_path(&self) -> PathBuf {
        self.worktree.join(".probe.json")
    }

    fn report(&self) -> Value {
        let bytes = std::fs::read(self.report_path()).expect("the fake host wrote no probe report");
        serde_json::from_slice(&bytes).expect("probe report is JSON")
    }

    /// Host environment names are handed to the probe so it can prove none crossed into the sandbox.
    fn probe_env(&self) -> BTreeMap<String, String> {
        // PWD, SHLVL and OLDPWD are minted by the sandbox's own /bin/sh, not inherited.
        let skip = [
            "PATH", "HOME", "LANG", "LC_ALL", "TERM", "TZ", "PWD", "SHLVL", "OLDPWD", "_",
        ];
        // The opencode adapter sets these itself; `assert_xdg_isolated` checks their values instead.
        let minted = |name: &str| {
            self.agent == OPENCODE_AGENT && XDG_HOMES.iter().any(|(var, _)| *var == name)
        };
        let host_env: Vec<String> = std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .filter(|name| !skip.contains(&name.as_str()) && !name.contains(','))
            .filter(|name| !minted(name))
            .collect();
        assert!(
            host_env.iter().any(|name| name == "CARGO_MANIFEST_DIR"),
            "the test host has no ambient env to prove isolation against"
        );
        [
            ("PROBE_REPORT", self.report_path().display().to_string()),
            ("PROBE_STATE", self.state.display().to_string()),
            (
                "PROBE_SELF_MCP",
                self.mcp_sock(self.agent).display().to_string(),
            ),
            (
                "PROBE_OTHER_MCP",
                self.mcp_sock(OTHER_AGENT).display().to_string(),
            ),
            ("PROBE_HOST_ENV", host_env.join(",")),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    fn spec(&self, bearer: bool) -> LaunchSpec {
        LaunchSpec {
            cwd: self.worktree.clone(),
            env: bearer
                .then(|| (ENV_AGENT_TOKEN.to_owned(), BEARER.to_owned()))
                .into_iter()
                .collect(),
            ..LaunchSpec::default()
        }
    }

    fn codex_config(&self, containment: ContainmentPolicy) -> CodexConfig {
        CodexConfig {
            binary: self.host_program("codex", MOCK_CODEX),
            state_dir: self.state.join("codex"),
            env: self.probe_env(),
            startup_timeout: Duration::from_secs(20),
            request_timeout: Duration::from_secs(10),
            containment,
            ..CodexConfig::default()
        }
    }

    fn opencode_config(
        &self,
        containment: ContainmentPolicy,
        mcp_bridge: Option<McpBridge>,
    ) -> OpenCodeConfig {
        OpenCodeConfig {
            binary: self.host_program("opencode", FAKE_OPENCODE),
            state_dir: self.state.join("opencode"),
            env: self.probe_env(),
            startup_timeout: Duration::from_secs(20),
            request_timeout: Duration::from_secs(10),
            containment,
            mcp_bridge,
            bridge_path: Some(bridge_binary().to_path_buf()),
            ..OpenCodeConfig::default()
        }
    }

    fn opencode_log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.worktree.join(".fake-opencode.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("fake opencode log line"))
            .collect()
    }

    /// Nothing the fake hosts would write exists: no host ever executed.
    fn assert_never_executed(&self) {
        assert!(!self.report_path().exists(), "a worker host executed");
        assert!(
            !self.worktree.join(".fake-opencode.jsonl").exists(),
            "opencode executed"
        );
    }

    /// Codex host records name the bwrap leader (or the bare host); kill only one whose argv serves our socket.
    fn kill_codex_hosts(&self) {
        let homes = self.state.join("agent-home");
        let entries = |dir: PathBuf| {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
        };
        for dir in entries(homes).flat_map(|agent| entries(agent.join("cx"))) {
            let pid = std::fs::read(dir.join("host.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|record| record["pid"].as_u64())
                .and_then(|pid| i32::try_from(pid).ok())
                .and_then(rustix::process::Pid::from_raw);
            let Some(pid) = pid else { continue };
            let cmdline = std::fs::read(format!("/proc/{}/cmdline", pid.as_raw_nonzero()))
                .unwrap_or_default();
            if String::from_utf8_lossy(&cmdline).contains(&*dir.join("app.sock").to_string_lossy())
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.kill_codex_hosts();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn key(harness: &str, agent: &str) -> SessionKey {
    SessionKey {
        agent_id: agent.into(),
        harness_key: harness.into(),
        provider_key: harness.into(),
        account_key: "acct".into(),
    }
}

fn assert_isolated(report: &Value, agent: &str, worktree: &Path, sealed_bearer: bool) {
    assert_eq!(report["token_exists"], false, "session.token visible");
    assert_eq!(report["token_readable"], false, "session.token readable");
    assert_eq!(report["daemon_sock_exists"], false, "akortd.sock visible");
    let entries = report["state_entries"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for secret in ["session.token", "akortd.sock"] {
        assert!(
            !entries.iter().any(|entry| entry == secret),
            "state dir shows {secret}: {entries:?}"
        );
    }
    assert_eq!(
        report["meta_visible"],
        serde_json::json!([]),
        "daemon metadata visible in the sandbox"
    );
    assert_eq!(
        report["private_state_visible"],
        serde_json::json!([]),
        "daemon-private host state dir visible in the sandbox"
    );
    assert_eq!(report["self_mcp_exists"], true, "own mcp.sock not visible");
    assert_eq!(
        report["other_mcp_exists"], false,
        "another agent's mcp.sock visible"
    );
    let siblings = report["agent_sockets"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        siblings.iter().all(|name| name == agent),
        "agent-sockets lists other agents: {siblings:?}"
    );
    assert_eq!(report["agent_id"], agent);
    assert_eq!(report["worktree"], worktree.display().to_string());
    let names: Vec<&str> = report["env_names"]
        .as_array()
        .expect("env names")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !names.contains(&"AKORT_SESSION_TOKEN"),
        "AKORT_SESSION_TOKEN reached the host env"
    );
    assert_eq!(
        names.contains(&"AKORT_AGENT_TOKEN"),
        sealed_bearer,
        "the host env carries the agent bearer iff the launch sealed one into fd 3"
    );
    assert_eq!(
        report["leaked_host_env"],
        serde_json::json!([]),
        "ambient host env crossed into the sandbox"
    );
    assert!(
        report["host_env_checked"].as_u64().unwrap_or(0) > 0,
        "the probe checked no host env"
    );
}

/// The only `XDG_*` variables are the adapter's own four, all inside one private runtime home of `agent`.
fn assert_xdg_isolated(report: &Value, world: &World) {
    let homes = world.state.join("agent-home").join(world.agent);
    let runtime = homes.join("opencode-xdg");
    let xdg = report["xdg"].as_object().expect("xdg env");
    assert_eq!(xdg.len(), XDG_HOMES.len(), "{xdg:?}");
    let roots: Vec<&Path> = XDG_HOMES
        .iter()
        .map(|(var, subdir)| {
            let value = xdg.get(*var).and_then(Value::as_str);
            let value = Path::new(value.unwrap_or_else(|| panic!("{var} is not set: {xdg:?}")));
            assert!(value.ends_with(subdir), "{var}: {value:?}");
            let root = value
                .ancestors()
                .nth(Path::new(subdir).components().count());
            root.expect("a runtime home")
        })
        .collect();
    assert_eq!(roots[0].parent(), Some(runtime.as_path()), "{xdg:?}");
    assert!(roots.iter().all(|root| *root == roots[0]), "{xdg:?}");
}

const META_NAMES: [&str; 4] = ["host.json", "bindings", "bindings.json", "password"];

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        out.push(path.clone());
        if is_dir {
            walk(&path, out);
        }
    }
}

/// The sandbox-writable dir a host URI's control socket lives in.
fn socket_dir_of(uri: &str) -> PathBuf {
    let base = uri.split_once('#').map_or(uri, |(base, _)| base);
    let sock = base.strip_prefix("unix://").expect("a unix control URI");
    Path::new(sock).parent().expect("socket dir").to_path_buf()
}

fn instance_id_of(uri: &str) -> &str {
    uri.rsplit_once('#').expect("a URI naming its instance").1
}

/// Daemon metadata lives only in the private `private_root/<instance>`; the sandbox-mounted `agent-home` holds sockets alone.
fn assert_metadata_private(
    world: &World,
    private_root: &Path,
    uri: &str,
    expected: &[&str],
    allowed_in_socket_dir: &[&str],
) {
    let mut all = Vec::new();
    walk(&world.state, &mut all);
    let named: Vec<&PathBuf> = all
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| META_NAMES.contains(&name))
        })
        .collect();
    let agent_home = world.state.join("agent-home");
    let exposed: Vec<_> = named
        .iter()
        .filter(|path| path.starts_with(&agent_home))
        .collect();
    assert!(exposed.is_empty(), "metadata under agent-home: {exposed:?}");
    let private = private_root.join(instance_id_of(uri));
    for name in expected {
        assert!(
            private.join(name).exists(),
            "{name} missing from the daemon-private {private:?}"
        );
    }
    let socket_dir = socket_dir_of(uri);
    assert!(socket_dir.starts_with(&agent_home), "{socket_dir:?}");
    assert!(!private.starts_with(&agent_home), "{private:?}");
    for entry in std::fs::read_dir(&socket_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            allowed_in_socket_dir.contains(&name.as_str()),
            "{name} in the sandbox-visible socket dir {socket_dir:?}"
        );
    }
}

/// No host process argv carries `BEARER`, and at least one names `sock`, so the launcher was in the scan.
fn assert_bearer_absent_from_argv(sock: &Path) {
    let sock = sock.to_string_lossy();
    let (mut launchers, mut scanned) = (0, 0);
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        scanned += 1;
        let cmdline = String::from_utf8_lossy(&cmdline);
        assert!(
            !cmdline.contains(BEARER),
            "bearer in /proc/{:?}/cmdline",
            entry.file_name()
        );
        launchers += usize::from(cmdline.contains(&*sock));
    }
    assert!(scanned > 0, "scanned no /proc cmdlines");
    assert!(launchers > 0, "no launcher argv names {sock}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_fails_closed_without_bwrap_unless_explicitly_overridden() {
    let world = World::new(CODEX_AGENT);
    let k = key("codex", CODEX_AGENT);
    let closed = CodexAppServer::new(Arc::new(ProcfsHost), world.codex_config(missing_bwrap()));
    let refused = closed.prepare(&k, &world.spec(false)).await;
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    world.assert_never_executed();

    let open = CodexAppServer::new(
        Arc::new(ProcfsHost),
        world.codex_config(missing_bwrap().with_allow_uncontained_local_workers(true)),
    );
    let spec = world.spec(false);
    let prepared = open.prepare(&k, &spec).await.expect("override launches");
    let launch = open
        .spawn(&k, &spec, &SessionBinding::fresh(prepared))
        .await
        .expect("override spawns a thread");
    assert_eq!(
        open.containment_mode(&launch),
        Some(ContainmentMode::UncontainedOverride)
    );
    assert!(
        world.report_path().exists(),
        "the overridden host never ran"
    );
    assert_eq!(
        open.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opencode_fails_closed_without_bwrap_unless_explicitly_overridden() {
    let world = World::new(OPENCODE_AGENT);
    let k = key("opencode", OPENCODE_AGENT);
    let closed = OpenCodeServe::new(
        Arc::new(ProcfsHost),
        world.opencode_config(missing_bwrap(), None),
    );
    let refused = closed.prepare(&k, &world.spec(false)).await;
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    world.assert_never_executed();

    let open = OpenCodeServe::new(
        Arc::new(ProcfsHost),
        world.opencode_config(
            missing_bwrap().with_allow_uncontained_local_workers(true),
            None,
        ),
    );
    let prepared = open
        .prepare(&k, &world.spec(false))
        .await
        .expect("override launches");
    assert!(
        prepared
            .control_channel_uri
            .as_deref()
            .is_some_and(|uri| uri.starts_with("http://127.0.0.1:")),
        "{prepared:?}"
    );
    assert!(
        world.report_path().exists(),
        "the overridden host never ran"
    );
    let slot = format!("acct\u{0}{OPENCODE_AGENT}");
    assert_eq!(open.supervisor().remove(&slot).await, Ok(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_host_runs_under_bwrap_without_daemon_secrets() {
    let Some(policy) = bwrap_policy() else { return };
    let world = World::new(CODEX_AGENT);
    let adapter = CodexAppServer::new(Arc::new(ProcfsHost), world.codex_config(policy));
    let k = key("codex", CODEX_AGENT);
    let spec = world.spec(true);
    let prepared = adapter.prepare(&k, &spec).await.expect("contained prepare");
    let launch = adapter
        .spawn(&k, &spec, &SessionBinding::fresh(prepared))
        .await
        .expect("contained spawn reads the sealed bearer, answers initialize and thread/start");
    assert_eq!(
        adapter.containment_mode(&launch),
        Some(ContainmentMode::Contained)
    );
    assert_isolated(&world.report(), CODEX_AGENT, &world.worktree, true);
    let uri = launch.control_channel_uri.clone().expect("control uri");
    assert_metadata_private(
        &world,
        &world.state.join("codex"),
        &uri,
        &["host.json", "bindings"],
        &[
            "app.sock",
            "requests.jsonl",
            "cli.json",
            "mcp.jsonl",
            "bridge.stderr",
        ],
    );
    let record: Value = serde_json::from_slice(
        &std::fs::read(
            world
                .state
                .join("codex")
                .join(instance_id_of(&uri))
                .join("host.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let pid = record["pid"].as_u64().expect("host.json pid");
    let launcher = std::fs::read(format!("/proc/{pid}/cmdline")).expect("launcher is alive");
    assert!(
        String::from_utf8_lossy(&launcher).contains("bwrap"),
        "host.json pid {pid} is not the bwrap launcher"
    );
    assert_bearer_absent_from_argv(&socket_dir_of(&uri).join("app.sock"));
    assert_eq!(
        adapter.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opencode_host_runs_under_bwrap_behind_a_control_socket_without_daemon_secrets() {
    let Some(policy) = bwrap_policy() else { return };
    let bridge = McpBridge {
        command: bridge_binary().display().to_string(),
        args: vec!["stdio".into()],
    };
    let world = World::new(OPENCODE_AGENT);
    let adapter = OpenCodeServe::new(
        Arc::new(ProcfsHost),
        world.opencode_config(policy, Some(bridge)),
    );
    let k = key("opencode", OPENCODE_AGENT);
    let spec = world.spec(true);
    let prepared = adapter.prepare(&k, &spec).await.expect("contained prepare");
    let uri = prepared.control_channel_uri.clone().expect("control uri");
    assert!(
        uri.starts_with("unix://"),
        "ingress-exec did not bridge --unshare-net: {uri}"
    );
    adapter
        .spawn(&k, &spec, &SessionBinding::fresh(prepared))
        .await
        .expect("contained spawn reaches the host over its control socket");

    assert_isolated(&world.report(), OPENCODE_AGENT, &world.worktree, false);
    assert_xdg_isolated(&world.report(), &world);
    assert_metadata_private(
        &world,
        &world.state.join("opencode"),
        &uri,
        &["host.json", "bindings.json", "password"],
        &["control.sock"],
    );
    assert_bearer_absent_from_argv(&socket_dir_of(&uri).join("control.sock"));
    let log = world.opencode_log();
    let started = log
        .iter()
        .find(|entry| entry["started"] == true)
        .expect("host started");
    let server = &started["config"]["mcp"]["akort"];
    assert_eq!(server["command"][0], bridge_binary().display().to_string());
    assert_eq!(server["command"][1], "stdio");
    assert_eq!(
        server["command"][2],
        world.mcp_sock(OPENCODE_AGENT).display().to_string()
    );
    assert!(server.get("environment").is_none(), "bearer in host config");
    assert_eq!(started["env_has_agent_token"], false);
    let put = log
        .iter()
        .find(|entry| entry.get("mcp_put").is_some())
        .expect("session registered no MCP server");
    let folder = world.worktree.display().to_string();
    assert_eq!(put["location"], folder);
    assert_eq!(
        put["query"],
        serde_json::json!({ "location[directory]": folder })
    );

    let slot = format!("acct\u{0}{OPENCODE_AGENT}");
    assert_eq!(adapter.supervisor().remove(&slot).await, Ok(true));
}
