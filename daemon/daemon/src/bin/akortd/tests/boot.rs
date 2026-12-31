use super::*;

#[test]
fn a_restart_does_not_wait_for_a_stuck_blocking_task() {
    let (_held, hold) = std::sync::mpsc::channel::<()>();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = on_runtime(async move {
            tokio::task::spawn_blocking(move || hold.recv());
            Ok(Some(PathBuf::from("next")))
        });
        done.send(outcome.is_ok())
    });
    assert_eq!(finished.recv_timeout(Duration::from_secs(20)), Ok(true));
}

#[tokio::test]
async fn mode2_never_starts_when_boot_reconciliation_fails() {
    let dir = std::env::temp_dir().join(format!("akortd-mode2-boot-{}", std::process::id()));
    let daemon = Arc::new(AkortDaemon::open(DaemonConfig::new(&dir)).unwrap());
    let config = || {
        coord_args(&["--state-dir", TMP_S_DIR], None)
            .expect("parse")
            .coord
            .config()
            .expect("config")
    };
    let started = std::sync::atomic::AtomicUsize::new(0);
    let start = |_: &Arc<AkortDaemon>, _: CoordConfig| {
        started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    };

    let failed = boot_then_mode2(
        &daemon,
        async { Err("reconcile failed".to_owned()) },
        config(),
        start,
    )
    .await;
    assert_eq!(failed, Err("reconcile failed".to_owned()));
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);

    boot_then_mode2(&daemon, async { Ok(()) }, config(), start)
        .await
        .expect("boot ok");
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn forge_provisioning_failure_prevents_mode2_and_drains_boot_resources() {
    let dir = std::env::temp_dir().join(format!("akortd-forge-boot-fail-{}", std::process::id()));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    let authority = Arc::new(akort_daemon_mcp::mcp::McpTokenAuthority::new().unwrap());
    let pool = akort_daemon_mcp::mcp::ExternalMcpPool::with_config(
        akort_daemon_mcp::mcp::ExternalPoolConfig::from_daemon(&daemon),
    );
    let gateway = akort_daemon_mcp::mcp::McpGateway::with_seams(
        daemon.clone(),
        authority,
        Arc::new(pool),
        akort_daemon_mcp::mcp::McpGatewayConfig::new(),
        Arc::new(akort_daemon_mcp::mcp::advisories::AdvisoryTracker::new()),
        Arc::new(akort_daemon_harness::doc_hints::DocHints::new(
            daemon.clone(),
        )),
    );
    let agent_sockets = akort_daemon_harness::agent_sockets::AgentSockets::new(
        daemon.state_dir().to_path_buf(),
        gateway.clone(),
        None,
    );
    let hibernator = Arc::new(akort_daemon_harness::hibernation::Hibernator::new(
        daemon.clone(),
        akort_daemon_harness::memory::default_sampler(),
        Arc::new(akort_daemon_kernel::clock::SystemClock),
        Arc::new(akort_daemon_containment::process::ProcfsHost),
    ));
    let drain_consumer = akort_daemon_mcp::mcp::drain::spawn_mcp_drain_consumer(
        daemon.clone(),
        gateway.pool().clone(),
    );
    let mesh_sweep = akort_daemon_mesh::host_keys::start(&daemon);
    let config = || {
        coord_args(&["--state-dir", TMP_S_DIR], None)
            .expect("parse")
            .coord
            .config()
            .expect("config")
    };
    let started = std::sync::atomic::AtomicUsize::new(0);
    let start = |_: &Arc<AkortDaemon>, _: CoordConfig| {
        started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    };
    let tokens = BTreeMap::from([(
        "github".to_owned(),
        SecretRef::File(dir.join("missing-token").to_string_lossy().into_owned()),
    )]);
    let boot = async {
        akort_daemon_supervisor::pr_poller::provision_forge_tokens(&daemon, &tokens)
            .await
            .map_err(|error| format!("forge token provisioning failed: {error}"))?;
        Ok::<(), String>(())
    };
    let failed = boot_then_mode2(&daemon, boot, config(), start).await;
    assert!(
        failed
            .as_ref()
            .is_err_and(|error| error.contains("forge token provisioning failed")),
        "{failed:?}"
    );
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);

    let turn_ledger = akort_daemon_harness::settle::TurnLedger::new(daemon.clone());
    drain_boot_failure(
        &daemon,
        &hibernator,
        &agent_sockets,
        &gateway,
        drain_consumer,
        &turn_ledger,
        mesh_sweep,
    )
    .await;
    assert!(
        !akort_daemon_mission::dispatch_gate::DispatchGate::admission_open(hibernator.as_ref()),
        "dispatch admission closed on boot failure"
    );
    assert!(
        daemon.host(|_| Ok(())).await.is_err(),
        "daemon store stopped on boot failure"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

struct CountingConnector(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl akort_daemon_mesh::coord_tunnel::TunnelConnector for CountingConnector {
    type Link = akort_mesh::tunnel::TunnelClient;

    fn connect(
        &self,
        _: akort_mesh::tunnel::DeliveryCursor,
    ) -> impl Future<Output = Result<Self::Link, akort_mesh::tunnel::TunnelError>> + Send {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::pending()
    }
}

struct CountingHttp(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl akort_daemon_mesh::coord_tunnel::CoordHttp for CountingHttp {
    fn send(
        &self,
        _: akort_daemon_mesh::coord_tunnel::HttpRequest,
    ) -> impl Future<
        Output = Result<
            akort_daemon_mesh::coord_tunnel::HttpReply,
            akort_daemon_kernel::error::DaemonError,
        >,
    > + Send {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::pending()
    }
}

/// Adds a Local /v1 account whose own row has no endpoint, so only a flag routes it.
fn register_keyed(
    tx: &mut akort_daemon_kernel::storage::Tx,
    account: &str,
) -> Result<(), akort_daemon_kernel::error::Rejection> {
    use akort_daemon_routing::routing::accounts::{
        SourceBinding, register_source, rejection, sync_routable_account_in_tx,
    };
    let own = SourceBinding::KeyedEndpoint("https://own.example/v1");
    let row = register_source(tx, "local_v1", account, "", 0, own).map_err(rejection)?;
    sync_routable_account_in_tx(tx, &row);
    Ok(())
}

/// The unresolvable forge token stops the boot after the steps under test; the state is then read from a reopened daemon.
#[cfg(unix)]
#[tokio::test]
async fn an_account_that_boot_recovery_turns_off_gets_no_flag_endpoint() {
    let dir = PathBuf::from("/tmp").join(format!(
        "akortd-recovery-{}",
        &uuid::Uuid::now_v7().simple().to_string()[20..]
    ));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    daemon
        .host(|tx| {
            register_keyed(tx, "from")?;
            register_keyed(tx, "to")?;
            // Both ends on is no finished switch, so recovery rolls back and turns the target off.
            tx.sql
                .execute(
                    "INSERT INTO rotation_attempts (attempt_id, agent_id, provider,
                       from_account_id, to_account_id, reason, outcome, started_at_ms)
                     VALUES ('move', ?1, 'local_v1', 'from', 'to', ?2, 'pending', 1)",
                    [
                        akort_daemon_routing::routing::accounts::MOVE_AGENT_ID,
                        akort_daemon_routing::routing::accounts::MOVE_REASON,
                    ],
                )
                .expect("a pending move");
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    daemon.shutdown();
    drop(daemon);

    let state_dir = dir.to_string_lossy().into_owned();
    let missing_token = format!("github=file:{state_dir}/no-token");
    let parsed = parse(
        args(&[
            "--state-dir",
            &state_dir,
            "--route-endpoint",
            "from=https://from.example",
            "--route-endpoint",
            "to=https://to.example",
            "--forge-token",
            &missing_token,
        ]),
        no_env,
    )
    .expect("parse");
    let providers = providers_of(&parsed);
    let failed = run(
        parsed,
        providers,
        no_memory_groups(),
        test_install_path(),
        None,
    )
    .await;
    assert!(
        matches!(&failed, Err(StartupError::Failed(message)) if message.contains("forge token")),
        "{failed:?}"
    );

    let reopened = AkortDaemon::open(DaemonConfig::new(&dir)).expect("state released");
    let enabled = reopened
        .query_ledger(|sql| Ok(akort_daemon_routing::routing::accounts::get(sql, "to")))
        .await
        .unwrap()
        .unwrap()
        .expect("the row stays")
        .enabled;
    assert!(!enabled, "recovery turned the target off");
    reopened.read(|state| {
        let internal = &state.internal;
        assert!(internal.route_endpoints.contains_key("to"), "reconciled");
        assert_eq!(internal.accounts["to"].endpoint, None);
        assert_eq!(
            internal.accounts["from"].endpoint,
            Some(endpoint("https://from.example"))
        );
    });
    reopened.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_restart_without_a_route_flag_never_proves_a_hold_against_the_retired_endpoint() {
    let dir = std::env::temp_dir().join(format!("akortd-reconcile-{}", std::process::id()));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    daemon
        .host(|tx| {
            for account in ["acct-a", "acct-b", "acct-c"] {
                register_keyed(tx, account)?;
            }
            for account in ["acct-a", "acct-b"] {
                tx.internal()
                    .agents
                    .insert(format!("agent-{account}"), held_agent(account));
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let probed = |daemon: &AkortDaemon| {
        daemon.read(|state| {
            akort_daemon_harness::outage::due_set(state, i64::MAX)
                .into_iter()
                .map(|due| (due.account, due.endpoint.map(|endpoint| endpoint.url)))
                .collect::<BTreeMap<_, _>>()
        })
    };
    let old = ["a", "b", "c"].map(|name| {
        let url = format!("https://{name}-old.example");
        (format!("acct-{name}"), endpoint(&url))
    });
    akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(&daemon, &old.into())
        .await
        .unwrap();
    assert_eq!(
        probed(&daemon)["acct-a"].as_deref(),
        Some("https://a-old.example")
    );

    let routes = BTreeMap::from([("acct-b".to_owned(), endpoint("https://b-new.example"))]);
    assert_eq!(
        akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(&daemon, &routes)
            .await
            .unwrap(),
        3
    );
    let after = probed(&daemon);
    assert_eq!(
        after["acct-a"], None,
        "A's flag is gone, so its old endpoint is not a probe target"
    );
    assert_eq!(after["acct-b"].as_deref(), Some("https://b-new.example"));
    assert_eq!(
        akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(&daemon, &routes)
            .await
            .unwrap(),
        0
    );

    assert_eq!(
        akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(
            &daemon,
            &BTreeMap::new()
        )
        .await
        .unwrap(),
        1
    );
    assert!(
        probed(&daemon).values().all(Option::is_none),
        "no flag clears every route"
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn without_coord_url_akortd_attempts_no_connection() {
    let dir = std::env::temp_dir().join(format!("akortd-mode2-off-{}", std::process::id()));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("daemon");
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let config = || {
        coord_args(&["--state-dir", TMP_S_DIR], None)
            .expect("parse")
            .coord
            .config()
            .expect("config")
    };
    let tunnel = akort_daemon_runtime::mesh_rpc::coord::start_with(
        &daemon,
        &config(),
        CountingConnector(attempts.clone()),
        CountingHttp(attempts.clone()),
    )
    .expect("off");
    assert!(tunnel.is_none());
    let production = akort_daemon_runtime::mesh_rpc::coord::start(&daemon, config()).expect("off");
    assert!(production.is_none());
    tokio::task::yield_now().await;
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 0);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

const PRODUCTION_ADAPTER_KEYS: [&str; 5] =
    ["antigravity", "claude", "codex", "local-v1", "opencode"];

struct StubAdapter(&'static str);

impl RuntimeAdapter for StubAdapter {
    fn adapter_key(&self) -> &'static str {
        self.0
    }

    fn runtime_class(&self) -> akort_daemon_kernel::session::RuntimeClass {
        akort_daemon_kernel::session::RuntimeClass::InProcess
    }

    fn spawn<'a>(
        &'a self,
        _key: &'a akort_daemon_kernel::session::SessionKey,
        _spec: &'a akort_providers::pool::LaunchSpec,
        _binding: &'a akort_daemon_kernel::session::SessionBinding,
    ) -> akort_daemon_kernel::Io<
        'a,
        Result<
            akort_daemon_kernel::session::SessionLaunch,
            akort_daemon_kernel::session::PoolError,
        >,
    > {
        Box::pin(async { Err(akort_daemon_kernel::session::PoolError::Unsupported("stub")) })
    }

    fn resume<'a>(
        &'a self,
        _key: &'a akort_daemon_kernel::session::SessionKey,
        _spec: &'a akort_providers::pool::LaunchSpec,
        _external_session_id: &'a str,
        _binding: &'a akort_daemon_kernel::session::SessionBinding,
    ) -> akort_daemon_kernel::Io<
        'a,
        Result<
            akort_daemon_kernel::session::SessionLaunch,
            akort_daemon_kernel::session::PoolError,
        >,
    > {
        Box::pin(async { Err(akort_daemon_kernel::session::PoolError::Unsupported("stub")) })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a akort_daemon_kernel::session::SessionKey,
        _binding: &'a akort_daemon_kernel::session::SessionBinding,
    ) -> akort_daemon_kernel::Io<
        'a,
        Result<akort_providers::pool::Reattached, akort_providers::pool::ReattachRefused>,
    > {
        Box::pin(async { Err(akort_providers::pool::ReattachRefused::NotReconnectable) })
    }

    fn terminate<'a>(
        &'a self,
        _launch: &'a akort_daemon_kernel::session::SessionLaunch,
    ) -> akort_daemon_kernel::Io<
        'a,
        Result<akort_providers::pool::TerminateOutcome, akort_daemon_kernel::session::PoolError>,
    > {
        Box::pin(async { Ok(akort_providers::pool::TerminateOutcome::NotRunning) })
    }
}

fn agent_sockets_for_test(
    daemon: &Arc<AkortDaemon>,
) -> Arc<akort_daemon_harness::agent_sockets::AgentSockets> {
    let gateway = akort_daemon_mcp::mcp::McpGateway::new(
        daemon.clone(),
        akort_daemon_mcp::mcp::McpTokenAuthority::new().unwrap(),
        akort_daemon_mcp::mcp::ExternalMcpPool::new(),
    );
    akort_daemon_harness::agent_sockets::AgentSockets::new(
        daemon.state_dir().to_path_buf(),
        gateway,
        None,
    )
}

#[tokio::test]
async fn wrap_adapters_with_agent_sockets_preserves_every_production_adapter_key() {
    let dir = std::env::temp_dir().join(format!(
        "akortd-wrap-keys-{}",
        &uuid::Uuid::now_v7().simple().to_string()[20..]
    ));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
    let agent_sockets = agent_sockets_for_test(&daemon);
    let adapters = akort_daemon_harness::test_support::production_runtimes(Arc::new(
        akort_daemon_containment::process::ProcfsHost,
    ));
    assert_eq!(
        adapters.adapter_keys().collect::<Vec<_>>(),
        PRODUCTION_ADAPTER_KEYS
    );

    let wrapped = wrap_adapters_with_agent_sockets(adapters, &agent_sockets);

    assert_eq!(
        wrapped.adapter_keys().collect::<Vec<_>>(),
        PRODUCTION_ADAPTER_KEYS
    );
    agent_sockets.shutdown().await;
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn wrap_adapters_with_agent_sockets_ensures_sockets_for_every_adapter_on_prepare() {
    let id = uuid::Uuid::now_v7().to_string();
    // Short root keeps agent-sockets/<agent>/mcp.sock under SUN_LEN.
    let dir = PathBuf::from(format!("/tmp/akw-{}", &id[id.len() - 10..]));
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = AkortDaemon::open(DaemonConfig::new(dir.join("state"))).unwrap();
    let agent_sockets = agent_sockets_for_test(&daemon);
    let adapters = PRODUCTION_ADAPTER_KEYS
        .iter()
        .fold(RuntimeTable::empty(), |adapters, key| {
            adapters.with(Arc::new(StubAdapter(key)))
        });
    let wrapped = wrap_adapters_with_agent_sockets(adapters, &agent_sockets);
    let spec = akort_providers::pool::LaunchSpec {
        cwd: dir.clone(),
        model: None,
        env: BTreeMap::new(),
        scope_join: None,
        ..Default::default()
    };

    let mut sockets = Vec::new();
    for (index, adapter_key) in PRODUCTION_ADAPTER_KEYS.iter().enumerate() {
        let agent_id = format!("agent{index}");
        let key = akort_daemon_kernel::session::SessionKey {
            agent_id: agent_id.clone(),
            harness_key: (*adapter_key).to_owned(),
            provider_key: "provider".to_owned(),
            account_key: "acct".to_owned(),
        };
        let socket = daemon
            .state_dir()
            .join("agent-sockets")
            .join(&agent_id)
            .join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE);
        assert!(!socket.exists(), "{adapter_key}: nothing pre-creates it");
        wrapped
            .get(adapter_key)
            .expect("registered")
            .prepare(&key, &spec)
            .await
            .unwrap_or_else(|error| panic!("{adapter_key}: prepare: {error}"));
        assert!(socket.exists(), "{adapter_key}: prepare binds mcp.sock");
        sockets.push((adapter_key, socket));
    }

    agent_sockets.shutdown().await;
    for (adapter_key, socket) in sockets {
        assert!(!socket.exists(), "{adapter_key}: shutdown removes mcp.sock");
    }
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn a_lane_mover_that_outlives_the_limit_is_gone_with_its_child() {
    use tokio::io::AsyncReadExt as _;

    struct DirGuard(PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let root = temp_state_dir("lane-mover-limit");
    std::fs::create_dir_all(&root).unwrap();
    let _root_guard = DirGuard(root.clone());
    let (started, late) = (root.join("started"), root.join("late"));
    // `read` is a POSIX shell builtin blocked on stdin, so there is no external descendant
    // process (`sleep`) to orphan when the shell itself is killed on task drop.
    let script = format!(
        ": >'{}'; read _ || true; : >'{}'",
        started.display(),
        late.display()
    );
    let (dropped_tx, mut dropped) = tokio::sync::oneshot::channel::<()>();
    let (pipes_tx, pipes_rx) = tokio::sync::oneshot::channel();
    let stuck = tokio::spawn(async move {
        let _held = dropped_tx;
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", &script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let _ = pipes_tx.send((stdin, stdout));
        let _ = child.wait().await;
    });
    let (_stdin, mut stdout) = tokio::time::timeout(Duration::from_secs(20), pipes_rx)
        .await
        .expect("the child spawned in time")
        .expect("child pipes channel stayed open");

    tokio::time::timeout(Duration::from_secs(20), async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the child started");

    let tasks = [("stuck", stuck), ("idle", tokio::spawn(async {}))];
    join_lane_movers(tasks, Duration::from_millis(50)).await;
    assert_eq!(
        dropped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed),
        "the task is gone before the caller may release the lock"
    );
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stdout.read_to_end(&mut buf))
        .await
        .expect("stdout reached EOF once the killed child exited")
        .expect("read child stdout");
    assert!(!late.exists(), "its child must not write after that");
}

#[tokio::test]
async fn a_lane_mover_that_stops_in_time_is_left_to_finish() {
    let (done_tx, mut done) = tokio::sync::oneshot::channel();
    let finishing = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = done_tx.send(());
    });
    join_lane_movers([("finishing", finishing)], Duration::from_secs(20)).await;
    assert_eq!(done.try_recv(), Ok(()));
}
