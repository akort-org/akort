use super::*;

pub(super) fn test_keypair() -> (SigningKey, String) {
    let signing = SigningKey::from_bytes(&[73; 32]);
    let public = URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes());
    (signing, public)
}

fn signed_manifest(signing: &SigningKey, artifact_url: &str, artifact: &[u8]) -> Vec<u8> {
    let artifact_entry = TargetArtifact {
        url: artifact_url.to_owned(),
        sha256: hex::encode(Sha256::digest(artifact)),
        size_bytes: artifact.len() as u64,
    };
    let mut manifest = ReleaseManifest {
        version: "1.8.0".into(),
        source_sha: "c".repeat(40),
        min_schema_version: LATEST_SCHEMA_VERSION as u32,
        targets: KNOWN_TARGETS
            .iter()
            .map(|target| ((*target).to_owned(), artifact_entry.clone()))
            .collect(),
        changelog: "rollback-safe activation".into(),
        ed25519_sig: None,
    };
    let canonical = canonical_unsigned_bytes(&manifest).expect("canonical");
    manifest.ed25519_sig = Some(URL_SAFE_NO_PAD.encode(signing.sign(&canonical).to_bytes()));
    serde_json::to_vec(&manifest).expect("manifest")
}

pub(super) struct ReleaseServer {
    manifest_url: String,
    manifest_hits: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for ReleaseServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[derive(Clone)]
struct Release {
    manifest: Arc<Mutex<Vec<u8>>>,
    artifact: Arc<Vec<u8>>,
    manifest_hits: Arc<AtomicUsize>,
}

/// A loopback release endpoint serving one signed manifest and its artifact.
pub(super) async fn start_release_server(signing: &SigningKey) -> ReleaseServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let packed = TempDir::new("release");
    let artifact =
        std::fs::read(release_tar_gz(&packed.0, &Bundle::candidate())).expect("the archive");
    let release = Release {
        manifest: Arc::new(Mutex::new(signed_manifest(
            signing,
            &format!("{base}/artifact"),
            &artifact,
        ))),
        artifact: Arc::new(artifact),
        manifest_hits: Arc::new(AtomicUsize::new(0)),
    };
    let manifest_hits = release.manifest_hits.clone();
    let app = Router::new()
        .route(
            "/release-manifest.json",
            get(|State(release): State<Release>| async move {
                release.manifest_hits.fetch_add(1, Ordering::SeqCst);
                release.manifest.lock().clone()
            }),
        )
        .route(
            "/artifact",
            get(|State(release): State<Release>| async move { release.artifact.as_ref().clone() }),
        )
        .with_state(release);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    ReleaseServer {
        manifest_url: format!("{base}/release-manifest.json"),
        manifest_hits,
        handle,
    }
}

pub(super) fn meta_for(daemon: &AkortDaemon) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            ..Default::default()
        }),
        expected_revision: 0,
        device_id: Actor::owner().device.clone(),
    })
}

pub(super) fn overrides(public_key: &str) -> UpdaterRuntimeOverrides {
    UpdaterRuntimeOverrides {
        public_key_b64url: Some(public_key.to_owned()),
        current_version: Some("1.0.0".into()),
        allow_http_loopback: true,
        ..Default::default()
    }
}

async fn set_policy(daemon: &AkortDaemon, auto_check: bool, manifest_url: Option<String>) {
    let receipt = daemon
        .submit(
            &Actor::owner(),
            v1::SetUpdatePolicyRequest {
                meta: meta_for(daemon),
                policy: Some(v1::UpdatePolicy {
                    auto_check,
                    auto_stage: false,
                    channel: Some(v1::UpdateChannel::Stable as i32),
                    drain_grace_secs: 60,
                    manifest_url,
                }),
            },
        )
        .await
        .expect("policy");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
}

pub(super) async fn apply_daemon(daemon: &AkortDaemon) -> v1::Receipt {
    daemon
        .submit(
            &Actor::owner(),
            v1::ApplyUpdateRequest {
                meta: meta_for(daemon),
                version: "1.8.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                drain_mode: Some(v1::UpdateDrainMode::HibernateNow as i32),
                grace_secs: Some(15),
            },
        )
        .await
        .expect("apply")
}

/// Checks and stages the signed candidate through the RPC path, leaving `ApplyUpdate(Daemon)` ready.
pub(super) async fn stage_signed_candidate(daemon: &AkortDaemon, server: &ReleaseServer) {
    set_policy(daemon, true, None).await;
    let check = daemon
        .submit(
            &Actor::owner(),
            v1::CheckForUpdateRequest {
                meta: meta_for(daemon),
                manifest_url: Some(server.manifest_url.clone()),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));
    let stage = daemon
        .submit(
            &Actor::owner(),
            v1::StageUpdateRequest {
                meta: meta_for(daemon),
                version: "1.8.0".into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));
}

/// Activation hooks for the RPC wiring proof: real admission close and resume list, then a fault after release.
struct RpcHooks {
    daemon: Arc<AkortDaemon>,
    binary: PathBuf,
    calls: Mutex<Vec<String>>,
    done: Arc<Notify>,
}

impl ActivationRuntimeHooks for RpcHooks {
    fn close_admission(&self) -> HookFuture<'_, ()> {
        self.calls.lock().push("close_admission".into());
        self.daemon.set_draining_for_update(true);
        Box::pin(async { Ok(()) })
    }

    fn drain(
        &self,
        mode: v1::UpdateDrainMode,
        _grace: Duration,
    ) -> HookFuture<'_, Vec<UpdateResumeEntry>> {
        self.calls.lock().push(format!("drain:{mode:?}"));
        Box::pin(async { Ok(vec![UpdateResumeEntry::for_agent(AGENT_1)]) })
    }

    fn record_resume_list<'a>(
        &'a self,
        update_id: &'a str,
        entries: &'a [UpdateResumeEntry],
    ) -> HookFuture<'a, ()> {
        self.calls.lock().push(format!("record:{update_id}"));
        Box::pin(self.daemon.record_update_resume_entries(update_id, entries))
    }

    fn release_runtime(&self) -> HookFuture<'_, ()> {
        self.calls.lock().push("release".into());
        Box::pin(async { Ok(()) })
    }

    fn launch_committed_candidate<'a>(
        &'a self,
        _binary: &'a Path,
        _state_dir: &'a Path,
    ) -> HookFuture<'a, ()> {
        self.calls.lock().push("launch".into());
        Box::pin(async { Ok(()) })
    }

    fn resume_after_rollback(&self, runtime_released: bool) -> HookFuture<'_, ()> {
        self.calls
            .lock()
            .push(format!("resume_after_rollback:{runtime_released}"));
        self.daemon.set_draining_for_update(false);
        self.done.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn current_binary_path(&self) -> Result<PathBuf, DaemonError> {
        Ok(self.binary.clone())
    }

    fn start_args(&self) -> Vec<std::ffi::OsString> {
        Vec::new()
    }

    fn fault(&self, point: ActivationFaultPoint) -> FaultAction {
        match point {
            ActivationFaultPoint::AfterRelease => FaultAction::Fail("rpc wiring probe".into()),
            _ => FaultAction::Continue,
        }
    }
}

async fn assert_dispatched_through_hooks(
    daemon: &Arc<AkortDaemon>,
    hooks: &RpcHooks,
    update_id: &str,
) {
    tokio::time::timeout(Duration::from_secs(60), hooks.done.notified())
        .await
        .expect("the dispatcher runs the activation");
    assert_eq!(
        hooks.calls.lock().clone(),
        [
            "close_admission".to_owned(),
            "drain:HibernateNow".to_owned(),
            format!("record:{update_id}"),
            "release".to_owned(),
            "resume_after_rollback:true".to_owned(),
        ]
    );
    let db = daemon.state_dir().join(DATABASE_FILE);
    assert_eq!(
        resume_outbox(&db, update_id),
        [(AGENT_1.to_owned(), "done".to_owned())],
        "the rollback retired the resume intent"
    );
    assert!(!is_activation_locked(daemon.state_dir()));
    assert!(!daemon.is_draining_for_update());
    let status = daemon
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(status.phase, Some(v1::UpdatePhase::RolledBack as i32));
}

fn rpc_runtime(fx: &Fixture, daemon: &Arc<AkortDaemon>) -> Arc<RpcHooks> {
    Arc::new(RpcHooks {
        daemon: daemon.clone(),
        binary: fx.binary.clone(),
        calls: Mutex::new(Vec::new()),
        done: Arc::new(Notify::new()),
    })
}

#[tokio::test]
async fn apply_update_daemon_over_rpc_reaches_the_activation_runtime_through_the_dispatcher() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f619-live", "unused");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    let hooks = rpc_runtime(&fx, &daemon);
    let _runtime = install_activation_runtime(&fx.state_dir, hooks.clone());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let dispatcher = daemon.spawn_activation_dispatcher(stopped);

    stage_signed_candidate(&daemon, &server).await;
    let apply = apply_daemon(&daemon).await;
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;
    assert_dispatched_through_hooks(&daemon, &hooks, &update_id).await;

    stop.send_replace(true);
    dispatcher.await.expect("dispatcher stops");
    fx.assert_all_old();
    fx.assert_settled();
    shutdown(daemon);
}

#[tokio::test]
async fn a_daemon_apply_committed_without_a_dispatcher_runs_when_the_dispatcher_boots() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f619-boot", "unused");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    stage_signed_candidate(&daemon, &server).await;
    let apply = apply_daemon(&daemon).await;
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;
    let pending = daemon
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status_of(&pending),
        (
            Some(v1::UpdatePhase::Draining as i32),
            Some(update_id.as_str()),
            Some(v1::UpdateApplyTarget::Daemon as i32)
        )
    );

    let hooks = rpc_runtime(&fx, &daemon);
    let _runtime = install_activation_runtime(&fx.state_dir, hooks.clone());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let dispatcher = daemon.spawn_activation_dispatcher(stopped);
    assert_dispatched_through_hooks(&daemon, &hooks, &update_id).await;

    stop.send_replace(true);
    dispatcher.await.expect("dispatcher stops");
    fx.assert_all_old();
    fx.assert_settled();
    shutdown(daemon);
}

fn gate_blocked(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
        && receipt.issue.as_ref().and_then(|issue| issue.code)
            == Some(v1::IssueCode::GateBlocked as i32)
}

#[tokio::test]
async fn a_held_update_lock_excludes_opens_launches_recovery_and_apply_or_cancel() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("lock", "upd-lock");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    stage_signed_candidate(&daemon, &server).await;
    assert_eq!(
        apply_daemon(&daemon).await.phase,
        Some(v1::ReceiptPhase::Accepted as i32)
    );

    let guard =
        acquire_update_lock(&fx.state_dir, lock_state(&fx, "upd-lock", false)).expect("hold");
    assert!(fx.state_dir.join(UPDATE_LOCK_GUARD_FILE).exists());
    assert!(is_activation_locked(&fx.state_dir));
    let competing = AkortDaemon::open(DaemonConfig::new(&fx.state_dir));
    assert!(
        competing.as_ref().is_err_and(|error| error
            .to_string()
            .contains("update activation is in progress")),
        "a second daemon never opens a state dir under activation"
    );
    assert!(check_update_lock_for_launch(&fx.state_dir).is_err());
    assert!(recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").is_err());
    assert!(
        gate_blocked(&apply_daemon(&daemon).await),
        "ApplyUpdate is GateBlocked"
    );
    let cancel = daemon
        .submit(
            &Actor::owner(),
            v1::CancelUpdateRequest {
                meta: meta_for(&daemon),
                version: None,
            },
        )
        .await
        .expect("cancel");
    assert!(gate_blocked(&cancel), "CancelUpdate is GateBlocked");

    guard.clear().expect("release");
    assert!(!is_activation_locked(&fx.state_dir));
    let cancel = daemon
        .submit(
            &Actor::owner(),
            v1::CancelUpdateRequest {
                meta: meta_for(&daemon),
                version: None,
            },
        )
        .await
        .expect("cancel");
    assert_eq!(
        cancel.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "the reverse state works again"
    );
    drop(server);
    shutdown(daemon);
}

#[tokio::test]
async fn the_auto_check_scheduler_runs_only_when_enabled_provisioned_idle_and_due() {
    let _serial = SERIAL.lock().await;
    let root = TempDir::new("f601");
    let state_dir = root.0.join("raw");
    std::fs::create_dir_all(&state_dir).expect("dir");
    let db = state_dir.join(DATABASE_FILE);
    migrate_schema(&mut raw(&db)).expect("migrate");
    let now = 10_000_000;
    let due = |interval: u64| {
        should_run_auto_check(&state_dir, &read_only(&db), interval, now).expect("decision")
    };
    let set_state = |auto_check: bool, phase: v1::UpdatePhase, last_checked: Option<i64>| {
        let mut state: serde_json::Value =
            serde_json::from_str(&updater_state_json(None, phase)).expect("json");
        state["policy"]["auto_check"] = auto_check.into();
        state["last_checked_at_ms"] = last_checked.into();
        put_meta(&db, UPDATER_STATE_KEY, &state.to_string());
    };

    set_state(true, v1::UpdatePhase::Idle, None);
    assert!(!due(60), "no verifying key is provisioned");
    let (signing, public) = test_keypair();
    let _key = install_runtime_overrides(&state_dir, overrides(&public));
    assert!(!due(0), "a zero interval disables");
    assert!(due(60));
    set_state(false, v1::UpdatePhase::Idle, None);
    assert!(!due(60), "auto_check=false skips");
    for busy in [
        v1::UpdatePhase::Staging,
        v1::UpdatePhase::Draining,
        v1::UpdatePhase::Applying,
    ] {
        set_state(true, busy, None);
        assert!(!due(60), "{busy:?} skips");
    }
    set_state(true, v1::UpdatePhase::Idle, Some(now - 30_000));
    assert!(!due(60), "not yet due");
    set_state(true, v1::UpdatePhase::Idle, Some(now - 60_000));
    assert!(due(60), "elapsed interval triggers");

    let unprovisioned = open_daemon(&root.0.join("unprovisioned"), None);
    let unprovisioned_db = unprovisioned.state_dir().join(DATABASE_FILE);
    let receipts = count(&unprovisioned_db, "SELECT COUNT(*) FROM receipts");
    assert!(spawn_auto_check(unprovisioned.clone(), 0).is_none());
    assert_eq!(
        run_auto_check_once(&unprovisioned, 60).await.expect("skip"),
        None
    );
    assert_eq!(
        count(&unprovisioned_db, "SELECT COUNT(*) FROM receipts"),
        receipts,
        "a quiet skip writes no receipt"
    );
    shutdown(unprovisioned);

    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&root.0.join("provisioned"), None);
    let _overrides = install_runtime_overrides(daemon.state_dir(), overrides(&public));
    set_policy(&daemon, false, Some(server.manifest_url.clone())).await;
    assert_eq!(
        run_auto_check_once(&daemon, 60).await.expect("disabled"),
        None
    );
    set_policy(&daemon, true, Some(server.manifest_url.clone())).await;
    let receipt = run_auto_check_once(&daemon, 60)
        .await
        .expect("check")
        .expect("due");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(server.manifest_hits.load(Ordering::SeqCst), 1);
    let status = daemon
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status.available.map(|c| c.version).as_deref(),
        Some("1.8.0")
    );
    assert_eq!(
        run_auto_check_once(&daemon, 60).await.expect("not due"),
        None,
        "the next check waits for the interval"
    );
    assert_eq!(server.manifest_hits.load(Ordering::SeqCst), 1);
    let scheduled = spawn_auto_check(daemon.clone(), 3600).expect("scheduled");
    daemon.shutdown();
    scheduled
        .await
        .expect("the scheduler stops with the daemon");
    shutdown(daemon);
}
