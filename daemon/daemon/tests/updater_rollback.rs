// SPDX-License-Identifier: AGPL-3.0-only
//! Rollback-safe daemon activation against real SQLite state, real migrations, real vaults and the real `akortd` preflight.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::ipc::{SESSION_TOKEN_FILE, UNIX_SOCKET_FILE};
use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;
use akort_daemon_kernel::state::SecretRef;
use akort_daemon_kernel::storage::{
    self, DATABASE_FILE, LATEST_SCHEMA_VERSION, UPDATE_RESUME_OUTBOX_KIND, UpdateResumeEntry,
    migrate_schema, sha256_file_hex,
};
use akort_daemon_mesh::credentials::CredentialConfig;
use akort_daemon_plan_engine::pr_sync::{
    ForgeCredentialSource, ForgeCredentialStatus, GITHUB, token_key, vault_record,
};
use akort_daemon_runtime::bound::update_status::dispatch_pending_activation;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::at;
use akort_daemon_supervisor::pr_poller::{forge_credential_status, provision_forge_tokens};
use akort_daemon_supervisor::update_check::{run_auto_check_once, spawn_auto_check};
use akort_daemon_updater::updater::activate::{
    ActivationFaultPoint, ActivationPlan, ActivationRuntimeHooks, BootRecovery, BootRecoveryHooks,
    FaultAction, HookFuture, PRE_UPDATE_DB_FILE, PREFLIGHT_UPDATE_ID_ARG, UPDATE_LOCK_FILE,
    UPDATE_LOCK_GUARD_FILE, UPDATE_LOCK_SCHEMA_VERSION, UPDATE_RESUME_HANDOFF_FILE,
    UpdateLaunchAction, UpdateLockPhase, UpdateLockState, UpdateResumeHandoff, acquire_update_lock,
    check_update_lock_for_launch, install_activation_runtime, is_activation_locked,
    mark_handoff_agent_resumed, read_resume_handoff, read_update_lock_state,
    recover_forward_after_commit, recover_interrupted_update_on_boot,
    resume_pending_handoff_after_rollback, run_activation, spawn_candidate_preflight,
    write_resume_handoff,
};
use akort_daemon_updater::updater::control::{
    DaemonActivationOutcome, UpdaterRuntimeOverrides, install_runtime_overrides,
    should_run_auto_check,
};
use akort_daemon_updater::updater::manifest::{
    KNOWN_TARGETS, ReleaseManifest, TargetArtifact, canonical_unsigned_bytes,
};
use akort_proto::v1;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

#[path = "updater_rollback/hooks.rs"]
mod hooks;
#[path = "updater_rollback/predecessor.rs"]
mod predecessor;
#[path = "updater_rollback/undecodable_state.rs"]
mod undecodable_state;

use hooks::*;
use predecessor::*;

const AKORTD: &str = env!("CARGO_BIN_EXE_akortd");
const ENV: &str = "env-rollback";
const MISSION_ID: &str = "mission-000001";
const AGENT_1: &str = "agent-1";
const AGENT_2: &str = "agent-2";
const HOST_CHANNEL: &str = "unix:///run/akort/host.sock";
const BIND_TOKEN: &str = "bind-agent-2";
const UPDATER_STATE_KEY: &str = "updater.state.v1";
const CANDIDATE_WRITE_KEY: &str = "candidate.boot_write";
const PREDECESSOR_BINARY: &[u8] = b"#!/bin/sh\n# akortd 1.0.0 predecessor\nexit 0\n";

type Rows = Vec<Vec<rusqlite::types::Value>>;

/// A child forked by a concurrent test holds this test's `flock` fds until it execs, so lock-release checks would flake.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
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
fn candidate_launcher() -> String {
    format!("#!/bin/sh\nexec '{AKORTD}' \"$@\"\n")
}

struct Fixture {
    root: TempDir,
    state_dir: PathBuf,
    binary: PathBuf,
    plan: ActivationPlan,
}

impl Fixture {
    fn new(label: &str, update_id: &str) -> Self {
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

    fn db(&self) -> PathBuf {
        self.state_dir.join(DATABASE_FILE)
    }

    fn prev(&self) -> PathBuf {
        self.binary.with_file_name("akortd.prev")
    }

    fn sidecar(&self, suffix: &str) -> PathBuf {
        self.state_dir.join(format!("{DATABASE_FILE}{suffix}"))
    }

    fn with_update(&self, update_id: &str) -> ActivationPlan {
        ActivationPlan {
            update_id: update_id.into(),
            ..self.plan.clone()
        }
    }

    fn with_artifact(&self, artifact: PathBuf) -> ActivationPlan {
        ActivationPlan {
            staged_sha256: sha256_file_hex(&artifact).expect("artifact sha"),
            artifact_path: artifact,
            ..self.plan.clone()
        }
    }
}

const RELEASE_TARGET: &str = "x86_64-unknown-linux-gnu";

/// Packs `members` the way `.github/workflows/release.yml` does: `tar -C dist -czf <name>.tar.gz akort-<v>-<target>`.
fn release_tar_gz(root: &Path, members: &[(&str, &[u8])]) -> PathBuf {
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
fn traversal_tar_gz(root: &Path) -> PathBuf {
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

fn sibling_members() -> [(&'static str, &'static [u8]); 3] {
    [
        ("akort-mcp-bridge", b"#!/bin/sh\nexit 0\n"),
        ("akort-browser-host", b"#!/bin/sh\nexit 0\n"),
        ("akort-desktop", b"#!/bin/sh\nexit 0\n"),
    ]
}

/// Rewrites `akortd.update.lock` as a crashed holder would have left it.
fn rewrite_lock(state_dir: &Path, change: impl FnOnce(&mut UpdateLockState)) {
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

fn open_daemon(state_dir: &Path, vault: Option<&Arc<MemoryVault>>) -> Arc<AkortDaemon> {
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

fn shutdown(daemon: Arc<AkortDaemon>) {
    daemon.shutdown();
    drop(daemon);
}

fn raw(db: &Path) -> Connection {
    let conn = Connection::open(db).expect("open db");
    conn.busy_timeout(Duration::from_secs(5)).expect("busy");
    conn
}

fn read_only(db: &Path) -> Connection {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open db");
    conn.busy_timeout(Duration::from_secs(5)).expect("busy");
    conn
}

fn all_rows(conn: &Connection, sql: &str) -> Rows {
    let mut stmt = conn.prepare(sql).expect("prepare");
    let width = stmt.column_count();
    stmt.query_map([], |row| (0..width).map(|i| row.get(i)).collect())
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn count(db: &Path, sql: &str) -> i64 {
    read_only(db)
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

fn updater_state_json(update_id: Option<&str>, phase: v1::UpdatePhase) -> String {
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

fn put_meta(db: &Path, key: &str, value: &str) {
    raw(db)
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )
        .expect("meta");
}

fn meta(db: &Path, key: &str) -> Option<String> {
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

fn updater_state(db: &Path) -> serde_json::Value {
    serde_json::from_str(&meta(db, UPDATER_STATE_KEY).expect("updater state")).expect("json")
}

/// A live per-session agent, a multiplexed host agent, one hibernated before the update and a closed one.
fn seed_live_sessions(db: &Path) {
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
fn hibernate_per_session(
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
fn open_predecessor(fx: &Fixture, vault: Option<&Arc<MemoryVault>>) -> Arc<AkortDaemon> {
    shutdown(open_daemon(&fx.state_dir, vault));
    seed_live_sessions(&fx.db());
    put_meta(
        &fx.db(),
        UPDATER_STATE_KEY,
        &updater_state_json(Some(&fx.plan.update_id), v1::UpdatePhase::Draining),
    );
    open_daemon(&fx.state_dir, vault)
}

fn fixed_entries() -> Vec<UpdateResumeEntry> {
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
fn listing(state_dir: &Path) -> BTreeSet<String> {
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
fn with_state_lock(mut files: BTreeSet<String>) -> BTreeSet<String> {
    files.insert(akort_daemon_kernel::ipc::LOCK_FILE.to_owned());
    files
}

fn assert_no_runtime_artifacts(state_dir: &Path) {
    for name in [
        UNIX_SOCKET_FILE,
        akort_daemon_mcp::mcp::MCP_SOCKET_FILE,
        "bridge.token",
    ] {
        assert!(!state_dir.join(name).exists(), "{name} must not exist");
    }
}

fn resume_list(db: &Path, update_id: &str) -> storage::UpdateResumeList {
    storage::get_update_resume_list(&read_only(db), update_id)
        .expect("resume list")
        .expect("activation listed")
}

fn resume_outbox(db: &Path, update_id: &str) -> Vec<(String, String)> {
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

fn both_agents(state: &str) -> Vec<(String, String)> {
    [AGENT_1, AGENT_2]
        .into_iter()
        .map(|agent| (agent.to_owned(), state.to_owned()))
        .collect()
}

fn lock_state(fx: &Fixture, update_id: &str, committed: bool) -> UpdateLockState {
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

fn status_of(status: &v1::UpdateStatus) -> (Option<i32>, Option<&str>, Option<i32>) {
    (
        status.phase,
        status.active_update_id.as_deref(),
        status.pending_target,
    )
}

#[tokio::test]
async fn a_committed_activation_drains_snapshots_swaps_preflights_and_recovers_forward_once() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("happy", "upd-happy");
    let daemon = open_predecessor(&fx, None);
    let session_token = std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token");
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::Pass);

    run_activation(&fx.plan, &hooks)
        .await
        .expect("activation commits");
    assert_eq!(
        hooks.calls(),
        [
            "close_admission:refusing",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "launch",
        ]
    );

    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("the committed lock stays until forward recovery");
    assert!(lock.activation_committed && lock.binary_swapped);
    assert_eq!(
        lock.pre_update_schema_version,
        Some(LATEST_SCHEMA_VERSION as u32)
    );
    let snapshot = lock.pre_update_db_sha256.clone().expect("snapshot digest");
    assert_eq!(
        sha256_file_hex(&fx.state_dir.join(PRE_UPDATE_DB_FILE)).expect("pre-update"),
        snapshot
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes()
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), PREDECESSOR_BINARY);
    assert_eq!(
        std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token"),
        session_token
    );

    let handoff = read_resume_handoff(&fx.state_dir)
        .expect("handoff")
        .expect("handoff written");
    assert_eq!(
        handoff.pre_update_db_sha256.as_deref(),
        Some(snapshot.as_str())
    );
    assert_eq!(
        handoff.entries,
        [
            UpdateResumeEntry {
                runtime_kind: Some("claude".into()),
                hibernated: true,
                ..UpdateResumeEntry::for_agent(AGENT_1)
            },
            UpdateResumeEntry {
                runtime_kind: Some("codex".into()),
                control_channel_uri: Some(HOST_CHANNEL.into()),
                session_bind_token: Some(BIND_TOKEN.into()),
                ..UpdateResumeEntry::for_agent(AGENT_2)
            },
        ],
        "the multiplexed host channel and the hibernated session both carry over"
    );
    let listed = resume_list(&fx.db(), "upd-happy");
    assert!(
        listed.activation_committed_at_ms.is_some(),
        "the DB recorded the commit"
    );
    assert_eq!(
        listed.agents,
        [(AGENT_1.to_owned(), None), (AGENT_2.to_owned(), None)]
    );
    assert_eq!(resume_outbox(&fx.db(), "upd-happy"), both_agents("pending"));

    let state = match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot") {
        BootRecovery::ForwardPending(state) => state,
        other => panic!("expected forward recovery, got {other:?}"),
    };
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    let candidate = open_daemon(&fx.state_dir, None);
    let boot = BootHooks::new(candidate.clone());
    assert_eq!(
        recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("forward"),
        2
    );
    assert_eq!(
        recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("replay"),
        0,
        "auto-resume is idempotent"
    );
    assert_eq!(boot.resumed(), [AGENT_1, AGENT_2]);
    assert!(
        resume_list(&fx.db(), "upd-happy")
            .agents
            .iter()
            .all(|(_, resumed)| resumed.is_some())
    );
    assert_eq!(resume_outbox(&fx.db(), "upd-happy"), both_agents("done"));
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert!(
        read_resume_handoff(&fx.state_dir)
            .expect("handoff")
            .is_none()
    );
    assert!(!is_activation_locked(&fx.state_dir));
    let status = candidate
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status_of(&status),
        (Some(v1::UpdatePhase::Idle as i32), None, None)
    );
    shutdown(candidate);
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

#[tokio::test]
async fn a_post_migration_failure_before_commit_restores_db_binary_and_keeps_the_resume_journal() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("precommit", "upd-pre");
    let daemon = open_predecessor(&fx, None);
    let session_token = std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token");
    let (schema, checksums, receipts) = {
        let conn = read_only(&fx.db());
        (
            all_rows(&conn, SCHEMA),
            all_rows(&conn, CHECKSUMS),
            all_rows(
                &conn,
                "SELECT * FROM receipts ORDER BY actor, environment_id, client_request_id",
            ),
        )
    };
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::FailAfterMigration);

    let error = run_activation(&fx.plan, &hooks)
        .await
        .expect_err("preflight fails");
    assert!(
        error.to_string().contains("candidate health check failed"),
        "{error}"
    );
    assert_eq!(
        hooks.calls(),
        [
            "close_admission:refusing",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ]
    );

    assert!(!fx.sidecar("-wal").exists(), "candidate WAL is deleted");
    assert!(!fx.sidecar("-shm").exists(), "candidate SHM is deleted");
    assert!(
        !fx.state_dir.join(PRE_UPDATE_DB_FILE).exists(),
        "snapshot renamed into place"
    );
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists(), "akortd.prev renamed back");
    assert_eq!(
        std::fs::read(fx.state_dir.join(SESSION_TOKEN_FILE)).expect("token"),
        session_token
    );
    assert_no_runtime_artifacts(&fx.state_dir);
    let handoff = read_resume_handoff(&fx.state_dir)
        .expect("handoff")
        .expect("the resume journal survives a rollback");
    let conn = read_only(&fx.db());
    assert_eq!(all_rows(&conn, SCHEMA), schema, "exact schema");
    assert_eq!(
        all_rows(&conn, CHECKSUMS),
        checksums,
        "exact schema_migrations"
    );
    assert_eq!(
        all_rows(
            &conn,
            "SELECT * FROM receipts ORDER BY actor, environment_id, client_request_id"
        ),
        receipts,
        "no receipt acks reached the restored state"
    );
    drop(conn);
    assert_eq!(
        meta(&fx.db(), CANDIDATE_WRITE_KEY),
        None,
        "no candidate boot write"
    );
    let state = updater_state(&fx.db());
    assert_eq!(
        state["phase"],
        v1::UpdatePhase::RolledBack as i32,
        "durably RolledBack"
    );
    assert!(state["active_update_id"].is_null() && state["pending_daemon_activation"].is_null());
    assert_eq!(
        resume_outbox(&fx.db(), "upd-pre"),
        both_agents("done"),
        "no later daemon replays a rolled-back update's intents"
    );
    assert_eq!(handoff.pending().count(), 2);
    assert_eq!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::NormalBoot
    );

    let restarted = open_daemon(&fx.state_dir, None);
    let boot = BootHooks::new(restarted.clone());
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("resume"),
        2
    );
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("replay"),
        0
    );
    assert_eq!(
        boot.resumed(),
        [AGENT_1, AGENT_2],
        "each agent resumes exactly once"
    );
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
    drop(boot);

    let status = restarted
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status_of(&status),
        (Some(v1::UpdatePhase::RolledBack as i32), None, None)
    );
    shutdown(restarted);
}

#[tokio::test]
async fn a_crash_before_commit_rolls_a_migrated_db_and_binary_back_on_boot() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("crash-precommit", "upd-crash-pre");
    let before = seed_predecessor(&fx.db(), "upd-crash-pre");
    let hooks = LiveHooks::new(&fx, None, Preflight::PassLeavingWal)
        .with_fault(ActivationFaultPoint::AfterPreflight, FaultAction::Crash);

    let error = run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    assert!(error.to_string().contains("crashed"), "{error}");
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("left behind");
    assert!(!lock.activation_committed && lock.binary_swapped);
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes()
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), PREDECESSOR_BINARY);
    assert_eq!(
        schema_of(&fx.db()),
        LATER_SCHEMA_VERSION,
        "the candidate migrated before it died"
    );
    assert!(has_table(&read_only(&fx.db()), LATER_TABLE));
    assert_eq!(main_file_schema(&fx.db()), LATEST_SCHEMA_VERSION);
    assert!(fx.sidecar("-wal").exists() && fx.sidecar("-shm").exists());
    assert!(matches!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::RecoverRollback(state) if !state.activation_committed
    ));

    match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
        BootRecovery::RolledBack {
            relaunch_required,
            state,
        } => {
            assert!(
                relaunch_required,
                "the candidate image relaunches the predecessor"
            );
            assert_eq!(state.update_id, "upd-crash-pre");
        }
        other => panic!("expected a rollback, got {other:?}"),
    }
    assert_predecessor_restored(&fx, &before);
    assert!(!fx.sidecar("-wal").exists() && !fx.sidecar("-shm").exists());
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

#[tokio::test]
async fn a_crash_after_commit_recovers_forward_and_never_re_resumes_an_agent() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("crash-postcommit", "upd-crash-post");
    let daemon = open_predecessor(&fx, None);
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterCommit, FaultAction::Crash);

    run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    assert_eq!(hooks.calls().last().map(String::as_str), Some("preflight"));
    assert!(matches!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::RecoverForward(state) if state.activation_committed
    ));
    let state = match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot") {
        BootRecovery::ForwardPending(state) => state,
        other => panic!("a committed activation never rolls back, got {other:?}"),
    };
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes()
    );

    let candidate = open_daemon(&fx.state_dir, None);
    assert!(
        candidate
            .complete_update_agent_resume("upd-crash-post", AGENT_1)
            .await
            .expect("agent-1 resumed before the crash")
    );
    let torn = read_resume_handoff(&fx.state_dir)
        .expect("handoff")
        .expect("kept");
    assert_eq!(
        torn.pending()
            .map(|entry| entry.agent_id.as_str())
            .collect::<Vec<_>>(),
        [AGENT_1, AGENT_2],
        "the crash hit between the SQLite mark and the handoff write"
    );
    let boot = BootHooks::new(candidate.clone());
    assert_eq!(
        recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("forward"),
        1
    );
    assert_eq!(boot.resumed(), [AGENT_2], "agent-1 is never resumed twice");
    let listed = resume_list(&fx.db(), "upd-crash-post");
    assert!(listed.agents.iter().all(|(_, resumed)| resumed.is_some()));
    assert_eq!(
        resume_outbox(&fx.db(), "upd-crash-post"),
        both_agents("done")
    );
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert!(
        read_resume_handoff(&fx.state_dir)
            .expect("handoff")
            .is_none()
    );
    assert_eq!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::NormalBoot
    );
    shutdown(candidate);
}

#[tokio::test]
async fn a_migrated_snapshot_rolls_back_exactly_and_its_handoff_resumes_each_agent_once() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f166", "upd-f166");
    let before = seed_predecessor(&fx.db(), "upd-f166");
    let hooks = LiveHooks::new(&fx, None, Preflight::FailAfterCheckpoint);

    run_activation(&fx.plan, &hooks)
        .await
        .expect_err("candidate fails");
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ]
    );
    assert_predecessor_restored(&fx, &before);
    assert!(!fx.sidecar("-wal").exists() && !fx.sidecar("-shm").exists());
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );

    let handoff = read_resume_handoff(&fx.state_dir)
        .expect("digest verifies")
        .expect("handoff survives");
    assert_eq!(handoff.update_id, "upd-f166");
    assert_eq!(
        handoff.pre_update_db_sha256,
        hooks.snapshot_sha256.lock().clone(),
        "the handoff is bound to the snapshot that was restored"
    );
    assert_eq!(
        handoff
            .entries
            .iter()
            .map(|e| e.agent_id.as_str())
            .collect::<Vec<_>>(),
        [AGENT_1, AGENT_2],
        "duplicate agents collapse"
    );

    let restored = open_daemon(&fx.state_dir, None);
    let crashing = BootHooks::crashing_on(restored.clone(), AGENT_2);
    resume_pending_handoff_after_rollback(&fx.state_dir, &crashing)
        .await
        .expect_err("crash mid-resume");
    assert_eq!(crashing.resumed(), [AGENT_1]);
    let mid = read_resume_handoff(&fx.state_dir)
        .expect("read")
        .expect("kept");
    assert!(mid.entries[0].resumed_at_ms.is_some() && mid.entries[1].resumed_at_ms.is_none());
    drop(crashing);
    shutdown(restored);

    let restarted = open_daemon(&fx.state_dir, None);
    let retry = BootHooks::new(restarted.clone());
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &retry)
            .await
            .expect("retry"),
        1
    );
    assert_eq!(retry.resumed(), [AGENT_2], "only the unresumed agent runs");
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
    assert_eq!(resume_outbox(&fx.db(), "upd-f166"), both_agents("done"));
    drop(retry);
    shutdown(restarted);
    assert_eq!(schema_of(&fx.db()), LATEST_SCHEMA_VERSION);
}

#[tokio::test]
async fn a_partly_resumed_handoff_imports_into_the_restored_store_and_resumes_the_rest() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f166-import", "upd-import");
    let before = seed_predecessor(&fx.db(), "upd-import");
    let hooks = LiveHooks::new(&fx, None, Preflight::FailAfterMigration);
    run_activation(&fx.plan, &hooks)
        .await
        .expect_err("candidate fails");
    assert_predecessor_restored(&fx, &before);
    let entities = all_rows(&read_only(&fx.db()), ENTITIES);
    assert!(
        mark_handoff_agent_resumed(&fx.state_dir, "upd-import", AGENT_1, 77)
            .expect("agent-1 resumed, but this store never recorded it")
    );
    let partial = read_resume_handoff(&fx.state_dir)
        .expect("read")
        .expect("kept");
    assert_eq!(partial.entries[0].resumed_at_ms, Some(77));
    assert!(partial.entries[1].resumed_at_ms.is_none());

    assert!(
        !fx.state_dir.join(UPDATE_LOCK_FILE).exists(),
        "no update lock exists on this path"
    );
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
    let candidate = open_daemon(&fx.state_dir, None);
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    let boot = BootHooks::new(candidate.clone());
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("import without a trigger abort"),
        1
    );
    assert_eq!(boot.resumed(), [AGENT_2], "agent-1 is never resumed twice");
    assert!(
        read_resume_handoff(&fx.state_dir).expect("read").is_none(),
        "the completed handoff is removed"
    );
    let listed = resume_list(&fx.db(), "upd-import");
    assert_eq!(listed.agents[0], (AGENT_1.to_owned(), Some(77)));
    assert!(listed.agents[1].1.is_some());
    assert_eq!(
        resume_outbox(&fx.db(), "upd-import"),
        [(AGENT_2.to_owned(), "done".to_owned())],
        "agent-1 never gets a resume intent"
    );
    assert_eq!(
        candidate
            .import_update_resume_handoff(
                "upd-import",
                &partial.entries,
                listed.activation_committed_at_ms
            )
            .await
            .expect("re-import"),
        0,
        "a replayed import is a no-op"
    );
    assert!(
        candidate
            .list_pending_update_resume_agents("upd-import")
            .await
            .expect("pending")
            .is_empty()
    );
    assert_eq!(
        all_rows(
            &read_only(&fx.db()),
            "SELECT * FROM entities WHERE kind IN ('missions', 'agents') ORDER BY kind, id"
        ),
        entities
    );
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("replay"),
        0
    );
    assert_eq!(boot.resumed(), [AGENT_2]);
    shutdown(candidate);
}

#[tokio::test]
async fn a_tampered_or_foreign_handoff_fails_closed() {
    let _serial = SERIAL.lock().await;
    let root = TempDir::new("tamper");
    let handoff = UpdateResumeHandoff::new("upd-t", ENV, fixed_entries(), 3).expect("handoff");
    write_resume_handoff(&root.0, &handoff).expect("write");
    let path = root.0.join(UPDATE_RESUME_HANDOFF_FILE);
    let genuine = std::fs::read_to_string(&path).expect("read");

    std::fs::write(&path, genuine.replace(AGENT_2, "agent-x")).expect("forge");
    assert!(matches!(
        read_resume_handoff(&root.0),
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert!(mark_handoff_agent_resumed(&root.0, "upd-t", AGENT_1, 9).is_err());

    std::fs::write(
        &path,
        genuine.replace(HOST_CHANNEL, "unix:///tmp/evil.sock"),
    )
    .expect("forge");
    assert!(
        read_resume_handoff(&root.0).is_err(),
        "a redirected host channel is rejected"
    );

    let mut foreign: serde_json::Value = serde_json::from_str(&genuine).expect("json");
    foreign["schema_version"] = 99.into();
    std::fs::write(&path, foreign.to_string()).expect("forge");
    assert!(read_resume_handoff(&root.0).is_err());

    let mut resumed: serde_json::Value = serde_json::from_str(&genuine).expect("json");
    resumed["entries"][1]["resumed_at_ms"] = 5.into();
    std::fs::write(&path, resumed.to_string()).expect("forge");
    assert!(
        matches!(
            read_resume_handoff(&root.0),
            Err(DaemonError::QuarantineRejected(_))
        ),
        "a forged resume time fails integrity_sha256"
    );

    let mut moved: serde_json::Value = serde_json::from_str(&genuine).expect("json");
    moved["environment_id"] = "env-foreign".into();
    std::fs::write(&path, moved.to_string()).expect("forge");
    assert!(
        matches!(
            read_resume_handoff(&root.0),
            Err(DaemonError::QuarantineRejected(_))
        ),
        "an edited environment_id fails integrity_sha256"
    );

    std::fs::write(&path, &genuine).expect("restore");
    assert_eq!(read_resume_handoff(&root.0).expect("read"), Some(handoff));

    let state_dir = root.0.join("state");
    let daemon = open_daemon(&state_dir, None);
    let foreign =
        UpdateResumeHandoff::new("upd-foreign", "env-foreign", fixed_entries(), 3).expect("sealed");
    write_resume_handoff(&state_dir, &foreign).expect("write");
    assert_eq!(
        read_resume_handoff(&state_dir).expect("sealed and intact"),
        Some(foreign)
    );
    let boot = BootHooks::new(daemon.clone());
    assert!(
        matches!(
            resume_pending_handoff_after_rollback(&state_dir, &boot).await,
            Err(DaemonError::QuarantineRejected(_))
        ),
        "a validly sealed handoff of another environment is rejected"
    );
    assert!(boot.resumed().is_empty());
    assert!(state_dir.join(UPDATE_RESUME_HANDOFF_FILE).exists());

    let own = UpdateResumeHandoff::new("upd-own", ENV, fixed_entries(), 3).expect("sealed");
    write_resume_handoff(&state_dir, &own).expect("write");
    assert_eq!(
        resume_pending_handoff_after_rollback(&state_dir, &boot)
            .await
            .expect("the same handoff bound to this environment resumes"),
        2
    );
    assert_eq!(boot.resumed(), [AGENT_1, AGENT_2]);
    shutdown(daemon);
}

#[tokio::test]
async fn the_resume_list_and_its_outbox_commit_atomically_and_settle_idempotently() {
    let _serial = SERIAL.lock().await;
    let root = TempDir::new("f170");
    let state_dir = root.0.join("state");
    let daemon = open_daemon(&state_dir, None);
    let db = state_dir.join(DATABASE_FILE);
    assert!(!akort_daemon_kernel::outbox::is_agent_outbox_kind(
        UPDATE_RESUME_OUTBOX_KIND
    ));

    for _ in 0..2 {
        daemon
            .record_update_resume_entries("upd-f170", &fixed_entries())
            .await
            .expect("duplicates collapse instead of failing");
    }
    let listed = resume_list(&db, "upd-f170");
    assert_eq!(
        listed.agents,
        [(AGENT_1.to_owned(), None), (AGENT_2.to_owned(), None)]
    );
    assert_eq!(resume_outbox(&db, "upd-f170"), both_agents("pending"));
    let first: storage::UpdateResumeIntent = serde_json::from_slice(
        &read_only(&db)
            .query_row(
                "SELECT payload FROM outbox WHERE intent_key = ?1",
                params![storage::update_resume_intent_key("upd-f170", AGENT_1)],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .expect("payload"),
    )
    .expect("intent");
    assert_eq!(
        first.entry,
        fixed_entries()[0],
        "the first entry per agent wins"
    );

    daemon
        .record_update_resume_entries(
            "upd-f170-bad",
            &[
                UpdateResumeEntry::for_agent("x"),
                UpdateResumeEntry::for_agent(""),
            ],
        )
        .await
        .expect_err("an empty agent id refuses the whole list");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM update_activations WHERE update_id = 'upd-f170-bad'"
        ) + count(
            &db,
            "SELECT COUNT(*) FROM update_resume_list WHERE update_id = 'upd-f170-bad'"
        ),
        0
    );
    assert!(
        resume_outbox(&db, "upd-f170-bad").is_empty(),
        "no partial list"
    );

    storage::ensure_update_activation_committed(&raw(&db), "upd-f170", 3).expect("commit");
    assert_eq!(
        resume_list(&db, "upd-f170").activation_committed_at_ms,
        Some(3)
    );
    let pending = |daemon: Arc<AkortDaemon>| async move {
        daemon
            .list_pending_update_resume_agents("upd-f170")
            .await
            .expect("pending")
            .into_iter()
            .map(|entry| entry.agent_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        pending(daemon.clone()).await,
        [AGENT_1, AGENT_2],
        "a crash before settling loses nothing"
    );
    assert!(
        daemon
            .complete_update_agent_resume("upd-f170", AGENT_1)
            .await
            .expect("first")
    );
    assert!(
        !daemon
            .complete_update_agent_resume("upd-f170", AGENT_1)
            .await
            .expect("replay")
    );
    assert_eq!(
        pending(daemon.clone()).await,
        [AGENT_2],
        "a crash after settling never duplicates"
    );
    assert_eq!(
        resume_outbox(&db, "upd-f170"),
        [
            (AGENT_1.to_owned(), "done".to_owned()),
            (AGENT_2.to_owned(), "pending".to_owned())
        ]
    );
    assert!(
        daemon
            .complete_update_agent_resume("upd-f170", AGENT_2)
            .await
            .expect("second")
    );
    assert!(pending(daemon.clone()).await.is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_forge_credential_survives_rollback_and_is_rewritten_only_after_commit() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f425", "upd-f425-a");
    let vault = Arc::new(MemoryVault::new());
    let seeded = vault_record("env:GH_TOKEN", "ghp_seeded");
    vault
        .put(&token_key(GITHUB), seeded.as_bytes())
        .await
        .expect("seed token");
    let raw_token = || {
        let vault = vault.clone();
        async move {
            vault
                .get(&token_key(GITHUB))
                .await
                .expect("vault")
                .map(|bytes| bytes.to_vec())
        }
    };
    let provisioned_from_env = ForgeCredentialStatus::Provisioned {
        forge: GITHUB.into(),
        source: ForgeCredentialSource::Env("GH_TOKEN".into()),
    };

    let daemon = open_predecessor(&fx, Some(&vault));
    assert_eq!(
        forge_credential_status(&daemon, GITHUB).await,
        provisioned_from_env
    );
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::FailAfterMigration);
    run_activation(&fx.plan, &hooks)
        .await
        .expect_err("rolled back");
    assert_eq!(raw_token().await.as_deref(), Some(seeded.as_bytes()));
    let restarted = open_daemon(&fx.state_dir, Some(&vault));
    assert_eq!(
        forge_credential_status(&restarted, GITHUB).await,
        provisioned_from_env
    );
    shutdown(restarted);
    assert_eq!(raw_token().await.as_deref(), Some(seeded.as_bytes()));

    put_meta(
        &fx.db(),
        UPDATER_STATE_KEY,
        &updater_state_json(Some("upd-f425-b"), v1::UpdatePhase::Draining),
    );
    let daemon = open_daemon(&fx.state_dir, Some(&vault));
    let hooks = LiveHooks::new(&fx, Some(daemon), Preflight::Pass);
    run_activation(&fx.with_update("upd-f425-b"), &hooks)
        .await
        .expect("committed");
    assert_eq!(
        raw_token().await.as_deref(),
        Some(seeded.as_bytes()),
        "nothing before the commit point rewrites the vault"
    );
    let state = match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot") {
        BootRecovery::ForwardPending(state) => state,
        other => panic!("expected forward recovery, got {other:?}"),
    };
    let candidate = open_daemon(&fx.state_dir, Some(&vault));
    recover_forward_after_commit(&fx.state_dir, &state, &BootHooks::new(candidate.clone()))
        .await
        .expect("forward");
    let token_file = fx.root.0.join("forge.token");
    std::fs::write(&token_file, "ghp_rotated").expect("token file");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600))
            .expect("owner-only token file");
    }
    let token_path = token_file.to_str().expect("utf8").to_owned();
    provision_forge_tokens(
        &candidate,
        &BTreeMap::from([(GITHUB.to_owned(), SecretRef::File(token_path.clone()))]),
    )
    .await
    .expect("provision after commit");
    assert_eq!(
        raw_token().await,
        Some(format!("akort-forge-v1\nfile:{token_path}\nghp_rotated").into_bytes()),
        "the new record is written after the commit"
    );
    assert_eq!(
        forge_credential_status(&candidate, GITHUB).await,
        ForgeCredentialStatus::Provisioned {
            forge: GITHUB.into(),
            source: ForgeCredentialSource::File(token_path),
        }
    );
    shutdown(candidate);
}

fn test_keypair() -> (SigningKey, String) {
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

struct ReleaseServer {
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
async fn start_release_server(signing: &SigningKey) -> ReleaseServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let artifact = b"akortd-daemon-release-1.8.0".to_vec();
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

fn meta_for(daemon: &AkortDaemon) -> Option<v1::CommandMeta> {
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

fn overrides(public_key: &str) -> UpdaterRuntimeOverrides {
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

async fn apply_daemon(daemon: &AkortDaemon) -> v1::Receipt {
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
async fn stage_signed_candidate(daemon: &AkortDaemon, server: &ReleaseServer) {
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

#[test]
fn the_akortd_update_preflight_passes_a_current_db_without_tokens_or_sockets() {
    let _serial = SERIAL.blocking_lock();
    let root = TempDir::new("preflight-bin");
    let state_dir = root.0.join("state");
    akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
    let db = state_dir.join(DATABASE_FILE);
    let before = seed_predecessor(&db, "upd-bin");
    let files = listing(&state_dir);

    let status = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir"])
        .arg(&state_dir)
        .stdin(std::process::Stdio::null())
        .status()
        .expect("run akortd");
    assert!(status.success(), "{status}");
    assert_eq!(
        predecessor_rows(&read_only(&db)),
        before,
        "schema, checksums and rows are untouched"
    );
    assert_eq!(
        listing(&state_dir),
        with_state_lock(files),
        "no file appears"
    );
    assert!(!state_dir.join(SESSION_TOKEN_FILE).exists());
    assert_no_runtime_artifacts(&state_dir);

    let missing = root.0.join("missing");
    let status = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir"])
        .arg(&missing)
        .status()
        .expect("run akortd");
    assert_eq!(
        status.code(),
        Some(1),
        "a missing database fails the preflight"
    );
    assert!(
        !missing.join(DATABASE_FILE).exists(),
        "and is never created"
    );

    let status = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir", ""])
        .status()
        .expect("run akortd");
    assert_eq!(
        status.code(),
        Some(2),
        "an empty --state-dir is a usage error"
    );
}

#[test]
fn an_undecodable_updater_state_fails_the_akortd_update_preflight() {
    let _serial = SERIAL.blocking_lock();
    let root = TempDir::new("preflight-state");
    let state_dir = root.0.join("state");
    akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
    let db = state_dir.join(DATABASE_FILE);
    let before = seed_predecessor(&db, "upd-state");
    let genuine = meta(&db, UPDATER_STATE_KEY).expect("state");
    let preflight = || {
        std::process::Command::new(AKORTD)
            .args(["--update-preflight", "--state-dir"])
            .arg(&state_dir)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run akortd")
    };

    let undecodable = r#"{"revision":"quoted-secret"}"#;
    put_meta(&db, UPDATER_STATE_KEY, undecodable);
    let refused = preflight();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(UPDATER_STATE_KEY), "{stderr}");
    assert!(!stderr.contains("quoted-secret"), "{stderr}");
    assert_eq!(meta(&db, UPDATER_STATE_KEY).as_deref(), Some(undecodable));
    assert_eq!(predecessor_rows(&read_only(&db)), before);

    put_meta(&db, UPDATER_STATE_KEY, &genuine);
    let passed = preflight();
    assert!(
        passed.status.success(),
        "{}",
        String::from_utf8_lossy(&passed.stderr)
    );
}

#[tokio::test]
async fn a_pre_release_database_is_refused_by_the_candidate_and_rolled_back() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("pre-release", "upd-pre-release");
    seed_predecessor(&fx.db(), "upd-pre-release");
    record_pre_release_migrations(&fx.db());
    let before = predecessor_rows(&read_only(&fx.db()));
    let stderr_path = fx.root.0.join("preflight.err");
    let artifact = fx.root.0.join("candidate.bin");
    std::fs::write(
        &artifact,
        format!(
            "#!/bin/sh\nexec '{AKORTD}' \"$@\" 2>'{}'\n",
            stderr_path.display()
        ),
    )
    .expect("artifact");
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

    let error = run_activation(&fx.with_artifact(artifact), &hooks)
        .await
        .expect_err("the preflight refuses the database");
    assert!(error.to_string().contains("exit status: 1"), "{error}");
    let stderr = std::fs::read_to_string(&stderr_path).expect("stderr");
    for part in ["pre-release", "reset", DATABASE_FILE] {
        assert!(stderr.contains(part), "{part}: {stderr}");
    }
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ],
        "never launched"
    );
    assert_eq!(
        predecessor_rows(&read_only(&fx.db())),
        before,
        "the pre-release database is back as it was"
    );
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
}

#[tokio::test]
async fn a_real_release_tar_gz_installs_its_extracted_akortd_and_preflights_it() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f771-targz", "upd-targz");
    seed_predecessor(&fx.db(), "upd-targz");
    let args_path = fx.root.0.join("preflight.args");
    let launcher = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >'{}'\nexec '{AKORTD}' \"$@\"\n",
        args_path.display()
    );
    let mut members = vec![("akortd", launcher.as_bytes())];
    members.extend(sibling_members());
    let archive = release_tar_gz(&fx.root.0, &members);
    assert_eq!(
        &std::fs::read(&archive).expect("archive")[..2],
        [0x1f, 0x8b],
        "the staged artifact is a gzip archive"
    );
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass).with_launcher(&launcher);

    run_activation(&fx.with_artifact(archive.clone()), &hooks)
        .await
        .expect("the archive activation commits");
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "launch",
        ]
    );
    let installed = std::fs::read(&fx.binary).expect("binary");
    assert_eq!(installed, launcher.as_bytes(), "akortd, not the archive");
    assert_ne!(installed, std::fs::read(&archive).expect("archive"));
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&fx.binary)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), PREDECESSOR_BINARY);
    assert_eq!(schema_of(&fx.db()), LATEST_SCHEMA_VERSION);
    let args = std::fs::read_to_string(&args_path).expect("the extracted akortd ran");
    let state_dir = fx.state_dir.display().to_string();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "--update-preflight",
            "--state-dir",
            state_dir.as_str(),
            PREFLIGHT_UPDATE_ID_ARG,
            "upd-targz",
        ]
    );
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("committed lock");
    assert!(lock.activation_committed && lock.binary_swapped);
}

#[tokio::test]
async fn a_candidate_that_cannot_use_its_shim_is_rolled_back_before_the_commit() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("bad-shim", "upd-shim");
    let before = seed_predecessor(&fx.db(), "upd-shim");
    let shim = fx.root.0.join("missing-shim");
    let artifact = fx.root.0.join("bad-shim.bin");
    let launcher = format!(
        "#!/bin/sh\nexport AKORT_SHIM_BIN='{}'\nexec '{AKORTD}' \"$@\" 2>'{}'\n",
        shim.display(),
        fx.root.0.join("preflight.err").display()
    );
    std::fs::write(&artifact, launcher).expect("artifact");
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

    let error = run_activation(&fx.with_artifact(artifact), &hooks)
        .await
        .expect_err("the preflight refuses the shim");
    assert!(error.to_string().contains("exit status: 2"), "{error}");
    let stderr = std::fs::read_to_string(fx.root.0.join("preflight.err")).expect("stderr");
    assert!(
        stderr.contains("AKORT_SHIM_BIN") && stderr.contains(&shim.display().to_string()),
        "{stderr}"
    );
    assert_eq!(
        hooks.calls(),
        [
            "close_admission",
            "drain:HibernateNow",
            "record:2",
            "release",
            "preflight",
            "resume_after_rollback:true",
        ],
        "never launched"
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert_predecessor_restored(&fx, &before);
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
}

#[tokio::test]
async fn a_traversal_or_daemonless_tar_gz_fails_closed_before_the_swap() {
    let _serial = SERIAL.lock().await;
    for (label, build) in [
        ("traversal", traversal_tar_gz as fn(&Path) -> PathBuf),
        ("no-akortd", |root: &Path| {
            release_tar_gz(root, &sibling_members())
        }),
    ] {
        let update_id = format!("upd-{label}");
        let fx = Fixture::new(label, &update_id);
        let before = seed_predecessor(&fx.db(), &update_id);
        let archive = build(&fx.root.0);
        let hooks = LiveHooks::new(&fx, None, Preflight::Pass);

        let error = run_activation(&fx.with_artifact(archive), &hooks)
            .await
            .expect_err("the archive is refused");
        assert!(
            matches!(error, DaemonError::QuarantineRejected(_)),
            "{label}: {error}"
        );
        assert!(
            !hooks.calls().iter().any(|call| call == "preflight"),
            "{label}: nothing ran"
        );
        assert_eq!(
            std::fs::read(&fx.binary).expect("binary"),
            PREDECESSOR_BINARY,
            "{label}: akortd was never swapped"
        );
        assert!(!fx.prev().exists(), "{label}: no akortd.prev was cut");
        let leftovers: Vec<_> = std::fs::read_dir(fx.binary.parent().expect("bin dir"))
            .expect("bin dir")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name != "akortd")
            .collect();
        assert!(leftovers.is_empty(), "{label}: {leftovers:?}");
        assert_predecessor_restored(&fx, &before);
        assert!(
            read_update_lock_state(&fx.state_dir)
                .expect("lock")
                .is_none()
        );
    }
}

#[tokio::test]
async fn a_crash_after_rollback_wrote_rolled_back_but_before_the_lock_cleared_finishes_on_boot() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f772", "upd-f772");
    let before = seed_predecessor(&fx.db(), "upd-f772");
    let hooks = LiveHooks::new(&fx, None, Preflight::PassLeavingWal)
        .with_fault(ActivationFaultPoint::AfterPreflight, FaultAction::Crash);
    run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("left behind");
    let snapshot = lock.pre_update_db_sha256.clone().expect("snapshot");

    std::fs::copy(fx.state_dir.join(PRE_UPDATE_DB_FILE), fx.db()).expect("restore db");
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(fx.sidecar(suffix));
    }
    std::fs::remove_file(fx.state_dir.join(PRE_UPDATE_DB_FILE)).expect("drop snapshot");
    std::fs::copy(fx.prev(), &fx.binary).expect("restore binary");
    std::fs::remove_file(fx.prev()).expect("drop prev");
    let mut state = updater_state(&fx.db());
    state["phase"] = (v1::UpdatePhase::RolledBack as i32).into();
    state["active_update_id"] = serde_json::Value::Null;
    state["pending_target"] = serde_json::Value::Null;
    state["last_error"] = "candidate health check failed".into();
    put_meta(&fx.db(), UPDATER_STATE_KEY, &state.to_string());
    rewrite_lock(&fx.state_dir, |state| {
        state.db_restored = true;
        state.binary_restored = true;
    });
    let restored_sha = sha256_file_hex(&fx.db()).expect("db sha");
    assert_ne!(
        restored_sha, snapshot,
        "the durable RolledBack write changed the restored database"
    );

    match recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot finishes") {
        BootRecovery::RolledBack {
            relaunch_required,
            state,
        } => {
            assert!(!relaunch_required);
            assert_eq!(state.update_id, "upd-f772");
        }
        other => panic!("expected the rollback to finish, got {other:?}"),
    }
    assert!(
        !fx.state_dir.join(UPDATE_LOCK_FILE).exists(),
        "lock removed"
    );
    assert_eq!(
        sha256_file_hex(&fx.db()).expect("db sha"),
        restored_sha,
        "the restored database is not touched again"
    );
    assert_predecessor_restored(&fx, &before);
    assert_eq!(
        updater_state(&fx.db())["phase"],
        v1::UpdatePhase::RolledBack as i32
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

/// A restored `VACUUM INTO` snapshot uses a rollback journal; the predecessor's next open puts it back in WAL.
fn reopen_journal_as_predecessor(db: &Path) {
    raw(db)
        .pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
}

#[tokio::test]
async fn a_stale_akortd_prev_is_never_restored_unless_it_is_the_recorded_predecessor() {
    let _serial = SERIAL.lock().await;
    const STALE: &[u8] = b"#!/bin/sh\n# akortd 0.9.0 stale leftover\nexit 0\n";
    let fx = Fixture::new("f773", "upd-f773-a");
    let before = seed_predecessor(&fx.db(), "upd-f773-a");
    std::fs::write(fx.prev(), STALE).expect("stale prev");

    let crashed = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterSnapshot, FaultAction::Crash);
    run_activation(&fx.plan, &crashed)
        .await
        .expect_err("crashed");
    assert!(
        !read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .expect("left")
            .binary_swapped
    );
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::RolledBack { .. }
    ));
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY,
        "an unswapped boot recovery never copies akortd.prev"
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), STALE);

    reopen_journal_as_predecessor(&fx.db());
    let failed = LiveHooks::new(&fx, None, Preflight::Pass).with_fault(
        ActivationFaultPoint::AfterSnapshot,
        FaultAction::Fail("before swap".into()),
    );
    run_activation(&fx.with_update("upd-f773-b"), &failed)
        .await
        .expect_err("failed");
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY,
        "an unswapped in-process rollback never copies akortd.prev"
    );
    assert_eq!(std::fs::read(fx.prev()).expect("prev"), STALE);
    assert_predecessor_restored(&fx, &before);

    std::fs::remove_file(fx.prev()).expect("clear stale");
    reopen_journal_as_predecessor(&fx.db());
    let swapped = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterSwap, FaultAction::Crash);
    let crash = run_activation(&fx.with_update("upd-f773-c"), &swapped)
        .await
        .expect_err("crashed");
    assert!(crash.to_string().contains("AfterSwap"), "{crash}");
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("left");
    assert!(lock.binary_swapped);
    assert_eq!(
        lock.prev_binary_sha256.as_deref(),
        Some(hex::encode(Sha256::digest(PREDECESSOR_BINARY)).as_str())
    );
    std::fs::write(fx.prev(), STALE).expect("prev replaced by a stale release");

    let refused = recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0")
        .expect_err("a mismatched akortd.prev is refused");
    assert!(
        matches!(refused, DaemonError::QuarantineRejected(_)),
        "{refused}"
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        candidate_launcher().as_bytes(),
        "the mismatched binary was not installed"
    );
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("kept for the next boot");
    assert!(lock.db_restored && !lock.binary_restored);

    std::fs::write(fx.prev(), PREDECESSOR_BINARY).expect("real predecessor back");
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot"),
        BootRecovery::RolledBack {
            relaunch_required: true,
            ..
        }
    ));
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert_predecessor_restored(&fx, &before);
}

/// Runs the real `akortd --update-preflight` for `update_id` with its supervisor pipe held open until it exits.
fn run_fenced_preflight(state_dir: &Path, update_id: &str) -> std::process::ExitStatus {
    let mut child = std::process::Command::new(AKORTD)
        .args(["--update-preflight", "--state-dir"])
        .arg(state_dir)
        .arg(PREFLIGHT_UPDATE_ID_ARG)
        .arg(update_id)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("run akortd");
    let supervisor_pipe = child.stdin.take();
    let status = child.wait().expect("wait");
    drop(supervisor_pipe);
    status
}

#[test]
fn an_orphaned_or_fenced_update_preflight_refuses_and_never_migrates() {
    let _serial = SERIAL.blocking_lock();
    let fx = Fixture::new("f776", "upd-f776");
    std::fs::write(fx.db(), b"").expect("a database any admitted preflight migrates");
    let schema = || schema_of(&fx.db());
    let hold = |phase: UpdateLockPhase| {
        let _ = std::fs::remove_file(fx.state_dir.join(UPDATE_LOCK_FILE));
        let mut guard =
            acquire_update_lock(&fx.state_dir, lock_state(&fx, "upd-f776", false)).expect("lock");
        guard.update(|state| state.phase = phase).expect("phase");
        guard
    };

    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "no lock at all: {status}");
    assert_eq!(schema(), 0);

    drop(hold(UpdateLockPhase::Preflight));
    assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "dead supervisor: {status}");
    assert_eq!(schema(), 0);

    let guard = hold(UpdateLockPhase::RecoveringRollback);
    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "recovery fenced it: {status}");
    assert_eq!(schema(), 0);
    drop(guard);

    let guard = hold(UpdateLockPhase::Preflight);
    let status = run_fenced_preflight(&fx.state_dir, "upd-other");
    assert!(!status.success(), "another update's preflight: {status}");
    assert_eq!(schema(), 0);

    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(!status.success(), "it has no environment yet: {status}");
    assert_eq!(
        schema(),
        LATEST_SCHEMA_VERSION,
        "the same database migrates once the fence admits the preflight"
    );

    for path in [fx.db(), fx.sidecar("-wal"), fx.sidecar("-shm")] {
        let _ = std::fs::remove_file(path);
    }
    seed_predecessor(&fx.db(), "upd-f776");
    let status = run_fenced_preflight(&fx.state_dir, "upd-f776");
    assert!(
        status.success(),
        "the live supervisor's preflight runs: {status}"
    );
    guard.clear().expect("clear");
}

#[tokio::test]
async fn cancelling_another_version_keeps_a_draining_daemon_update() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f780", "unused");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    stage_signed_candidate(&daemon, &server).await;
    let apply = apply_daemon(&daemon).await;
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;

    let mut state = updater_state(&fx.db());
    let mut other = state["staged"].clone();
    assert!(other.is_object(), "1.8.0 is staged");
    other["version"] = "1.9.0".into();
    state["available"] = other;
    put_meta(&fx.db(), UPDATER_STATE_KEY, &state.to_string());

    let cancel = |version: Option<&str>| v1::CancelUpdateRequest {
        meta: meta_for(&daemon),
        version: version.map(str::to_owned),
    };
    let receipt = daemon
        .submit(&Actor::owner(), cancel(Some("1.9.0")))
        .await
        .expect("cancel");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let after = updater_state(&fx.db());
    assert!(after["available"].is_null(), "1.9.0 is cancelled");
    assert_eq!(after["phase"], v1::UpdatePhase::Draining as i32);
    assert_eq!(after["active_update_id"], update_id.as_str());
    assert_eq!(
        after["pending_daemon_activation"]["update_id"],
        update_id.as_str()
    );
    assert_eq!(after["pending_daemon_activation"]["version"], "1.8.0");
    assert_eq!(after["staged"]["version"], "1.8.0");

    let receipt = daemon
        .submit(&Actor::owner(), cancel(None))
        .await
        .expect("cancel");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let cleared = updater_state(&fx.db());
    assert_eq!(cleared["phase"], v1::UpdatePhase::Idle as i32);
    assert!(cleared["active_update_id"].is_null());
    assert!(cleared["pending_daemon_activation"].is_null());
    drop(server);
    shutdown(daemon);
}

#[tokio::test]
async fn a_failed_dispatch_reverification_durably_fails_the_draining_update() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("f785", "unused");
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    let daemon = open_daemon(&fx.state_dir, None);
    let _overrides = install_runtime_overrides(&fx.state_dir, overrides(&public));
    stage_signed_candidate(&daemon, &server).await;
    let apply = apply_daemon(&daemon).await;
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;

    let mut state = updater_state(&fx.db());
    assert_eq!(state["phase"], v1::UpdatePhase::Draining as i32);
    state["pending_daemon_activation"]["sha256"] = "00".repeat(32).into();
    put_meta(&fx.db(), UPDATER_STATE_KEY, &state.to_string());

    let error = dispatch_pending_activation(&daemon)
        .await
        .expect_err("re-verification fails");
    assert!(error.to_string().contains("does not match"), "{error}");
    let after = updater_state(&fx.db());
    assert_eq!(
        after["phase"],
        v1::UpdatePhase::Failed as i32,
        "durably Failed"
    );
    assert!(after["active_update_id"].is_null());
    assert!(after["pending_daemon_activation"].is_null());
    assert!(after["pending_target"].is_null());
    assert!(!is_activation_locked(&fx.state_dir));
    let status = daemon
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status_of(&status),
        (Some(v1::UpdatePhase::Failed as i32), None, None)
    );
    assert_eq!(
        dispatch_pending_activation(&daemon)
            .await
            .expect("nothing left"),
        None,
        "the failed update is never dispatched again"
    );
    shutdown(daemon);
    let restarted = open_daemon(&fx.state_dir, None);
    let status = restarted
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(
        status.phase,
        Some(v1::UpdatePhase::Failed as i32),
        "{update_id}"
    );
    drop(server);
    shutdown(restarted);
}
