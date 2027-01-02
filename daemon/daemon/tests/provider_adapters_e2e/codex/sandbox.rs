use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_records_stay_outside_the_sandbox_and_decoys_there_change_nothing() {
    let scratch = Scratch::new("cx-private");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, _keep_alive) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let (meta, sandboxed) = (scratch.meta_dir(&uri), socket_dir(&uri));
    let agent_home = scratch.state_dir().join("agent-home");
    assert!(meta.join("host.json").is_file());
    assert!(meta.join("bindings").is_dir());
    assert!(meta.join("app-server.log").is_file());
    assert!(
        !meta.starts_with(&agent_home),
        "{meta:?} is sandbox-reachable"
    );
    assert!(sandboxed.starts_with(agent_home.join("agent-a")));
    assert_eq!(scratch.socket_dirs(), std::slice::from_ref(&sandboxed));
    let mock_outputs = ["requests.jsonl", "cli.json", "mcp.jsonl", "bridge.stderr"];
    for entry in entries(sandboxed.clone()) {
        let name = entry.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            name == "app.sock" || mock_outputs.contains(&name.as_str()),
            "{name} in the sandbox-writable socket dir"
        );
    }
    let real_record = std::fs::read(meta.join("host.json")).unwrap();

    // What a compromised worker can do to the one dir it can write: forge records and plant symlinks.
    let victim = scratch.0.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    let decoy = json!({
        "socket": sandboxed.join("app.sock"),
        "pid": std::process::id(),
        "start_identity": "forged",
        "account_key": ACCOUNT,
        "agent_id": "agent-a",
        "contained": false,
        "worktree": "/",
    });
    std::fs::write(sandboxed.join("host.json"), decoy.to_string()).unwrap();
    std::os::unix::fs::symlink(&victim, sandboxed.join("bindings")).unwrap();
    let forged_unbind = json!({
        "resume_attempt_id": binding.resume_attempt_id,
        "session_gen": binding.session_gen,
        "session_bind_token": binding.session_bind_token,
        "control_channel_uri": uri,
        "thread_id": launch.external_session_id,
        "unbound": true,
    });
    for name in std::fs::read_dir(meta.join("bindings")).unwrap().flatten() {
        std::fs::write(victim.join(name.file_name()), forged_unbind.to_string()).unwrap();
    }
    let planted: Vec<PathBuf> = entries(victim.clone());

    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    let reattached = fresh.reattach(&a, &binding).await.unwrap();
    assert_eq!(
        reattached.launch, launch,
        "the forged unbind and host record are never read"
    );
    let unscoped = SessionBinding {
        control_channel_uri: Some(uri.split_once('#').unwrap().0.to_owned()),
        ..binding.clone()
    };
    assert_eq!(
        fresh.reattach(&a, &unscoped).await,
        Err(ReattachRefused::Mismatch),
        "a URI without its instance id never reads records beside the socket"
    );
    drop(fresh);

    let detached = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        detached.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_eq!(
        scratch
            .adapter(&Arc::new(Recorder::default()))
            .reattach(&a, &binding)
            .await,
        Err(ReattachRefused::Absent)
    );
    let stored: Value = serde_json::from_slice(
        &std::fs::read(record_path(&scratch, &uri, &binding.session_bind_token)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        stored["unbound"], true,
        "the unbind landed in the private dir"
    );
    assert_eq!(
        entries(victim.clone()),
        planted,
        "nothing was written through the symlink"
    );
    for planted in &planted {
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(planted).unwrap()).unwrap(),
            forged_unbind
        );
    }
    assert_eq!(
        std::fs::read(meta.join("host.json")).unwrap(),
        real_record,
        "the daemon's host record is untouched"
    );
    assert_eq!(
        std::fs::read_to_string(sandboxed.join("host.json")).unwrap(),
        decoy.to_string()
    );
    assert!(mock_alive(host_pid_in(&meta).unwrap()));
}

const MCP_AGENT: &str = "agent-cx-mcp";
const MCP_ROLE: &str = "reviewer";

fn canonical(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or_else(|error| panic!("canonicalize {path:?}: {error}"))
}

/// `AKORT_MCP_BRIDGE_BIN` wins; otherwise the executable path comes from cargo's own build artifact.
fn bridge_binary() -> PathBuf {
    static BRIDGE: OnceLock<PathBuf> = OnceLock::new();
    BRIDGE
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("AKORT_MCP_BRIDGE_BIN") {
                let path = PathBuf::from(path);
                assert!(
                    path.is_file(),
                    "AKORT_MCP_BRIDGE_BIN {path:?} is not a file"
                );
                return canonical(path);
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
                .expect("cargo reported no akort-mcp-bridge executable; set AKORT_MCP_BRIDGE_BIN");
            canonical(built)
        })
        .clone()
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
                role_key: MCP_ROLE.into(),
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

/// A real daemon, gateway and per-agent `mcp.sock` in front of a contained codex host configured with the real `akort-mcp-bridge`.
struct McpRig {
    scratch: Scratch,
    recorder: Arc<Recorder>,
    daemon: Arc<AkortDaemon>,
    sockets: Arc<AgentSockets>,
    codex: Arc<CodexAppServer>,
    adapter: Arc<WithAgentSockets>,
    bridge: PathBuf,
    bearer: String,
}

impl McpRig {
    async fn new(label: &str) -> Self {
        let scratch = Scratch::new(label);
        let state_dir = scratch.state_dir();
        std::fs::create_dir_all(&state_dir).unwrap();
        let daemon = akort_daemon_runtime::daemon::test_support::template::open(
            DaemonConfig::new(&state_dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        daemon
            .host(|tx| {
                register_source(tx, "codex", ACCOUNT, ACCOUNT, 100, SourceBinding::OwnHome)
                    .expect("source");
                Ok(())
            })
            .await
            .expect("host")
            .expect("register the account");
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().expect("authority"),
            ExternalMcpPool::new(),
        );
        let pin_generation = ensure_agent(&daemon, MCP_AGENT).await;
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
                    agent_id: MCP_AGENT.into(),
                    role_key: MCP_ROLE.into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch,
                    pin_generation,
                },
            )
            .await
            .expect("mint")
            .bearer()
            .to_owned();
        let sockets = AgentSockets::new(state_dir, gateway, None);
        let bridge = bridge_binary();
        let recorder = Arc::new(Recorder::default());
        let codex = Arc::new(scratch.adapter_with(&recorder, |config| {
            config.mcp_bridge = Some(McpBridge {
                command: bridge.display().to_string(),
                args: vec!["stdio".into()],
            });
        }));
        let adapter = Arc::new(WithAgentSockets::new(codex.clone(), sockets.clone()));
        Self {
            scratch,
            recorder,
            daemon,
            sockets,
            codex,
            adapter,
            bridge,
            bearer,
        }
    }

    /// The launch spec `spawn` and `resume` see: the agent's bearer, as hibernation injects it after `prepare`.
    fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            env: [(ENV_AGENT_TOKEN.to_owned(), self.bearer.clone())].into(),
            ..self.scratch.spec()
        }
    }

    async fn bind(&self, session_gen: i64) -> SessionBinding {
        let prepared = self
            .adapter
            .prepare(&key(MCP_AGENT), &self.scratch.spec())
            .await
            .unwrap();
        SessionBinding {
            session_gen,
            resume_attempt_id: format!("attempt-{session_gen}"),
            ..SessionBinding::fresh(prepared)
        }
    }

    fn endpoint(&self) -> String {
        let endpoint = agent_mcp_endpoint(&self.scratch.state_dir(), MCP_AGENT).unwrap();
        canonical(PathBuf::from(endpoint)).display().to_string()
    }

    /// The host was started with `mcp_servers.akort` on its command line, never with the bearer in its environment.
    fn assert_host_configured(&self, uri: &str) {
        let cli: Value =
            serde_json::from_slice(&std::fs::read(socket_dir(uri).join("cli.json")).unwrap())
                .unwrap();
        assert_eq!(
            cli["overrides"],
            json!({
                "agents.enabled": false,
                "features.goals": false,
                "tools.experimental_request_user_input.enabled": false,
                "mcp_servers.akort.command": self.bridge.display().to_string(),
                "mcp_servers.akort.args": ["stdio", self.endpoint()],
            })
        );
        assert_eq!(
            cli["host_env_has_agent_token"], false,
            "the bearer reached the host's own environment"
        );
    }

    /// Every `method` the host received handed the thread the real bridge on this agent's `mcp.sock` with its bearer.
    fn assert_thread_configured(&self, uri: &str, method: &str) {
        let calls = requests(uri, method);
        assert!(!calls.is_empty(), "no {method} reached the host");
        for call in calls {
            assert_eq!(
                call["params"]["config"],
                json!({
                    "mcp_servers.akort.command": self.bridge.display().to_string(),
                    "mcp_servers.akort.args": ["stdio", self.endpoint()],
                    "mcp_servers.akort.env": { ENV_AGENT_TOKEN: self.bearer },
                    "features.multi_agent": false,
                }),
                "{method}"
            );
            let sandbox = match containment().1 {
                ContainmentMode::Contained => json!("danger-full-access"),
                ContainmentMode::UncontainedOverride => Value::Null,
            };
            assert_eq!(call["params"]["sandbox"], sandbox, "{method}");
        }
    }

    /// Drives one turn in which the host lists the tools and calls one through its own copy of the bridge.
    async fn call_through_bridge(&self, launch: &SessionLaunch, name: &str) {
        let request = turn(&attempt(name), r#"CALL_MCP:akort.docs:{"action":"index"}"#);
        self.adapter.deliver_turn(launch, &request).await.unwrap();
        assert_eq!(
            self.recorder.settled(&format!("turn-{name}")).await,
            TurnOutcome::Completed
        );
        let uri = launch.control_channel_uri.as_deref().unwrap();
        let log = std::fs::read_to_string(socket_dir(uri).join("mcp.jsonl")).unwrap_or_default();
        let result = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .rfind(|entry| entry["threadId"] == launch.external_session_id.as_str())
            .expect("the host logged no MCP exchange")["result"]
            .clone();
        assert!(
            result.get("error").is_none(),
            "MCP exchange failed: {result}; bridge stderr: {}",
            std::fs::read_to_string(socket_dir(uri).join("bridge.stderr")).unwrap_or_default()
        );
        assert_eq!(result["init"]["result"]["serverInfo"]["name"], "akortd");
        let tools: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for tool in [
            "akort.stage_update",
            "akort.review_submit",
            "akort.lane_verify",
            "akort.browser",
        ] {
            assert!(tools.contains(&tool), "{tool} missing from {tools:?}");
        }
        assert!(
            result["call"].get("error").is_none() && result["call"]["result"]["content"].is_array(),
            "tools/call through the bridge did not execute: {}",
            result["call"]
        );
    }

    async fn finish(self) {
        self.sockets.shutdown().await;
        self.daemon.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_and_resume_hand_the_contained_host_a_working_akort_bridge() {
    let rig = McpRig::new("cx-mcp").await;
    let k = key(MCP_AGENT);
    let spec = rig.spec();
    let binding = rig.bind(1).await;
    let first = rig.adapter.spawn(&k, &spec, &binding).await.unwrap();
    assert_eq!(rig.codex.containment_mode(&first), Some(containment().1));
    let uri = first.control_channel_uri.clone().unwrap();
    rig.assert_host_configured(&uri);
    rig.assert_thread_configured(&uri, "thread/start");
    rig.call_through_bridge(&first, "via-start").await;

    let keep_binding = rig.bind(99).await;
    let _keep_alive = rig
        .adapter
        .spawn(&k, &rig.spec(), &keep_binding)
        .await
        .unwrap();
    assert_eq!(
        rig.adapter.terminate(&first).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let binding = rig.bind(2).await;
    let resumed = rig
        .adapter
        .resume(&k, &spec, &first.external_session_id, &binding)
        .await
        .unwrap();
    assert_eq!(resumed.external_session_id, first.external_session_id);
    assert_eq!(resumed.control_channel_uri.as_deref(), Some(uri.as_str()));
    rig.assert_thread_configured(&uri, "thread/resume");
    rig.call_through_bridge(&resumed, "via-resume").await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bridged_launch_without_a_bearer_or_socket_is_refused_before_any_thread_opens() {
    let rig = McpRig::new("cx-mcp-refuse").await;
    let k = key(MCP_AGENT);
    let binding = rig.bind(1).await;
    let uri = binding.control_channel_uri.clone().unwrap();
    for bearer in [None, Some("")] {
        let mut spec = rig.spec();
        match bearer {
            Some(bearer) => spec
                .env
                .insert(ENV_AGENT_TOKEN.to_owned(), bearer.to_owned()),
            None => spec.env.remove(ENV_AGENT_TOKEN),
        };
        let spawned = rig.adapter.spawn(&k, &spec, &binding).await;
        assert!(
            matches!(&spawned, Err(PoolError::LaunchRefused(_))),
            "{spawned:?}"
        );
        let resumed = rig.adapter.resume(&k, &spec, "any-thread", &binding).await;
        assert!(
            matches!(&resumed, Err(PoolError::LaunchRefused(_))),
            "{resumed:?}"
        );
    }
    assert!(requests(&uri, "thread/start").is_empty());
    assert!(requests(&uri, "thread/resume").is_empty());
    rig.finish().await;

    let scratch = Scratch::new("cx-mcp-nosock");
    let adapter = scratch.adapter_with(&Arc::new(Recorder::default()), |config| {
        config.mcp_bridge = Some(McpBridge {
            command: "/opt/akort-mcp-bridge".into(),
            args: vec!["stdio".into()],
        });
    });
    let mut spec = scratch.spec();
    spec.env.insert(
        ENV_MCP_SOCK.to_owned(),
        scratch.0.join("absent/mcp.sock").display().to_string(),
    );
    let prepared = adapter.prepare(&key("agent-a"), &spec).await;
    assert!(
        matches!(&prepared, Err(PoolError::LaunchRefused(reason)) if reason.contains("MCP socket")),
        "{prepared:?}"
    );
    assert!(
        scratch.host_dirs().is_empty(),
        "no host starts without its agent's socket"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unavailable_sandbox_refuses_the_host_unless_explicitly_overridden() {
    let scratch = Scratch::new("cx-nobwrap");
    let recorder = Arc::new(Recorder::default());
    let a = key("agent-a");
    let missing = ContainmentPolicy::new().with_bwrap_binary("/nonexistent/bwrap");
    let closed = scratch.adapter_with(&recorder, |config| {
        config.containment = missing.clone();
    });
    let refused = closed.prepare(&a, &scratch.spec()).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("containment")),
        "{refused:?}"
    );
    assert!(
        scratch
            .host_dirs()
            .iter()
            .all(|dir| host_pid_in(dir).is_none()),
        "no host process was started"
    );

    let no_forwarder = scratch.adapter_with(&recorder, |config| config.egress_proxy = true);
    let refused = no_forwarder.prepare(&a, &scratch.spec()).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("bridge_path")),
        "{refused:?}"
    );

    let overridden = scratch.adapter_with(&recorder, |config| {
        config.containment = missing.with_allow_uncontained_local_workers(true);
    });
    let (_, launch) = spawn_session(&overridden, &scratch, &a, |b| b).await;
    assert_eq!(
        overridden.containment_mode(&launch),
        Some(ContainmentMode::UncontainedOverride)
    );
}
