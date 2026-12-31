use super::*;

pub(super) const AKORTD: &str = env!("CARGO_BIN_EXE_akortd");
pub(super) const ENV: &str = "env-rollback";
pub(super) const MISSION_ID: &str = "mission-000001";
pub(super) const AGENT_1: &str = "agent-1";
pub(super) const AGENT_2: &str = "agent-2";
pub(super) const HOST_CHANNEL: &str = "unix:///run/akort/host.sock";
pub(super) const BIND_TOKEN: &str = "bind-agent-2";
pub(super) const UPDATER_STATE_KEY: &str = "updater.state.v1";
pub(super) const CANDIDATE_WRITE_KEY: &str = "candidate.boot_write";
pub(super) const PREDECESSOR_BINARY: &[u8] = b"#!/bin/sh\n# akortd 1.0.0 predecessor\nexit 0\n";

pub(super) type Rows = Vec<Vec<rusqlite::types::Value>>;

/// A child forked by a concurrent test holds this test's `flock` fds until it execs, so lock-release checks would flake.
pub(super) static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "akort-updater-rollback-{label}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A launcher whose bytes are the staged artifact and which execs the real `akortd`, so the swap copies bytes, not 800 MB.
pub(super) fn candidate_launcher() -> String {
    format!("#!/bin/sh\nexec '{AKORTD}' \"$@\"\n")
}

pub(super) struct Fixture {
    pub(super) root: TempDir,
    pub(super) state_dir: PathBuf,
    pub(super) binary: PathBuf,
    pub(super) plan: ActivationPlan,
}

impl Fixture {
    pub(super) fn new(label: &str, update_id: &str) -> Self {
        let root = TempDir::new(label);
        let state_dir = root.0.join("state");
        akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
        let bin_dir = root.0.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let binary = bin_dir.join("akortd");
        std::fs::write(&binary, PREDECESSOR_BINARY).expect("predecessor binary");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
                .expect("executable");
        }
        let artifact = root.0.join("artifact.bin");
        std::fs::write(&artifact, candidate_launcher()).expect("artifact");
        let plan = ActivationPlan {
            update_id: update_id.into(),
            version: "2.0.0".into(),
            from_version: "1.0.0".into(),
            drain_mode: v1::UpdateDrainMode::HibernateNow,
            drain_grace_secs: 5,
            staged_sha256: sha256_file_hex(&artifact).expect("artifact sha"),
            artifact_path: artifact,
            state_dir: state_dir.clone(),
        };
        Self {
            root,
            state_dir,
            binary,
            plan,
        }
    }

    pub(super) fn db(&self) -> PathBuf {
        self.state_dir.join(DATABASE_FILE)
    }

    pub(super) fn prev(&self) -> PathBuf {
        self.binary.with_file_name("akortd.prev")
    }

    pub(super) fn sidecar(&self, suffix: &str) -> PathBuf {
        self.state_dir.join(format!("{DATABASE_FILE}{suffix}"))
    }

    pub(super) fn with_update(&self, update_id: &str) -> ActivationPlan {
        ActivationPlan {
            update_id: update_id.into(),
            ..self.plan.clone()
        }
    }

    pub(super) fn with_artifact(&self, artifact: PathBuf) -> ActivationPlan {
        ActivationPlan {
            staged_sha256: sha256_file_hex(&artifact).expect("artifact sha"),
            artifact_path: artifact,
            ..self.plan.clone()
        }
    }
}

const RELEASE_TARGET: &str = "x86_64-unknown-linux-gnu";

/// Packs `members` the way `.github/workflows/release.yml` does: `tar -C dist -czf <name>.tar.gz akort-<v>-<target>`.
pub(super) fn release_tar_gz(root: &Path, members: &[(&str, &[u8])]) -> PathBuf {
    let dist = root.join("dist");
    let stage_name = format!("akort-2.0.0-{RELEASE_TARGET}");
    let stage = dist.join(&stage_name);
    std::fs::create_dir_all(&stage).expect("stage dir");
    for (name, bytes) in members {
        std::fs::write(stage.join(name), bytes).expect("member");
    }
    let archive = dist.join(format!("{stage_name}.tar.gz"));
    let status = std::process::Command::new("tar")
        .arg("-C")
        .arg(&dist)
        .arg("-czf")
        .arg(&archive)
        .arg(&stage_name)
        .status()
        .expect("run tar");
    assert!(status.success(), "tar: {status}");
    archive
}

/// A `.tar.gz` whose only daemon member escapes its directory as `../payload/akortd`.
pub(super) fn traversal_tar_gz(root: &Path) -> PathBuf {
    let work = root.join("traversal");
    let payload = root.join("payload");
    std::fs::create_dir_all(&work).expect("work dir");
    std::fs::create_dir_all(&payload).expect("payload dir");
    std::fs::write(payload.join("akortd"), candidate_launcher()).expect("payload");
    let archive = root.join("traversal.tar.gz");
    let status = std::process::Command::new("tar")
        .arg("-C")
        .arg(&work)
        .arg("--absolute-names")
        .arg("-czf")
        .arg(&archive)
        .arg("../payload/akortd")
        .status()
        .expect("run tar");
    assert!(status.success(), "tar: {status}");
    let listed = std::process::Command::new("tar")
        .arg("-tzf")
        .arg(&archive)
        .output()
        .expect("list tar");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout).trim(),
        "../payload/akortd",
        "the archive really carries a traversal member"
    );
    archive
}

pub(super) fn sibling_members() -> [(&'static str, &'static [u8]); 3] {
    [
        ("akort-mcp-bridge", b"#!/bin/sh\nexit 0\n"),
        ("akort-browser-host", b"#!/bin/sh\nexit 0\n"),
        ("akort-desktop", b"#!/bin/sh\nexit 0\n"),
    ]
}

/// Rewrites `akortd.update.lock` as a crashed holder would have left it.
pub(super) fn rewrite_lock(state_dir: &Path, change: impl FnOnce(&mut UpdateLockState)) {
    let mut state = read_update_lock_state(state_dir)
        .expect("lock")
        .expect("lock present");
    change(&mut state);
    std::fs::write(
        state_dir.join(UPDATE_LOCK_FILE),
        serde_json::to_vec_pretty(&state).expect("json"),
    )
    .expect("rewrite lock");
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(at(12, 0)))
}

pub(super) fn open_daemon(state_dir: &Path, vault: Option<&Arc<MemoryVault>>) -> Arc<AkortDaemon> {
    let mut config = DaemonConfig::new(state_dir)
        .with_environment(ENV, ENV)
        .with_clock(clock());
    if let Some(vault) = vault {
        let vault: Arc<dyn SecretVault> = vault.clone();
        config = config.with_credentials(CredentialConfig {
            vault: Some(vault),
            ..Default::default()
        });
    }
    AkortDaemon::open(config).expect("open daemon")
}

pub(super) fn shutdown(daemon: Arc<AkortDaemon>) {
    daemon.shutdown();
    drop(daemon);
}

pub(super) fn raw(db: &Path) -> Connection {
    let conn = Connection::open(db).expect("open db");
    conn.busy_timeout(Duration::from_secs(5)).expect("busy");
    conn
}

pub(super) fn read_only(db: &Path) -> Connection {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open db");
    conn.busy_timeout(Duration::from_secs(5)).expect("busy");
    conn
}

pub(super) fn all_rows(conn: &Connection, sql: &str) -> Rows {
    let mut stmt = conn.prepare(sql).expect("prepare");
    let width = stmt.column_count();
    stmt.query_map([], |row| (0..width).map(|i| row.get(i)).collect())
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

pub(super) fn count(db: &Path, sql: &str) -> i64 {
    read_only(db)
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

pub(super) fn updater_state_json(update_id: Option<&str>, phase: v1::UpdatePhase) -> String {
    serde_json::json!({
        "revision": 4,
        "cancel_epoch": 0,
        "policy": {
            "auto_check": true,
            "auto_stage": false,
            "channel": 0,
            "drain_grace_secs": 60,
            "manifest_url": null,
        },
        "phase": phase as i32,
        "available": null,
        "staged": null,
        "progress": null,
        "last_error": null,
        "last_checked_at_ms": null,
        "active_update_id": update_id,
        "pending_target": update_id.map(|_| v1::UpdateApplyTarget::Daemon as i32),
        "pending_desktop_handoff": null,
        "pending_daemon_activation": null,
        "pending_desktop_receipt": null,
    })
    .to_string()
}

pub(super) fn put_meta(db: &Path, key: &str, value: &str) {
    raw(db)
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )
        .expect("meta");
}

pub(super) fn meta(db: &Path, key: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    read_only(db)
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .expect("meta")
}

pub(super) fn updater_state(db: &Path) -> serde_json::Value {
    serde_json::from_str(&meta(db, UPDATER_STATE_KEY).expect("updater state")).expect("json")
}

/// A live per-session agent, a multiplexed host agent, one hibernated before the update and a closed one.
pub(super) fn seed_live_sessions(db: &Path) {
    raw(db)
        .execute_batch(&format!(
            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state,
               control_channel_uri, session_bind_token, last_activity_ms) VALUES
             ('{AGENT_1}', 'claude', 'anthropic', 'acct-1', 'warm', NULL, NULL, 1),
             ('{AGENT_2}', 'codex', 'openai', 'acct-2', 'warm', '{HOST_CHANNEL}', '{BIND_TOKEN}', 1),
             ('agent-parked', 'claude', 'anthropic', 'acct-1', 'hibernated', NULL, NULL, 1),
             ('agent-closed', 'claude', 'anthropic', 'acct-1', 'closed', NULL, NULL, 1);"
        ))
        .expect("session handles");
}

/// Stands in for the per-session runtimes checkpointing as the real drain hibernates them.
pub(super) fn hibernate_per_session(
    db: &Path,
    candidates: &akort_daemon_runtime::daemon::UpdateResumeCandidates,
) {
    let conn = raw(db);
    for key in &candidates.per_session {
        conn.execute(
            "UPDATE session_handles SET state = 'hibernated' WHERE agent_id = ?1",
            params![key.agent_id],
        )
        .expect("hibernate");
    }
}

/// A latest-schema predecessor daemon with live sessions and an updater state draining for `plan.update_id`.
pub(super) fn open_predecessor(fx: &Fixture, vault: Option<&Arc<MemoryVault>>) -> Arc<AkortDaemon> {
    shutdown(open_daemon(&fx.state_dir, vault));
    seed_live_sessions(&fx.db());
    put_meta(
        &fx.db(),
        UPDATER_STATE_KEY,
        &updater_state_json(Some(&fx.plan.update_id), v1::UpdatePhase::Draining),
    );
    open_daemon(&fx.state_dir, vault)
}

pub(super) fn fixed_entries() -> Vec<UpdateResumeEntry> {
    vec![
        UpdateResumeEntry {
            hibernated: true,
            runtime_kind: Some("claude".into()),
            ..UpdateResumeEntry::for_agent(AGENT_1)
        },
        UpdateResumeEntry {
            control_channel_uri: Some(HOST_CHANNEL.into()),
            session_bind_token: Some(BIND_TOKEN.into()),
            runtime_kind: Some("codex".into()),
            ..UpdateResumeEntry::for_agent(AGENT_2)
        },
        UpdateResumeEntry::for_agent(AGENT_1),
    ]
}

/// File names in the state directory other than SQLite's WAL sidecars.
pub(super) fn listing(state_dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(state_dir)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| !name.ends_with("-wal") && !name.ends_with("-shm"))
        .collect()
}

/// `files` plus `akortd.lock`, which the predecessor always holds and a preflight takes to fence the state dir.
pub(super) fn with_state_lock(mut files: BTreeSet<String>) -> BTreeSet<String> {
    files.insert(akort_daemon_kernel::ipc::LOCK_FILE.to_owned());
    files
}

pub(super) fn assert_no_runtime_artifacts(state_dir: &Path) {
    for name in [
        UNIX_SOCKET_FILE,
        akort_daemon_mcp::mcp::MCP_SOCKET_FILE,
        "bridge.token",
    ] {
        assert!(!state_dir.join(name).exists(), "{name} must not exist");
    }
}

pub(super) fn resume_list(db: &Path, update_id: &str) -> storage::UpdateResumeList {
    storage::get_update_resume_list(&read_only(db), update_id)
        .expect("resume list")
        .expect("activation listed")
}

pub(super) fn resume_outbox(db: &Path, update_id: &str) -> Vec<(String, String)> {
    let prefix = storage::update_resume_intent_key(update_id, "");
    let conn = read_only(db);
    let mut stmt = conn
        .prepare(
            "SELECT target_id, state FROM outbox
             WHERE kind = ?1 AND substr(intent_key, 1, length(?2)) = ?2 ORDER BY target_id",
        )
        .expect("prepare");
    stmt.query_map(params![UPDATE_RESUME_OUTBOX_KIND, prefix], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .expect("query")
    .collect::<Result<_, _>>()
    .expect("rows")
}

pub(super) fn both_agents(state: &str) -> Vec<(String, String)> {
    [AGENT_1, AGENT_2]
        .into_iter()
        .map(|agent| (agent.to_owned(), state.to_owned()))
        .collect()
}

pub(super) fn lock_state(fx: &Fixture, update_id: &str, committed: bool) -> UpdateLockState {
    UpdateLockState {
        schema_version: UPDATE_LOCK_SCHEMA_VERSION,
        update_id: update_id.into(),
        from_version: "1.0.0".into(),
        to_version: "2.0.0".into(),
        pid: std::process::id(),
        started_at_ms: 1,
        activation_committed: committed,
        phase: UpdateLockPhase::Draining,
        preflight_pid: None,
        pre_update_db_path: fx.state_dir.join(PRE_UPDATE_DB_FILE),
        pre_update_db_sha256: None,
        pre_update_schema_version: None,
        current_binary_path: fx.binary.clone(),
        prev_binary_path: fx.prev(),
        candidate_binary_path: fx.plan.artifact_path.clone(),
        binary_swapped: false,
        prev_binary_sha256: None,
        db_restored: false,
        binary_restored: false,
        handoff_path: fx.state_dir.join(UPDATE_RESUME_HANDOFF_FILE),
        handoff_sha256: None,
        last_error: None,
    }
}

pub(super) fn status_of(status: &v1::UpdateStatus) -> (Option<i32>, Option<&str>, Option<i32>) {
    (
        status.phase,
        status.active_update_id.as_deref(),
        status.pending_target,
    )
}
