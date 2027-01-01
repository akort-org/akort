//! A whole akortd with its shim, bridge and sandbox: the memory group of an agent over a crash and an operator stop.

use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Instant;

use akort_client::{AkortClient, BackendMode};
use akort_daemon_containment::containment::{ContainmentPolicy, probe_containment_available};
use akort_daemon_kernel::outbox::OUTBOX_KIND_SEND;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use akort_shim::client::ShimClient;
use rustix::process::{Pid, Signal, kill_process};

use super::rig::{Folder, Groups, LIMIT, gone, placed_in, until};
use crate::common;

const FAKE_CLAUDE: &str = include_str!("../provider_adapters_e2e/fixtures/claude/fake-claude.sh");
/// The gate keeps the turn open, so the agent has work when akortd goes away.
const AGENT: &str = r#"#!/bin/sh
export FAKE_CLAUDE_LOG="$AKORT_WORKTREE/fake-claude.log" FAKE_CLAUDE_GATE="$AKORT_WORKTREE/gate"
exec "$AKORT_WORKTREE/fake-claude.sh" "$@"
"#;
const DEVICE: &str = "desktop-local";
const WORKSPACE: &str = "ws-resources";
/// The least a project may have.
const LIMIT_MIB: u32 = 1024;

/// A program of this workspace that cargo does not build for this package's tests.
fn program(package: &str, given: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(given) {
        return std::fs::canonicalize(path).expect("the given program");
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let built = Command::new(cargo)
        .args(["build", "-p", package, "--message-format=json"])
        .stderr(Stdio::inherit())
        .output()
        .expect("run cargo build");
    assert!(built.status.success(), "cargo build -p {package} failed");
    let messages = String::from_utf8_lossy(&built.stdout);
    let program = messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["target"]["name"] == package)
        .filter_map(|message| message["executable"].as_str().map(PathBuf::from))
        .next_back();
    program.unwrap_or_else(|| panic!("cargo named no {package}; set {given}"))
}

struct Programs {
    shim: PathBuf,
    bridge: PathBuf,
}

/// Killed on drop; what it started is left to the test's groups.
struct Akortd(Child);

impl Akortd {
    fn start(folder: &Folder, programs: &Programs) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_akortd"))
            .env_remove("AKORT_COORD_URL")
            .env("RUST_LOG", "info")
            .env(akort_shim::ENV_SHIM_BIN, &programs.shim)
            .arg("--state-dir")
            .arg(folder.state())
            .args(["--seed-atlas", "--update-check-interval-secs", "0"])
            .arg("--workspace")
            .arg(format!("{WORKSPACE}={}", folder.work().display()))
            .arg("--adapter-bin")
            .arg(format!(
                "claude={}",
                folder.work().join("agent.sh").display()
            ))
            .arg("--mcp-bridge")
            .arg(&programs.bridge)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn akortd");
        let stdout = child.stdout.take().expect("stdout");
        let akortd = Self(child);
        let (ready, is_ready): (_, Receiver<()>) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("akortd ready ") {
                    let _ = ready.send(());
                }
            }
        });
        is_ready.recv_timeout(LIMIT).expect("akortd is ready");
        akortd
    }

    async fn stop(mut self, signal: Signal) -> ExitStatus {
        let pid = i32::try_from(self.0.id()).ok().and_then(Pid::from_raw);
        kill_process(pid.expect("a pid"), signal).expect("signal akortd");
        until("akortd to end", || {
            self.0.try_wait().expect("wait for akortd")
        })
        .await
    }
}

impl Drop for Akortd {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn connect(folder: &Folder) -> Arc<dyn AkortClient> {
    let backend = BackendMode::local_ipc(&folder.state()).expect("local ipc");
    let connected = backend.connect_with_token_file(None, "owner", DEVICE).await;
    connected.expect("connect as the owner").client
}

fn in_project(project: &str) -> v1::Target {
    v1::Target {
        project_id: Some(project.to_owned()),
        ..common::local()
    }
}

fn done(receipt: v1::Receipt) -> v1::Ref {
    common::assert_accepted(&receipt);
    receipt.result.expect("a result")
}

/// A project over the workspace, with [`LIMIT_MIB`].
async fn limited_project(client: &Arc<dyn AkortClient>) -> String {
    let created = client.upsert_project(v1::UpsertProjectRequest {
        meta: common::meta(common::local(), 0),
        name: WORKSPACE.into(),
        workspace_ref: Some(v1::Ref {
            kind: "workspace".into(),
            id: WORKSPACE.into(),
            revision: 0,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        settings: None,
    });
    let project = done(created.await.expect("upsert_project"));
    let limited = client.update_project(v1::UpdateProjectRequest {
        meta: common::meta(in_project(&project.id), project.revision),
        memory_max_mib: Some(LIMIT_MIB),
        ..Default::default()
    });
    done(limited.await.expect("update_project"));
    project.id
}

/// Waits until the owner is shown the limit as applied.
async fn limit_applies(client: &Arc<dyn AkortClient>, project: &str) {
    let deadline = Instant::now() + LIMIT;
    loop {
        let usage = client.get_resource_usage(v1::GetResourceUsageRequest {});
        let usage = usage.await.expect("get_resource_usage");
        let row = usage.rows.iter().find(|row| row.project_id == project);
        let applied = row.is_some_and(|row| {
            row.state == Some(v1::LimitState::Applied as i32)
                && row.max_bytes == Some(u64::from(LIMIT_MIB) << 20)
        });
        if applied {
            return;
        }
        assert!(Instant::now() < deadline, "not applied: {usage:?}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Starts a mission in the project and sends its root agent a turn.
async fn turn(client: &Arc<dyn AkortClient>, project: &str) {
    let created = client.create_mission(v1::CreateMissionRequest {
        meta: common::meta(in_project(project), 0),
        goal: String::new(),
        title: Some("memory groups".into()),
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
    });
    let mission = done(created.await.expect("create_mission")).id;
    let window = v1::Window {
        target: Some(common::local()),
        page: Some(v1::PageRequest {
            page_size: 200,
            ..Default::default()
        }),
        ..Default::default()
    };
    let missions = client.list_missions(v1::ListMissionsRequest {
        window: Some(window.clone()),
    });
    let missions = missions.await.expect("list_missions").rows;
    let mission = missions
        .into_iter()
        .find(|row| row.r#ref.as_ref().is_some_and(|found| found.id == mission))
        .expect("the new mission");
    let root = mission.root_id;
    let agents = client.list_subtree(v1::ListSubtreeRequest {
        root_id: root.clone(),
        min_depth: 0,
        max_depth: 1,
        window: Some(window),
    });
    let agents = agents.await.expect("list_subtree").rows;
    let agent = agents
        .into_iter()
        .find(|row| row.r#ref.as_ref().is_some_and(|found| found.id == root))
        .expect("the root agent");
    let target = v1::Target {
        entity_id: Some(root),
        thread_id: Some(agent.thread_id),
        ..common::local()
    };
    let staged = client.stage_batch(common::stage_message(target.clone(), "hold on"));
    let message = done(staged.await.expect("stage_batch"));
    let sent = client.send(v1::SendRequest {
        meta: common::meta(target, 0),
        message_ref: Some(message),
        ..Default::default()
    });
    common::assert_accepted(&sent.await.expect("send"));
}

/// The shim's pid and its program's, once the one session runs.
async fn session(state_dir: &Path) -> (u32, u32) {
    let shims = state_dir.join(akort_shim::SHIMS_DIR);
    let deadline = Instant::now() + LIMIT;
    loop {
        let sockets = ShimClient::list(&shims).unwrap_or_default();
        if let [socket] = &sockets[..]
            && let Ok(status) = ShimClient::inspect(socket).await
            && let Some(program) = status.child_pid
            && status.child_alive
        {
            return (status.shim_pid, program);
        }
        assert!(Instant::now() < deadline, "no session: {sockets:?}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Waits until akortd has committed that the agent took the turn; a crash before that holds or refuses the launch.
async fn turn_accepted(state_dir: &Path) {
    until("the turn to be accepted", || {
        let sends = ledger(state_dir).query_row(
            "SELECT COUNT(*), COALESCE(SUM(state = 'done'), 0) FROM outbox WHERE kind = ?1",
            [OUTBOX_KIND_SEND],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        );
        (sends.expect("the sends") == (1, 1)).then_some(())
    })
    .await;
}

fn ledger(state_dir: &Path) -> rusqlite::Connection {
    let path = state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE);
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    rusqlite::Connection::open_with_flags(path, flags).expect("open the ledger")
}

/// The units of launches that count as running.
fn open_units(state_dir: &Path) -> Vec<String> {
    let sql = ledger(state_dir);
    let mut units = sql
        .prepare("SELECT unit FROM resource_scopes WHERE kind = 'session' AND ended_at IS NULL")
        .expect("query");
    let units = units.query_map([], |row| row.get(0)).expect("rows");
    units.collect::<Result<_, _>>().expect("units")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_keeps_its_group_over_a_crash_and_loses_it_at_an_operator_stop() {
    if let Err(error) = probe_containment_available(&ContainmentPolicy::new()) {
        return super::rig::skip(&error);
    }
    let folder = Folder::new();
    let (state, work) = (folder.state(), folder.work());
    let Some(groups) = Groups::of(&state) else {
        return;
    };
    let programs = Programs {
        shim: program("akort-shim", akort_shim::ENV_SHIM_BIN),
        bridge: program("akort-mcp-bridge", "AKORT_MCP_BRIDGE_BIN"),
    };
    common::write_program(&work.join("fake-claude.sh"), FAKE_CLAUDE);
    common::write_program(&work.join("agent.sh"), AGENT);
    std::fs::write(work.join("gate"), "").expect("gate");

    let akortd = Akortd::start(&folder, &programs);
    let client = connect(&folder).await;
    let project = limited_project(&client).await;
    limit_applies(&client, &project).await;
    turn(&client, &project).await;
    turn_accepted(&state).await;
    let (shim, program) = session(&state).await;
    let (slice, unit) = placed_in(shim);
    assert_eq!(slice, groups.0.names.own(&project));
    assert_eq!(placed_in(program), (slice, unit.clone()));
    assert_eq!(open_units(&state), [unit.as_str()]);
    drop(client);

    let status = akortd.stop(Signal::KILL).await;
    assert_eq!(status.signal(), Some(9));
    assert!(!gone(shim) && !gone(program));
    let akortd = Akortd::start(&folder, &programs);
    assert_eq!(session(&state).await, (shim, program), "the same processes");
    assert_eq!(placed_in(shim).1, unit);
    assert_eq!(open_units(&state), [unit.as_str()]);
    let client = connect(&folder).await;
    limit_applies(&client, &project).await;
    drop(client);

    let status = akortd.stop(Signal::TERM).await;
    assert!(status.success(), "{status}");
    assert_eq!(groups.scopes(), Vec::<PathBuf>::new());
    assert!(gone(shim) && gone(program));

    // It may take the interrupted turn up again, in a new scope.
    let akortd = Akortd::start(&folder, &programs);
    until("the ended launch to be recorded", || {
        (!open_units(&state).contains(&unit)).then_some(())
    })
    .await;
    assert!(akortd.stop(Signal::TERM).await.success());
    assert_eq!(groups.scopes(), Vec::<PathBuf>::new());
}
