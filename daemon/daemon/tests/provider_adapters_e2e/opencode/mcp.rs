use std::process::Stdio;
use std::sync::OnceLock;

use akort_daemon_authz::agent_tokens::next_pin_generation;
use akort_daemon_containment::containment::{
    ContainmentPolicy, ENV_AGENT_TOKEN, probe_containment_available,
};
use akort_daemon_harness::adapters::claude::McpBridge;
use akort_daemon_harness::agent_sockets::{AgentSockets, WithAgentSockets};
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_mcp::mcp::{ExternalMcpPool, McpGateway, McpTokenAuthority, MintTokenSpec};
use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::{at, ids};
use akort_proto::v1;
use akort_providers::agent_endpoint::agent_mcp_endpoint;

use super::*;
use crate::common;

mod refusals;
use refusals::{
    a_host_below_the_lowest_version_is_stopped, a_refused_registration_leaves_no_process_or_socket,
    assert_registered_for, bindings_of,
};

/// The script stand-in with the recorded answers in front.
const FAKE_OPENCODE: &str = concat!(
    "#!/usr/bin/env python3\nANSWERS = r'''",
    include_str!("../fixtures/opencode/answers-2.6.7.json"),
    "'''\n",
    include_str!("../fixtures/opencode/fake-opencode.py")
);
const AGENT: &str = "agent-oc-mcp";
const ROLE: &str = "reviewer";
const ROLE_TOOLS: [&str; 4] = [
    "akort.stage_update",
    "akort.review_submit",
    "akort.lane_verify",
    "akort.browser",
];

/// `AKORT_MCP_BRIDGE_BIN` wins; otherwise the executable path comes from cargo's own build artifact.
fn bridge_binary() -> PathBuf {
    static BRIDGE: OnceLock<PathBuf> = OnceLock::new();
    BRIDGE
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("AKORT_MCP_BRIDGE_BIN") {
                return std::fs::canonicalize(path).expect("AKORT_MCP_BRIDGE_BIN is a file");
            }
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
                .expect("cargo reported no akort-mcp-bridge executable");
            std::fs::canonicalize(built).unwrap()
        })
        .clone()
}

fn bridge() -> McpBridge {
    McpBridge {
        command: bridge_binary().display().to_string(),
        args: vec!["stdio".into()],
    }
}

async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str) -> u64 {
    let agent_id = agent_id.to_owned();
    daemon
        .host(move |tx| {
            tx.remove::<v1::Pin>(&agent_id);
            let generation = next_pin_generation(tx, &agent_id, 1)?;
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &agent_id, generation)),
                agent_id: agent_id.clone(),
                generation,
                ..Default::default()
            });
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent_id, 0)),
                parent_id: None,
                thread_id: format!("thread-{agent_id}"),
                title: agent_id.clone(),
                role_key: ROLE.into(),
                state: Some(v1::AgentState::Running as i32),
                overlay: None,
                pin_ref: None,
                stage_ref: None,
                child_count: 0,
                wave_id: None,
                execution_environment_id: ids::ENV_LOCAL.into(),
            });
            tx.internal().agents.insert(
                agent_id.clone(),
                akort_daemon_kernel::state::AgentMeta {
                    mission_id: ids::MISSION_LIVE.to_owned(),
                    turn_id: format!("turn-{agent_id}"),
                    ..Default::default()
                },
            );
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("insert agent")
}

/// A short root, so `control.sock` and `mcp.sock` paths fit `sun_path`.
struct Rig {
    root: PathBuf,
    daemon: Arc<AkortDaemon>,
    sockets: Arc<AgentSockets>,
    bearer: String,
}

impl Rig {
    async fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/aoc-{}", &id[id.len() - 10..]));
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::create_dir_all(root.join("ws")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let daemon = akort_daemon_runtime::daemon::test_support::template::open(
            DaemonConfig::new(root.join("state"))
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        daemon
            .host(|tx| {
                register_source(tx, "opencode", "acct", "acct", 100, SourceBinding::OwnHome)
                    .expect("source");
                Ok(())
            })
            .await
            .expect("host")
            .expect("register acct");
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().expect("authority"),
            ExternalMcpPool::new(),
        );
        let pin_generation = ensure_agent(&daemon, AGENT).await;
        let owner_epoch = daemon.read(|s| {
            s.internal
                .missions
                .get(ids::MISSION_LIVE)
                .expect("mission")
                .owner_epoch
        });
        let bearer = gateway
            .authority()
            .mint_agent_token(
                gateway.daemon(),
                MintTokenSpec {
                    agent_id: AGENT.into(),
                    role_key: ROLE.into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch,
                    pin_generation,
                },
            )
            .await
            .expect("mint")
            .bearer()
            .to_owned();
        let sockets = AgentSockets::new(root.join("state"), gateway, None);
        Self {
            root,
            daemon,
            sockets,
            bearer,
        }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn workspace(&self) -> PathBuf {
        self.root.join("ws")
    }

    /// Outside any checkout, because containment refuses to mount a worker CLI from inside one.
    fn fake_opencode(&self) -> PathBuf {
        let path = self.root.join("fake-opencode.py");
        common::write_program(&path, FAKE_OPENCODE);
        path
    }

    fn spec(&self, bearer: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            cwd: self.workspace(),
            env: bearer
                .map(|bearer| (ENV_AGENT_TOKEN.to_owned(), bearer.to_owned()))
                .into_iter()
                .collect(),
            ..LaunchSpec::default()
        }
    }

    fn config(&self, mcp_bridge: Option<McpBridge>) -> OpenCodeConfig {
        OpenCodeConfig {
            state_dir: self.state().join("opencode"),
            request_timeout: Duration::from_secs(10),
            startup_timeout: Duration::from_secs(20),
            mcp_bridge,
            ..OpenCodeConfig::default()
        }
    }

    /// The `akort` server config a launch must register: the bridge on this agent's own `mcp.sock`, with its bearer.
    fn registered_server(&self) -> Value {
        let endpoint = agent_mcp_endpoint(&self.state(), AGENT).unwrap();
        json!({
            "type": "local",
            "command": [bridge_binary().display().to_string(), "stdio", endpoint],
            "environment": { (ENV_AGENT_TOKEN): self.bearer },
            "enabled": true,
        })
    }

    async fn finish(self) {
        self.sockets.shutdown().await;
        self.daemon.shutdown();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn assert_working_exchange(result: &Value) {
    assert!(
        result.get("error").is_none(),
        "MCP exchange failed: {result}"
    );
    assert_eq!(result["init"]["result"]["serverInfo"]["name"], "akortd");
    let tools: Vec<&str> = result["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for tool in ROLE_TOOLS {
        assert!(tools.contains(&tool), "{tool} missing from {tools:?}");
    }
    assert!(
        result["call"].get("error").is_none() && result["call"]["result"]["content"].is_array(),
        "tools/call through the bridge did not execute: {}",
        result["call"]
    );
}

const CALL_DOCS: &str = r#"CALL_MCP:akort.docs:{"action":"index"}"#;

async fn call_through_bridge(
    adapter: &WithAgentSockets,
    host: &MockHost,
    recorder: &Recorder,
    launch: &SessionLaunch,
    intent: &str,
) {
    let before = host.state.lock().mcp_results.len();
    adapter
        .deliver_turn(launch, &turn(intent, intent, CALL_DOCS))
        .await
        .unwrap();
    assert_eq!(recorder.settled(intent).await, TurnOutcome::Completed);
    let results = host.state.lock().mcp_results.clone();
    assert_eq!(results.len(), before + 1);
    assert_working_exchange(&results[before]);
}

#[tokio::test]
async fn spawn_and_resume_register_a_working_akort_bridge_on_the_agents_socket() {
    let rig = Rig::new().await;
    let world = Arc::new(World::default());
    let recorder = Arc::new(Recorder::default());
    let inner = OpenCodeServe::with_backend(
        rig.config(Some(bridge())),
        Arc::new(MockBackend(world.clone())),
    )
    .with_observer(recorder.clone());
    let adapter = WithAgentSockets::new(Arc::new(inner), rig.sockets.clone());
    let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));
    let location = rig.workspace().display().to_string();

    let binding = SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap());
    let first = adapter.spawn(&k, &spec, &binding).await.unwrap();
    let host = world.only_host();
    assert_eq!(
        host.state.lock().mcp,
        vec![(
            "akort".to_owned(),
            location.clone(),
            rig.registered_server()
        )]
    );
    call_through_bridge(&adapter, &host, &recorder, &first, "via-spawn").await;

    assert_eq!(
        adapter.terminate(&first).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let binding = SessionBinding {
        session_gen: 2,
        resume_attempt_id: "attempt-2".into(),
        ..SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap())
    };
    let resumed = adapter
        .resume(&k, &spec, &first.external_session_id, &binding)
        .await
        .unwrap();
    assert_eq!(resumed.external_session_id, first.external_session_id);
    assert_eq!(
        host.state.lock().mcp,
        vec![
            (
                "akort".to_owned(),
                location.clone(),
                rig.registered_server()
            ),
            ("akort".to_owned(), location, rig.registered_server()),
        ]
    );
    call_through_bridge(&adapter, &host, &recorder, &resumed, "via-resume").await;
    rig.finish().await;
}

#[tokio::test]
async fn a_host_that_refuses_the_tools_ends_the_launch_in_words_with_its_version() {
    let rig = Rig::new().await;
    let world = Arc::new(World::default());
    let inner = OpenCodeServe::with_backend(
        rig.config(Some(bridge())),
        Arc::new(MockBackend(world.clone())),
    );
    let adapter = WithAgentSockets::new(Arc::new(inner), rig.sockets.clone());
    let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));
    let cases = [(400, true), (404, true), (503, false)];
    for ((status, permanent), resumes) in cases
        .iter()
        .flat_map(|case| [(*case, false), (*case, true)])
    {
        let binding = SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap());
        let host = world.hosts.lock().values().next_back().unwrap().clone();
        if resumes {
            let location = json!({ "directory": rig.workspace().display().to_string() });
            let known = json!({ "id": "ses_any", "location": location });
            host.state.lock().sessions.insert("ses_any".into(), known);
        }
        host.refuse_with.store(status, Ordering::SeqCst);
        let refused = match resumes {
            true => adapter.resume(&k, &spec, "ses_any", &binding).await,
            false => adapter.spawn(&k, &spec, &binding).await,
        };
        host.refuse_with.store(0, Ordering::SeqCst);
        let error = refused.expect_err("launched without its tools");
        assert_eq!(
            matches!(error, PoolError::LaunchRefused(_)),
            permanent,
            "{error:?}"
        );
        let words = error.shown("opencode");
        let expected = match permanent {
            true => format!(
                "launch refused: OpenCode 2.6.7 did not take Akort's tools (HTTP {status}), so the agent was not started."
            ),
            false => "opencode failed to launch".to_owned(),
        };
        assert!(words.starts_with(&expected), "{words}");
        let folder = rig.workspace().display().to_string();
        assert!(
            !words.contains(&rig.bearer) && !words.contains(&folder),
            "{words}"
        );
        let raw = error.to_string();
        assert!(!raw.contains(&folder) && !raw.contains("_tag"), "{raw}");
        let held = bindings_of(&rig, &binding);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0]["unbound"], permanent, "{held:?}");
        let mut state = host.state.lock();
        assert_eq!(state.sessions.remove("ses_any").is_some(), resumes);
        assert!(state.mcp.is_empty() && state.sessions.is_empty());
    }
    assert_eq!(cases.len() * 2, 6);
    println!("variants: 6");
    rig.finish().await;
    a_refused_registration_leaves_no_process_or_socket().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn both_stand_ins_answer_a_registration_like_the_recorded_program() {
    // Both are bound before either is released, so they differ.
    let held = [(); 2].map(|()| std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap());
    let [in_process, script] = held.map(|held| held.local_addr().unwrap().port());
    let world = Arc::new(World::default());
    MockBackend(world.clone())
        .start(Path::new("/"), in_process, "x", &BTreeMap::new())
        .await
        .unwrap();
    let dir = PathBuf::from(format!("/tmp/aoc-{}", uuid::Uuid::now_v7().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let program = dir.join("fake-opencode.py");
    common::write_program(&program, FAKE_OPENCODE);
    let mut child = std::process::Command::new(&program)
        .args(["serve", "--port", &script.to_string()])
        .env("OPENCODE_SERVER_PASSWORD", "x")
        .env("AKORT_WORKTREE", &dir)
        .current_dir(&dir)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let up = tokio::time::timeout(WAIT, async {
        while ask(script, "GET", "/api/info", "").is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let up = up.await;
    let host = world.only_host();
    let script_log = || -> Vec<Value> {
        std::fs::read_to_string(dir.join(".fake-opencode.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let mut wrong = Vec::new();
    for (name, recorded) in recorded()["register"].as_object().unwrap() {
        let path = format!(
            "/api/experimental/mcp/akort?{}",
            recorded["query"].as_str().unwrap()
        );
        let body = match recorded["config"].as_bool().unwrap() {
            true => r#"{"config":{"type":"local","command":["/bin/false"],"enabled":false}}"#,
            false => "{}",
        };
        let real = (
            recorded["status"].as_u64().unwrap() as u16,
            recorded["body"].clone(),
        );
        // Another key in the brackets is taken for the server's own folder, which only the folder shows.
        let folder = |own: &str| match name.as_str() {
            "taken" => vec![json!("/tmp")],
            "other_key_is_ignored" => vec![json!(own)],
            _ => Vec::new(),
        };
        let got = ask(in_process, "PUT", &path, body);
        let puts = std::mem::take(&mut host.state.lock().mcp);
        let folders: Vec<Value> = puts
            .into_iter()
            .map(|(_, folder, _)| folder.into())
            .collect();
        if got.as_ref() != Some(&real) || folders != folder("the server's own folder") {
            wrong.push(format!("in-process {name}: {got:?} {folders:?}"));
        }
        let before = script_log().len();
        let got = ask(script, "PUT", &path, body);
        let folders: Vec<Value> = script_log()
            .into_iter()
            .skip(before)
            .map(|entry| entry["location"].clone())
            .filter(|folder| !folder.is_null())
            .collect();
        if got.as_ref() != Some(&real) || folders != folder("/") {
            wrong.push(format!("script {name}: {got:?} {folders:?}"));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(up.is_ok(), "the script stand-in never answered");
    assert!(wrong.is_empty(), "{wrong:#?}");
    host.crash();
    assert_eq!(recorded()["register"].as_object().unwrap().len(), 5);
    println!("variants: 10");
}

#[tokio::test]
async fn a_bridged_launch_without_its_bearer_or_endpoint_is_refused_before_any_session() {
    let rig = Rig::new().await;
    let world = Arc::new(World::default());
    let recorder = Arc::new(Recorder::default());
    let inner = Arc::new(
        OpenCodeServe::with_backend(
            rig.config(Some(bridge())),
            Arc::new(MockBackend(world.clone())),
        )
        .with_observer(recorder.clone()),
    );
    let adapter = WithAgentSockets::new(inner.clone(), rig.sockets.clone());
    let k = key(AGENT);
    let good = rig.spec(Some(&rig.bearer));
    let binding = SessionBinding::fresh(adapter.prepare(&k, &good).await.unwrap());
    for spec in [rig.spec(None), rig.spec(Some(""))] {
        let refused = adapter.spawn(&k, &spec, &binding).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains(ENV_AGENT_TOKEN)),
            "{refused:?}"
        );
        let refused = adapter.resume(&k, &spec, "ses_any", &binding).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains(ENV_AGENT_TOKEN)),
            "{refused:?}"
        );
    }
    let unresolvable = key("..");
    let binding = SessionBinding::fresh(inner.prepare(&unresolvable, &good).await.unwrap());
    let refused = inner.spawn(&unresolvable, &good, &binding).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains("MCP endpoint")),
        "{refused:?}"
    );
    let host = world.only_host();
    assert!(host.state.lock().mcp.is_empty());
    assert!(host.state.lock().sessions.is_empty());

    let unbridged =
        OpenCodeServe::with_backend(rig.config(None), Arc::new(MockBackend(world.clone())));
    let other = Fixture::new();
    let (_, launch) = open(&unbridged, &other, "agent-plain", "ws-a").await;
    assert!(!launch.external_session_id.is_empty());
    let hosts: Vec<Host> = world.hosts.lock().values().cloned().collect();
    assert!(hosts.iter().all(|host| host.state.lock().mcp.is_empty()));
    rig.finish().await;
}

#[tokio::test]
async fn a_contained_host_fails_closed_without_bubblewrap() {
    let rig = Rig::new().await;
    let adapter = OpenCodeServe::new(
        Arc::new(ProcfsHost),
        OpenCodeConfig {
            binary: rig.fake_opencode(),
            containment: ContainmentPolicy::new().with_bwrap_binary("/nonexistent/bwrap"),
            ..rig.config(None)
        },
    );
    let refused = adapter.prepare(&key(AGENT), &rig.spec(None)).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains("bwrap")),
        "{refused:?}"
    );
    assert!(
        !rig.workspace().join(".fake-opencode.jsonl").exists(),
        "opencode ran uncontained"
    );
    rig.finish().await;
}

fn fake_log(rig: &Rig) -> Vec<Value> {
    std::fs::read_to_string(rig.workspace().join(".fake-opencode.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn a_contained_host_serves_sessions_and_the_agents_mcp_over_its_control_socket() {
    let rig = Rig::new().await;
    let contained = match probe_containment_available(&ContainmentPolicy::new()) {
        Ok(_) => true,
        Err(reason) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "bwrap containment unavailable ({reason}); using uncontained override"
            ));
            false
        }
    };
    eprintln!(
        "opencode containment mode: {}",
        if contained {
            "bwrap + ingress-exec"
        } else {
            "uncontained override"
        }
    );
    let recorder = Arc::new(Recorder::default());
    let inner = Arc::new(
        OpenCodeServe::new(
            Arc::new(ProcfsHost),
            OpenCodeConfig {
                binary: rig.fake_opencode(),
                containment: ContainmentPolicy::new()
                    .with_allow_uncontained_local_workers(!contained),
                bridge_path: Some(bridge_binary()),
                env: [(
                    "FAKE_PROBE_PATH".to_owned(),
                    rig.state().join("session.token").display().to_string(),
                )]
                .into(),
                ..rig.config(Some(bridge()))
            },
        )
        .with_observer(recorder.clone()),
    );
    let adapter = WithAgentSockets::new(inner.clone(), rig.sockets.clone());
    let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));

    let prepared = adapter.prepare(&k, &spec).await.unwrap();
    let uri = prepared.control_channel_uri.clone().unwrap();
    assert!(
        uri.starts_with(if contained {
            "unix:///"
        } else {
            "http://127.0.0.1:"
        }),
        "{uri}"
    );
    let binding = SessionBinding::fresh(prepared);
    let launch = adapter.spawn(&k, &spec, &binding).await.unwrap();
    adapter
        .deliver_turn(&launch, &turn("contained", "contained", CALL_DOCS))
        .await
        .unwrap();
    assert_eq!(recorder.settled("contained").await, TurnOutcome::Completed);
    assert_eq!(recorder.text_of("contained"), "done");
    assert_eq!(
        adapter.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );

    let log = fake_log(&rig);
    let started = log
        .iter()
        .find(|entry| entry["started"] == true)
        .expect("host started");
    let mut host_server = rig.registered_server();
    host_server.as_object_mut().unwrap().remove("environment");
    assert_eq!(started["config"]["mcp"]["akort"], host_server);
    assert_eq!(
        started["env_has_agent_token"], false,
        "the bearer reached the host env"
    );
    assert_eq!(started["password_in_env"], true);
    assert_eq!(
        started["probe_visible"], !contained,
        "session.token visibility"
    );
    let put = log
        .iter()
        .find(|entry| entry.get("mcp_put").is_some())
        .expect("registration");
    assert_eq!(put["config"], rig.registered_server());
    assert_eq!(put["location"], rig.workspace().display().to_string());
    assert_registered_for(&log, &rig.workspace());
    let result = log
        .iter()
        .find_map(|entry| entry.get("mcp_result"))
        .expect("the host ran no MCP exchange");
    assert_working_exchange(result);

    let slot = format!("acct\u{0}{AGENT}");
    // Terminating its only session already stopped the host.
    assert_eq!(inner.supervisor().remove(&slot).await, Ok(false));
    rig.finish().await;
}

fn uncontained(rig: &Rig, binary: PathBuf) -> OpenCodeConfig {
    OpenCodeConfig {
        binary,
        containment: ContainmentPolicy::new()
            .with_bwrap_binary("/nonexistent/bwrap")
            .with_allow_uncontained_local_workers(true),
        ..rig.config(None)
    }
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .flat_map(|path| match path.is_dir() {
            true => files_under(&path),
            false => vec![path],
        })
        .collect()
}

#[tokio::test]
async fn an_uncontained_host_reattaches_only_for_its_own_agent_and_account() {
    let rig = Rig::new().await;
    let config = uncontained(&rig, rig.fake_opencode());
    let recorder = Arc::new(Recorder::default());
    let first =
        OpenCodeServe::new(Arc::new(ProcfsHost), config.clone()).with_observer(recorder.clone());
    let (k, spec) = (key(AGENT), rig.spec(None));
    let prepared = first.prepare(&k, &spec).await.unwrap();
    let uri = prepared.control_channel_uri.clone().unwrap();
    assert!(uri.starts_with("http://127.0.0.1:"), "{uri}");
    let binding = SessionBinding::fresh(prepared);
    let launch = first.spawn(&k, &spec, &binding).await.unwrap();
    first
        .deliver_turn(&launch, &turn("before", "before", "hello"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("before").await, TurnOutcome::Completed);
    assert!(
        !rig.state()
            .join("agent-home")
            .join(AGENT)
            .join("oc")
            .exists(),
        "an uncontained host made a sandbox socket dir"
    );
    drop(first);

    let fresh =
        OpenCodeServe::new(Arc::new(ProcfsHost), config.clone()).with_observer(recorder.clone());
    let other_account = SessionKey {
        account_key: "other-acct".into(),
        ..key(AGENT)
    };
    for foreign in [key("agent-other"), other_account] {
        assert!(
            matches!(
                fresh.reattach(&foreign, &binding).await,
                Err(ReattachRefused::Mismatch)
            ),
            "reattached for {foreign:?}"
        );
    }
    let reattached = fresh.reattach(&k, &binding).await.unwrap();
    assert_eq!(reattached.launch, launch);
    fresh
        .deliver_turn(&reattached.launch, &turn("after", "after", "hello"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("after").await, TurnOutcome::Completed);

    let slot = format!("acct\u{0}{AGENT}");
    assert_eq!(fresh.supervisor().remove(&slot).await, Ok(true));
    assert!(files_under(&rig.state().join("opencode")).is_empty());
    rig.finish().await;
}

#[tokio::test]
async fn an_agent_that_calls_opencodes_question_tool_is_told_no_and_goes_on() {
    let rig = Rig::new().await;
    let recorder = Arc::new(Recorder::default());
    let inner = OpenCodeServe::new(Arc::new(ProcfsHost), uncontained(&rig, rig.fake_opencode()))
        .with_observer(recorder.clone());
    let adapter = WithAgentSockets::new(Arc::new(inner), rig.sockets.clone());
    let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));
    let binding = SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap());
    let launch = adapter.spawn(&k, &spec, &binding).await.unwrap();
    adapter
        .deliver_turn(&launch, &turn("ask", "ask", "ASK_QUESTION"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("ask").await, TurnOutcome::Completed);
    let seen: Vec<Seen> = recorder
        .seen
        .lock()
        .iter()
        .map(|(_, seen)| seen.clone())
        .collect();
    let [
        Seen::Tool(_, call),
        Seen::Result(_, result),
        Seen::Text(_, after),
        Seen::Settled(_, TurnOutcome::Completed),
    ] = seen.as_slice()
    else {
        panic!("not a call, its refusal, then more words and the end: {seen:?}");
    };
    assert_eq!((call.name.as_str(), &call.id), ("question", &result.id));
    assert!(!result.succeeded);
    let refusal = recorded()["question"]["off"][2]["data"]["error"]["message"].clone();
    assert_eq!(refusal, result.output);
    assert_eq!(after, "done");
    adapter.terminate(&launch).await.unwrap();
    rig.finish().await;
}

#[tokio::test]
async fn a_host_that_never_gets_ready_is_stopped_not_orphaned() {
    let rig = Rig::new().await;
    let hang = rig.root.join("hang-opencode");
    std::fs::write(
        &hang,
        "#!/bin/sh\necho $$ > \"$(pwd)/.hang.pid\"\nexec /bin/sleep 300\n",
    )
    .unwrap();
    std::fs::set_permissions(&hang, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let adapter = OpenCodeServe::new(
        Arc::new(ProcfsHost),
        OpenCodeConfig {
            startup_timeout: Duration::from_secs(1),
            ..uncontained(&rig, hang)
        },
    );
    let refused = adapter.prepare(&key(AGENT), &rig.spec(None)).await;
    assert!(
        matches!(&refused, Err(PoolError::Launch(m)) if m.contains("not ready")),
        "{refused:?}"
    );
    let pid = std::fs::read_to_string(rig.workspace().join(".hang.pid")).unwrap();
    let state = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
        .ok()
        .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next());
    assert!(
        matches!(state, None | Some('Z')),
        "opencode serve {} outlived its failed startup in state {state:?}",
        pid.trim()
    );
    assert!(files_under(&rig.state().join("opencode")).is_empty());
    rig.finish().await;
    a_host_below_the_lowest_version_is_stopped().await;
}

const SANDBOX_PROBE: &str = r#"    home = os.environ["FAKE_HOME_OC"]
    log({
        "sandbox_probe": True,
        "oc_files": sorted(os.path.relpath(os.path.join(d, f), home) for d, _, fs in os.walk(home) for f in fs),
        "private_visible": os.path.exists(os.environ["FAKE_PRIVATE_DIR"]),
        "fd9_open": os.path.exists("/proc/self/fd/9"),
    })
"#;

#[tokio::test]
async fn a_sandboxed_host_sees_only_its_control_socket_and_never_its_password_file() {
    let rig = Rig::new().await;
    if let Err(error) = probe_containment_available(&ContainmentPolicy::new()) {
        akort_daemon_kernel::test_support::without_rig(format!(
            "bubblewrap is unavailable: {error}"
        ));
        return rig.finish().await;
    }
    let serve_line = "    ThreadingHTTPServer((\"127.0.0.1\", port), Handler).serve_forever()";
    assert!(FAKE_OPENCODE.contains(serve_line));
    let probe = rig.root.join("probe-opencode.py");
    common::write_program(
        &probe,
        FAKE_OPENCODE.replace(serve_line, &format!("{SANDBOX_PROBE}{serve_line}")),
    );
    let private = rig.state().join("opencode");
    let homes = rig.state().join("agent-home");
    let recorder = Arc::new(Recorder::default());
    let adapter = OpenCodeServe::new(
        Arc::new(ProcfsHost),
        OpenCodeConfig {
            binary: probe,
            bridge_path: Some(bridge_binary()),
            env: [
                (
                    "FAKE_HOME_OC".to_owned(),
                    homes.join(AGENT).join("oc").display().to_string(),
                ),
                ("FAKE_PRIVATE_DIR".to_owned(), private.display().to_string()),
                (
                    "FAKE_PROBE_PATH".to_owned(),
                    rig.state().join("session.token").display().to_string(),
                ),
            ]
            .into(),
            ..rig.config(None)
        },
    )
    .with_observer(recorder.clone());
    let (k, spec) = (key(AGENT), rig.spec(None));
    let prepared = adapter.prepare(&k, &spec).await.unwrap();
    let uri = prepared.control_channel_uri.clone().unwrap();
    let (sock, instance_id) = uri
        .strip_prefix("unix://")
        .and_then(|uri| uri.rsplit_once('#'))
        .expect("a contained host answers on a control socket");
    let launch = adapter
        .spawn(&k, &spec, &SessionBinding::fresh(prepared))
        .await
        .unwrap();
    adapter
        .deliver_turn(&launch, &turn("probe", "probe", "hello"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("probe").await, TurnOutcome::Completed);

    let log = fake_log(&rig);
    let started = log.iter().find(|e| e["started"] == true).unwrap();
    assert_eq!(started["password_in_env"], true);
    assert_eq!(started["probe_visible"], false, "session.token is visible");
    let seen = log.iter().find(|e| e["sandbox_probe"] == true).unwrap();
    assert_eq!(
        seen["private_visible"], false,
        "the private state dir is visible"
    );
    assert_eq!(
        seen["fd9_open"], false,
        "the password pipe reached opencode"
    );
    let oc_files: Vec<&str> = seen["oc_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(oc_files.len(), 1, "{oc_files:?}");
    assert!(oc_files[0].ends_with("/control.sock"), "{oc_files:?}");

    let socket_dir = Path::new(sock).parent().unwrap().to_path_buf();
    assert!(socket_dir.starts_with(homes.join(AGENT)));
    assert_eq!(files_under(&socket_dir), vec![PathBuf::from(sock)]);
    let instance = private.join(instance_id);
    for name in ["password", "host.json", "bindings.json", "serve.log"] {
        assert!(instance.join(name).is_file(), "{name} missing");
        assert!(
            files_under(&homes).iter().all(|f| !f.ends_with(name)),
            "{name} is in a sandbox-mountable agent home"
        );
    }
    let password = std::fs::read_to_string(instance.join("password")).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(instance.join("password"))
            .unwrap()
            .permissions(),
    );
    assert_eq!(mode & 0o777, 0o600);
    let record: Value =
        serde_json::from_slice(&std::fs::read(instance.join("host.json")).unwrap()).unwrap();
    assert_eq!(record["agent_id"], AGENT);
    assert_eq!(record["account_key"], "acct");
    let launcher = record["launcher"]["pid"].as_u64().unwrap();
    let argv = std::fs::read(format!("/proc/{launcher}/cmdline")).unwrap();
    assert!(
        !String::from_utf8_lossy(&argv).contains(password.trim()),
        "the password is on the launcher's argv"
    );

    let slot = format!("acct\u{0}{AGENT}");
    assert_eq!(adapter.supervisor().remove(&slot).await, Ok(true));
    assert!(
        !instance.exists(),
        "the private instance dir outlived its host"
    );
    assert!(!socket_dir.exists(), "the socket dir outlived its host");
    rig.finish().await;
}
