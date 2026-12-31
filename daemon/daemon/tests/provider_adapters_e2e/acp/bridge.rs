use super::*;

const MCP_AGENT: &str = "agent-acp-mcp";
const MCP_ROLE: &str = "reviewer";
const BEARER: &str = "akort-agent-test-bearer";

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

/// A real daemon, gateway and per-agent `mcp.sock` in front of an ACP adapter configured with the real `akort-mcp-bridge`.
struct McpRig {
    world: World,
    daemon: Arc<AkortDaemon>,
    sockets: Arc<AgentSockets>,
    adapter: Arc<WithAgentSockets>,
    bridge: PathBuf,
    spec: LaunchSpec,
}

impl McpRig {
    async fn new(label: &str, flags: &[&str]) -> Self {
        let world = World::new(label);
        let state_dir = world.root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let daemon = akort_daemon_runtime::daemon::test_support::template::open(
            DaemonConfig::new(&state_dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        daemon
            .host(|tx| {
                register_source(
                    tx,
                    "antigravity",
                    ACCOUNT,
                    ACCOUNT,
                    100,
                    SourceBinding::OwnHome,
                )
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
        let acp = AntigravityAcp::new(
            Arc::new(ProcfsHost),
            AcpConfig {
                mcp_bridge: Some(McpBridge {
                    command: bridge.display().to_string(),
                    args: vec!["stdio".into()],
                }),
                ..world.config(flags)
            },
        )
        .with_observer(world.recorder.clone());
        let adapter = Arc::new(WithAgentSockets::new(Arc::new(acp), sockets.clone()));
        let spec = LaunchSpec {
            env: [(ENV_AGENT_TOKEN.to_owned(), bearer)].into(),
            ..world.spec()
        };
        Self {
            world,
            daemon,
            sockets,
            adapter,
            bridge,
            spec,
        }
    }

    fn bearer(&self) -> &str {
        &self.spec.env[ENV_AGENT_TOKEN]
    }

    async fn bind(&self, session_gen: i64) -> SessionBinding {
        let prepared = self
            .adapter
            .prepare(&key(MCP_AGENT), &self.spec)
            .await
            .unwrap();
        SessionBinding {
            session_gen,
            resume_attempt_id: format!("attempt-{session_gen}"),
            ..SessionBinding::fresh(prepared)
        }
    }

    /// The `akort` server each `session/new` or `session/load` handed the agent must be the real bridge on this agent's `mcp.sock`.
    fn assert_handed_bridge(&self, method: &str) {
        let endpoint = agent_mcp_endpoint(&self.world.root.join("state"), MCP_AGENT).unwrap();
        let calls = self.world.received_method(method);
        assert!(!calls.is_empty(), "no {method} reached the agent");
        for (_, call) in calls {
            assert_eq!(
                call["params"]["mcpServers"],
                serde_json::json!([{
                    "name": "akort",
                    "command": self.bridge.display().to_string(),
                    "args": ["stdio", endpoint],
                    "env": [{ "name": ENV_AGENT_TOKEN, "value": self.bearer() }],
                }]),
                "{method}"
            );
        }
    }

    /// Drives one turn in which the agent lists the tools and calls one through its own copy of the bridge.
    async fn call_through_bridge(&self, launch: &SessionLaunch, intent: &str) {
        let request = turn(intent, r#"CALL_MCP:akort.docs:{"action":"index"}"#);
        self.adapter.deliver_turn(launch, &request).await.unwrap();
        assert_eq!(
            self.world.recorder.settled(MCP_AGENT, intent).await,
            TurnOutcome::Completed
        );
        let result = mcp_results(&self.world, &launch.external_session_id)
            .pop()
            .expect("the agent logged no MCP exchange");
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

fn mock_log(world: &World) -> Vec<Value> {
    std::fs::read_to_string(world.root.join("mock.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn mcp_results(world: &World, session_id: &str) -> Vec<Value> {
    mock_log(world)
        .into_iter()
        .filter(|entry| entry["sid"] == session_id)
        .filter_map(|entry| entry.get("mcp_result").cloned())
        .collect()
}

#[tokio::test]
async fn spawn_and_resume_hand_the_agent_a_working_akort_bridge() {
    let rig = McpRig::new("mcp", &["--load-session"]).await;
    let k = key(MCP_AGENT);
    let binding = rig.bind(1).await;
    let first = rig.adapter.spawn(&k, &rig.spec, &binding).await.unwrap();
    rig.assert_handed_bridge("session/new");
    rig.call_through_bridge(&first, "via-new").await;

    assert_eq!(
        rig.adapter.terminate(&first).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let binding = rig.bind(2).await;
    let resumed = rig
        .adapter
        .resume(&k, &rig.spec, &first.external_session_id, &binding)
        .await
        .unwrap();
    assert_eq!(resumed.external_session_id, first.external_session_id);
    rig.assert_handed_bridge("session/load");
    rig.call_through_bridge(&resumed, "via-load").await;

    let host_env: Vec<bool> = mock_log(&rig.world)
        .into_iter()
        .filter_map(|entry| entry.get("host_env_has_agent_token")?.as_bool())
        .collect();
    assert!(!host_env.is_empty());
    assert!(
        host_env.iter().all(|has| !has),
        "the bearer reached the agent host's own environment: {host_env:?}"
    );
    rig.finish().await;
}

/// A spec for a bridged launch carrying `token` and `endpoint` as given.
fn bridge_spec(world: &World, token: Option<&str>, endpoint: Option<&str>) -> LaunchSpec {
    let mut spec = world.spec();
    for (name, value) in [(ENV_AGENT_TOKEN, token), (ENV_MCP_SOCK, endpoint)] {
        if let Some(value) = value {
            spec.env.insert(name.to_owned(), value.to_owned());
        }
    }
    spec
}

fn bridged(world: &World, state_dir: Option<PathBuf>, flags: &[&str]) -> AntigravityAcp {
    AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            mcp_bridge: Some(McpBridge {
                command: "/opt/akort-mcp-bridge".into(),
                args: vec!["stdio".into()],
            }),
            state_dir,
            ..world.config(flags)
        },
    )
}

#[tokio::test]
async fn a_launch_without_a_bearer_or_endpoint_is_refused_not_given_an_mcp_less_session() {
    let world = World::new("mcp-refuse");
    let adapter = bridged(&world, world.config(&[]).state_dir, &["--load-session"]);
    let k = key("agent-a");
    let binding = SessionBinding::fresh(adapter.prepare(&k, &world.spec()).await.unwrap());
    for spec in [
        bridge_spec(&world, None, Some("/tmp/akacp-endpoint.sock")),
        bridge_spec(&world, Some(""), Some("/tmp/akacp-endpoint.sock")),
    ] {
        let spawned = adapter.spawn(&k, &spec, &binding).await;
        assert!(
            matches!(spawned, Err(PoolError::LaunchRefused(_))),
            "{spawned:?}"
        );
        let resumed = adapter.resume(&k, &spec, "any-session", &binding).await;
        assert!(
            matches!(resumed, Err(PoolError::LaunchRefused(_))),
            "{resumed:?}"
        );
    }
    assert!(world.received_method("session/new").is_empty());
    assert!(world.received_method("session/load").is_empty());

    let no_state = bridged(&world, None, &[]);
    let spawned = no_state
        .spawn(
            &k,
            &bridge_spec(&world, Some(BEARER), None),
            &SessionBinding::fresh(Prepared::default()),
        )
        .await;
    assert!(
        matches!(&spawned, Err(PoolError::LaunchRefused(reason)) if reason.contains("state_dir")),
        "{spawned:?}"
    );
}

#[tokio::test]
async fn the_endpoint_falls_back_to_the_state_dir_and_no_bridge_means_no_servers() {
    let world = World::new("mcp-endpoint");
    let adapter = bridged(&world, world.config(&[]).state_dir, &[]);
    let k = key("agent-a");
    let spec = bridge_spec(&world, Some(BEARER), None);
    let prepared = adapter.prepare(&k, &spec).await.unwrap();
    adapter
        .spawn(&k, &spec, &SessionBinding::fresh(prepared))
        .await
        .unwrap();
    let endpoint = agent_mcp_endpoint(&world.root.join("state"), "agent-a").unwrap();
    let sent = world.received_method("session/new");
    assert_eq!(
        sent[0].1["params"]["mcpServers"][0]["args"],
        serde_json::json!(["stdio", endpoint])
    );

    let plain = World::new("mcp-none");
    let adapter = plain.adapter(&[]);
    launch(&adapter, &plain, "agent-a").await;
    let sent = plain.received_method("session/new");
    assert_eq!(sent[0].1["params"]["mcpServers"], serde_json::json!([]));
}
