//! Process identity, liveness and runtime resource leases (compile, cargo-build, gpu) per host.

use akort_daemon_kernel::ledger::required;
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::clock::ts;
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::state::{DaemonState, ResourceMeta, ref_id};
use crate::storage::{Accepted, Decision, Tx};
use crate::telemetry::{GuardrailEvent, GuardrailKind};

pub mod cgroup;
pub mod holders;
pub mod revocation;
pub mod session_proof;

#[doc(hidden)]
pub use cgroup::lane_adopted;

/// Host-local runtime resources: `compile` is a two-slot semaphore, the others are exclusive.
pub const DEFAULT_RESOURCES: &[(&str, u32)] = &[("compile", 2), ("cargo-build", 1), ("gpu", 1)];

fn resource(tx: &mut Tx, key: &str) -> Result<ResourceMeta, crate::error::Rejection> {
    if let Some(meta) = tx.internal_ref().resources.get(key) {
        return Ok(meta.clone());
    }
    let capacity = DEFAULT_RESOURCES
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, capacity)| *capacity)
        .ok_or_else(invalid)?;
    let meta = ResourceMeta {
        capacity,
        ..Default::default()
    };
    tx.internal().resources.insert(key.to_owned(), meta.clone());
    Ok(meta)
}

fn used(tx: &Tx, key: &str) -> u64 {
    tx.rows::<v1::Lease>()
        .values()
        .filter(|lease| lease.resource_key == key && lease.environment_id == tx.env)
        .map(|lease| u64::from(lease.slots))
        .sum()
}

/// Whether `slots` fit in what `capacity` leaves after `used`, without overflow.
fn fits(used: u64, slots: u32, capacity: u32) -> bool {
    u64::from(capacity)
        .checked_sub(used)
        .is_some_and(|remaining| u64::from(slots) <= remaining)
}

fn grant(
    tx: &mut Tx,
    key: &str,
    holder: &str,
    slots: u32,
    phase: Option<i32>,
    plan_node_id: &str,
) -> v1::Lease {
    let fence = {
        let meta = tx.internal().resources.entry(key.to_owned()).or_default();
        meta.fence += 1;
        meta.fence
    };
    let id = tx.next_id("lease");
    let lease = v1::Lease {
        r#ref: Some(tx.make_ref("leases", &id, fence)),
        environment_id: tx.env.to_owned(),
        resource_key: key.to_owned(),
        slots,
        holder_id: holder.to_owned(),
        fence,
        acquired_at: Some(ts(tx.now)),
        phase,
        plan_node_id: plan_node_id.to_owned(),
        state: Some(v1::LeaseState::Active as i32),
    };
    tx.put(lease.clone());
    cgroup::grant_scope(tx, &id, holder);
    lease
}

pub(crate) fn is_revoking(lease: &v1::Lease) -> bool {
    lease.state == Some(v1::LeaseState::Revoking as i32)
}

/// VERIFY/GATE work on a node with an `exclusive_resource` needs an active lease held for that node and phase.
pub fn require_phase_lease(
    state: &DaemonState,
    env: &str,
    node_id: &str,
    phase: v1::LeasePhase,
) -> Result<(), crate::error::Rejection> {
    let node = state.get::<v1::PlanNode>(node_id).ok_or_else(not_found)?;
    let Some(resource) = node.exclusive_resource.as_deref().filter(|r| !r.is_empty()) else {
        return Ok(());
    };
    if !matches!(phase, v1::LeasePhase::Verify | v1::LeasePhase::Gate) {
        return Ok(());
    }
    let held = state.rows::<v1::Lease>().values().any(|lease| {
        lease.resource_key == resource
            && lease.environment_id == env
            && lease.plan_node_id == node_id
            && lease.phase == Some(phase as i32)
            && !is_revoking(lease)
    });
    if held {
        return Ok(());
    }
    Err(issue(IssueCode::GateBlocked).with_blockers(v1::Ref {
        kind: "exclusive_resource_lease_required".to_owned(),
        id: resource.to_owned(),
        revision: 0,
        environment_id: env.to_owned(),
    }))
}

/// Removes the waiters that may no longer wait, then wakes the others in FIFO order while capacity allows; one that
/// does not fit blocks those behind it.
fn promote_waiters(tx: &mut Tx, key: &str) -> Result<(), crate::error::Rejection> {
    let mut queued: Vec<v1::Waiter> = tx
        .rows::<v1::Waiter>()
        .values()
        .filter(|waiter| waiter.resource_key == key && waiter.environment_id == tx.env)
        .cloned()
        .collect();
    queued.sort_by_key(|waiter| waiter.position);
    let mut waiting = Vec::with_capacity(queued.len());
    for waiter in queued {
        if !holders::remove_refused(tx, &waiter)? {
            waiting.push(waiter);
        }
    }
    let capacity = tx
        .internal_ref()
        .resources
        .get(key)
        .map(|meta| meta.capacity)
        .unwrap_or_default();
    for waiter in waiting {
        if !fits(used(tx, key), waiter.slots, capacity) {
            break;
        }
        tx.remove::<v1::Waiter>(&ref_id(&waiter.r#ref));
        grant(
            tx,
            key,
            &waiter.holder_id,
            waiter.slots,
            waiter.phase,
            &waiter.plan_node_id,
        );
    }
    Ok(())
}

#[doc(hidden)]
pub fn acquire_lease(tx: &mut Tx, request: &v1::AcquireLeaseRequest) -> Decision {
    if request.resource_key.is_empty() || request.holder_id.is_empty() || request.slots == 0 {
        return Err(invalid());
    }
    if let Some(why) = holders::holder_refusal(tx, &request.holder_id, request.phase)? {
        return Err(issue(IssueCode::GateBlocked).with_reason(&why));
    }
    let meta = resource(tx, &request.resource_key)?;
    if request.slots > meta.capacity {
        return Err(invalid());
    }
    if let Some(existing) = tx.rows::<v1::Lease>().values().find(|lease| {
        lease.resource_key == request.resource_key && lease.holder_id == request.holder_id
    }) {
        if is_revoking(existing) {
            return Err(issue(IssueCode::GateBlocked).with_reason(
                "this holder's lease is being taken back; try again once that is done",
            ));
        }
        return Ok(Accepted::completed(existing.fence, existing.r#ref.clone()));
    }
    let queue_empty = !tx
        .rows::<v1::Waiter>()
        .values()
        .any(|waiter| waiter.resource_key == request.resource_key);
    if queue_empty
        && fits(
            used(tx, &request.resource_key),
            request.slots,
            meta.capacity,
        )
    {
        let lease = grant(
            tx,
            &request.resource_key,
            &request.holder_id,
            request.slots,
            request.phase,
            &request.plan_node_id,
        );
        return Ok(Accepted::completed(lease.fence, lease.r#ref));
    }
    let position = {
        let meta = tx
            .internal()
            .resources
            .entry(request.resource_key.clone())
            .or_default();
        meta.waiter_seq += 1;
        meta.waiter_seq
    };
    let id = tx.next_id("waiter");
    let waiter = v1::Waiter {
        r#ref: Some(tx.make_ref("waiters", &id, 1)),
        environment_id: tx.env.to_owned(),
        resource_key: request.resource_key.clone(),
        slots: request.slots,
        holder_id: request.holder_id.clone(),
        position,
        queued_at: Some(ts(tx.now)),
        phase: request.phase,
        plan_node_id: request.plan_node_id.clone(),
    };
    let result = waiter.r#ref.clone();
    tx.put(waiter);
    let mission_id = tx
        .internal_ref()
        .nodes
        .get(&request.plan_node_id)
        .map(|meta| meta.mission_id.clone())
        .unwrap_or_default();
    crate::telemetry::record_guardrail(
        tx,
        &GuardrailEvent {
            kind: GuardrailKind::ExclusiveResourceQueued,
            mission_id,
            plan_node_id: (!request.plan_node_id.is_empty()).then(|| request.plan_node_id.clone()),
            detail: Some(request.resource_key.clone()),
        },
    )?;
    Ok(Accepted::intent(0, result))
}

/// The live lease at exactly `fence`; a moved fence is a `REVISION_CONFLICT` carrying the current one.
pub(crate) fn fenced_lease(
    tx: &Tx,
    lease_id: &str,
    fence: u64,
) -> Result<v1::Lease, crate::error::Rejection> {
    let lease = tx
        .get::<v1::Lease>(lease_id)
        .cloned()
        .ok_or_else(not_found)?;
    if lease.fence != fence {
        return Err(revision_conflict(lease.fence));
    }
    Ok(lease)
}

/// Removes a lease and promotes the waiters its capacity was blocking.
pub(crate) fn drop_lease(tx: &mut Tx, lease: &v1::Lease) -> Result<(), crate::error::Rejection> {
    tx.remove::<v1::Lease>(&ref_id(&lease.r#ref));
    promote_waiters(tx, &lease.resource_key)
}

/// Gives an active lease back: nothing new joins its scope, and what runs there goes on.
fn give_back(tx: &mut Tx, lease: &v1::Lease) -> Result<(), crate::error::Rejection> {
    cgroup::withdraw(tx, &ref_id(&lease.r#ref), &lease.holder_id);
    drop_lease(tx, lease)
}

#[doc(hidden)]
pub fn release_lease(tx: &mut Tx, request: &v1::ReleaseLeaseRequest) -> Decision {
    let lease = fenced_lease(tx, &request.lease_id, request.fence)?;
    if is_revoking(&lease) {
        return Err(issue(IssueCode::GateBlocked));
    }
    give_back(tx, &lease)?;
    Ok(Accepted::completed(lease.fence, lease.r#ref))
}

#[doc(hidden)]
pub fn cancel_wait(tx: &mut Tx, request: &v1::CancelWaitRequest) -> Decision {
    let waiter = tx
        .remove::<v1::Waiter>(&request.waiter_id)
        .ok_or_else(not_found)?;
    promote_waiters(tx, &waiter.resource_key)?;
    Ok(Accepted::completed(waiter.position, waiter.r#ref))
}

/// Two-phase revocation: REVOKING + fence bump + scope Withdrawn + observation intent, never promotion. Only the
/// worker's proven scope removal or the Owner's `confirm_quiesced` (D-11) releases.
#[doc(hidden)]
pub fn force_release(tx: &mut Tx, request: &v1::ForceReleaseRequest) -> Decision {
    let confirmation = request.confirmation_ref.clone().ok_or_else(invalid)?;
    if confirmation.id.is_empty() {
        return Err(invalid());
    }
    let lease = fenced_lease(tx, &request.lease_id, request.fence)?;
    // The Owner confirmed this lane as shown: another holder's processes must not be killed in its place.
    if confirmation.kind == "plan_nodes" {
        let current = tx
            .get::<v1::PlanNode>(&lease.holder_id)
            .map(|node| node.structural_revision);
        if confirmation.id != lease.holder_id || current != Some(confirmation.revision) {
            return Err(revision_conflict(current.unwrap_or(0)));
        }
    }
    if request.confirm_quiesced {
        let attested = if revocation::confirm_quiesced(tx, &lease)? {
            // The receipt has no free-text field: the result ref names the degraded attestation.
            Some(tx.make_ref(
                revocation::DEGRADED_UNREADABLE_ROSTER,
                &request.lease_id,
                lease.fence,
            ))
        } else {
            lease.r#ref
        };
        return Ok(Accepted::completed(lease.fence, attested));
    }
    if is_revoking(&lease) {
        revocation::rearm_revocation(tx, &lease)?;
        return Ok(Accepted::intent(lease.fence, lease.r#ref));
    }
    revocation::begin_revocation(tx, &request.lease_id, "the owner released it")?;
    let revoking = tx
        .get::<v1::Lease>(&request.lease_id)
        .ok_or_else(not_found)?;
    Ok(Accepted::intent(revoking.fence, revoking.r#ref.clone()))
}

/// The agents a lease holder binds: the holder agent itself, and the owner agent of a holder lane.
pub(crate) fn holder_agents(state: &DaemonState, holder_id: &str) -> Vec<String> {
    let owner = state
        .get::<v1::PlanNode>(holder_id)
        .map(|node| node.owner.clone())
        .filter(|owner| !owner.is_empty());
    std::iter::once(holder_id.to_owned()).chain(owner).collect()
}

/// Every process bound to a lease holder: the holder agent's own, or the owner agent's of a holder lane.
#[doc(hidden)]
pub fn holder_processes(state: &DaemonState, holder_id: &str) -> Vec<v1::OwnedProcess> {
    let agents = holder_agents(state, holder_id);
    state
        .rows::<v1::OwnedProcess>()
        .values()
        .filter(|process| agents.contains(&process.agent_id))
        .cloned()
        .collect()
}

/// The holder lane's `structural_revision`: an owner edit moves it, `AdoptAgent` does not; 0 for an agent holder.
#[doc(hidden)]
pub fn ownership_revision(state: &DaemonState, holder_id: &str) -> u64 {
    state
        .get::<v1::PlanNode>(holder_id)
        .map_or(0, |node| node.structural_revision)
}

/// True while `holder_id` holds a REVOKING lease, directly or as owner of the holder lane: it may start
/// no new process. Launch paths that write `processes` outside `register_process` must check this.
pub fn admission_fenced(state: &DaemonState, holder_id: &str) -> bool {
    state.rows::<v1::Lease>().values().any(|lease| {
        is_revoking(lease)
            && (lease.holder_id == holder_id
                || state
                    .get::<v1::PlanNode>(&lease.holder_id)
                    .is_some_and(|node| node.owner == holder_id))
    })
}

#[doc(hidden)]
pub fn register_process(
    tx: &mut Tx,
    process: v1::OwnedProcess,
) -> Result<(), crate::error::Rejection> {
    if process.start_identity.is_empty() || ref_id(&process.r#ref).is_empty() {
        return Err(invalid());
    }
    if admission_fenced(tx.state(), &process.agent_id) {
        return Err(issue(IssueCode::GateBlocked));
    }
    tx.put(process);
    Ok(())
}

/// `DeclareResource` (OwnerOnly): upserts `ResourceMeta.capacity`; raised capacity promotes waiters.
pub fn declare_resource(tx: &mut Tx, request: &v1::DeclareResourceRequest) -> Decision {
    if request.resource_key.trim().is_empty() || request.capacity == 0 {
        return Err(invalid());
    }
    let revision = {
        let meta = tx
            .internal()
            .resources
            .entry(request.resource_key.clone())
            .or_default();
        meta.capacity = request.capacity;
        meta.fence
    };
    promote_waiters(tx, &request.resource_key)?;
    Ok(Accepted::completed(
        revision,
        Some(tx.make_ref("resources", &request.resource_key, revision)),
    ))
}

/// Records the kill intent only for a verified handle with a matching start identity; after commit the
/// effect worker SIGKILLs exactly that identity through its pidfd until it is proven gone.
#[doc(hidden)]
pub fn kill_process(tx: &mut Tx, request: &v1::KillProcessRequest) -> Decision {
    let process_ref = request.process_ref.clone().ok_or_else(invalid)?;
    let process = tx
        .get::<v1::OwnedProcess>(&process_ref.id)
        .cloned()
        .ok_or_else(not_found)?;
    if process.environment_id != tx.env {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    if required(Some(&request.start_identity))? != process.start_identity {
        return Err(issue(IssueCode::GateBlocked));
    }
    let command = command_id(tx);
    revocation::enqueue(tx, &revocation::Fence::kill(&process, &command));
    Ok(Accepted::intent(1, process.r#ref))
}

/// Exactly the receipt-replay scope (actor, device, environment, request id): only a replay, which receipt dedup
/// answers before decide, can share it.
fn command_id(tx: &Tx) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    for part in [
        tx.actor,
        tx.device,
        tx.env,
        tx.request_id.unwrap_or_default(),
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hex::encode(&hasher.finalize()[..16])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// A task still holds the pid with the captured start identity (a zombie included).
    Alive,
    /// No task holds the pid any more: the whole process exited and was reaped.
    Exited,
    /// The PID now names a different process than the captured start identity.
    Reused,
    /// The host could not prove either way (unreadable or malformed `/proc`, no procfs); never treat as exit.
    Unknown,
}

/// Captured process identity seam; only verified handles may be quiesced or reaped.
pub trait ProcessHost: Send + Sync {
    fn inspect(&self, pid: u32, start_identity: &str) -> Liveness;

    /// What a live, identity-verified process shows of its tree; `None` when unreadable.
    fn topology(&self, _pid: u32, _start_identity: &str) -> Option<Topology> {
        None
    }

    /// The PID-namespace init of the sandbox a registered process started; `None` when it cannot be proven.
    fn sandbox_init(&self, _pid: u32, _start_identity: &str) -> Option<(u32, String)> {
        None
    }

    /// The process-effects worker has drained and now waits only for a commit notification: no pass is queued and
    /// no retry is armed. A synchronisation point for test hosts.
    fn worker_idle(&self) {}
}

/// An indication only, never a proof: a fork after the read is invisible (group quiescence is hook H7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Topology {
    pub leads_group: bool,
    pub has_children: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalOutcome {
    Signaled,
    /// The pid is gone or now names a different process; nothing was signalled.
    NotRunning,
    /// Identity could not be proven or the signal failed; nothing is known to have been signalled.
    Failed(String),
}

/// Signals exactly `(pid, start_identity)`: pidfd first, identity verified after, `pidfd_send_signal`; never a PGID.
#[cfg(target_os = "linux")]
pub fn signal_verified(
    pid: u32,
    start_identity: &str,
    signal: rustix::process::Signal,
) -> SignalOutcome {
    use rustix::io::Errno;
    use rustix::process::{Pid, PidfdFlags, pidfd_open, pidfd_send_signal};

    let Some(typed) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return SignalOutcome::Failed(format!("invalid pid {pid}"));
    };
    let pidfd = match pidfd_open(typed, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(Errno::SRCH) => return SignalOutcome::NotRunning,
        Err(err) => return SignalOutcome::Failed(format!("pidfd_open({pid}): {err}")),
    };
    match ProcfsHost.inspect(pid, start_identity) {
        Liveness::Alive => {}
        Liveness::Exited | Liveness::Reused => return SignalOutcome::NotRunning,
        Liveness::Unknown => {
            return SignalOutcome::Failed(format!("identity of pid {pid} unknown"));
        }
    }
    match pidfd_send_signal(&pidfd, signal) {
        Ok(()) => SignalOutcome::Signaled,
        Err(Errno::SRCH) => SignalOutcome::NotRunning,
        Err(err) => SignalOutcome::Failed(format!("pidfd_send_signal({pid}): {err}")),
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn signal_verified(
    _pid: u32,
    _start_identity: &str,
    _signal: rustix::process::Signal,
) -> SignalOutcome {
    SignalOutcome::Failed("identity-bound signalling needs Linux pidfds".to_owned())
}

/// Linux `/proc` identity `procfs:<boot_id>:<start ticks>`; ticks (field 22 of `/proc/<pid>/stat`) alone repeat across reboots.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcfsHost;

const PROCFS_IDENTITY_PREFIX: &str = "procfs:";

impl ProcfsHost {
    pub fn start_identity(pid: u32) -> Option<String> {
        Self::stat(pid).map(|(identity, _)| identity)
    }

    /// The pid's identity and its `/proc/<pid>/stat` fields after `comm` (index 0 is field 3).
    #[cfg(target_os = "linux")]
    fn stat(pid: u32) -> Option<(String, Vec<String>)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields: Vec<String> = stat
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let identity = format!(
            "{PROCFS_IDENTITY_PREFIX}{}:{}",
            Self::boot_id()?,
            fields.get(19)?
        );
        Some((identity, fields))
    }

    #[cfg(not(target_os = "linux"))]
    fn stat(_pid: u32) -> Option<(String, Vec<String>)> {
        None
    }

    /// This boot's `/proc/sys/kernel/random/boot_id`.
    #[cfg(target_os = "linux")]
    pub fn boot_id() -> Option<String> {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(id.trim().to_owned()).filter(|id| !id.is_empty())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn boot_id() -> Option<String> {
        None
    }

    /// The boot a recorded identity was captured on; `None` for legacy tick-only or foreign identities.
    fn recorded_boot(start_identity: &str) -> Option<&str> {
        let (boot, ticks) = start_identity
            .strip_prefix(PROCFS_IDENTITY_PREFIX)?
            .split_once(':')?;
        (!boot.is_empty() && !ticks.is_empty()).then_some(boot)
    }
}

impl ProcfsHost {
    /// Only `ESRCH` from `pidfd_open` proves no task holds the pid; every other answer is unproven.
    #[cfg(target_os = "linux")]
    fn pid_absent(pid: u32) -> bool {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
            return false;
        };
        matches!(
            pidfd_open(pid, PidfdFlags::empty()),
            Err(rustix::io::Errno::SRCH)
        )
    }

    #[cfg(not(target_os = "linux"))]
    fn pid_absent(_pid: u32) -> bool {
        false
    }

    fn classify(found: Option<String>, start_identity: &str, pid_absent: bool) -> Liveness {
        match found {
            Some(found) if found == start_identity => Liveness::Alive,
            Some(_) => Liveness::Reused,
            None if pid_absent => Liveness::Exited,
            None => Liveness::Unknown,
        }
    }
}

impl ProcessHost for ProcfsHost {
    fn inspect(&self, pid: u32, start_identity: &str) -> Liveness {
        let Some(recorded_boot) = Self::recorded_boot(start_identity) else {
            return Liveness::Unknown;
        };
        match Self::boot_id() {
            Some(boot) if boot != recorded_boot => return Liveness::Exited,
            Some(_) => {}
            None => return Liveness::Unknown,
        }
        let found = Self::start_identity(pid);
        let absent = found.is_none() && Self::pid_absent(pid);
        Self::classify(found, start_identity, absent)
    }

    fn sandbox_init(&self, pid: u32, start_identity: &str) -> Option<(u32, String)> {
        session_proof::sandbox_init(pid, start_identity)
    }

    #[cfg(target_os = "linux")]
    fn topology(&self, pid: u32, start_identity: &str) -> Option<Topology> {
        let (identity, fields) = Self::stat(pid)?;
        if identity != start_identity {
            return None;
        }
        let leads_group = fields.get(2)?.parse::<u32>().ok()? == pid;
        let mut has_children = false;
        for task in std::fs::read_dir(format!("/proc/{pid}/task")).ok()? {
            let children = std::fs::read_to_string(task.ok()?.path().join("children")).ok()?;
            has_children |= !children.trim().is_empty();
        }
        Some(Topology {
            leads_group,
            has_children,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn topology(&self, _pid: u32, _start_identity: &str) -> Option<Topology> {
        None
    }
}

#[cfg(test)]
mod force_release_tests;
#[cfg(test)]
mod lane_adopted_tests;

#[cfg(test)]
mod liveness_tests {
    use super::*;

    #[test]
    fn admission_is_fenced_only_while_the_holder_or_its_lane_has_a_revoking_lease() {
        let mut state = DaemonState::default();
        state.tables.plan_nodes.insert(
            "lane-x".into(),
            v1::PlanNode {
                id: "lane-x".into(),
                owner: "agent-owner".into(),
                ..Default::default()
            },
        );
        let lease = |id: &str, holder: &str, revoking: bool| v1::Lease {
            r#ref: Some(v1::Ref {
                id: id.into(),
                ..Default::default()
            }),
            holder_id: holder.into(),
            state: Some(if revoking {
                v1::LeaseState::Revoking
            } else {
                v1::LeaseState::Active
            } as i32),
            ..Default::default()
        };
        state
            .tables
            .leases
            .insert("l-agent".into(), lease("l-agent", "agent-direct", false));
        state
            .tables
            .leases
            .insert("l-lane".into(), lease("l-lane", "lane-x", false));
        for holder in ["agent-direct", "agent-owner", "lane-x", "agent-other"] {
            assert!(!admission_fenced(&state, holder), "{holder}: active leases");
        }
        state
            .tables
            .leases
            .insert("l-agent".into(), lease("l-agent", "agent-direct", true));
        state
            .tables
            .leases
            .insert("l-lane".into(), lease("l-lane", "lane-x", true));
        for holder in ["agent-direct", "agent-owner", "lane-x"] {
            assert!(admission_fenced(&state, holder), "{holder}: revoking");
        }
        assert!(!admission_fenced(&state, "agent-other"));
    }

    #[test]
    fn unreadable_identity_of_a_present_pid_is_unknown_not_exited() {
        assert_eq!(
            ProcfsHost::classify(None, "procfs:1", false),
            Liveness::Unknown
        );
        assert_eq!(
            ProcfsHost::classify(None, "procfs:1", true),
            Liveness::Exited
        );
        assert_eq!(
            ProcfsHost::classify(Some("procfs:2".into()), "procfs:1", false),
            Liveness::Reused
        );
    }

    /// The main thread exits (a `Z` leader in `/proc/<pid>/stat`) while another thread keeps the process alive.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_leader_with_live_threads_is_alive_until_the_whole_process_is_reaped() {
        use std::os::unix::process::ExitStatusExt;

        let script = "import threading, time, ctypes\n\
                      threading.Thread(target=time.sleep, args=(30,)).start()\n\
                      ctypes.CDLL(None).pthread_exit(None)";
        let mut child = match std::process::Command::new("python3")
            .args(["-c", script])
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                akort_daemon_kernel::test_support::without_rig(format!(
                    "python3 unavailable: {error}"
                ));
                return;
            }
        };
        let pid = child.id();
        let identity = ProcfsHost::start_identity(pid).expect("identity");
        let zombie_leader = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| Some(stat.rsplit_once(')')?.1.split_whitespace().next()? == "Z"))
                .unwrap_or(false)
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !zombie_leader() {
            assert!(
                std::time::Instant::now() < deadline,
                "leader never became a zombie"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let tasks = std::fs::read_dir(format!("/proc/{pid}/task"))
            .expect("task dir")
            .count();
        assert!(
            tasks >= 2,
            "a live thread outlives the leader: {tasks} task(s)"
        );
        assert_eq!(ProcfsHost.inspect(pid, &identity), Liveness::Alive);

        assert_eq!(
            signal_verified(pid, &identity, rustix::process::Signal::KILL),
            SignalOutcome::Signaled
        );
        let status = child.wait().expect("reap");
        assert_eq!(status.signal(), Some(9), "{status:?}");
        assert_eq!(ProcfsHost.inspect(pid, &identity), Liveness::Exited);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_pid_with_a_malformed_identity_is_never_reported_exited() {
        let pid = std::process::id();
        let found = ProcfsHost::start_identity(pid).expect("own identity");
        assert_eq!(ProcfsHost.inspect(pid, &found), Liveness::Alive);
        assert!(!ProcfsHost::pid_absent(pid));
        assert_eq!(
            ProcfsHost::classify(None, &found, ProcfsHost::pid_absent(pid)),
            Liveness::Unknown
        );
    }

    /// Own pid's identity rewritten with another boot id or without one.
    #[cfg(target_os = "linux")]
    fn own_identity_variants() -> (u32, String, String, String) {
        let pid = std::process::id();
        let found = ProcfsHost::start_identity(pid).expect("own identity");
        let ticks = found
            .rsplit_once(':')
            .expect("boot-bound identity")
            .1
            .to_owned();
        let other_boot =
            format!("{PROCFS_IDENTITY_PREFIX}00000000-0000-0000-0000-000000000000:{ticks}");
        let legacy = format!("{PROCFS_IDENTITY_PREFIX}{ticks}");
        (pid, found, other_boot, legacy)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn identity_is_bound_to_the_boot_it_was_captured_on() {
        let (pid, found, other_boot, legacy) = own_identity_variants();
        assert_eq!(
            ProcfsHost::recorded_boot(&found),
            ProcfsHost::boot_id().as_deref()
        );
        assert_eq!(
            ProcfsHost.inspect(pid, &found),
            Liveness::Alive,
            "same boot, same start"
        );
        assert_eq!(
            ProcfsHost.inspect(pid, &other_boot),
            Liveness::Exited,
            "a process recorded on another boot cannot exist now, even if pid and ticks match"
        );
        assert_eq!(
            ProcfsHost.inspect(pid, &legacy),
            Liveness::Unknown,
            "a tick-only identity proves nothing"
        );
        let other_ticks = format!("{}:0", found.rsplit_once(':').unwrap().0);
        assert_eq!(ProcfsHost.inspect(pid, &other_ticks), Liveness::Reused);
    }
}
