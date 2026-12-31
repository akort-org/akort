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
    ActivationFaultPoint, ActivationPlan, ActivationRuntimeHooks, BUNDLE_BINARIES, BootRecovery,
    BootRecoveryHooks, BundleJournal, BundlePhase, DAEMON_BINARY_NAME, FaultAction, HookFuture,
    INSTALL_IN_USE_LOCK_FILE, INSTALL_UPDATE_LOCK_FILE, InstallFence, PRE_UPDATE_DB_FILE,
    PREFLIGHT_UPDATE_ID_ARG, UPDATE_LOCK_FILE, UPDATE_LOCK_GUARD_FILE, UPDATE_RESUME_HANDOFF_FILE,
    UpdateLaunchAction, UpdateLockPhase, UpdateLockState, UpdateResumeHandoff, acquire_update_lock,
    check_update_lock_for_launch, install_activation_runtime, is_activation_locked,
    mark_handoff_agent_resumed, read_install_journal, read_resume_handoff, read_update_lock_state,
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

#[path = "updater_rollback/archives.rs"]
mod archives;
#[path = "updater_rollback/bundle_crash.rs"]
mod bundle_crash;
#[path = "updater_rollback/bundle_shared_folder.rs"]
mod bundle_shared_folder;
#[path = "updater_rollback/fences.rs"]
mod fences;
#[path = "updater_rollback/handoff.rs"]
mod handoff;
#[path = "updater_rollback/hooks.rs"]
mod hooks;
#[path = "updater_rollback/marker.rs"]
mod marker;
#[path = "updater_rollback/predecessor.rs"]
mod predecessor;
#[path = "updater_rollback/recovery.rs"]
mod recovery;
#[path = "updater_rollback/refusals.rs"]
mod refusals;
#[path = "updater_rollback/rpc.rs"]
mod rpc;
#[path = "updater_rollback/serving.rs"]
mod serving;
#[path = "updater_rollback/support.rs"]
mod support;
#[path = "updater_rollback/undecodable_state.rs"]
mod undecodable_state;

use hooks::*;
use predecessor::*;
use rpc::{
    apply_daemon, meta_for, overrides, stage_signed_candidate, start_release_server, test_keypair,
};
use support::*;
