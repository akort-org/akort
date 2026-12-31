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

/// Execs the real `akortd`, so staging copies a script instead of 800 MB.
pub(super) fn candidate_launcher() -> String {
    format!("#!/bin/sh\nexec '{AKORTD}' \"$@\"\n")
}

/// The contents of the five binaries by name; one that is left out is not installed, or missing from the archive.
#[derive(Clone)]
pub(super) struct Bundle(BTreeMap<&'static str, Vec<u8>>);

impl Bundle {
    fn of(version: &str, akortd: impl Into<Vec<u8>>) -> Self {
        let helper = |name: &str| format!("#!/bin/sh\n# {name} {version}\nexit 0\n").into_bytes();
        Self(BUNDLE_BINARIES.map(|name| (name, helper(name))).into())
            .with(DAEMON_BINARY_NAME, akortd)
    }

    /// What `Fixture::new` installs.
    pub(super) fn predecessor() -> Self {
        Self::of("1.0.0", PREDECESSOR_BINARY)
    }

    /// What `Fixture::new` offers as the update; every member differs from the predecessor's.
    pub(super) fn candidate() -> Self {
        Self::of("2.0.0", candidate_launcher())
    }

    pub(super) fn with(mut self, name: &'static str, contents: impl Into<Vec<u8>>) -> Self {
        self.0.insert(name, contents.into());
        self
    }

    pub(super) fn without(mut self, name: &str) -> Self {
        self.0.remove(name).expect("a member");
        self
    }

    pub(super) fn akortd(&self) -> &[u8] {
        &self.0[DAEMON_BINARY_NAME]
    }

    fn digests(&self) -> BTreeMap<&'static str, String> {
        self.0
            .iter()
            .map(|(name, contents)| (*name, hex::encode(Sha256::digest(contents))))
            .collect()
    }

    fn write_to(&self, dir: &Path) {
        for (name, contents) in &self.0 {
            write_executable(&dir.join(name), contents);
        }
    }
}

pub(super) fn write_executable(path: &Path, contents: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, contents).expect("binary");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("executable");
}

/// A state folder, an install folder holding `old`, and a plan whose release archive carries `new`.
pub(super) struct Fixture {
    pub(super) root: TempDir,
    pub(super) state_dir: PathBuf,
    /// The installed `akortd`.
    pub(super) binary: PathBuf,
    pub(super) plan: ActivationPlan,
    pub(super) old: Bundle,
    pub(super) new: Bundle,
}

impl Fixture {
    pub(super) fn new(label: &str, update_id: &str) -> Self {
        Self::with_bundles(label, update_id, Bundle::predecessor(), Bundle::candidate())
    }

    pub(super) fn with_bundles(label: &str, update_id: &str, old: Bundle, new: Bundle) -> Self {
        let root = TempDir::new(label);
        let state_dir = root.0.join("state");
        akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
        let bin_dir = root.0.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        old.write_to(&bin_dir);
        let artifact = release_tar_gz(&root.0, &new);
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
            binary: bin_dir.join(DAEMON_BINARY_NAME),
            plan,
            old,
            new,
        }
    }

    pub(super) fn db(&self) -> PathBuf {
        self.state_dir.join(DATABASE_FILE)
    }

    pub(super) fn bin_dir(&self) -> &Path {
        self.binary.parent().expect("bin dir")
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

    fn installed(&self) -> BTreeMap<&'static str, String> {
        BUNDLE_BINARIES
            .into_iter()
            .filter(|name| self.bin_dir().join(name).symlink_metadata().is_ok())
            .map(|name| {
                let sha = sha256_file_hex(&self.bin_dir().join(name)).expect("installed sha");
                (name, sha)
            })
            .collect()
    }

    /// All five installed binaries are `old`, by digest.
    #[track_caller]
    pub(super) fn assert_all_old(&self) {
        assert_eq!(self.installed(), self.old.digests(), "all five old");
    }

    /// All five installed binaries are `new`, by digest.
    #[track_caller]
    pub(super) fn assert_all_new(&self) {
        assert_eq!(self.installed(), self.new.digests(), "all five new");
    }

    /// The binaries at `new` in `BUNDLE_BINARIES` are the new ones, by digest, and the others the old ones.
    #[track_caller]
    pub(super) fn assert_only_new(&self, new: std::ops::Range<usize>) {
        let (mut expected, candidates) = (self.old.digests(), self.new.digests());
        for name in &BUNDLE_BINARIES[new.clone()] {
            expected.insert(name, candidates[name].clone());
        }
        assert_eq!(self.installed(), expected, "only {new:?} are new");
    }

    /// The install folder holds no staged file and no journal: only the binaries and the two lock files.
    #[track_caller]
    pub(super) fn assert_settled(&self) {
        let mut extra = listing(self.bin_dir());
        extra.retain(|name| {
            !BUNDLE_BINARIES.contains(&name.as_str())
                && name != INSTALL_UPDATE_LOCK_FILE
                && name != INSTALL_IN_USE_LOCK_FILE
        });
        assert_eq!(extra, BTreeSet::new(), "no staged files and no journal");
    }

    /// The journal of an update that has not settled.
    #[track_caller]
    pub(super) fn journal(&self) -> BundleJournal {
        read_install_journal(self.bin_dir())
            .expect("journal")
            .expect("an unsettled update")
    }

    /// The swap is journaled for this fixture's folder, and every replaced binary is saved with its recorded digest.
    #[track_caller]
    pub(super) fn assert_swapping_with_old_saved(&self) {
        let journal = self.journal();
        assert_eq!(journal.phase, BundlePhase::Swapping);
        let mut saved = BTreeMap::new();
        for (name, member) in BUNDLE_BINARIES.into_iter().zip(&journal.members) {
            let sha = sha256_file_hex(&self.bin_dir().join(&member.prev)).ok();
            assert_eq!(sha, member.prev_sha256, "{name}");
            saved.extend(sha.map(|sha| (name, sha)));
        }
        assert_eq!(saved, self.old.digests());
    }
}

/// Boots an akortd of `version`: the installed binaries settle first, then its own database.
pub(super) fn boot(fx: &Fixture, version: &str) -> (Arc<InstallFence>, BootRecovery) {
    let fence = InstallFence::enter(&fx.binary).expect("the binaries settle");
    assert!(fence.holds_in_use() && !fence.holds_exclusive());
    let recovery =
        recover_interrupted_update_on_boot(&fx.state_dir, version).expect("the database settles");
    (fence, recovery)
}

/// Every file of an install folder with its contents, except the two lock files.
pub(super) fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    listing(dir)
        .into_iter()
        .filter(|name| name != INSTALL_UPDATE_LOCK_FILE && name != INSTALL_IN_USE_LOCK_FILE)
        .map(|name| {
            let bytes = std::fs::read(dir.join(&name)).expect("read");
            (name, bytes)
        })
        .collect()
}

const RELEASE_TARGET: &str = "x86_64-unknown-linux-gnu";

/// Packs `bundle` the way `.github/workflows/release.yml` does: `tar -C dist -czf <name>.tar.gz akort-<v>-<target>`.
pub(super) fn release_tar_gz(root: &Path, bundle: &Bundle) -> PathBuf {
    let dist = root.join(format!("dist-{}", uuid::Uuid::now_v7()));
    let stage_name = format!("akort-2.0.0-{RELEASE_TARGET}");
    let stage = dist.join(&stage_name);
    std::fs::create_dir_all(&stage).expect("stage dir");
    bundle.write_to(&stage);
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
        "pending_daemon_activation": null,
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

/// File names in a directory other than SQLite's WAL sidecars.
pub(super) fn listing(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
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
    let plan = fx.with_update(update_id);
    let mut state = UpdateLockState::draining(&plan, fx.binary.clone(), 1).expect("lock state");
    state.activation_committed = committed;
    state
}

pub(super) fn status_of(status: &v1::UpdateStatus) -> (Option<i32>, Option<&str>, Option<i32>) {
    (
        status.phase,
        status.active_update_id.as_deref(),
        status.pending_target,
    )
}
