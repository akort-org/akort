//! Lane verification: mint an attempt bound to its evidence tuple, and settle it strictly by `attempt_id`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::pipelining::{ReconcileBaseline, gate, hooks};
use super::{contracts, live_node, node_target, review_gates};
use crate::docs::stale::{DocChanges, on_head_advanced};
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found};
use crate::state::{Attestation, DaemonState, FailedEntry};
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub mod git;
mod parser;

pub use crate::state::DiffCounts;
pub(crate) use git::{TempHome, pinned_git};
use tokio::sync::Notify;

/// Test seam over the `pub(crate)` parser: `(counts, added bytes, sections)` of one patch stream.
#[doc(hidden)]
pub fn scan_patch_stats<R: io::BufRead>(
    reader: R,
    max_rule_match_bytes: usize,
) -> Result<(DiffCounts, u64, u64), v1::VerificationEntryStatus> {
    let (mut added, mut sections) = (0u64, 0u64);
    let counts = parser::scan_patch(
        reader,
        max_rule_match_bytes,
        &mut |_| Ok(()),
        &mut |_, bytes| added += bytes.len() as u64,
        &mut |_, _| {
            sections += 1;
            Ok(())
        },
    )?;
    Ok((counts, added, sections))
}

/// Outbox kind of every `verify:<attempt_id>` intent.
#[doc(hidden)]
pub const VERIFY_KIND: &str = "plan_verify_lane";
const INTENT_PREFIX: &str = "verify:";
/// `v1::Artifact.media_type` of a settled attempt's manifest.
pub const MANIFEST_MEDIA_TYPE: &str = "application/vnd.akort.verify-manifest+jsonl";
const VERIFY_AUTHOR: &str = "akortd:verify";

/// One `git diff --raw -z` record, surfaced before its hunks are scanned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct RawEntry {
    /// Raw status letter: A, C, D, M, R, T, U, X.
    pub status: u8,
    pub similarity: Option<u8>,
    pub src_mode: u32,
    pub dst_mode: u32,
    pub src_path: String,
    pub dst_path: String,
}

/// Why a streaming diff attempt stopped; every abort discards all emitted entries.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum VerifyAbort {
    Status(v1::VerificationEntryStatus),
    /// A raw path failed the FileLock grant check.
    OutOfScope(String),
}

/// The typed status of `entry`; a missing or unknown one aborts instead of reading as `Passed`.
#[doc(hidden)]
pub fn entry_status(
    entry: &v1::VerificationEntry,
) -> Result<v1::VerificationEntryStatus, VerifyAbort> {
    entry
        .status
        .and_then(|raw| v1::VerificationEntryStatus::try_from(raw).ok())
        .ok_or(VerifyAbort::Status(
            v1::VerificationEntryStatus::DiffUnavailable,
        ))
}

/// Consumer of one attempt's diff stream (C3 implements it; C2 drives it).
#[doc(hidden)]
pub trait DiffSink {
    fn on_raw_entry(&mut self, entry: &RawEntry) -> Result<(), VerifyAbort>;
    fn on_added(&mut self, path: &str, bytes: &[u8]);
    fn on_entry(&mut self, entry: v1::VerificationEntry) -> Result<(), VerifyAbort>;
}

/// Verify worker limits and locations; `DaemonConfig.verify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyConfig {
    /// `RLIMIT_AS` for each git child.
    pub child_as_limit_bytes: u64,
    /// Sliding overlap kept between scanner chunks; bounds the longest rule match.
    pub max_rule_match_bytes: usize,
    /// Snapshot worktree parent; `None` means `$STATE_DIR/verify/wt`.
    pub snapshot_root: Option<PathBuf>,
    /// Content-addressed manifest store; `None` means `$STATE_DIR/verify/manifests`.
    pub manifest_root: Option<PathBuf>,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            child_as_limit_bytes: 1 << 30,
            max_rule_match_bytes: 4096,
            snapshot_root: None,
            manifest_root: None,
        }
    }
}

impl VerifyConfig {
    /// Fills unset roots under `state_dir`; `None` when a root is unset and there is no state dir.
    pub fn resolved(&self, state_dir: &Path) -> Option<Self> {
        let under_state = |leaf: &str| {
            (!state_dir.as_os_str().is_empty()).then(|| state_dir.join("verify").join(leaf))
        };
        let snapshot_root = self.snapshot_root.clone().or_else(|| under_state("wt"))?;
        let manifest_root = self
            .manifest_root
            .clone()
            .or_else(|| under_state("manifests"))?;
        Some(Self {
            snapshot_root: Some(snapshot_root),
            manifest_root: Some(manifest_root),
            ..self.clone()
        })
    }
}

/// One declared verification command, run inside the snapshot with `CARGO_TARGET_DIR` outside it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyCommand {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Non-regression diff budget checked against the attempt's `DiffCounts` (also the diff-bloat alarm).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffBudget {
    pub max_files: u64,
    pub max_added: u64,
}

impl DiffBudget {
    pub fn exceeded_by(&self, counts: &DiffCounts) -> bool {
        counts.files > self.max_files || counts.added > self.max_added
    }
}

/// The verification policy a lane's attempts run under.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanePolicy {
    pub commands: Vec<VerifyCommand>,
    pub budget: Option<DiffBudget>,
}

/// No source declares lane commands or budgets yet (`gate_ref` commands are a later track), so every lane runs the empty policy.
#[doc(hidden)]
pub fn lane_policy(_state: &DaemonState, _lane_id: &str) -> LanePolicy {
    LanePolicy::default()
}

/// Reason an attempt settles with when its node's `exclusive_resource` has no active VERIFY lease.
pub const LEASE_REQUIRED: &str = "exclusive_resource_lease_required";

/// VERIFY-phase work on a node that declares `PlanNode.exclusive_resource` must hold a matching lease.
#[doc(hidden)]
pub fn require_verify_lease(
    state: &DaemonState,
    env: &str,
    node: &v1::PlanNode,
) -> Result<(), Rejection> {
    if node
        .exclusive_resource
        .as_deref()
        .is_some_and(|resource| !resource.is_empty())
    {
        crate::process::require_phase_lease(state, env, &node.id, v1::LeasePhase::Verify)?;
    }
    Ok(())
}

/// `sha256:<hex>` over the canonical JSON of `commands`; the attempt tuple binds it.
pub fn commands_hash(commands: &[VerifyCommand]) -> String {
    let body = serde_json::to_vec(commands).expect("string-only commands always serialize");
    tagged_sha256(b"akort-verify-commands-v1\n", &body)
}

/// `sha256:<hex>` over the canonical JSON of the diff budget (`null` when none).
pub fn policy_hash(budget: Option<&DiffBudget>) -> String {
    let body = serde_json::to_vec(&budget).expect("integer-only budget always serializes");
    tagged_sha256(b"akort-verify-policy-v1\n", &body)
}

fn tagged_sha256(domain: &[u8], body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(body);
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// The evidence half of the attestation tuple; a change in any field bumps `evidence_revision`.
struct EvidenceKey {
    head_sha: String,
    scope_grant_version: u64,
    policy_hash: String,
    commands_hash: String,
}

impl EvidenceKey {
    fn current(state: &DaemonState, node: &v1::PlanNode, head_sha: &str) -> Self {
        let policy = lane_policy(state, &node.id);
        Self {
            head_sha: head_sha.to_owned(),
            scope_grant_version: node.ownership_version,
            policy_hash: policy_hash(policy.budget.as_ref()),
            commands_hash: commands_hash(&policy.commands),
        }
    }

    fn matches(&self, attestation: &Attestation) -> bool {
        attestation.head_sha == self.head_sha
            && attestation.scope_grant_version == self.scope_grant_version
            && attestation.policy_hash == self.policy_hash
            && attestation.commands_hash == self.commands_hash
    }
}

#[doc(hidden)]
pub fn intent_key(attempt_id: &str) -> String {
    format!("{INTENT_PREFIX}{attempt_id}")
}

#[doc(hidden)]
pub fn attempt_of(intent_key: &str) -> Option<&str> {
    intent_key.strip_prefix(INTENT_PREFIX)
}

fn sql_error(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

fn stale() -> Rejection {
    issue(IssueCode::StaleTurn)
}

/// Authoritative binding of `project_id`, `repo_root` and mission `owner_epoch`: the immutable `verify:<attempt_id>` payload; claim and settle compare it to current state (`STALE_TURN` on mismatch).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct AttemptBinding {
    pub project_id: String,
    pub repo_root: Option<String>,
    pub owner_epoch: u64,
    /// The baseline enforced on a live adoption; a reconcile, re-adoption or owner reassignment that changes it stales the attempt.
    #[serde(deserialize_with = "Option::deserialize")]
    pub adopted_at_sha: Option<String>,
    /// Paths already dirty in a shared workspace at adoption; they are not the lane's own edits.
    pub adopted_dirty: Vec<String>,
}

impl AttemptBinding {
    /// `NodeMeta.mission_id → Mission.project_id → project_repo_bindings.repo_root`, plus the mission's owner epoch.
    fn current(tx: &Tx, lane_id: &str) -> Result<Self, Rejection> {
        let mission_id = tx
            .internal_ref()
            .nodes
            .get(lane_id)
            .map(|meta| meta.mission_id.clone())
            .unwrap_or_default();
        let owner_epoch = tx
            .internal_ref()
            .missions
            .get(&mission_id)
            .map_or(0, |mission| mission.owner_epoch);
        let project_id = tx
            .get::<v1::Mission>(&mission_id)
            .map(|mission| mission.project_id.clone())
            .unwrap_or_default();
        let repo_root = if project_id.is_empty() {
            None
        } else {
            tx.sql
                .query_row(
                    "SELECT repo_root FROM project_repo_bindings WHERE project_id = ?1",
                    params![project_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_error)?
        };
        let adoption = if crate::plan_engine::has_live_adoption_with_stamp(
            tx.state(),
            tx.sql,
            &mission_id,
            lane_id,
        )? {
            crate::plan_engine::current_adoption(tx.state(), lane_id)
        } else {
            None
        };
        Ok(Self {
            project_id,
            repo_root,
            owner_epoch,
            adopted_at_sha: adoption.and_then(|record| {
                reconciled_baseline(tx.state(), lane_id)
                    .map(|baseline| baseline.sha.clone())
                    .or_else(|| record.adopted_at_sha.clone())
            }),
            adopted_dirty: adoption.map_or_else(Vec::new, |record| record.dirty_snapshot.clone()),
        })
    }
}

/// The only baseline `plan_verify_lane` accepts for the lane; `None` unless its adoption is live.
pub(crate) fn enforced_baseline(tx: &Tx, lane_id: &str) -> Result<Option<String>, Rejection> {
    Ok(AttemptBinding::current(tx, lane_id)?.adopted_at_sha)
}

/// The baseline the reconciler stored once an upstream of the lane settled.
#[doc(hidden)]
pub fn reconciled_baseline<'a>(
    state: &'a DaemonState,
    lane_id: &str,
) -> Option<&'a ReconcileBaseline> {
    state.internal.pipelining.baselines.get(lane_id)
}

/// The baseline of a lane whose caller names none: reconciled, then adopted, then the C1 of its only speculative dep.
#[doc(hidden)]
pub fn default_baseline(state: &DaemonState, lane_id: &str) -> Option<String> {
    if let Some(baseline) = reconciled_baseline(state, lane_id) {
        return Some(baseline.sha.clone());
    }
    if let Some(adoption) = crate::plan_engine::current_adoption(state, lane_id) {
        return adoption.adopted_at_sha.clone();
    }
    let launch = state.internal.pipelining.launch_baseline(lane_id);
    launch.map(str::to_owned)
}

/// Retires the lane's unclaimed attempts; a claimed one fails its settle once the attestation it names is gone.
pub(crate) fn retire_pending_attempts(tx: &Tx, lane_id: &str) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done'
             WHERE kind = ?1 AND target_kind = 'plan_nodes' AND target_id = ?2 AND state = 'pending'",
            params![VERIFY_KIND, lane_id],
        )
        .map(|_| ())
        .map_err(sql_error)
}

/// One `verify:<attempt_id>` outbox row: its immutable binding, state and claim generation.
#[doc(hidden)]
pub struct AttemptRow {
    pub binding: AttemptBinding,
    pub state: String,
    pub claim_generation: u64,
}

#[doc(hidden)]
pub fn attempt_row(tx: &Tx, attempt_id: &str) -> Result<Option<AttemptRow>, Rejection> {
    read_attempt_row(tx.sql, attempt_id)
}

/// [`attempt_row`] on any connection, for readers outside the writer.
#[doc(hidden)]
pub fn read_attempt_row(
    sql: &Connection,
    attempt_id: &str,
) -> Result<Option<AttemptRow>, Rejection> {
    let row = sql
        .query_row(
            "SELECT payload, state, claim_generation FROM outbox WHERE intent_key = ?1 AND kind = ?2",
            params![intent_key(attempt_id), VERIFY_KIND],
            |row| {
                let state = match row.get_ref(1)? {
                    rusqlite::types::ValueRef::Text(bytes) => {
                        std::str::from_utf8(bytes).ok().map(str::to_owned)
                    }
                    _ => None,
                };
                let claim_generation = match row.get_ref(2)? {
                    rusqlite::types::ValueRef::Integer(value) if value >= 0 => Some(value),
                    _ => None,
                };
                Ok((
                    crate::storage::blob_payload(row, 0)?,
                    state,
                    claim_generation,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?;
    let Some((payload, state, claim_generation)) = row else {
        return Ok(None);
    };
    let (Some(state), Some(claim_generation)) = (state, claim_generation) else {
        tracing::warn!(%attempt_id, "verify outbox metadata unreadable; isolating attempt");
        return Ok(None);
    };
    let Some(payload) = payload else {
        tracing::warn!(%attempt_id, "verify outbox payload is not a BLOB; isolating attempt");
        return Ok(None);
    };
    match serde_json::from_slice(&payload) {
        Ok(binding) => Ok(Some(AttemptRow {
            binding,
            state,
            claim_generation: claim_generation as u64,
        })),
        Err(error) => {
            tracing::warn!(%attempt_id, %error, "verify outbox payload failed to decode; isolating attempt");
            Ok(None)
        }
    }
}

/// The unsettled attestation of `attempt_id` and its row, only while SHAs, grant, policy, evidence, PR head, epoch and repo binding all still hold.
#[doc(hidden)]
pub fn current_attempt(
    tx: &Tx,
    lane_id: &str,
    attempt_id: &str,
) -> Result<(Attestation, AttemptRow), Rejection> {
    let node = live_node(tx, lane_id)?;
    let attestation = tx
        .internal_ref()
        .nodes
        .get(lane_id)
        .and_then(|meta| meta.attestation.clone())
        .filter(|a| !attempt_id.is_empty() && a.attempt_id == attempt_id && a.passed.is_none())
        .ok_or_else(stale)?;
    let row = attempt_row(tx, attempt_id)?
        .filter(|row| row.state != "done")
        .ok_or_else(stale)?;
    let policy = lane_policy(tx.state(), lane_id);
    let holds = git::is_sha_pair(&attestation.baseline_id, &attestation.head_sha)
        && pr_head_matches(tx.state(), lane_id, &attestation.head_sha) == Ok(true)
        && attestation.scope_grant_version == node.ownership_version
        && attestation.policy_hash == policy_hash(policy.budget.as_ref())
        && attestation.commands_hash == commands_hash(&policy.commands)
        && attestation.evidence_revision == node.evidence_revision
        && attestation.owner_epoch == row.binding.owner_epoch
        && AttemptBinding::current(tx, lane_id)? == row.binding;
    if !holds {
        return Err(stale());
    }
    Ok((attestation, row))
}

/// False when a linked PR with a different head binds the lane; decide and every recheck share it.
fn pr_head_matches(state: &DaemonState, lane_id: &str, head_sha: &str) -> Result<bool, Rejection> {
    Ok(review_gates::bound_pr(state, lane_id)?
        .map(|pr| pr.head_sha.as_str())
        .filter(|head| !head.is_empty())
        .is_none_or(|head| head == head_sha))
}

/// `PlanVerifyLane`: mints a UUIDv7 attempt bound to the full tuple and enqueues `verify:<attempt_id>`.
#[doc(hidden)]
pub fn plan_verify_lane(tx: &mut Tx, request: &v1::PlanVerifyLaneRequest) -> Decision {
    let lane_id = node_target(&request.meta)?;
    let mut node = live_node(tx, &lane_id)?;
    let binding = AttemptBinding::current(tx, &lane_id)?;
    let speculative = gate::has_obligations(tx.state(), &lane_id);
    let baseline = match &request.baseline_ref {
        Some(baseline) => baseline.id.clone(),
        None if speculative => default_baseline(tx.state(), &lane_id).ok_or_else(invalid)?,
        None => return Err(invalid()),
    };
    if !git::is_sha_pair(&baseline, &request.head_sha)
        || binding
            .adopted_at_sha
            .as_ref()
            .is_some_and(|enforced| *enforced != baseline)
    {
        return Err(invalid());
    }
    if !pr_head_matches(tx.state(), &lane_id, &request.head_sha)? {
        return Err(stale());
    }
    let unmet = contracts::required_outputs_blockers(tx.state(), tx.env, &lane_id);
    if !unmet.is_empty() {
        return Err(gate_blocked(
            tx.make_ref("lane_blockers", &lane_id, node.revision),
            unmet.len() as u64,
        ));
    }
    require_verify_lease(tx.state(), tx.env, &node)?;
    let key = EvidenceKey::current(tx.state(), &node, &request.head_sha);
    let meta = tx
        .internal_ref()
        .nodes
        .get(&lane_id)
        .cloned()
        .unwrap_or_default();
    let unchanged = meta
        .attestation
        .as_ref()
        .is_some_and(|prev| key.matches(prev));
    if !unchanged {
        node.evidence_revision += 1;
    }
    let attempt_id = uuid::Uuid::now_v7().to_string();
    let attestation = Attestation {
        head_sha: key.head_sha,
        baseline_id: baseline,
        passed: None,
        attempt_id: attempt_id.clone(),
        repo_id: meta.repo_id.clone(),
        evidence_revision: node.evidence_revision,
        scope_grant_version: key.scope_grant_version,
        policy_hash: key.policy_hash,
        commands_hash: key.commands_hash,
        owner_epoch: binding.owner_epoch,
        ..Default::default()
    };
    tx.internal()
        .nodes
        .entry(lane_id.clone())
        .or_default()
        .attestation = Some(attestation);
    retire_pending_attempts(tx, &lane_id)?;
    let payload =
        serde_json::to_vec(&binding).expect("string and integer binding always serializes");
    tx.enqueue(
        intent_key(&attempt_id),
        VERIFY_KIND,
        ("plan_nodes", &lane_id),
        payload,
    );
    let revision = node.revision;
    if !unchanged {
        // evidence_revision is versioned apart from revision, so staged selections and review CAS stay valid.
        tx.put(node);
    }
    wake();
    Ok(Accepted::intent(
        revision,
        Some(tx.make_ref("attestations", &attempt_id, 1)),
    ))
}

/// A durable, content-addressed manifest of one attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestRecord {
    /// `sha256:<hex>` of the manifest bytes; the file lives at `<manifest_root>/sha256/<hex>`.
    pub digest: String,
    pub size_bytes: u64,
    pub counts: DiffCounts,
}

/// Worker-side settlement evidence: the outbox claim it fences on and the manifest it attaches.
#[doc(hidden)]
pub struct Settlement {
    pub claim_generation: u64,
    pub manifest: ManifestRecord,
    pub failed_entries: Vec<FailedEntry>,
    pub failed_entries_total: u64,
}

/// [`settle`] for tests of the attempt alone: no worker evidence, and no doc is refreshed.
#[cfg(any(test, feature = "test-support"))]
pub fn settle_attempt(
    tx: &mut Tx,
    lane_id: &str,
    attempt_id: &str,
    passed: bool,
) -> Result<(), Rejection> {
    settle(tx, lane_id, attempt_id, passed, None, None)
}

/// The single settlement path (host, worker, recovery): full-tuple recheck (`STALE_TURN`), then one atomic `→ done` transition; `docs` was read for this attempt before the transaction, `None` without a repo.
#[doc(hidden)]
pub fn settle(
    tx: &mut Tx,
    lane_id: &str,
    attempt_id: &str,
    passed: bool,
    docs: Option<&DocChanges>,
    worker: Option<&Settlement>,
) -> Result<(), Rejection> {
    let (attestation, _) = current_attempt(tx, lane_id, attempt_id)?;
    let key = intent_key(attempt_id);
    let transitioned = match worker {
        Some(settlement) => tx.sql.execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
            params![key, settlement.claim_generation as i64],
        ),
        None => tx.sql.execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state != 'done'",
            params![key],
        ),
    }
    .map_err(sql_error)?;
    if transitioned != 1 {
        return Err(stale());
    }
    let mut settled = Attestation {
        passed: Some(passed),
        ..attestation
    };
    if let Some(settlement) = worker {
        let artifact_ref = tx.make_ref("artifacts", attempt_id, 1);
        tx.put(v1::Artifact {
            r#ref: Some(artifact_ref),
            source_revision: settled.head_sha.clone(),
            digest: settlement.manifest.digest.clone(),
            media_type: MANIFEST_MEDIA_TYPE.to_owned(),
            size_bytes: settlement.manifest.size_bytes,
            author_id: VERIFY_AUTHOR.to_owned(),
        });
        settled.artifact_ref = Some(attempt_id.to_owned());
        settled.diffstat = Some(settlement.manifest.counts);
        settled.claim_generation = settlement.claim_generation;
        settled.failed_entries = settlement.failed_entries.clone();
        settled.failed_entries_total = settlement.failed_entries_total;
    }
    tx.internal()
        .nodes
        .get_mut(lane_id)
        .ok_or_else(not_found)?
        .attestation = Some(settled);
    if passed {
        hooks::on_attested(tx, lane_id)?;
    }
    crate::mission::control::reopen_checks_for(tx, lane_id)?;
    docs.map_or(Ok(()), |docs| on_head_advanced(tx, docs))
}

/// Path of a manifest digest (`sha256:<64 hex>`) under a resolved `manifest_root`.
pub fn manifest_path(config: &VerifyConfig, digest: &str) -> io::Result<PathBuf> {
    let root = config
        .manifest_root
        .as_deref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "manifest_root unresolved"))?;
    let hex = digest
        .strip_prefix("sha256:")
        .filter(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "malformed manifest digest"))?;
    Ok(root.join("sha256").join(hex))
}

/// Reads the diffstat of a stored manifest; recovery and tests use it, `lane_inspect` reads `Attestation.diffstat`.
///
/// Manifest format (JSONL, one object per line, content-addressed at `<manifest_root>/sha256/<hex>`):
/// 1. `{"attempt_id","base","head"}` — the attempt and the requested revisions;
/// 2. zero or more `{"path","old_mode","new_mode","change_kind","status","reason"}` entries (none when the diff aborted);
/// 3. `{"passed","reason"}` — the attempt outcome;
/// 4. `{"files","added","removed"}` — the `DiffCounts`, always the final line.
pub fn read_manifest_counts(config: &VerifyConfig, digest: &str) -> io::Result<DiffCounts> {
    const TAIL_BYTES: u64 = 4096;
    let mut file = File::open(manifest_path(config, digest)?)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
    let mut tail = Vec::with_capacity(TAIL_BYTES as usize);
    file.take(TAIL_BYTES).read_to_end(&mut tail)?;
    let last = tail
        .strip_suffix(b"\n")
        .unwrap_or(&tail)
        .rsplit(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    serde_json::from_slice(last).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Wakes the worker after a decide enqueues; the claim runs on the writer, so it always sees the commit.
#[doc(hidden)]
pub static WAKE: Notify = Notify::const_new();

#[doc(hidden)]
pub fn wake() {
    WAKE.notify_one();
}

thread_local! {
    #[doc(hidden)]
    pub static DIR_SYNCS: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
}

impl VerifyConfig {
    /// Test seam: runs `work` on this thread and returns every directory it fsynced, in order.
    #[doc(hidden)]
    pub fn dir_syncs_of<T>(work: impl FnOnce() -> T) -> (T, Vec<PathBuf>) {
        let previous = DIR_SYNCS.replace(Some(Vec::new()));
        let value = work();
        (value, DIR_SYNCS.replace(previous).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::AttemptBinding;

    #[test]
    fn a_binding_missing_an_adoption_field_is_refused() {
        let whole = serde_json::to_value(AttemptBinding::default()).unwrap();
        let decoded = serde_json::from_value::<AttemptBinding>(whole.clone()).unwrap();
        assert_eq!(decoded, AttemptBinding::default());
        for field in ["adopted_at_sha", "adopted_dirty"] {
            let mut partial = whole.clone();
            partial.as_object_mut().unwrap().remove(field).unwrap();
            let refused = serde_json::from_value::<AttemptBinding>(partial).unwrap_err();
            assert!(refused.to_string().contains(field), "{refused}");
        }
    }
}
