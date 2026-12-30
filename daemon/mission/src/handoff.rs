//! Route-switch handoff synthesis: the extractive packet a committed switch leaves for its target session,
//! the `fresh:` watermark, and the restart a same-key model change or a warm Fresh target needs.

use akort_proto::v1;
use akort_proto::v1::{ContextPolicy, IssueCode};
use rusqlite::params;
use sha2::{Digest, Sha256};

use crate::error::{DaemonError, Rejection, issue};
use crate::harness::pool::SessionKey;
use crate::harness::session_store::{self as store, HandleState, SessionHandle};
use crate::mcp::preamble::estimate_tokens;
use crate::mission::{mission_of_agent, pause_phase, restart_seeded_in_tx};
pub use crate::session::FRESH_CHECKPOINT_PREFIX;
use crate::storage::Tx;
use crate::transcript::{saturated_range, unreadable};

/// The exact Compact seed a restart delivers, persisted in its outbox payload at enqueue so every retry reads the same one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "origin", rename_all = "snake_case")]
pub enum RestartSeed {
    /// A committed route switch: exactly its immutable packet, `None` only when the switch had nothing to cover.
    RouteSwitch {
        pin_generation: u64,
        artifact_id: Option<String>,
        covered_to: i64,
    },
    /// An Owner restart: the extract synthesized once under `artifact_id`.
    Owner {
        pin_generation: u64,
        artifact_id: String,
    },
}

/// The Owner seed identity of a Compact restart enqueued as `intent_key`; `None` without a pin.
pub fn owner_seed(tx: &Tx, agent_id: &str, intent_key: &str) -> Option<RestartSeed> {
    let pin_generation = tx.get::<v1::Pin>(agent_id)?.generation;
    Some(RestartSeed::Owner {
        pin_generation,
        artifact_id: owner_artifact_id(agent_id, pin_generation, intent_key),
    })
}

/// Hard cap on one Compact packet, per the handoff protocol.
pub const HANDOFF_BUDGET_TOKENS: usize = 1_500;
pub const ARTIFACT_PREFIX: &str = "handoff:";
/// A Keep packet's `artifact_ref`: the thread's own transcript is the payload.
pub const TRANSCRIPT_ARTIFACT_PREFIX: &str = "transcript:";

const RETIRE_MARKER_PREFIX: &str = "retire:";
const EXCERPT_BYTES: usize = 240;
const ROUTE_KEY_BYTES: usize = 64;
const MIN_LINE_TOKENS: usize = 12;

/// Where a switch starts or ends: the three fields whose difference makes it a committed route change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route<'a> {
    pub harness: &'a str,
    pub model: &'a str,
    pub account: &'a str,
}

impl<'a> Route<'a> {
    pub fn new(route: &'a v1::RouteTarget, account: &'a str) -> Self {
        Self {
            harness: &route.harness_key,
            model: &route.model_key,
            account,
        }
    }

    pub fn of_pin(pin: &'a v1::Pin) -> Self {
        let (harness, model) = pin.route.as_ref().map_or(("", ""), |route| {
            (route.harness_key.as_str(), route.model_key.as_str())
        });
        Self {
            harness,
            model,
            account: &pin.account_key,
        }
    }

    /// The session this route runs on; `provider_key` is the harness.
    pub fn session_key(&self, agent_id: &str) -> SessionKey {
        SessionKey {
            agent_id: agent_id.to_owned(),
            harness_key: self.harness.to_owned(),
            provider_key: self.harness.to_owned(),
            account_key: self.account.to_owned(),
        }
    }
}

/// Keep for an account-only change, Compact once the harness or model differs.
pub fn default_policy(from: Option<Route>, to: Route) -> ContextPolicy {
    match from.is_some_and(|from| (from.harness, from.model) == (to.harness, to.model)) {
        true => ContextPolicy::Keep,
        false => ContextPolicy::Compact,
    }
}

/// The `handoff_packets.packet_id` prefix of `key`'s packets; `session_store`'s hibernation packets share it.
pub fn packet_prefix(key: &SessionKey) -> String {
    format!(
        "hibernation:{}:{}:{}:{}:",
        key.agent_id, key.harness_key, key.provider_key, key.account_key
    )
}

fn packet_id(key: &SessionKey, pin_generation: u64) -> String {
    format!("{}pin{pin_generation}", packet_prefix(key))
}

/// The immutable Artifact of a Compact packet; its single Chunk is `{artifact_id}/0`.
pub fn artifact_id(agent_id: &str, pin_generation: u64) -> String {
    format!("{ARTIFACT_PREFIX}{agent_id}:{pin_generation}")
}

/// The Compact packet text written for `agent_id`'s switch to `pin_generation`.
pub fn compact_seed(tx: &Tx, agent_id: &str, pin_generation: u64) -> Option<String> {
    let chunk = tx.get::<v1::Chunk>(&format!("{}/0", artifact_id(agent_id, pin_generation)))?;
    String::from_utf8(chunk.data.clone()).ok()
}

/// The ordinal a `fresh:<n>` checkpoint discarded history through.
pub fn fresh_watermark(checkpoint_ref: &str) -> Option<i64> {
    crate::harness::session_store::CheckpointRef::parse(checkpoint_ref).fresh
}

fn unsupported() -> Rejection {
    issue(IssueCode::Unsupported)
}

fn sql_failed(_: rusqlite::Error) -> Rejection {
    unsupported()
}

fn load_handle(tx: &Tx, key: &SessionKey) -> Result<Option<SessionHandle>, Rejection> {
    store::load(tx.sql, key).map_err(|_| unsupported())
}

/// A row whose native session a restart must retire before the target may start clean.
fn holds_native_session(handle: &SessionHandle) -> bool {
    handle.external_session_id.is_some() && handle.state != HandleState::Closed
}

/// A warm session whose launch bearer is bound to the pin generation being replaced; only a relaunch mints it a current one.
fn holds_stale_bearer(tx: &Tx, key: &SessionKey) -> Result<bool, Rejection> {
    if !tx.state().providers.seals_agent_bearer(&key.harness_key) {
        return Ok(false);
    }
    Ok(load_handle(tx, key)?.is_some_and(|handle| handle.state == HandleState::Warm))
}

/// Whether committing `from → to` under `policy` must restart the agent: a same-key model change, a warm target whose bearer
/// the new pin generation outdates, or Fresh on a reused target.
fn needs_restart(
    tx: &Tx,
    agent_id: &str,
    from: Route,
    to: Route,
    policy: ContextPolicy,
    released: bool,
) -> Result<bool, Rejection> {
    let to_key = to.session_key(agent_id);
    if from != to && to_key == from.session_key(agent_id) {
        return Ok(true);
    }
    if holds_stale_bearer(tx, &to_key)? {
        return Ok(true);
    }
    // Reinstalling a released pin is a new pin even on the same route, so Fresh must still discard the reused target.
    if from == to && !released {
        return Ok(false);
    }
    if policy != ContextPolicy::Fresh {
        return Ok(false);
    }
    Ok(load_handle(tx, &to_key)?.is_some_and(|handle| holds_native_session(&handle)))
}

/// True while an outbox intent of one of `kinds` for the agent is staged in this tx or written and not done.
fn outbox_open(tx: &Tx, agent_id: &str, kinds: &[&str]) -> Result<bool, Rejection> {
    if tx.has_staged_outbox_for(("agents", agent_id), kinds) {
        return Ok(true);
    }
    let placeholders = (2..kinds.len() + 2)
        .map(|n| format!("?{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let open: bool = tx
        .sql
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM outbox WHERE target_kind = 'agents' AND target_id = ?1 AND state != 'done'
                 AND kind IN ({placeholders}))"
            ),
            rusqlite::params_from_iter(std::iter::once(agent_id).chain(kinds.iter().copied())),
            |row| row.get(0),
        )
        .map_err(sql_failed)?;
    Ok(open)
}

/// True while a Send, Steer or Restart for the agent is not done, written or staged; a restart would close it unexecuted.
fn queued_work(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    use crate::mission::{OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND, OUTBOX_KIND_STEER};
    outbox_open(
        tx,
        agent_id,
        &[
            OUTBOX_KIND_SEND,
            OUTBOX_KIND_STEER,
            OUTBOX_KIND_RESTART_AGENT,
        ],
    )
}

/// True while a RestartAgent of the agent is open: its origin pins the route, so no switch may advance the pin until it is done.
pub fn restart_open(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    outbox_open(tx, agent_id, &[crate::mission::OUTBOX_KIND_RESTART_AGENT])
}

/// The pin a released agent last ran on, rebuilt from its newest `RouteEvent.to_route` below `before_generation`.
pub fn released_pin(tx: &Tx, agent_id: &str, before_generation: u64) -> Option<v1::Pin> {
    let event = tx
        .rows::<v1::RouteEvent>()
        .values()
        .filter(|event| {
            event.agent_id == agent_id
                && event.to_route.is_some()
                && event.pin_generation < before_generation
        })
        .max_by_key(|event| event.pin_generation)?;
    Some(v1::Pin {
        agent_id: agent_id.to_owned(),
        route: event.to_route.clone(),
        account_key: event.to_account_key.clone(),
        generation: event.pin_generation,
        ..Default::default()
    })
}

/// Where a pin install starts: the agent's installed pin, or the one it last ran on before its pin was released.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    Installed(&'a v1::Pin),
    /// Reinstalling it is always a new pin, never a keep, even on the identical route.
    Released(&'a v1::Pin),
}

impl<'a> Source<'a> {
    pub fn pin(self) -> &'a v1::Pin {
        match self {
            Source::Installed(pin) | Source::Released(pin) => pin,
        }
    }

    fn released(self) -> bool {
        matches!(self, Source::Released(_))
    }
}

/// The only "no new pin" predicate: the installed `pin` already is this full target (every route field and the account).
/// Anything else installs a new pin and must pass `gate`.
pub fn keeps_pin(pin: &v1::Pin, route: &v1::RouteTarget, account_key: &str) -> bool {
    pin.account_key == account_key && pin.route.as_ref() == Some(route)
}

/// Read-only gate of every pin install (callers skip it only when `keeps_pin`): each refusal `commit` could hit, before any write.
/// `unsettled`: the source turn is not affirmatively settled; a new pin then is `OwnershipUncertain`, never queued.
pub fn gate(
    tx: &Tx,
    agent_id: &str,
    source: Option<Source>,
    route: &v1::RouteTarget,
    account_key: &str,
    policy: ContextPolicy,
    unsettled: bool,
) -> Result<(), Rejection> {
    let Some(source) = source else {
        return Ok(());
    };
    if unsettled || restart_open(tx, agent_id)? {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    let (from, to) = (Route::of_pin(source.pin()), Route::new(route, account_key));
    if !needs_restart(tx, agent_id, from, to, policy, source.released())? {
        return Ok(());
    }
    let paused = mission_of_agent(tx.state(), agent_id)
        .and_then(|mission_id| tx.get::<v1::Mission>(&mission_id))
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live);
    if paused || queued_work(tx, agent_id)? {
        return Err(issue(IssueCode::GateBlocked));
    }
    Ok(())
}

/// What a committed switch left behind.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Committed {
    /// The Compact packet's Artifact, for `HandoffNotice.artifact_ref`.
    pub artifact_ref: Option<v1::Ref>,
}

/// Commits the handoff of `from → to` under `policy` in the switch's own transaction; any error rejects the whole switch.
pub fn commit(
    tx: &mut Tx,
    from: Option<&v1::Pin>,
    to: &v1::Pin,
    policy: ContextPolicy,
) -> Result<Committed, Rejection> {
    let agent_id = to.agent_id.as_str();
    let released = from.is_none();
    let Some(from) = from
        .cloned()
        .or_else(|| released_pin(tx, agent_id, to.generation))
    else {
        return Ok(Committed::default());
    };
    let restart = needs_restart(
        tx,
        agent_id,
        Route::of_pin(&from),
        Route::of_pin(to),
        policy,
        released,
    )?;
    // Packets follow the triple; a Fresh reinstall discards the reused target even on the same route.
    let route_changed = Route::of_pin(&from) != Route::of_pin(to);
    let fresh_reinstall = released && policy == ContextPolicy::Fresh;
    if !route_changed && !restart && !fresh_reinstall {
        return Ok(Committed::default());
    }
    let thread_id = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.thread_id.clone())
        .filter(|thread_id| !thread_id.is_empty())
        .ok_or_else(unsupported)?;
    let key = Route::of_pin(to).session_key(agent_id);
    let target = load_handle(tx, &key)?;
    let newest = tx.transcripts().max_ordinal(&thread_id);
    let committed = ordinal(newest.map_err(unreadable)?);
    let internal_wm = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.fresh_context_watermark);
    let floor = i64::try_from(store::effective_replay_floor(tx.sql, agent_id, internal_wm))
        .unwrap_or(i64::MAX);
    // A delta is valid only while the target keeps its native baseline; a restart retires it, so seed the whole thread.
    let last_delivered = target
        .as_ref()
        .filter(|row| !restart && holds_native_session(row))
        .map_or(0, |row| row.last_delivered_ordinal);
    let covered_from = last_delivered.max(floor).saturating_add(1);
    let keep_from = floor.saturating_add(1).max(1);
    let artifact_ref = match policy {
        ContextPolicy::Keep => {
            if committed >= keep_from {
                write_packet(
                    tx,
                    &key,
                    &thread_id,
                    (from.generation, to.generation),
                    (keep_from, committed),
                    &format!("{TRANSCRIPT_ARTIFACT_PREFIX}{thread_id}"),
                )?;
            }
            None
        }
        ContextPolicy::Compact => write_compact(
            tx,
            &key,
            to,
            &thread_id,
            (
                from.generation,
                covered_from,
                committed,
                last_delivered > floor,
            ),
        )?,
        ContextPolicy::Fresh => {
            write_fresh_watermark(tx, &key, target.as_ref(), committed)?;
            None
        }
    };
    if restart {
        let seed = (policy == ContextPolicy::Compact).then(|| RestartSeed::RouteSwitch {
            pin_generation: to.generation,
            artifact_id: artifact_ref.as_ref().map(|r| r.id.clone()),
            covered_to: committed,
        });
        restart_seeded_in_tx(tx, agent_id.to_owned(), policy, None, None, seed)?;
    }
    Ok(Committed { artifact_ref })
}

fn ordinal(raw: u64) -> i64 {
    i64::try_from(raw).unwrap_or(i64::MAX)
}

/// One immutable `handoff_packets` row keyed to the target's prefix; a duplicate id is a refusal, never an overwrite.
fn write_packet(
    tx: &Tx,
    key: &SessionKey,
    thread_id: &str,
    (from_generation, to_generation): (u64, u64),
    (covered_from, covered_to): (i64, i64),
    artifact_ref: &str,
) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "INSERT INTO handoff_packets (packet_id, thread_id, from_generation, to_generation, covered_from, covered_to, artifact_ref)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                packet_id(key, to_generation),
                thread_id,
                ordinal(from_generation),
                ordinal(to_generation),
                covered_from,
                covered_to,
                artifact_ref,
            ],
        )
        .map(|_| ())
        .map_err(sql_failed)
}

/// The Compact packet: an immutable Artifact + Chunk plus its row; delta mode when the target saw part of the thread.
fn write_compact(
    tx: &mut Tx,
    key: &SessionKey,
    to: &v1::Pin,
    thread_id: &str,
    (from_generation, covered_from, covered_to, delta): (u64, i64, i64, bool),
) -> Result<Option<v1::Ref>, Rejection> {
    if covered_from > covered_to {
        return Ok(None);
    }
    let agent_id = to.agent_id.as_str();
    let record_id = artifact_id(agent_id, to.generation);
    let chunk_id = format!("{record_id}/0");
    if tx.get::<v1::Artifact>(&record_id).is_some() || tx.get::<v1::Chunk>(&chunk_id).is_some() {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let text = render_packet(
        tx,
        to,
        thread_id,
        covered_from,
        covered_to,
        delta.then_some(covered_from - 1),
    )
    .map_err(unreadable)?;
    let artifact_ref = put_artifact(tx, agent_id, &record_id, thread_id, covered_to, text);
    write_packet(
        tx,
        key,
        thread_id,
        (from_generation, to.generation),
        (covered_from, covered_to),
        &record_id,
    )?;
    Ok(Some(artifact_ref))
}

/// Writes the immutable Artifact and its single Chunk `{record_id}/0` holding `text`.
fn put_artifact(
    tx: &mut Tx,
    agent_id: &str,
    record_id: &str,
    thread_id: &str,
    covered_to: i64,
    text: String,
) -> v1::Ref {
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    let artifact_ref = tx.make_ref("artifacts", record_id, 1);
    tx.put(v1::Artifact {
        r#ref: Some(artifact_ref.clone()),
        source_revision: format!("thread:{thread_id}@{covered_to}"),
        digest: digest.clone(),
        media_type: "text/markdown".into(),
        size_bytes: text.len() as u64,
        author_id: agent_id.to_owned(),
    });
    tx.put(v1::Chunk {
        r#ref: Some(tx.make_ref("chunks", &format!("{record_id}/0"), 1)),
        ordinal: 0,
        digest,
        data: text.into_bytes(),
    });
    artifact_ref
}

/// The immutable Artifact of the Compact packet an owner restart intent synthesized; it has no `handoff_packets` row, so route replay never selects it.
pub fn owner_artifact_id(agent_id: &str, pin_generation: u64, intent_key: &str) -> String {
    format!(
        "{}:owner:{intent_key}",
        artifact_id(agent_id, pin_generation)
    )
}

/// The text of a complete Artifact/Chunk pair; `None` when either half is absent or the chunk is not UTF-8.
fn artifact_text(tx: &Tx, record_id: &str) -> Option<String> {
    tx.get::<v1::Artifact>(record_id)?;
    let chunk = tx.get::<v1::Chunk>(&format!("{record_id}/0"))?;
    String::from_utf8(chunk.data.clone()).ok()
}

/// Why a restart has no Compact seed to deliver.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    /// The recorded seed is missing or does not match: hold the session, never deliver.
    #[error("{0}")]
    Unproven(String),
    /// Its rows could not be read, which proves nothing about the seed: abort the transaction.
    #[error(transparent)]
    Storage(#[from] DaemonError),
}

impl From<String> for SeedError {
    fn from(reason: String) -> Self {
        Self::Unproven(reason)
    }
}

/// `(packet id, text)` a non-rotation Compact restart on `key` seeds through `covered_to`, validated against the seed its
/// payload persisted; `Ok(None)` only for a route switch that had nothing to cover.
pub fn restart_compact_seed(
    tx: &mut Tx,
    key: &SessionKey,
    seed: Option<&RestartSeed>,
    covered_to: i64,
) -> Result<Option<(String, String)>, SeedError> {
    let agent_id = key.agent_id.as_str();
    let pin = tx
        .get::<v1::Pin>(agent_id)
        .cloned()
        .ok_or_else(|| format!("agent {agent_id} has no pin"))?;
    let internal_wm = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.fresh_context_watermark);
    let floor = i64::try_from(store::effective_replay_floor(tx.sql, agent_id, internal_wm))
        .unwrap_or(i64::MAX);
    let expected_from = floor.saturating_add(1).max(1);
    let seed = seed.ok_or_else(|| format!("compact restart of {agent_id} carries no seed"))?;
    match seed {
        RestartSeed::RouteSwitch {
            pin_generation,
            artifact_id: recorded,
            covered_to: recorded_to,
        } => {
            if *pin_generation != pin.generation || *recorded_to != covered_to {
                return Err(SeedError::Unproven(format!(
                    "route seed of pin {pin_generation} through #{recorded_to} does not match pin {} through #{covered_to}",
                    pin.generation
                )));
            }
            let Some(record_id) = recorded else {
                return match covered_to < expected_from {
                    true => Ok(None),
                    false => Err(SeedError::Unproven(format!(
                        "route switch left no seed through #{covered_to}"
                    ))),
                };
            };
            let linked: bool = tx
                .sql
                .query_row(
                    "SELECT covered_from = ?4 AND covered_to = ?2 AND artifact_ref = ?3 FROM handoff_packets WHERE packet_id = ?1",
                    params![packet_id(key, pin.generation), covered_to, record_id, expected_from],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            let text = (linked && *record_id == artifact_id(agent_id, pin.generation))
                .then(|| artifact_text(tx, record_id))
                .flatten()
                .ok_or_else(|| format!("route seed {record_id} is missing or unlinked"))?;
            Ok(Some((record_id.clone(), text)))
        }
        RestartSeed::Owner {
            pin_generation,
            artifact_id: record_id,
        } => {
            if *pin_generation != pin.generation {
                return Err(SeedError::Unproven(format!(
                    "owner seed of pin {pin_generation} does not match pin {}",
                    pin.generation
                )));
            }
            if floor > 0 && covered_to < expected_from {
                return Ok(None);
            }
            let text = ensure_owner_artifact(tx, &pin, record_id, expected_from, covered_to)?;
            Ok(Some((record_id.clone(), text)))
        }
    }
}

/// The extractive Compact packet of an Owner restart through `covered_to`, written once under `record_id`; a retry re-reads it.
fn ensure_owner_artifact(
    tx: &mut Tx,
    pin: &v1::Pin,
    record_id: &str,
    covered_from: i64,
    covered_to: i64,
) -> Result<String, SeedError> {
    let agent_id = pin.agent_id.as_str();
    let artifact = tx.get::<v1::Artifact>(record_id).is_some();
    let chunk = tx.get::<v1::Chunk>(&format!("{record_id}/0")).is_some();
    match (artifact, chunk) {
        (true, true) => {
            return artifact_text(tx, record_id)
                .ok_or_else(|| format!("owner seed {record_id} is unreadable").into());
        }
        (false, false) => {}
        _ => return Err(format!("owner seed {record_id} is incomplete").into()),
    }
    if covered_to < covered_from {
        return Err(format!("owner compact restart of {agent_id} has no history to seed").into());
    }
    let thread_id = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.thread_id.clone())
        .filter(|thread_id| !thread_id.is_empty())
        .ok_or_else(|| format!("agent {agent_id} has no thread"))?;
    let text = render_packet(tx, pin, &thread_id, covered_from, covered_to, None)?;
    put_artifact(
        tx,
        agent_id,
        record_id,
        &thread_id,
        covered_to,
        text.clone(),
    );
    Ok(text)
}

/// Records on the target's row that its history through `committed` is discarded; an absent row becomes a `closed` one.
fn write_fresh_watermark(
    tx: &Tx,
    key: &SessionKey,
    target: Option<&SessionHandle>,
    committed: i64,
) -> Result<(), Rejection> {
    let marker = format!("{FRESH_CHECKPOINT_PREFIX}{committed}");
    let written = match target {
        Some(row) if row.checkpoint_ref.as_deref().is_some_and(is_retire_marker) => {
            return Err(issue(IssueCode::GateBlocked));
        }
        Some(_) => tx.sql.execute(
            "UPDATE session_handles SET checkpoint_ref = ?5
             WHERE agent_id = ?1 AND harness_key = ?2 AND provider_key = ?3 AND account_key = ?4",
            params![
                key.agent_id,
                key.harness_key,
                key.provider_key,
                key.account_key,
                marker
            ],
        ),
        None => tx.sql.execute(
            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, launch_marker_state, checkpoint_ref)
             VALUES (?1, ?2, ?3, ?4, 'closed', 'idle', ?5)",
            params![
                key.agent_id,
                key.harness_key,
                key.provider_key,
                key.account_key,
                marker
            ],
        ),
    };
    match written.map_err(sql_failed)? {
        1 => Ok(()),
        _ => Err(unsupported()),
    }
}

/// One session row as a context clear found it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClearedHandle {
    harness_key: String,
    provider_key: String,
    account_key: String,
    session_gen: i64,
    /// The clear wrote this row; there was none.
    inserted: bool,
    checkpoint_ref: Option<String>,
    /// What a hibernated row lost: its native session, resume attempt, channel, process group and bind token.
    native: Option<[Option<String>; 5]>,
}

impl ClearedHandle {
    fn of(handle: &SessionHandle) -> Self {
        let native = (handle.state == HandleState::Hibernated).then(|| {
            [
                handle.external_session_id.clone(),
                handle.resume_attempt_id.clone(),
                handle.control_channel_uri.clone(),
                handle.process_group_token.clone(),
                handle.session_bind_token.clone(),
            ]
        });
        Self {
            harness_key: handle.key.harness_key.clone(),
            provider_key: handle.key.provider_key.clone(),
            account_key: handle.key.account_key.clone(),
            session_gen: handle.session_gen,
            inserted: false,
            checkpoint_ref: handle.checkpoint_ref.clone(),
            native,
        }
    }
}

/// Marks everything the agent's sessions hold through `committed` as discarded; returns the rows as they were.
pub(crate) fn write_fresh_watermark_for_agent(
    tx: &Tx,
    agent_id: &str,
    committed: i64,
) -> Result<Vec<ClearedHandle>, Rejection> {
    let handles = store::list_for_agent(tx.sql, agent_id).map_err(|_| unsupported())?;
    let marker = format!("{FRESH_CHECKPOINT_PREFIX}{committed}");
    let pin_key = tx
        .get::<v1::Pin>(agent_id)
        .map(|pin| Route::of_pin(pin).session_key(agent_id));
    let mut cleared = Vec::with_capacity(handles.len() + 1);
    for handle in &handles {
        if handle
            .checkpoint_ref
            .as_deref()
            .is_some_and(is_retire_marker)
        {
            return Err(issue(IssueCode::GateBlocked));
        }
        cleared.push(ClearedHandle::of(handle));
        if handle.state == HandleState::Hibernated {
            tx.sql
                .execute(
                    "UPDATE session_handles
                     SET checkpoint_ref = ?5,
                         external_session_id = NULL,
                         resume_attempt_id = NULL,
                         control_channel_uri = NULL,
                         process_group_token = NULL,
                         session_bind_token = NULL
                     WHERE agent_id = ?1 AND harness_key = ?2 AND provider_key = ?3 AND account_key = ?4",
                    params![
                        handle.key.agent_id,
                        handle.key.harness_key,
                        handle.key.provider_key,
                        handle.key.account_key,
                        marker
                    ],
                )
                .map_err(sql_failed)?;
        } else {
            write_fresh_watermark(tx, &handle.key, Some(handle), committed)?;
        }
    }
    if let Some(key) = pin_key
        && !handles.iter().any(|handle| handle.key == key)
    {
        write_fresh_watermark(tx, &key, None, committed)?;
        cleared.push(ClearedHandle {
            harness_key: key.harness_key,
            provider_key: key.provider_key,
            account_key: key.account_key,
            session_gen: 0,
            inserted: true,
            checkpoint_ref: None,
            native: None,
        });
    }
    Ok(cleared)
}

/// Puts back what [`write_fresh_watermark_for_agent`] overwrote through `committed`, after it is proven that nothing was
/// delivered under it. `prior` is the clear that then holds again, if any. A session launched in between is empty: it
/// was told to skip the history through `committed`, so its replay starts after `prior` again.
pub(crate) fn restore_cleared_handles(
    tx: &Tx,
    agent_id: &str,
    committed: i64,
    prior: i64,
    cleared: &[ClearedHandle],
) -> Result<(), Rejection> {
    let handles = store::list_for_agent(tx.sql, agent_id).map_err(|_| unsupported())?;
    for handle in handles {
        let was = cleared.iter().find(|row| {
            row.harness_key == handle.key.harness_key
                && row.provider_key == handle.key.provider_key
                && row.account_key == handle.key.account_key
        });
        let mark = handle.checkpoint();
        let marked = mark.fresh == Some(committed);
        let untouched = was.filter(|row| {
            marked
                && row.session_gen == handle.session_gen
                && mark.handoff.is_none()
                && mark.retire.is_none()
        });
        if untouched.is_some_and(|row| row.inserted) && handle.state == HandleState::Closed {
            tx.sql
                .execute(
                    "DELETE FROM session_handles
                     WHERE agent_id = ?1 AND harness_key = ?2 AND provider_key = ?3 AND account_key = ?4",
                    params![
                        agent_id,
                        handle.key.harness_key,
                        handle.key.provider_key,
                        handle.key.account_key
                    ],
                )
                .map_err(sql_failed)?;
            continue;
        }
        let mut restored = handle.clone();
        if let Some(row) = untouched {
            restored.checkpoint_ref.clone_from(&row.checkpoint_ref);
            if let Some(native) = &row.native
                && handle.state == HandleState::Hibernated
            {
                [
                    restored.external_session_id,
                    restored.resume_attempt_id,
                    restored.control_channel_uri,
                    restored.process_group_token,
                    restored.session_bind_token,
                ] = native.clone();
            }
        } else if marked {
            restored.checkpoint_ref = store::CheckpointRef {
                fresh: (prior > 0).then_some(prior),
                ..mark
            }
            .encode();
        }
        if handle.last_delivered_ordinal == committed {
            restored.last_delivered_ordinal = prior;
        }
        if restored != handle {
            store::put_handle(tx, &restored).map_err(|_| unsupported())?;
        }
        // The packet of a session retired under the clear starts after it; extended, it covers the history again.
        tx.sql
            .execute(
                "UPDATE handoff_packets SET covered_from = ?3
                 WHERE substr(packet_id, 1, length(?1)) = ?1 AND covered_from = ?2
                   AND substr(artifact_ref, 1, length(?4)) = ?4",
                params![
                    packet_prefix(&handle.key),
                    committed.saturating_add(1),
                    prior.saturating_add(1),
                    TRANSCRIPT_ARTIFACT_PREFIX
                ],
            )
            .map_err(sql_failed)?;
    }
    Ok(())
}

/// The newest context clear among `cleared` rows and the agent's own `watermark`, 0 without one.
pub(crate) fn prior_clear(watermark: Option<u64>, cleared: &[ClearedHandle]) -> i64 {
    let marks = cleared.iter().filter_map(|row| {
        let raw = row.checkpoint_ref.as_deref()?;
        store::CheckpointRef::parse(raw).fresh
    });
    marks.chain(watermark.map(ordinal)).max().unwrap_or(0)
}

fn is_retire_marker(checkpoint_ref: &str) -> bool {
    checkpoint_ref.starts_with(RETIRE_MARKER_PREFIX)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Weight {
    Instruction,
    AgentText,
    Tool,
}

struct Candidate<'a> {
    weight: Weight,
    ordinal: u64,
    label: &'static str,
    text: &'a str,
}

fn candidate(item: &v1::TranscriptItem) -> Option<Candidate<'_>> {
    use v1::TranscriptSpeakerRole as Role;
    use v1::transcript_item::Body;
    match &item.body {
        Some(Body::Text(segment)) => {
            if crate::mission::waves::is_undelivered_wake(item)
                || crate::mission::waves::is_system_notice(segment)
            {
                return None;
            }
            let (weight, label) = match segment.author_role.and_then(|raw| Role::try_from(raw).ok())
            {
                Some(Role::TranscriptSpeakerOwner) => (Weight::Instruction, "owner"),
                Some(Role::TranscriptSpeakerCoordinator) => (Weight::Instruction, "coordinator"),
                Some(Role::TranscriptSpeakerSystem) => (Weight::Instruction, "system"),
                Some(Role::TranscriptSpeakerAgent) | None => (Weight::AgentText, "agent"),
            };
            Some(Candidate {
                weight,
                ordinal: item.ordinal,
                label,
                text: &segment.text,
            })
        }
        Some(Body::Tool(tool)) => Some(Candidate {
            weight: Weight::Tool,
            ordinal: item.ordinal,
            label: "tool",
            text: &tool.summary,
        }),
        _ => None,
    }
}

/// An open-string route key cut to `ROUTE_KEY_BYTES`, so the header never eats the packet budget.
fn clip(key: &str) -> String {
    let mut end = key.len().min(ROUTE_KEY_BYTES);
    while !key.is_char_boundary(end) {
        end -= 1;
    }
    let mut clipped = key[..end].to_owned();
    if end < key.len() {
        clipped.push('…');
    }
    clipped
}

fn excerpt(text: &str) -> String {
    let text = text.trim();
    let mut end = text.len().min(EXCERPT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut line: String = text[..end].split_whitespace().collect::<Vec<_>>().join(" ");
    if end < text.len() {
        line.push('…');
    }
    line
}

/// Extractive text of `[covered_from, covered_to]` within `HANDOFF_BUDGET_TOKENS`: instructions first, then the newest
/// agent text and tool summaries, shown in ordinal order. One scan over the thread's items.
fn render_packet(
    tx: &Tx,
    to: &v1::Pin,
    thread_id: &str,
    covered_from: i64,
    covered_to: i64,
    delta_after: Option<i64>,
) -> Result<String, DaemonError> {
    let covered = tx
        .transcripts()
        .thread_range(thread_id, saturated_range(covered_from, covered_to))?;
    let mut candidates: Vec<Candidate> = covered.iter().filter_map(candidate).collect();
    let total = candidates.len();
    let Route { harness, model, .. } = Route::of_pin(to);
    let (harness, model) = (clip(harness), clip(model));
    let mode = delta_after.map_or(String::new(), |seen| {
        format!(" (delta: you already saw through #{seen})")
    });
    let header = format!(
        "Handoff to {harness}/{model} at pin generation {}: an extractive summary of transcript #{covered_from}..#{covered_to}{mode}; {total} messages and tool calls, the most relevant kept verbatim. Verify against the repository before relying on it.",
        to.generation
    );
    let mut remaining = HANDOFF_BUDGET_TOKENS.saturating_sub(estimate_tokens(&header) + 1);
    candidates.sort_by(|a, b| (a.weight, b.ordinal).cmp(&(b.weight, a.ordinal)));
    let mut chosen: Vec<(u64, String)> = Vec::new();
    for candidate in &candidates {
        if remaining < MIN_LINE_TOKENS {
            break;
        }
        let line = format!(
            "[#{} {}] {}",
            candidate.ordinal,
            candidate.label,
            excerpt(candidate.text)
        );
        let cost = estimate_tokens(&line) + 1;
        if cost <= remaining {
            remaining -= cost;
            chosen.push((candidate.ordinal, line));
        }
    }
    chosen.sort_by_key(|(ordinal, _)| *ordinal);
    let mut text = header;
    for (_, line) in chosen {
        text.push('\n');
        text.push_str(&line);
    }
    Ok(text)
}

#[cfg(test)]
mod bearer_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn route(harness: &str, model: &str, account: &str) -> (v1::RouteTarget, String) {
        (
            v1::RouteTarget {
                harness_key: harness.into(),
                model_key: model.into(),
                ..Default::default()
            },
            account.into(),
        )
    }

    #[test]
    fn default_policy_keeps_account_only_and_compacts_model_or_harness_changes() {
        let (a, a_acct) = route("claude", "opus", "acct-1");
        let (b, b_acct) = route("claude", "opus", "acct-2");
        let (c, c_acct) = route("claude", "sonnet", "acct-1");
        let (d, d_acct) = route("codex", "opus", "acct-1");
        let from = Route::new(&a, &a_acct);
        assert_eq!(
            default_policy(Some(from), Route::new(&b, &b_acct)),
            ContextPolicy::Keep
        );
        assert_eq!(
            default_policy(Some(from), Route::new(&c, &c_acct)),
            ContextPolicy::Compact
        );
        assert_eq!(
            default_policy(Some(from), Route::new(&d, &d_acct)),
            ContextPolicy::Compact
        );
        assert_eq!(default_policy(None, from), ContextPolicy::Compact);
    }

    #[test]
    fn a_session_key_ignores_the_model_so_a_model_change_reuses_it() {
        let (a, acct) = route("claude", "opus", "acct-1");
        let (b, _) = route("claude", "sonnet", "acct-1");
        assert_ne!(Route::new(&a, &acct), Route::new(&b, &acct));
        assert_eq!(
            Route::new(&a, &acct).session_key("agent"),
            Route::new(&b, &acct).session_key("agent")
        );
    }

    #[test]
    fn packet_ids_extend_the_target_prefix_without_colliding_with_session_generations() {
        let key = Route::new(&route("claude", "opus", "acct-1").0, "acct-1").session_key("a1");
        assert_eq!(packet_prefix(&key), "hibernation:a1:claude:claude:acct-1:");
        assert_eq!(
            packet_id(&key, 3),
            "hibernation:a1:claude:claude:acct-1:pin3"
        );
        assert_eq!(artifact_id("a1", 3), "handoff:a1:3");
    }

    #[test]
    fn fresh_watermark_parses_only_its_own_prefix() {
        assert_eq!(fresh_watermark("fresh:42"), Some(42));
        assert_eq!(fresh_watermark("fresh:x"), None);
        assert_eq!(fresh_watermark("retire:42"), None);
        assert_eq!(fresh_watermark("handoff:42"), None);
    }

    #[test]
    fn excerpt_cuts_on_a_char_boundary_and_flattens_whitespace() {
        let long = format!("a\n  b {}", "é".repeat(400));
        let line = excerpt(&long);
        assert!(line.starts_with("a b é"));
        assert!(line.ends_with('…'));
        assert!(line.len() <= EXCERPT_BYTES + '…'.len_utf8());
        assert_eq!(excerpt("  short  "), "short");
    }

    #[test]
    fn candidates_rank_instructions_before_agent_text_before_tools() {
        assert!(Weight::Instruction < Weight::AgentText);
        assert!(Weight::AgentText < Weight::Tool);
    }
}
