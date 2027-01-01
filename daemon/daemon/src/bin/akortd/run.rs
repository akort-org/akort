use std::collections::BTreeMap;
use std::sync::Arc;

use akort_daemon_containment::process::cgroup::{CgroupFs, ScopeFs, Undelegated};
use akort_daemon_containment::resources::{Resources, scopes};
use akort_daemon_harness::routing::upstream::VaultUpstreams;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::RuntimeWiring;
use akort_providers::registry::ProviderRegistry;

#[cfg(unix)]
use super::OPERATOR_STOP_SHIM_BUDGET;
use super::args::Args;
use super::boot::{
    abort_and_join, boot_then_mode2, client_key_vault, daemon_config, drain_boot_failure,
    egress_policy, join_lane_movers, open_failure, probe_cgroup_delegation,
    wrap_adapters_with_agent_sockets,
};
use super::listeners::{ListenerFailure, Listeners, SocketList, bind_listeners};
use super::mcp_setup::load_or_create_mcp_hmac_key;
use super::preflight::validate_startup_config;
use super::resources;
#[cfg(unix)]
use super::shims::{reap_orphan_shims_on_boot, sweep_shims_on_operator_stop};
use super::tray_host::TrayHandle;
use super::update_runtime::{
    BootResume, Installed, UpdateRuntime, rolled_back_relaunch, wait_true,
};
use super::{LANE_MOVE_DRAIN, POOL_SHUTDOWN, RunOutcome, SERVER_DRAIN, StartupError};

/// Serves until shutdown; `Some(binary)` asks `main` to re-exec it after an update activation or rollback.
pub(super) async fn run(
    args: Args,
    providers: Arc<ProviderRegistry>,
    memory: Arc<Resources>,
    installed: Installed,
    tray: Option<TrayHandle>,
) -> RunOutcome {
    let coord_config = validate_startup_config(&args)?;
    use akort_daemon_updater::updater::activate::{self, BootRecovery};
    let boot_recovery = match activate::recover_interrupted_update_on_boot(
        &args.state_dir,
        env!("CARGO_PKG_VERSION"),
    ) {
        Ok(recovery) => {
            if let Some(restored) = rolled_back_relaunch(&recovery) {
                tracing::warn!(binary = %restored.display(), "interrupted update rolled back; restarting the restored binary");
                return Ok(Some(restored));
            }
            recovery
        }
        Err(error) => {
            return Err(StartupError::Failed(format!(
                "akortd: cannot start {}: {error}",
                args.state_dir.display()
            )));
        }
    };
    let workspaces = match akort_daemon_workspace::harness::workspace::WorkspaceResolver::new(
        args.workspaces.clone(),
    ) {
        Ok(resolver) => std::sync::Arc::new(resolver.with_state_dir(&args.state_dir)),
        Err(error) => return Err(StartupError::Usage(format!("akortd: {error}"))),
    };
    let socket_list = Arc::new(SocketList::default());
    let config = daemon_config(&args, &providers, &workspaces, &socket_list, &memory);
    if args.allow_uncontained_local_workers {
        tracing::warn!(
            audit = true,
            state_dir = %args.state_dir.display(),
            "akortd started with --allow-uncontained-local-workers (unsafe dev override)"
        );
    }
    let verify_config = config.verify.clone();
    let maintenance_interval = config.maintenance_interval;
    let daemon = match AkortDaemon::open(config) {
        Ok(daemon) => daemon,
        Err(error) => return Err(open_failure(&args.state_dir, error)),
    };
    let mcp_authority = match load_or_create_mcp_hmac_key(&args.state_dir) {
        Ok(key) => std::sync::Arc::new(akort_daemon_mcp::mcp::McpTokenAuthority::from_key(*key)),
        Err(error) => {
            daemon.shutdown();
            return Err(StartupError::Failed(format!(
                "akortd: cannot initialize MCP token authority: {error}"
            )));
        }
    };
    let Listeners {
        #[cfg(unix)]
            uds: (socket_path, uds_listener),
        #[cfg(unix)]
            mcp_uds: (mcp_socket_path, mcp_uds_listener),
        #[cfg(windows)]
            pipe: pipe_listener,
        tcp: tcp_listener,
        tls: tls_listener,
        sockets,
    } = match bind_listeners(
        &daemon,
        &args.state_dir,
        args.listen,
        args.listen_tls,
        socket_list,
    )
    .await
    {
        Ok(listeners) => listeners,
        Err(message) => {
            daemon.shutdown();
            return Err(StartupError::Failed(format!("akortd: {message}")));
        }
    };
    // Before boot recovery, which launches agents and ends what an earlier akortd left in memory groups.
    let wish_follower = resources::start(&daemon, &memory).await;
    let mesh_sweep = akort_daemon_mesh::host_keys::start(&daemon);
    let mcp_pool = akort_daemon_mcp::mcp::ExternalMcpPool::with_config(
        akort_daemon_mcp::mcp::ExternalPoolConfig::from_daemon(&daemon)
            .with_workspaces(workspaces.clone()),
    );
    let mcp_gateway = akort_daemon_mcp::mcp::McpGateway::with_seams(
        daemon.clone(),
        mcp_authority.clone(),
        std::sync::Arc::new(mcp_pool),
        akort_daemon_mcp::mcp::McpGatewayConfig::new(),
        std::sync::Arc::new(akort_daemon_mcp::mcp::advisories::AdvisoryTracker::new()),
        std::sync::Arc::new(akort_daemon_harness::doc_hints::DocHints::new(
            daemon.clone(),
        )),
    );
    let rotation_sink = std::sync::Arc::new(
        akort_daemon_supervisor::rotation_sink::RotationSink::new(daemon.clone()),
    );
    mcp_gateway.advisories().set_context_sink(rotation_sink);
    let turn_ledger = std::sync::Arc::new(akort_daemon_harness::settle::TurnLedger::new(
        daemon.clone(),
    ));
    let turn_observer: std::sync::Arc<dyn akort_providers::pool::TurnObserver> =
        std::sync::Arc::new(akort_daemon_harness::settle::FanOut(vec![
            std::sync::Arc::new(akort_daemon_harness::observers::AdvisoryBridge::new(
                daemon.clone(),
                mcp_gateway.advisories().clone(),
            )),
            std::sync::Arc::new(akort_daemon_harness::transcript::TranscriptBridge::new(
                turn_ledger.clone(),
            )),
            std::sync::Arc::new(akort_daemon_harness::settle::SettlementBridge::new(
                turn_ledger.clone(),
            )),
            std::sync::Arc::new(akort_daemon_harness::outage::HealthBridge::new(
                turn_ledger.clone(),
            )),
            std::sync::Arc::new(akort_daemon_harness::observers::UsageRecorder::new(
                daemon.clone(),
            )),
        ]));
    let agent_sockets = akort_daemon_harness::agent_sockets::AgentSockets::with_upstreams(
        args.state_dir.clone(),
        mcp_gateway.clone(),
        Some(egress_policy(&args.egress_trusted)),
        Arc::new(VaultUpstreams::new(
            args.state_dir.clone(),
            client_key_vault(daemon.mesh().credentials()),
        )),
    );
    let endpoints = Arc::new(
        akort_daemon_harness::routing::endpoint_source::RouteEndpoints::new(
            daemon.clone(),
            turn_ledger.clone(),
        ),
    );
    let permissions = Arc::new(akort_daemon_harness::permissions::PermissionHub::new(
        daemon.clone(),
    ));
    let adapters = providers.runtimes(&RuntimeWiring {
        host: Arc::new(akort_daemon_containment::process::ProcfsHost),
        observer: Some(turn_observer),
        endpoints: Some(endpoints.clone()),
        permissions: permissions.clone(),
    });
    let adapters = wrap_adapters_with_agent_sockets(adapters, &agent_sockets);
    tracing::info!(
        adapters = ?adapters.adapter_keys().collect::<Vec<_>>(),
        "adapter turn events feed the advisory tracker and turn settlement"
    );
    let scopes: Arc<dyn ScopeFs> = match &args.cgroup_delegated {
        Some(dir) => match probe_cgroup_delegation(dir) {
            Ok(()) => Arc::new(CgroupFs::new(dir)),
            Err(reason) => {
                tracing::error!(%reason, "--cgroup-delegated is unusable: lease revocation stays Owner-confirm");
                Arc::new(Undelegated)
            }
        },
        None => {
            match memory.capability() {
                Ok(()) => tracing::info!(
                    "leases are proven free by the memory groups of their holders' sessions"
                ),
                Err(_) => {
                    tracing::info!("no --cgroup-delegated: lease revocation stays Owner-confirm")
                }
            }
            Arc::new(Undelegated)
        }
    };
    let scopes: Arc<dyn ScopeFs> = Arc::new(scopes::ScopeFs::new(scopes, &memory));
    let hibernator = std::sync::Arc::new(
        akort_daemon_harness::hibernation::Hibernator::new(
            daemon.clone(),
            akort_daemon_harness::memory::default_sampler(),
            std::sync::Arc::new(akort_daemon_kernel::clock::SystemClock),
            std::sync::Arc::new(akort_daemon_containment::process::ProcfsHost),
        )
        .with_registry(&adapters)
        .with_providers(providers.clone())
        .with_launch_specs(workspaces.clone())
        .with_token_authority(mcp_authority.clone())
        .with_scope_fs(scopes.clone())
        // Boot registers an adopted seed here so its terminal callback settles.
        .with_ledger(turn_ledger.clone()),
    );
    let mcp_drain_consumer = akort_daemon_mcp::mcp::drain::spawn_mcp_drain_consumer(
        daemon.clone(),
        mcp_gateway.pool().clone(),
    );
    let tls_note = tls_listener
        .as_ref()
        .map(|(_, bound)| format!(" listen_tls={bound}"))
        .unwrap_or_default();
    let mut harness_sync = None;
    let boot = async {
        let recovered_moves =
            akort_daemon_supervisor::cliproxy_refresh::recover_moves_async(&daemon)
                .await
                .map_err(|error| format!("account move recovery failed: {error}"))?;
        // After move recovery, which may turn an account off, and before anything can ask for an endpoint.
        let reconciled = akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(
            &daemon,
            &args.route_endpoints,
        )
        .await
        .map_err(|error| format!("route endpoints not reconciled: {error}"))?;
        tracing::info!(
            reconciled,
            "route endpoints match the flags and the local endpoint rows"
        );
        let design_mcp = akort_daemon_mcp::mcp::presets::register_builtin_akort_design_mcp(
            &daemon,
            mcp_gateway.pool(),
        )
        .await;
        tracing::info!(
            server_key = akort_daemon_mission::preset_provenance::AKORT_DESIGN_SERVER_KEY,
            outcome = ?design_mcp,
            "built-in akort-design MCP preset registration"
        );
        let adopted = mcp_gateway
            .pool()
            .reconcile_from_store(&daemon)
            .await
            .map_err(|error| format!("MCP pool reconciliation failed: {error}"))?;
        let settled = hibernator
            .reconcile_on_boot()
            .await
            .map_err(|error| format!("hibernation boot reconciliation failed: {error}"))?;
        #[cfg(unix)]
        let shim_reap = reap_orphan_shims_on_boot(&daemon, &args.state_dir).await?;
        akort_daemon_supervisor::maintenance::boot_pass(&daemon, &verify_config)
            .await
            .map_err(|error| format!("maintenance boot pass failed: {error}"))?;
        if !args.forge_tokens.is_empty() {
            akort_daemon_supervisor::pr_poller::provision_forge_tokens(&daemon, &args.forge_tokens)
                .await
                .map_err(|error| format!("forge token provisioning failed: {error}"))?;
        }
        harness_sync = Some(
            akort_daemon_harness::discovery::start_harness_sync(
                daemon.clone(),
                providers,
                Arc::new(akort_daemon_containment::process::ProcfsHost),
                endpoints,
            )
            .await
            .map_err(|error| format!("harness catalogue sync failed: {error}"))?,
        );
        // The sessions are reconciled, and nothing can ask, answer or place a file before Mode 2 opens.
        permissions
            .recover()
            .await
            .map_err(|error| format!("permission card recovery failed: {error}"))?;
        akort_daemon_harness::turn_attachments::sweep(&daemon).await;
        #[cfg(unix)]
        tracing::info!(
            adopted,
            settled = settled.len(),
            recovered_moves,
            shims_preserved = shim_reap.preserved,
            shims_skipped_inherit = shim_reap.skipped_inherit,
            shims_reaped = shim_reap.reaped,
            shims_unlinked_stale = shim_reap.unlinked_stale,
            shims_failed = shim_reap.failed,
            shims_timed_out = shim_reap.timed_out,
            "boot reconciliation"
        );
        #[cfg(not(unix))]
        tracing::info!(
            adopted,
            settled = settled.len(),
            recovered_moves,
            "boot reconciliation"
        );
        Ok::<(), String>(())
    };
    let started = boot_then_mode2(
        &daemon,
        boot,
        coord_config,
        akort_daemon_runtime::mesh_rpc::coord::start,
    )
    .await;
    // Held for the daemon's lifetime: dropping the handle turns Mode 2 off.
    let _mode2 = match started {
        Ok(mode2) => mode2,
        Err(message) => {
            drop(sockets);
            if let Some(harness_sync) = harness_sync {
                harness_sync.stop().await;
            }
            drain_boot_failure(
                &daemon,
                &hibernator,
                &agent_sockets,
                &mcp_gateway,
                mcp_drain_consumer,
                &turn_ledger,
                mesh_sweep,
            )
            .await;
            let _ = wish_follower.await;
            return Err(StartupError::Failed(format!("akortd: {message}")));
        }
    };
    let boot_resume = BootResume {
        daemon: daemon.clone(),
        hibernator: hibernator.clone(),
    };
    // A failed recovery keeps its lock and handoff, so the next boot retries it; serving meanwhile is safe.
    let recovered = match &boot_recovery {
        BootRecovery::ForwardPending(state) => {
            activate::recover_forward_after_commit(&args.state_dir, state, &boot_resume).await
        }
        _ => activate::resume_pending_handoff_after_rollback(&args.state_dir, &boot_resume).await,
    };
    match recovered {
        Ok(resumed) if resumed > 0 => tracing::info!(resumed, "resumed agents after an update"),
        Ok(_) => {}
        Err(error) => tracing::error!(%error, "update boot recovery did not finish"),
    }
    let outbox_worker = akort_daemon_harness::runner::spawn_outbox_worker(
        &daemon,
        &adapters,
        hibernator.clone(),
        turn_ledger.clone(),
    );
    let verify_worker = akort_daemon_supervisor::plan_engine::verify::worker::spawn_verify_worker(
        daemon.clone(),
        verify_config.clone(),
    );
    let reconcile_worker =
        akort_daemon_supervisor::plan_engine::pipelining::worker::spawn_reconcile_worker(
            daemon.clone(),
        );
    let revocation_worker = akort_daemon_supervisor::process_effects::spawn_scoped_effects_worker(
        daemon.clone(),
        Arc::new(akort_daemon_containment::process::ProcfsHost),
        Arc::new(akort_daemon_containment::process::revocation::PidfdKill),
        scopes,
    );
    let supervisor = Arc::new(akort_daemon_harness::outage::Supervisor::new(
        daemon.clone(),
        adapters
            .adapter_keys()
            .filter_map(|key| adapters.get(key).map(|adapter| (key.to_owned(), adapter)))
            .collect::<BTreeMap<String, Arc<dyn RuntimeAdapter>>>(),
    ))
    .spawn();
    let maintenance_task = akort_daemon_supervisor::maintenance::spawn_maintenance(
        daemon.clone(),
        verify_config,
        maintenance_interval,
    );
    let pr_sync_task = akort_daemon_supervisor::pr_poller::spawn_github(
        daemon.clone(),
        std::time::Duration::from_secs(60),
    );
    let cliproxy_refresh_task =
        akort_daemon_supervisor::cliproxy_refresh::spawn_cliproxy_refresh_loop(
            daemon.clone(),
            None,
            std::time::Duration::from_secs(60),
        );
    let auto_check_task = akort_daemon_supervisor::update_check::spawn_auto_check(
        daemon.clone(),
        args.update_check_interval_secs,
    );
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stop_tx = Arc::new(stop_tx);
    let operator_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let update_runtime = Arc::new(UpdateRuntime::new(
        daemon.clone(),
        hibernator.clone(),
        stop_tx.clone(),
        installed,
        operator_shutdown.clone(),
        tray.clone(),
    ));
    let _activation_runtime =
        activate::install_activation_runtime(&args.state_dir, update_runtime.clone());
    let mut activation_dispatcher = daemon.spawn_activation_dispatcher(stop_rx.clone());
    let scheduled_tasks_task = tokio::spawn(
        akort_daemon_supervisor::schedule_loop::run_scheduled_tasks_loop(
            daemon.clone(),
            daemon.schedule_notify(),
            stop_rx.clone(),
        ),
    );
    if outbox_worker.is_none() {
        tracing::warn!("agent outbox worker already active; not starting the pool runner");
    }
    let mut ready = format!(
        "akortd ready environment={} epoch={}",
        daemon.environment_id(),
        daemon.stream_epoch()
    );
    #[cfg(unix)]
    ready.push_str(&format!(
        " socket={} mcp_socket={}",
        socket_path.display(),
        mcp_socket_path.display()
    ));
    #[cfg(windows)]
    ready.push_str(&format!(" pipe={}", pipe_listener.name()));
    if let Some((_, bound)) = &tcp_listener {
        ready.push_str(&format!(" listen={bound}"));
    }
    println!("{ready}{tls_note}");

    let failure = ListenerFailure {
        stop: stop_tx.clone(),
        first: std::sync::Mutex::new(None),
    };
    let hibernation_task = hibernator.clone().spawn_until(stop_rx.clone());
    if let Some(tray) = &tray {
        tray.ready(daemon.desktop());
    }
    let signal_tray = tray.clone();
    let signal_stop = stop_tx.clone();
    // Lives until `run` returns, so a stop signal during an activation is recorded instead of swallowed.
    let signal_task = tokio::spawn(async move {
        let tray_stop = async {
            match &signal_tray {
                Some(tray) => tray.stop_cause().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = termination_signal() => tracing::info!("shutdown requested"),
            cause = tray_stop => tracing::info!(?cause, "shutdown requested"),
        }
        if let Some(tray) = &signal_tray {
            tray.stopping();
        }
        operator_shutdown.store(true, std::sync::atomic::Ordering::Release);
        signal_stop.send_replace(true);
    });

    let mut stop_seen = stop_rx.clone();
    let stopped = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        let _ = rx.wait_for(|v| *v).await;
    };
    let tcp_fut = async {
        match tcp_listener {
            Some((tcp, _)) => {
                akort_daemon_runtime::server::serve_with_shutdown(
                    tcp,
                    daemon.clone(),
                    stopped(stop_rx.clone()),
                )
                .await
            }
            None => Ok(()),
        }
    };
    let tls_fut = async {
        match tls_listener {
            Some((tls, _)) => {
                akort_daemon_runtime::mesh_rpc::serve::serve_tls_listener_with_shutdown(
                    daemon.clone(),
                    tls,
                    stopped(stop_rx.clone()),
                )
                .await
            }
            None => Ok(()),
        }
    };
    #[cfg(unix)]
    let serve = async {
        let uds_fut = akort_daemon_runtime::server::serve_unix_listener_with_shutdown(
            uds_listener,
            daemon.clone(),
            stopped(stop_rx.clone()),
        );
        let mcp_fut = akort_daemon_mcp::mcp::serve_mcp_uds_with_shutdown(
            mcp_uds_listener,
            mcp_gateway.clone(),
            stopped(stop_rx.clone()),
        );
        tokio::join!(
            failure.guard(uds_fut),
            failure.guard(mcp_fut),
            failure.guard(tcp_fut),
            failure.guard(tls_fut)
        );
    };
    #[cfg(windows)]
    let serve = async {
        let pipe_fut = akort_daemon_runtime::server::serve_named_pipe_with_shutdown(
            pipe_listener,
            daemon.clone(),
            stopped(stop_rx.clone()),
        );
        tokio::join!(
            failure.guard(pipe_fut),
            failure.guard(tcp_fut),
            failure.guard(tls_fut)
        );
    };
    #[cfg(not(any(unix, windows)))]
    let serve = async {
        tokio::join!(failure.guard(tcp_fut), failure.guard(tls_fut));
    };
    tokio::pin!(serve);

    let finished = tokio::select! {
        () = &mut serve => true,
        _ = stop_seen.wait_for(|v| *v) => false,
    };
    stop_tx.send_if_modified(|stopped| {
        if *stopped {
            false
        } else {
            *stopped = true;
            true
        }
    });
    // Only a failed listener has not shown its stop yet.
    match &tray {
        Some(tray) if update_runtime.restarting() => tray.updating(),
        Some(tray) => tray.stopping(),
        None => {}
    }
    // An open desktop stream would hold the server drain to its limit.
    daemon.desktop().close();
    let _ = scheduled_tasks_task.await;
    let now = tokio::time::Instant::now();
    let drain = update_runtime
        .drain_grace()
        .unwrap_or(akort_daemon_harness::hibernation::RESUME_DRAIN);
    akort_daemon_harness::runner::shutdown_dispatch(
        &hibernator,
        outbox_worker,
        now + drain,
        now + 2 * drain,
    )
    .await;
    agent_sockets.shutdown().await;
    let pool_down = mcp_gateway
        .pool()
        .shutdown(tokio::time::Instant::now() + POOL_SHUTDOWN);
    if finished {
        pool_down.await;
    } else {
        let (_, bounded) = tokio::join!(pool_down, tokio::time::timeout(SERVER_DRAIN, &mut serve));
        if bounded.is_err() {
            tracing::warn!("servers did not drain in time; shutting down anyway");
        }
    }
    drop(sockets);

    supervisor.abort();
    mcp_drain_consumer.stop().await;
    if let Some(harness_sync) = harness_sync {
        harness_sync.stop().await;
    }
    let _ = hibernation_task.await;
    // Drained: an activation now records its resume list on the live Store, then asks for the release.
    update_runtime.drained.send_replace(true);
    let mut dispatcher_done = false;
    if update_runtime.activating() {
        tokio::select! {
            () = wait_true(update_runtime.release.subscribe()) => {}
            _ = &mut activation_dispatcher => dispatcher_done = true,
        }
    }
    abort_and_join("CLIProxy refresh", cliproxy_refresh_task).await;
    turn_ledger.flush_durably().await;
    daemon.signal_shutdown();
    let lane_movers = [
        ("lane reconcile", reconcile_worker),
        ("maintenance", maintenance_task),
    ];
    join_lane_movers(lane_movers, LANE_MOVE_DRAIN).await;
    daemon.drain_pasted_logins().await;
    #[cfg(unix)]
    let scopes_at_stop = resources::ScopesAtStop::note(&memory).await;
    daemon.shutdown();
    let _ = tokio::join!(
        verify_worker,
        revocation_worker,
        pr_sync_task,
        wish_follower
    );
    if let Some(auto_check) = auto_check_task {
        let _ = auto_check.await;
    }
    let _ = mesh_sweep.await;
    update_runtime.released.send_replace(true);
    if !dispatcher_done {
        let _ = activation_dispatcher.await;
    }
    signal_task.abort();
    let _ = signal_task.await;
    let restart = update_runtime.take_restart();
    #[cfg(unix)]
    if update_runtime.should_sweep_shims_on_stop(restart.as_deref()) {
        sweep_shims_on_operator_stop(&args.state_dir, OPERATOR_STOP_SHIM_BUDGET).await;
        scopes_at_stop.end().await;
    }
    match failure.take() {
        None => Ok(restart),
        Some(error) => Err(StartupError::Failed(format!("akortd: {error}"))),
    }
}

/// Ctrl-C, or SIGTERM on Unix, so a service manager's stop still runs the clean shutdown that unlinks sockets.
async fn termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot listen for SIGTERM; only Ctrl-C stops akortd cleanly");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
