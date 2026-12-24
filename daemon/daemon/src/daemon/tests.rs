use std::path::Path;

use akort_proto::v1;
use prost::Message;
use tonic::Status;

use super::command::receipt_accepted;
use super::draining::DRAIN_REFUSED_LAUNCHES;
use super::ledger::ledger_scrub;
use super::reads::canonical_browser_read_scope;
use super::*;
use crate::authz::{self, ActorKind, ReadScope};
use crate::clock::ManualClock;
use crate::error::DaemonError;
use crate::fixture::{self, at, ids};
use crate::storage::{self, Tx};

mod agent_tokens;
mod bridge_mint_queue;
mod bridge_tokens;
mod finding_evidence;
mod ledger;
mod owner_only;
mod plan_writes;
mod read_filters;
mod receipts;
mod revoked_reads;
mod state_dir;
mod target_resolution;
mod update_drain;
#[cfg(unix)]
mod update_lock_release;
mod watcher_replay;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("akort-daemon-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_seeded(dir: &TempDir) -> Arc<AkortDaemon> {
    AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon")
}

async fn insert_agent_token(
    daemon: &AkortDaemon,
    token_id: &str,
    agent_id: &str,
    role_key: &str,
    mission_id: &str,
    owner_epoch: u64,
    pin_generation: u64,
) -> String {
    let bearer = format!("akort-agent:{token_id}:a1b2c3d4e5f60718293a4b5c6d7e8f90");
    let digest = authz::token_digest_hex(&bearer);
    let token_id = token_id.to_owned();
    let agent_id = agent_id.to_owned();
    let role_key = role_key.to_owned();
    let mission_id = mission_id.to_owned();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                    rusqlite::params![
                        token_id,
                        agent_id,
                        role_key,
                        mission_id,
                        owner_epoch as i64,
                        pin_generation as i64,
                        digest
                    ],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("insert token");
    bearer
}

async fn auth_agent(
    daemon: &AkortDaemon,
    token_id: &str,
    agent_id: &str,
    role_key: &str,
    mission_id: &str,
) -> (Actor, String) {
    let pin_agent = agent_id.to_owned();
    let pin_generation = daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&pin_agent) {
                return Ok(pin.generation);
            }
            let generation = crate::mcp::auth::next_pin_generation(tx, &pin_agent, 1)?;
            let pin_ref = tx.make_ref("pins", &pin_agent, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut agent) = tx.get::<v1::Agent>(&pin_agent).cloned() {
                agent.pin_ref = Some(pin_ref);
                tx.put(agent);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("seed live pin");
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(mission_id)
            .map(|m| m.owner_epoch)
            .unwrap_or(1)
    });
    let bearer = insert_agent_token(
        daemon,
        token_id,
        agent_id,
        role_key,
        mission_id,
        owner_epoch,
        pin_generation,
    )
    .await;
    let actor = daemon
        .authenticate_request(None, None, Some(&bearer), PeerTransport::UnixSocket)
        .await
        .expect("authenticate agent");
    (actor, bearer)
}

/// Stands in for the `request_review` spawn tx, which writes this binding in production.
async fn bind_reviewer(
    daemon: &AkortDaemon,
    agent_id: &str,
    lane_id: &str,
    head_sha: &str,
    review_slot_id: &str,
) {
    let (agent_id, lane_id, head_sha, review_slot_id) = (
        agent_id.to_owned(),
        lane_id.to_owned(),
        head_sha.to_owned(),
        review_slot_id.to_owned(),
    );
    daemon
        .host(move |tx| {
            let node = tx.get::<v1::PlanNode>(&lane_id).cloned().expect("lane");
            // These tests exercise binding authz, not the round budget the fixture's review history would seed.
            tx.internal()
                .nodes
                .entry(lane_id.clone())
                .or_default()
                .review_rounds_seeded = true;
            let meta = tx
                .internal()
                .agents
                .get_mut(&agent_id)
                .expect("reviewer agent meta");
            meta.review_binding = Some(crate::state::ReviewBinding {
                lane_id,
                head_sha,
                review_slot_id,
                round: 1,
                structural_revision: node.structural_revision,
                review_generation: node.review_generation,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("bind reviewer");
}

fn cmd_meta(actor: &Actor, target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(target),
        expected_revision,
        device_id: actor.device.clone(),
    })
}

fn live_target() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        ..Default::default()
    }
}

async fn stage_for_actor(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: v1::Target,
    purpose: v1::StagePurpose,
    bytes: Vec<u8>,
) -> v1::Ref {
    let receipt = daemon
        .submit(
            actor,
            v1::StageBatchRequest {
                meta: cmd_meta(actor, target, 0),
                batch_id: akort_proto::new_request_id(),
                purpose: Some(purpose as i32),
                ordinal: 0,
                digest: crate::staging::digest(&bytes),
                chunk: bytes,
                final_chunk: true,
            },
        )
        .await
        .expect("stage batch submit");
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "stage batch completed: {receipt:?}"
    );
    receipt.result.expect("staged ref")
}

fn mint_request(owner: &Actor, profile_id: &str) -> v1::MintBridgeTokenRequest {
    v1::MintBridgeTokenRequest {
        meta: cmd_meta(owner, live_env_target(), 0),
        profile_id: profile_id.into(),
        ttl_secs: Some(60),
    }
}

fn live_env_target() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    }
}

fn pending_bridge_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with(".bridge.token.pending."))
        .collect()
}

/// Simulates a crash after the mint committed but before its pending secret was renamed.
fn strand_bridge_token(dir: &Path, token_id: &str) -> String {
    let token_path = crate::ipc::bridge_token_path(dir);
    let bearer = std::fs::read_to_string(&token_path).expect("bridge.token");
    std::fs::rename(
        &token_path,
        dir.join(format!(".bridge.token.pending.{token_id}")),
    )
    .expect("strand");
    bearer
}

/// Parks the writer thread (without holding the state lock) until the returned sender fires.
async fn park_writer(
    daemon: &Arc<AkortDaemon>,
) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
    let daemon = daemon.clone();
    let parked = tokio::spawn(async move {
        daemon
            .store
            .run(move |_writer| {
                let _ = parked_tx.send(());
                let _ = release_rx.recv();
            })
            .await
            .expect("parked writer job");
    });
    parked_rx.await.expect("writer parked");
    (release_tx, parked)
}

fn arm_enqueue_probe(daemon: &AkortDaemon) -> tokio::sync::oneshot::Receiver<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    *daemon.enqueue_probe.lock() = Some(tx);
    rx
}

fn update_lock_state(dir: &Path) -> crate::updater::activate::UpdateLockState {
    crate::updater::activate::UpdateLockState {
        schema_version: crate::updater::activate::UPDATE_LOCK_SCHEMA_VERSION,
        update_id: "upd-race".into(),
        from_version: "1.0.0".into(),
        to_version: "2.0.0".into(),
        pid: std::process::id(),
        started_at_ms: 0,
        activation_committed: false,
        phase: Default::default(),
        preflight_pid: None,
        pre_update_db_path: dir.join("pre"),
        pre_update_db_sha256: None,
        pre_update_schema_version: None,
        current_binary_path: dir.join("akortd"),
        prev_binary_path: dir.join("akortd.prev"),
        candidate_binary_path: dir.join("candidate"),
        binary_swapped: false,
        prev_binary_sha256: None,
        db_restored: false,
        binary_restored: false,
        handoff_path: dir.join("handoff"),
        handoff_sha256: None,
        last_error: None,
    }
}
