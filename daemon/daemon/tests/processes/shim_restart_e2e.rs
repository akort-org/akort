#![cfg(unix)]

//! Real-process mid-turn SIGKILL restart E2E proof for `akortd` + `akort-shim` + `akort-mcp-bridge`.

use crate::common;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use akort_client::{AkortClient, BackendMode};
use akort_daemon_containment::containment::{ContainmentPolicy, probe_containment_available};
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use akort_proto::v1::client_frame::Frame as Out;
use akort_proto::v1::server_frame::Frame as In;
use akort_shim::client::ShimClient;
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

const FAKE_CLAUDE: &str = include_str!("../provider_adapters_e2e/fixtures/claude/fake-claude.sh");
const OWNER_DEVICE: &str = "desktop-local";
const WORKSPACE_ID: &str = "ws-shim-e2e";
const TURN_PROMPT: &str = "hello-sigkill-mid-turn";
const TEST_TIMEOUT: Duration = Duration::from_secs(60);
const READY_TIMEOUT: Duration = Duration::from_secs(25);
const STEP_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

// Runs akort-mcp-bridge across akortd SIGKILL+restart (proving B1 HMAC key, RO socket dir rebind, 404 re-init), then releases fake-claude's inner gate.
const WRAPPER_SCRIPT: &str = r#"#!/bin/sh
set -u

worktree=${AKORT_WORKTREE:?AKORT_WORKTREE missing}
export FAKE_CLAUDE_LOG="$worktree/fake-claude.log"
export FAKE_CLAUDE_GATE="$worktree/inner.gate"

parse_mcp_config() {
  mcp=""
  while [ $# -gt 0 ]; do
    if [ "$1" = "--mcp-config" ] && [ $# -ge 2 ]; then
      mcp=$2
      break
    fi
    shift
  done
  printf '%s' "$mcp"
}

mcp_json=$(parse_mcp_config "$@")
bridge_cmd=$(printf '%s' "$mcp_json" | sed -n 's/.*"command":"\([^"]*\)".*/\1/p')
bridge_sock=$(printf '%s' "$mcp_json" | sed -n 's/.*"args":\["stdio","\([^"]*\)"\].*/\1/p')

(
  exec </dev/null >/dev/null 2>"$worktree/mcp-helper.err"
  set -u
  if [ -z "$bridge_cmd" ] || [ -z "$bridge_sock" ]; then
    echo "failed to parse --mcp-config: $mcp_json" >&2
    exit 1
  fi
  printf '%s\n' "$bridge_cmd" >"$worktree/mcp-bridge.cmd"
  printf '%s\n' "$bridge_sock" >"$worktree/mcp-bridge.sock"

  fifo="$worktree/mcp.in"
  out="$worktree/mcp.out"
  err="$worktree/mcp.err"
  rm -f "$fifo" "$out" "$err"
  mkfifo "$fifo"
  : >"$out"

  "$bridge_cmd" stdio "$bridge_sock" <"$fifo" >"$out" 2>"$err" &
  bridge_pid=$!
  exec 3>"$fifo"

  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"shim-restart-e2e","version":"1.0"}}}' >&3
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}' >&3
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' >&3

  waited=0
  while ! grep -Eq '"id"[[:space:]]*:[[:space:]]*2([[:space:]]*[,}])' "$out"; do
    sleep 0.05
    waited=$((waited + 1))
    if [ "$waited" -ge 300 ]; then
      echo "timed out waiting for pre-restart MCP tools/list response" >&2
      break
    fi
  done
  printf 'pre-ok\n' >"$worktree/mcp-pre.done"

  while [ -e "$worktree/outer.gate" ]; do
    sleep 0.05
  done

  printf '%s\n' '{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}' >&3

  waited=0
  while ! grep -Eq '"id"[[:space:]]*:[[:space:]]*3([[:space:]]*[,}])' "$out"; do
    sleep 0.05
    waited=$((waited + 1))
    if [ "$waited" -ge 300 ]; then
      echo "timed out waiting for post-restart MCP tools/list response" >&2
      break
    fi
  done

  exec 3>&-
  wait "$bridge_pid"
  rc=$?
  printf '%s\n' "$rc" >"$worktree/mcp-post.done"
  rm -f "$worktree/inner.gate"
) &

exec "$worktree/fake-claude.sh" "$@"
"#;

struct ShortDir(PathBuf);

impl ShortDir {
    fn new(label: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        // Short root keeps agent-sockets/<agent>/mcp.sock and shims/<id>.sock under SUN_LEN.
        let path = PathBuf::from(format!("/tmp/aksr-{label}-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&path).expect("create short temp dir");
        Self(canonical(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ShimCleanupGuard(PathBuf);

impl Drop for ShimCleanupGuard {
    fn drop(&mut self) {
        let shims_dir = self.0.join(akort_shim::SHIMS_DIR);
        let Ok(sockets) = ShimClient::list(&shims_dir) else {
            return;
        };
        if sockets.is_empty() {
            return;
        }
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                for socket in sockets {
                    let inspected = timeout(Duration::from_secs(1), ShimClient::inspect(&socket))
                        .await
                        .ok()
                        .and_then(Result::ok);
                    let _ =
                        timeout(Duration::from_secs(2), ShimClient::admin_shutdown(&socket)).await;
                    if let Some(status) = inspected {
                        if let Some(pid) = raw_pid(status.shim_pid) {
                            let _ = kill_process(pid, Signal::KILL);
                        }
                        if let Some(child_pid) = status.child_pid.and_then(raw_pid) {
                            let _ = kill_process(child_pid, Signal::KILL);
                        }
                    }
                    let _ = std::fs::remove_file(&socket);
                }
            });
        })
        .join();
    }
}

struct AkortdProcess {
    label: &'static str,
    child: Option<Child>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
}

impl AkortdProcess {
    async fn spawn(
        label: &'static str,
        state_dir: &Path,
        worktree: &Path,
        adapter_bin: &Path,
        bridge_bin: &Path,
        shim_bin: &Path,
        allow_uncontained: bool,
    ) -> (Self, String) {
        let mut cmd = Process::new(env!("CARGO_BIN_EXE_akortd"));
        cmd.env_remove("AKORT_COORD_URL")
            .env("RUST_LOG", "info")
            .env(akort_shim::ENV_SHIM_BIN, shim_bin)
            .arg("--state-dir")
            .arg(state_dir)
            .arg("--seed-atlas")
            .arg("--update-check-interval-secs")
            .arg("0")
            .arg("--workspace")
            .arg(format!("{WORKSPACE_ID}={}", worktree.display()))
            .arg("--adapter-bin")
            .arg(format!("claude={}", adapter_bin.display()))
            .arg("--mcp-bridge")
            .arg(bridge_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if allow_uncontained {
            cmd.arg("--allow-uncontained-local-workers");
        }
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|err| panic!("spawn {label}: {err}"));
        let stdout = child.stdout.take().expect("akortd stdout");
        let stderr = child.stderr.take().expect("akortd stderr");
        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let stderr_capture = stderr_lines.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[{label} stderr] {line}");
                if let Ok(mut buf) = stderr_capture.lock() {
                    if buf.len() >= 200 {
                        buf.remove(0);
                    }
                    buf.push(line);
                }
            }
        });
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            let mut tx = Some(tx);
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                eprintln!("[{label} stdout] {line}");
                if line.starts_with("akortd ready environment=")
                    && let Some(tx) = tx.take()
                {
                    let _ = tx.send(line);
                }
            }
        });
        let proc = Self {
            label,
            child: Some(child),
            stderr_lines,
        };
        let ready = timeout(READY_TIMEOUT, rx)
            .await
            .unwrap_or_else(|_| panic!("{label} timed out waiting for ready\n{}", proc.dump_logs()))
            .unwrap_or_else(|_| panic!("{label} exited before ready\n{}", proc.dump_logs()));
        (proc, ready)
    }

    fn dump_logs(&self) -> String {
        self.stderr_lines
            .lock()
            .map(|lines| lines.join("\n"))
            .unwrap_or_default()
    }

    fn pid(&self) -> u32 {
        self.child
            .as_ref()
            .unwrap_or_else(|| panic!("{} already exited", self.label))
            .id()
    }

    fn sigkill(&mut self) {
        let mut child = self
            .child
            .take()
            .unwrap_or_else(|| panic!("{} already exited", self.label));
        let pid = raw_pid(child.id()).expect("valid akortd pid");
        kill_process(pid, Signal::KILL).expect("send SIGKILL to akortd");
        let status = child.wait().expect("reap SIGKILLed akortd");
        assert_eq!(
            status.signal(),
            Some(9),
            "{} must terminate by SIGKILL, got {status:?}",
            self.label
        );
    }

    async fn sigterm_and_wait(&mut self) {
        let pid = {
            let child = self
                .child
                .as_ref()
                .unwrap_or_else(|| panic!("{} already exited", self.label));
            raw_pid(child.id()).expect("valid akortd pid")
        };
        kill_process(pid, Signal::TERM).expect("send SIGTERM to akortd");
        let label = self.label;
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            let maybe_status = self
                .child
                .as_mut()
                .expect("akortd child present")
                .try_wait()
                .expect("poll akortd exit");
            if let Some(status) = maybe_status {
                self.child = None;
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "{label} did not exit cleanly within 15s of SIGTERM\n{}",
                self.dump_logs()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert!(
            status.success(),
            "{label} must exit cleanly on SIGTERM, got {status:?}\n{}",
            self.dump_logs()
        );
    }
}

impl Drop for AkortdProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Some(pid) = raw_pid(child.id()) {
                let _ = kill_process(pid, Signal::KILL);
            }
            let _ = child.wait();
        }
    }
}

fn raw_pid(pid: u32) -> Option<Pid> {
    i32::try_from(pid).ok().and_then(Pid::from_raw)
}

fn pid_alive(pid: u32) -> bool {
    raw_pid(pid).is_some_and(|typed| test_kill_process(typed).is_ok())
}

fn canonical(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

fn build_workspace_binary(package: &str, env_override: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(env_override) {
        let path = PathBuf::from(path);
        assert!(path.is_file(), "{env_override} {path:?} is not a file");
        return canonical(path);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Process::new(cargo)
        .args(["build", "-p", package, "--message-format=json"])
        .stderr(Stdio::inherit())
        .output()
        .unwrap_or_else(|err| panic!("run cargo build for {package}: {err}"));
    assert!(output.status.success(), "cargo build -p {package} failed");
    let built = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|msg| msg["reason"] == "compiler-artifact")
        .filter(|msg| msg["target"]["name"] == package)
        .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
        .next_back()
        .unwrap_or_else(|| panic!("cargo reported no {package} executable; set {env_override}"));
    canonical(built)
}

fn shim_binary() -> PathBuf {
    static SHIM: OnceLock<PathBuf> = OnceLock::new();
    SHIM.get_or_init(|| build_workspace_binary("akort-shim", akort_shim::ENV_SHIM_BIN))
        .clone()
}

fn bridge_binary() -> PathBuf {
    static BRIDGE: OnceLock<PathBuf> = OnceLock::new();
    BRIDGE
        .get_or_init(|| build_workspace_binary("akort-mcp-bridge", "AKORT_MCP_BRIDGE_BIN"))
        .clone()
}

fn rid() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn local_target() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    }
}

fn command_meta(target: v1::Target) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(target),
        expected_revision: 0,
        device_id: OWNER_DEVICE.into(),
    })
}

fn assert_completed(receipt: &v1::Receipt, what: &str) {
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{what} must complete: {receipt:?}"
    );
}

fn assert_accepted(receipt: &v1::Receipt, what: &str) {
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Accepted as i32),
        "{what} must be accepted: {receipt:?}"
    );
}

fn parse_ready_field<'a>(ready: &'a str, key: &str) -> &'a str {
    let prefix = format!("{key}=");
    ready
        .split_whitespace()
        .find_map(|field| field.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("ready line missing {key}: {ready}"))
}

async fn connect_owner(state_dir: &Path) -> Arc<dyn AkortClient> {
    let backend = BackendMode::local_ipc(state_dir).expect("local ipc backend");
    let connected = backend
        .connect_with_token_file(None, "owner", OWNER_DEVICE)
        .await
        .expect("connect owner over akortd.sock");
    connected.client
}

async fn fetch_transcript(
    client: &Arc<dyn AkortClient>,
    thread_id: &str,
) -> Vec<v1::TranscriptItem> {
    let resp = client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    thread_id: Some(thread_id.to_owned()),
                    ..local_target()
                }),
                page: Some(v1::PageRequest {
                    page_size: 200,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("list_transcript");
    resp.rows
}

async fn fetch_agent(client: &Arc<dyn AkortClient>, root_id: &str) -> v1::Agent {
    let resp = client
        .list_subtree(v1::ListSubtreeRequest {
            root_id: root_id.to_owned(),
            min_depth: 0,
            max_depth: 1,
            window: Some(v1::Window {
                target: Some(local_target()),
                page: Some(v1::PageRequest {
                    page_size: 50,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })
        .await
        .expect("list_subtree");
    resp.rows
        .into_iter()
        .find(|agent| agent.r#ref.as_ref().is_some_and(|r| r.id == root_id))
        .unwrap_or_else(|| panic!("agent {root_id} missing from subtree"))
}

fn transcript_texts(items: &[v1::TranscriptItem]) -> Vec<(Option<i32>, String, String)> {
    items
        .iter()
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some((
                seg.author_role,
                item.r#ref
                    .as_ref()
                    .map(|r| r.id.clone())
                    .unwrap_or_default(),
                seg.text.clone(),
            )),
            _ => None,
        })
        .collect()
}

fn transcript_tools(items: &[v1::TranscriptItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Tool(tool)) => Some(tool.tool_key.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn verify_shim_and_child_alive(shim_pid: u32, expected_child_pid: u32) {
    assert!(pid_alive(shim_pid), "shim PID {shim_pid} must be alive");
    let children: Vec<u32> = std::fs::read_dir(format!("/proc/{shim_pid}/task"))
        .unwrap_or_else(|err| panic!("read /proc/{shim_pid}/task: {err}"))
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("children")).ok())
        .flat_map(|text| {
            text.split_whitespace()
                .filter_map(|tok| tok.parse::<u32>().ok())
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        children.contains(&expected_child_pid),
        "expected live child PID {expected_child_pid} under /proc/{shim_pid}/task/*/children, found {children:?}"
    );
    assert!(
        pid_alive(expected_child_pid),
        "shim child PID {expected_child_pid} must be alive"
    );
}

#[cfg(not(target_os = "linux"))]
fn verify_shim_and_child_alive(shim_pid: u32, expected_child_pid: u32) {
    assert!(pid_alive(shim_pid), "shim PID {shim_pid} must be alive");
    assert!(
        pid_alive(expected_child_pid),
        "shim child PID {expected_child_pid} must be alive"
    );
}

async fn assert_refused_before_state(akortd: &Path, shim_env: Option<&Path>, sibling: &Path) {
    let state_dir = sibling.with_file_name("state");
    let mut cmd = tokio::process::Command::new(akortd);
    cmd.env_remove("AKORT_COORD_URL")
        .env_remove(akort_shim::ENV_SHIM_BIN)
        .arg("--state-dir")
        .arg(&state_dir)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(path) = shim_env {
        cmd.env(akort_shim::ENV_SHIM_BIN, path);
    }
    let output = timeout(STEP_TIMEOUT, cmd.output())
        .await
        .expect("akortd must refuse, not serve")
        .expect("run akortd");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(akort_shim::ENV_SHIM_BIN), "{stderr}");
    assert!(stderr.contains(&sibling.display().to_string()), "{stderr}");
    assert!(!state_dir.exists(), "refused before any state is created");
}

#[tokio::test]
async fn akortd_refuses_an_unusable_shim_before_it_creates_state() {
    let dir = ShortDir::new("refuse");
    let sibling = dir.path().join(akort_shim::BINARY_NAME);
    let akortd = Path::new(env!("CARGO_BIN_EXE_akortd"));
    assert_refused_before_state(akortd, Some(&sibling), &sibling).await;

    // Only a release build refuses a merely absent shim.
    if !cfg!(debug_assertions) {
        let alone = dir.path().join("akortd");
        std::fs::copy(akortd, &alone).expect("copy akortd away from its siblings");
        assert_refused_before_state(&alone, None, &sibling).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn akortd_sigkill_mid_turn_child_survives_and_streams_final_output() {
    let shim_bin = shim_binary();
    let bridge_bin = bridge_binary();

    timeout(TEST_TIMEOUT, async move {
        let root = ShortDir::new("e2e");
        let state_dir = root.path().join("s");
        let worktree = root.path().join("w");
        std::fs::create_dir_all(&state_dir).expect("create state_dir");
        std::fs::create_dir_all(&worktree).expect("create worktree");
        let _shim_cleanup = ShimCleanupGuard(state_dir.clone());

        let fake_claude_path = worktree.join("fake-claude.sh");
        common::write_program(&fake_claude_path, FAKE_CLAUDE);

        let wrapper_path = worktree.join("fake-claude-wrapper.sh");
        common::write_program(&wrapper_path, WRAPPER_SCRIPT);

        let outer_gate = worktree.join("outer.gate");
        let inner_gate = worktree.join("inner.gate");
        std::fs::write(&outer_gate, b"hold").expect("write outer.gate");
        std::fs::write(&inner_gate, b"hold").expect("write inner.gate");

        let bwrap_available = match probe_containment_available(&ContainmentPolicy::new()) {
            Ok(_) => {
                eprintln!("shim_restart_e2e: using REAL Linux bwrap containment");
                true
            }
            Err(reason) => {
                akort_daemon_kernel::test_support::without_rig(format!(
                    "bwrap unavailable ({reason}); falling back to --allow-uncontained-local-workers"
                ));
                false
            }
        };
        let allow_uncontained = !bwrap_available;

        // (1) Spawn akortd #1, create project/mission/agent over real gRPC IPC, and send a turn.
        let (mut akortd1, ready1) = AkortdProcess::spawn(
            "akortd#1",
            &state_dir,
            &worktree,
            &wrapper_path,
            &bridge_bin,
            &shim_bin,
            allow_uncontained,
        )
        .await;
        assert_eq!(parse_ready_field(&ready1, "environment"), ids::ENV_LOCAL);
        let client1 = connect_owner(&state_dir).await;

        let project_receipt = client1
            .upsert_project(v1::UpsertProjectRequest {
                meta: command_meta(local_target()),
                name: WORKSPACE_ID.into(),
                workspace_ref: Some(v1::Ref {
                    kind: "workspace".into(),
                    id: WORKSPACE_ID.into(),
                    revision: 0,
                    environment_id: ids::ENV_LOCAL.into(),
                }),
                settings: None,
            })
            .await
            .expect("upsert_project");
        assert_completed(&project_receipt, "UpsertProject");
        let project_id = project_receipt.result.expect("project ref").id;

        let mission_receipt = client1
            .create_mission(v1::CreateMissionRequest {
                meta: command_meta(v1::Target {
                    project_id: Some(project_id),
                    ..local_target()
                }),
                goal: String::new(),
                title: Some("shim-restart-e2e".into()),
                stages_ref: None,
                runtime_mode: Some(v1::RuntimeMode::FullAccess as i32),
                interaction_mode: Some(v1::InteractionMode::Default as i32),
                worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
                initial_route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CLAUDE.into(),
                    model_key: ids::MODEL_CLAUDE_OPUS.into(),
                    pool_key: ids::POOL_CLAUDE.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                target_folders: Vec::new(),
            })
            .await
            .expect("create_mission");
        assert_completed(&mission_receipt, "CreateMission");
        let mission_id = mission_receipt.result.expect("mission ref").id;

        let missions = client1
            .list_missions(v1::ListMissionsRequest {
                window: Some(v1::Window {
                    target: Some(local_target()),
                    page: Some(v1::PageRequest {
                        page_size: 200,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })
            .await
            .expect("list_missions");
        let mission = missions
            .rows
            .into_iter()
            .find(|m| m.r#ref.as_ref().is_some_and(|r| r.id == mission_id))
            .expect("created mission listed");
        let root_id = mission.root_id;
        let root_agent = fetch_agent(&client1, &root_id).await;
        let thread_id = root_agent.thread_id;
        assert_eq!(root_agent.state, Some(v1::AgentState::Waiting as i32));

        let agent_target = v1::Target {
            entity_id: Some(root_id.clone()),
            thread_id: Some(thread_id.clone()),
            ..local_target()
        };
        let body = TURN_PROMPT.as_bytes().to_vec();
        let staged = client1
            .stage_batch(v1::StageBatchRequest {
                meta: command_meta(agent_target.clone()),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(&body),
                chunk: body,
                final_chunk: true,
            })
            .await
            .expect("stage_batch");
        assert_completed(&staged, "StageBatch");

        let send_receipt = client1
            .send(v1::SendRequest {
                meta: command_meta(agent_target.clone()),
                message_ref: staged.result,
                ..Default::default()
            })
            .await
            .expect("send");
        assert_accepted(&send_receipt, "Send");

        // (2) Wait for pre-restart partial output + tool summary in akortd #1's transcript and pre-restart MCP probe.
        let is_partial = |text: &str| text.starts_with("echo[1]: ") && text.contains(TURN_PROMPT);
        let is_final =
            |text: &str| text.starts_with("after-gate[1]: ") && text.contains(TURN_PROMPT);
        let pre_done_path = worktree.join("mcp-pre.done");
        let deadline = Instant::now() + STEP_TIMEOUT;
        let (pre_partial_id, pre_partial_text) = loop {
            let items = fetch_transcript(&client1, &thread_id).await;
            let texts = transcript_texts(&items);
            let tools = transcript_tools(&items);
            let found_partial = texts
                .iter()
                .find(|(role, _, text)| {
                    *role == Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32)
                        && is_partial(text)
                })
                .map(|(_, id, text)| (id.clone(), text.clone()));
            if let Some(found) = found_partial
                && tools.iter().any(|key| key == "mcp__akort__status")
                && pre_done_path.is_file()
            {
                break found;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pre-restart partial output and MCP probe\ntranscript={texts:?}\ntools={tools:?}\npre_done={}\nmcp_err={}\nhelper_err={}\nakortd1={}",
                pre_done_path.is_file(),
                std::fs::read_to_string(worktree.join("mcp.err")).unwrap_or_default(),
                std::fs::read_to_string(worktree.join("mcp-helper.err")).unwrap_or_default(),
                akortd1.dump_logs()
            );
            sleep(POLL_INTERVAL).await;
        };

        let agent_before_kill = fetch_agent(&client1, &root_id).await;
        assert_eq!(
            agent_before_kill.state,
            Some(v1::AgentState::Running as i32),
            "agent must still be mid-turn (Running) before SIGKILL"
        );

        let hmac_key_path = state_dir.join("mcp.hmac.key");
        let hmac_key_before = std::fs::read(&hmac_key_path).expect("read persisted mcp.hmac.key");
        assert_eq!(hmac_key_before.len(), 32, "mcp.hmac.key must be 32 bytes");
        assert_eq!(
            std::fs::metadata(&hmac_key_path)
                .expect("stat mcp.hmac.key")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "mcp.hmac.key must be mode 0600"
        );

        let shims_dir = state_dir.join(akort_shim::SHIMS_DIR);
        let sockets_before = ShimClient::list(&shims_dir).expect("list shims before SIGKILL");
        assert_eq!(
            sockets_before.len(),
            1,
            "expected exactly 1 live shim socket before SIGKILL: {sockets_before:?}"
        );
        let shim_sock = sockets_before[0].clone();

        // (3) Send real SIGKILL to akortd #1 and await its exit.
        let akortd1_pid = akortd1.pid();
        drop(client1);
        akortd1.sigkill();
        assert!(
            !pid_alive(akortd1_pid),
            "akortd #1 PID {akortd1_pid} must be dead after SIGKILL"
        );

        // (4) Verify akort-shim and its child (bwrap/fake-claude) survived SIGKILL intact.
        let status_after_kill = {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let status = ShimClient::inspect(&shim_sock)
                    .await
                    .expect("inspect surviving shim after akortd #1 SIGKILL");
                if !status.attached {
                    break status;
                }
                assert!(
                    Instant::now() < deadline,
                    "shim never observed akortd #1 disconnect: {status:?}"
                );
                sleep(POLL_INTERVAL).await;
            }
        };
        assert_eq!(status_after_kill.mode, akort_shim::StdioMode::Pipe);
        assert!(status_after_kill.child_alive, "shim child must still be alive");
        assert!(
            status_after_kill.exited.is_none(),
            "shim child must not have exited: {:?}",
            status_after_kill.exited
        );
        let shim_pid = status_after_kill.shim_pid;
        let child_pid = status_after_kill
            .child_pid
            .expect("surviving shim must report child_pid");
        verify_shim_and_child_alive(shim_pid, child_pid);

        // (5) Spawn akortd #2 on the exact same state_dir and verify boot reconciliation reattached the shim.
        let (mut akortd2, ready2) = AkortdProcess::spawn(
            "akortd#2",
            &state_dir,
            &worktree,
            &wrapper_path,
            &bridge_bin,
            &shim_bin,
            allow_uncontained,
        )
        .await;
        let stream_epoch2 = parse_ready_field(&ready2, "epoch").to_owned();

        let hmac_key_after = std::fs::read(&hmac_key_path).expect("read mcp.hmac.key after restart");
        assert_eq!(
            hmac_key_after, hmac_key_before,
            "akortd #2 must reuse persisted 0600 MCP HMAC key (B1)"
        );
        assert_eq!(
            std::fs::metadata(&hmac_key_path)
                .expect("stat mcp.hmac.key after restart")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let sockets_after_boot = ShimClient::list(&shims_dir).expect("list shims after boot");
        assert_eq!(
            sockets_after_boot,
            vec![shim_sock.clone()],
            "boot reconciliation must preserve the live shim without reaping it"
        );
        let status_reattached = ShimClient::inspect(&shim_sock)
            .await
            .expect("inspect shim after akortd #2 boot");
        assert_eq!(status_reattached.shim_pid, shim_pid);
        assert_eq!(status_reattached.child_pid, Some(child_pid));
        assert!(status_reattached.child_alive);
        assert!(
            status_reattached.attached,
            "akortd #2 boot reconciliation must reattach the surviving shim: {status_reattached:?}"
        );
        assert!(status_reattached.exited.is_none());

        let client2 = connect_owner(&state_dir).await;
        let agent_after_boot = fetch_agent(&client2, &root_id).await;
        assert_eq!(
            agent_after_boot.state,
            Some(v1::AgentState::Running as i32),
            "agent must remain mid-turn (Running) on akortd #2 before gate opens"
        );

        // Subscribe to SyncEvents on akortd #2 before opening the gate so every state transition is counted.
        let (sub_tx, sub_rx) = mpsc::channel::<v1::ClientFrame>(8);
        let mut inbound = client2
            .sync_events(ReceiverStream::new(sub_rx))
            .await
            .expect("sync_events on akortd #2");
        sub_tx
            .send(v1::ClientFrame {
                frame: Some(Out::Subscribe(v1::SubscribeRequest {
                    interest_id: "agents".into(),
                    generation: 1,
                    target: Some(local_target()),
                    collection: "agents".into(),
                    filter: String::new(),
                    after_cursor: None,
                    stream_epoch: Some(stream_epoch2),
                    read_proof: None,
                    gateway_read_proof: None,
                })),
            })
            .await
            .expect("send agents subscribe");
        let mut saw_ready = false;
        let mut saw_caught_up = false;
        while !(saw_ready && saw_caught_up) {
            let frame = timeout(Duration::from_secs(5), inbound.next())
                .await
                .expect("sync_events initial handshake timeout")
                .expect("sync_events stream open")
                .expect("sync_events frame ok");
            match frame.frame {
                Some(In::Ready(_)) => saw_ready = true,
                Some(In::CaughtUp(_)) => saw_caught_up = true,
                _ => {}
            }
        }

        // (6) Open the gate so the surviving worker runs its post-restart MCP call via akort-mcp-bridge and finishes the turn.
        std::fs::remove_file(&outer_gate).expect("remove outer.gate");

        // (7) Wait for turn to settle Completed (AgentState::Waiting) once, then verify MCP, transcript (B3), and fake log.
        let mut waiting_transitions = 0usize;
        let settle_deadline = Instant::now() + STEP_TIMEOUT;
        while waiting_transitions == 0 {
            let remaining = settle_deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for turn to settle on akortd #2\nmcp_out={}\nmcp_err={}\nhelper_err={}\nakortd2={}",
                std::fs::read_to_string(worktree.join("mcp.out")).unwrap_or_default(),
                std::fs::read_to_string(worktree.join("mcp.err")).unwrap_or_default(),
                std::fs::read_to_string(worktree.join("mcp-helper.err")).unwrap_or_default(),
                akortd2.dump_logs()
            );
            let next_frame = timeout(remaining, inbound.next())
                .await
                .expect("sync_events settle timeout")
                .expect("sync_events stream closed before settle")
                .expect("sync_events frame error");
            if let Some(In::Delta(delta)) = next_frame.frame
                && let Some(v1::event::Change::Agent(agent)) = delta.event.and_then(|e| e.change)
                && agent.r#ref.as_ref().is_some_and(|r| r.id == root_id)
            {
                let state = agent.state.and_then(|raw| v1::AgentState::try_from(raw).ok());
                assert_ne!(
                    state,
                    Some(v1::AgentState::Failed),
                    "agent must settle Completed, not Failed: {agent:?}"
                );
                if state == Some(v1::AgentState::Waiting) {
                    waiting_transitions += 1;
                }
            }
        }
        // Drain briefly to confirm no duplicate Waiting transition arrives.
        let quiet_until = Instant::now() + Duration::from_millis(300);
        while let Ok(Some(Ok(frame))) =
            timeout(quiet_until.saturating_duration_since(Instant::now()), inbound.next()).await
        {
            if let Some(In::Delta(delta)) = frame.frame
                && let Some(v1::event::Change::Agent(agent)) = delta.event.and_then(|e| e.change)
                && agent.r#ref.as_ref().is_some_and(|r| r.id == root_id)
                && agent.state == Some(v1::AgentState::Waiting as i32)
            {
                waiting_transitions += 1;
            }
        }
        assert_eq!(
            waiting_transitions, 1,
            "turn must settle Completed (Running -> Waiting) exactly once"
        );
        drop(sub_tx);
        drop(inbound);

        let agent_settled = fetch_agent(&client2, &root_id).await;
        assert_eq!(agent_settled.state, Some(v1::AgentState::Waiting as i32));

        // Verify post-restart MCP call succeeded with persisted HMAC key (B1) and 404 session re-init.
        let recorded_bridge =
            std::fs::read_to_string(worktree.join("mcp-bridge.cmd")).expect("read mcp-bridge.cmd");
        assert_eq!(
            Path::new(recorded_bridge.trim()),
            bridge_bin.as_path(),
            "worker must invoke the configured akort-mcp-bridge binary"
        );
        let post_done_path = worktree.join("mcp-post.done");
        let post_rc = std::fs::read_to_string(&post_done_path)
            .unwrap_or_else(|err| panic!("missing {}: {err}", post_done_path.display()));
        assert_eq!(
            post_rc.trim(),
            "0",
            "akort-mcp-bridge must exit cleanly with status 0; stderr={}",
            std::fs::read_to_string(worktree.join("mcp.err")).unwrap_or_default()
        );
        let mcp_out = std::fs::read_to_string(worktree.join("mcp.out")).expect("read mcp.out");
        let mcp_responses: Vec<serde_json::Value> = mcp_out
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line)
                    .unwrap_or_else(|err| panic!("invalid JSON-RPC line {line:?}: {err}"))
            })
            .collect();
        for expected_id in [1i64, 2, 3] {
            let resp = mcp_responses
                .iter()
                .find(|msg| msg["id"].as_i64() == Some(expected_id))
                .unwrap_or_else(|| {
                    panic!("missing MCP response id={expected_id} in {mcp_responses:?}")
                });
            assert!(
                resp.get("error").is_none(),
                "MCP response id={expected_id} must not error: {resp}"
            );
            assert!(
                resp.get("result").is_some(),
                "MCP response id={expected_id} must carry a result: {resp}"
            );
        }
        let pre_tools = mcp_responses
            .iter()
            .find(|msg| msg["id"].as_i64() == Some(2))
            .and_then(|msg| msg["result"]["tools"].as_array())
            .expect("pre-restart tools/list result.tools array");
        let post_tools = mcp_responses
            .iter()
            .find(|msg| msg["id"].as_i64() == Some(3))
            .and_then(|msg| msg["result"]["tools"].as_array())
            .expect("post-restart tools/list result.tools array");
        assert!(
            !pre_tools.is_empty() && !post_tools.is_empty(),
            "both pre- and post-restart MCP tools/list must return tools: pre={}, post={}",
            pre_tools.len(),
            post_tools.len()
        );

        // Verify BOTH pre-restart partial and post-restart final text survive without overwrite (B3).
        let final_items = fetch_transcript(&client2, &thread_id).await;
        let final_texts = transcript_texts(&final_items);
        let agent_texts: Vec<(&str, &str)> = final_texts
            .iter()
            .filter(|(role, _, _)| {
                *role == Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32)
            })
            .map(|(_, id, text)| (id.as_str(), text.as_str()))
            .collect();
        assert!(
            agent_texts
                .iter()
                .any(|(id, text)| *id == pre_partial_id && *text == pre_partial_text),
            "pre-restart partial text must survive byte-for-byte at its original row id {pre_partial_id} without overwrite (B3): {agent_texts:?}"
        );
        assert_eq!(
            agent_texts
                .iter()
                .filter(|(_, text)| is_partial(text))
                .count(),
            1,
            "pre-restart partial text must appear exactly once: {agent_texts:?}"
        );
        assert_eq!(
            agent_texts
                .iter()
                .filter(|(_, text)| is_final(text))
                .count(),
            1,
            "post-restart final text must appear exactly once: {agent_texts:?}"
        );
        let post_final_id = agent_texts
            .iter()
            .find(|(_, text)| is_final(text))
            .map(|(id, _)| *id)
            .expect("post-restart final text row");
        assert_ne!(
            post_final_id, pre_partial_id,
            "post-restart text must advance to a new transcript row instead of overwriting pre-restart row (B3)"
        );

        // Verify SQLite outbox settled once and usage recorded once.
        {
            let db_path = state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE);
            let conn = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .expect("open akortd.sqlite3 read-only");
            let (total_sends, done_sends): (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), COALESCE(SUM(CASE WHEN state = 'done' THEN 1 ELSE 0 END), 0) \
                     FROM outbox WHERE kind = 'send_agent' AND target_id = ?1",
                    [&root_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("query outbox send_agent");
            assert_eq!(
                (total_sends, done_sends),
                (1, 1),
                "send_agent outbox intent must settle Completed once"
            );
            let usage_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM usage_calls WHERE agent_id = ?1",
                    [&root_id],
                    |row| row.get(0),
                )
                .expect("query usage_calls");
            assert_eq!(usage_rows, 1, "turn usage must be recorded exactly once");
        }

        // Verify fake-claude log recorded exactly 1 user message (zero duplicate re-delivery).
        let fake_log =
            std::fs::read_to_string(worktree.join("fake-claude.log")).expect("read fake-claude.log");
        let user_lines: Vec<&str> = fake_log
            .lines()
            .filter(|line| line.starts_with("user "))
            .collect();
        assert_eq!(
            user_lines.len(),
            1,
            "fake-claude.log must record exactly 1 user message: {user_lines:?}"
        );

        // (8) Stop the agent via gRPC on akortd #2 and assert AgentState::Stopped.
        let stop_receipt = client2
            .stop_agent(v1::StopAgentRequest {
                meta: command_meta(agent_target),
                turn_id: String::new(),
            })
            .await
            .expect("stop_agent");
        assert_completed(&stop_receipt, "StopAgent");
        let agent_stopped = fetch_agent(&client2, &root_id).await;
        assert_eq!(
            agent_stopped.state,
            Some(v1::AgentState::Stopped as i32),
            "agent must transition to Stopped after StopAgent"
        );
        drop(client2);

        // (9) Shut down akortd #2 cleanly with SIGTERM (exercising sweep_shims_on_operator_stop) and verify 0 shims/*.sock remain.
        akortd2.sigterm_and_wait().await;
        let remaining_sockets = ShimClient::list(&shims_dir).expect("list shims after shutdown");
        assert!(
            remaining_sockets.is_empty(),
            "0 shims/*.sock files must remain after StopAgent + clean akortd #2 shutdown, found {remaining_sockets:?}"
        );
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while pid_alive(shim_pid) {
            assert!(
                Instant::now() < exit_deadline,
                "shim PID {shim_pid} must exit after operator stop sweep"
            );
            sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("akortd_sigkill_mid_turn_child_survives_and_streams_final_output exceeded 60s timeout");
}
