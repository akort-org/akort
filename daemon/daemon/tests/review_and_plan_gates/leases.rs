use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_daemon::AkortDaemon;
use akort_daemon::fixture::ids;
use akort_daemon::process::revocation::{
    DrainReport, ProcessSignaler, drain_process_effects, spawn_process_effects_worker,
};
use akort_daemon::process::{Liveness, ProcessHost, SignalOutcome, Topology, require_phase_lease};
use akort_daemon::v1;
use akort_daemon::v1::IssueCode;

use super::common::*;

const RIG: &str = "rig";

#[derive(Clone)]
struct Entry {
    identity: String,
    unknown: bool,
}

/// A point in the worker's interaction with the host where a script may change the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Inspect(u32),
    Signal(u32),
    /// The worker drained and waits for a notification only.
    Idle,
}

type Script = Box<dyn FnMut(Event, &mut BTreeMap<u32, Entry>) + Send>;

/// A scripted, identity-aware process table: the pid's *current* occupant decides liveness and who a signal
/// reaches, and a script may change the table at any inspect or signal.
#[derive(Default)]
struct Table {
    procs: Mutex<BTreeMap<u32, Entry>>,
    killed: Mutex<Vec<(u32, String)>>,
    refused: Mutex<Vec<(u32, String)>>,
    fail_signals: Mutex<bool>,
    stubborn: Mutex<Vec<u32>>,
    script: Mutex<Option<Script>>,
    wake: Option<tokio::sync::mpsc::UnboundedSender<u32>>,
}

impl Table {
    fn spawn(&self, pid: u32, start: u64) {
        let entry = Entry {
            identity: format!("procfs:{start}"),
            unknown: false,
        };
        self.procs.lock().unwrap().insert(pid, entry);
    }

    fn mark_unknown(&self, pid: u32) {
        self.procs.lock().unwrap().get_mut(&pid).unwrap().unknown = true;
    }

    fn script(&self, script: impl FnMut(Event, &mut BTreeMap<u32, Entry>) + Send + 'static) {
        *self.script.lock().unwrap() = Some(Box::new(script));
    }

    fn run_script(&self, event: Event, procs: &mut BTreeMap<u32, Entry>) {
        if let Some(script) = self.script.lock().unwrap().as_mut() {
            script(event, procs);
        }
    }

    fn alive(&self) -> Vec<u32> {
        self.procs.lock().unwrap().keys().copied().collect()
    }

    fn killed(&self) -> Vec<u32> {
        self.killed
            .lock()
            .unwrap()
            .iter()
            .map(|(pid, _)| *pid)
            .collect()
    }
}

impl ProcessHost for Table {
    fn inspect(&self, pid: u32, start_identity: &str) -> Liveness {
        let mut procs = self.procs.lock().unwrap();
        self.run_script(Event::Inspect(pid), &mut procs);
        match procs.get(&pid) {
            None => Liveness::Exited,
            Some(entry) if entry.unknown => Liveness::Unknown,
            Some(entry) if entry.identity == start_identity => Liveness::Alive,
            Some(_) => Liveness::Reused,
        }
    }

    /// Every live process is a lone non-leader without children: the shape the old automatic release trusted.
    fn topology(&self, pid: u32, start_identity: &str) -> Option<Topology> {
        let procs = self.procs.lock().unwrap();
        procs
            .get(&pid)
            .filter(|entry| entry.identity == start_identity)
            .map(|_| Topology {
                leads_group: false,
                has_children: false,
            })
    }

    fn worker_idle(&self) {
        let mut procs = self.procs.lock().unwrap();
        self.run_script(Event::Idle, &mut procs);
    }
}

impl ProcessSignaler for Table {
    fn kill(&self, pid: u32, start_identity: &str) -> SignalOutcome {
        let mut procs = self.procs.lock().unwrap();
        self.run_script(Event::Signal(pid), &mut procs);
        if *self.fail_signals.lock().unwrap() || self.stubborn.lock().unwrap().contains(&pid) {
            return SignalOutcome::Failed("EPERM".into());
        }
        match procs.get(&pid) {
            Some(entry) if entry.unknown => SignalOutcome::Failed("identity unknown".into()),
            Some(entry) if entry.identity == start_identity => {
                procs.remove(&pid);
                self.killed
                    .lock()
                    .unwrap()
                    .push((pid, start_identity.to_owned()));
                if let Some(wake) = &self.wake {
                    let _ = wake.send(pid);
                }
                SignalOutcome::Signaled
            }
            Some(_) => {
                self.refused
                    .lock()
                    .unwrap()
                    .push((pid, start_identity.to_owned()));
                SignalOutcome::NotRunning
            }
            None => SignalOutcome::NotRunning,
        }
    }
}

/// Crashes the worker between claim and settlement.
struct PanicHost;

impl ProcessHost for PanicHost {
    fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
        panic!("worker crashed after claiming");
    }
}

async fn declare(daemon: &AkortDaemon, key: &str, capacity: u32) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::DeclareResourceRequest {
                meta: meta(local(), 0),
                resource_key: key.into(),
                capacity,
            },
        )
        .await
        .expect("declare resource")
}

async fn acquire_slots(
    daemon: &AkortDaemon,
    key: &str,
    holder: &str,
    slots: u32,
    phase: Option<v1::LeasePhase>,
    plan_node_id: &str,
) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::AcquireLeaseRequest {
                meta: meta(local(), 0),
                resource_key: key.into(),
                holder_id: holder.into(),
                slots,
                phase: phase.map(|p| p as i32),
                plan_node_id: plan_node_id.into(),
            },
        )
        .await
        .expect("acquire lease")
}

async fn acquire(
    daemon: &AkortDaemon,
    key: &str,
    holder: &str,
    phase: Option<v1::LeasePhase>,
    plan_node_id: &str,
) -> v1::Receipt {
    acquire_slots(daemon, key, holder, 1, phase, plan_node_id).await
}

async fn force(daemon: &AkortDaemon, lease_id: &str, fence: u64, confirm: bool) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::ForceReleaseRequest {
                meta: meta(local(), 0),
                lease_id: lease_id.into(),
                fence,
                confirmation_ref: Some(v1::Ref {
                    kind: "operator".into(),
                    id: "confirm-1".into(),
                    ..Default::default()
                }),
                confirm_quiesced: confirm,
            },
        )
        .await
        .expect("force release")
}

async fn confirm_blocked(daemon: &AkortDaemon, lease_id: &str, fence: u64, why: &str) {
    let receipt = force(daemon, lease_id, fence, true).await;
    assert_eq!(
        issue(&receipt),
        Some(IssueCode::GateBlocked),
        "{why}: {receipt:?}"
    );
    assert!(revoking(&lease(daemon, lease_id).expect(why)), "{why}");
}

async fn release(daemon: &AkortDaemon, lease_id: &str, fence: u64) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::ReleaseLeaseRequest {
                meta: meta(local(), 0),
                lease_id: lease_id.into(),
                fence,
            },
        )
        .await
        .expect("release lease")
}

fn owned(id: &str, agent: &str, pid: u32, start: u64, env: &str) -> v1::OwnedProcess {
    v1::OwnedProcess {
        r#ref: Some(v1::Ref {
            kind: "processes".into(),
            id: id.into(),
            revision: 1,
            environment_id: env.into(),
        }),
        environment_id: env.into(),
        agent_id: agent.into(),
        pid,
        start_identity: format!("procfs:{start}"),
        command_label: "verify".into(),
        started_at: None,
    }
}

async fn register(daemon: &AkortDaemon, id: &str, agent: &str, pid: u32, start: u64, env: &str) {
    daemon
        .register_process(owned(id, agent, pid, start, env))
        .await
        .expect("register process");
}

async fn kill_request(daemon: &AkortDaemon, id: &str, start: u64) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::KillProcessRequest {
                meta: meta(local(), 0),
                process_ref: Some(v1::Ref {
                    kind: "processes".into(),
                    id: id.into(),
                    revision: 1,
                    environment_id: ids::ENV_LOCAL.into(),
                }),
                start_identity: format!("procfs:{start}"),
            },
        )
        .await
        .expect("kill process")
}

fn lease_ref(receipt: &v1::Receipt) -> (String, u64) {
    assert_eq!(phase(receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    let lease = receipt.result.as_ref().expect("lease ref");
    (lease.id.clone(), receipt.revision)
}

fn lease(daemon: &AkortDaemon, id: &str) -> Option<v1::Lease> {
    daemon.read(|s| s.get::<v1::Lease>(id).cloned())
}

fn holder_lease(daemon: &AkortDaemon, key: &str, holder: &str) -> Option<v1::Lease> {
    daemon.read(|s| {
        s.rows::<v1::Lease>()
            .values()
            .find(|l| l.holder_id == holder && l.resource_key == key)
            .cloned()
    })
}

fn waiters(daemon: &AkortDaemon) -> usize {
    daemon.read(|s| {
        s.rows::<v1::Waiter>()
            .values()
            .filter(|w| w.resource_key == RIG)
            .count()
    })
}

fn ledger_conn(daemon: &AkortDaemon) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger")
}

fn outbox_state(daemon: &AkortDaemon, key: &str) -> Option<String> {
    ledger_conn(daemon)
        .query_row(
            "SELECT state FROM outbox WHERE intent_key = ?1",
            [key],
            |row| row.get(0),
        )
        .ok()
}

fn ledger(daemon: &AkortDaemon, key: &str) -> Option<(String, Option<String>)> {
    ledger_conn(daemon)
        .query_row(
            "SELECT state, outcome FROM effect_ledger WHERE effect_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
}

fn claim_generation(daemon: &AkortDaemon, key: &str) -> i64 {
    ledger_conn(daemon)
        .query_row(
            "SELECT claim_generation FROM effect_ledger WHERE effect_key = ?1",
            [key],
            |row| row.get(0),
        )
        .expect("ledger row")
}

fn pending_kills(daemon: &AkortDaemon) -> Vec<String> {
    let conn = ledger_conn(daemon);
    let mut stmt = conn
        .prepare("SELECT intent_key FROM outbox WHERE kind = 'kill_process' AND state = 'pending' ORDER BY intent_key")
        .expect("prepare");
    stmt.query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<Vec<String>, _>>()
        .expect("rows")
}

/// `(pid, phase)` of every identity in the roster an intent carries.
fn roster(daemon: &AkortDaemon, key: &str) -> Vec<(u32, String)> {
    let body: Vec<u8> = ledger_conn(daemon)
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            [key],
            |row| row.get(0),
        )
        .expect("intent");
    let fence: serde_json::Value = serde_json::from_slice(&body).expect("roster payload");
    fence["roster"]
        .as_array()
        .expect("roster")
        .iter()
        .map(|member| {
            let phase = &member["phase"];
            let name = phase
                .as_str()
                .map(str::to_owned)
                .or_else(|| phase.as_object()?.keys().next().cloned())
                .expect("phase");
            let pid = member["identity"]["pid"].as_u64().expect("pid");
            (u32::try_from(pid).expect("pid fits"), name)
        })
        .collect()
}

fn payload(daemon: &AkortDaemon, key: &str) -> serde_json::Value {
    let body: Vec<u8> = ledger_conn(daemon)
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            [key],
            |row| row.get(0),
        )
        .expect("intent");
    serde_json::from_slice(&body).expect("payload")
}

fn set_payload(daemon: &AkortDaemon, key: &str, body: &serde_json::Value) {
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1",
            rusqlite::params![key, serde_json::to_vec(body).expect("encode")],
        )
        .expect("rewrite payload");
}

async fn add_lane(daemon: &AkortDaemon, id: &str, owner: &str) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: id.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: owner.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add lane");
}

async fn set_owner(daemon: &AkortDaemon, lane: &str, owner_id: &str) {
    let edit = daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node(lane), node_revision(daemon, lane)),
                patch_ref: Some(v1::Ref {
                    kind: "owner".into(),
                    id: owner_id.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("edit owner");
    assert_accepted(&edit);
}

/// The effect key of the latest kill accepted for `process_ref`.
fn kill_key(daemon: &AkortDaemon, process_ref: &str) -> String {
    ledger_conn(daemon)
        .query_row(
            "SELECT intent_key FROM outbox WHERE kind = 'kill_process' AND target_id = ?1
             ORDER BY created_cursor DESC LIMIT 1",
            [process_ref],
            |row| row.get(0),
        )
        .expect("kill intent")
}

fn raw_payload(daemon: &AkortDaemon, key: &str) -> Vec<u8> {
    ledger_conn(daemon)
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            [key],
            |row| row.get(0),
        )
        .expect("intent")
}

fn insert_intent(daemon: &AkortDaemon, key: &str, kind: &str, target: (&str, &str), body: &[u8]) {
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0)",
            rusqlite::params![key, kind, target.0, target.1, body],
        )
        .expect("queue a legacy intent");
}

fn revoking(lease: &v1::Lease) -> bool {
    lease.revoking && lease.state == Some(v1::LeaseState::Revoking as i32)
}

/// `holder` holds `rig` (capacity 1) with a queued VERIFY waiter, then is forced REVOKING.
async fn forced_rig(daemon: &AkortDaemon, holder: &str) -> (String, u64) {
    assert_accepted(&declare(daemon, RIG, 1).await);
    let (lease_id, fence) = lease_ref(&acquire(daemon, RIG, holder, None, "").await);
    let queued = acquire(
        daemon,
        RIG,
        "agent-rev-next",
        Some(v1::LeasePhase::Verify),
        ids::NODE_MOBILE_BUNDLE,
    )
    .await;
    assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted, "{queued:?}");
    let forced = force(daemon, &lease_id, fence, false).await;
    assert_eq!(phase(&forced), v1::ReceiptPhase::Accepted, "{forced:?}");
    assert!(forced.revision > fence);
    (lease_id, forced.revision)
}

async fn drain(daemon: &AkortDaemon, table: &Table, retries: bool) -> DrainReport {
    drain_process_effects(daemon, table, table, retries)
        .await
        .expect("drain process effects")
}

fn assert_promoted(daemon: &AkortDaemon) {
    let promoted = holder_lease(daemon, RIG, "agent-rev-next").expect("waiter promoted");
    assert_eq!(promoted.phase, Some(v1::LeasePhase::Verify as i32));
    assert_eq!(promoted.plan_node_id, ids::NODE_MOBILE_BUNDLE);
}

#[tokio::test]
async fn build_is_optional_and_verify_gate_require_an_active_matching_lease() {
    let dir = TestDir::new("lease-phase");
    let daemon = open_seeded(&dir, clock());
    let node = ids::NODE_MOBILE_BUNDLE;
    let env = ids::ENV_LOCAL;
    let check = |phase| daemon.read(|s| require_phase_lease(s, env, node, phase));
    assert_rejected(
        &declare(&daemon, "ios-01", 0).await,
        IssueCode::InvalidArgument,
    );
    assert_accepted(&declare(&daemon, "ios-01", 1).await);

    assert!(check(v1::LeasePhase::Build).is_ok(), "BUILD needs no lease");
    let unbound = daemon
        .read(|s| require_phase_lease(s, env, ids::NODE_LOCATION_STREAM, v1::LeasePhase::Verify));
    assert!(
        unbound.is_ok(),
        "a node without an exclusive_resource needs no lease"
    );
    let blocked = check(v1::LeasePhase::Verify).expect_err("VERIFY without a lease");
    assert_eq!(blocked.code(), Some(IssueCode::GateBlocked));
    assert_eq!(
        blocked.issue().blockers.as_ref().map(|b| b.kind.as_str()),
        Some("exclusive_resource_lease_required")
    );

    let build = acquire(
        &daemon,
        "ios-01",
        "agent-rev-a",
        Some(v1::LeasePhase::Build),
        node,
    )
    .await;
    let (build_id, build_fence) = lease_ref(&build);
    assert!(
        check(v1::LeasePhase::Verify).is_err(),
        "a BUILD lease does not cover VERIFY"
    );
    assert_accepted(&release(&daemon, &build_id, build_fence).await);

    let verify = acquire(
        &daemon,
        "ios-01",
        "agent-rev-a",
        Some(v1::LeasePhase::Verify),
        node,
    )
    .await;
    let (verify_id, verify_fence) = lease_ref(&verify);
    assert!(check(v1::LeasePhase::Verify).is_ok());
    assert!(check(v1::LeasePhase::Gate).is_err(), "phase must match");
    let gate = acquire(
        &daemon,
        "ios-01",
        "agent-rev-b",
        Some(v1::LeasePhase::Gate),
        node,
    )
    .await;
    assert_eq!(
        phase(&gate),
        v1::ReceiptPhase::Accepted,
        "queued behind capacity 1"
    );

    assert_eq!(
        phase(&force(&daemon, &verify_id, verify_fence, false).await),
        v1::ReceiptPhase::Accepted
    );
    assert!(
        check(v1::LeasePhase::Verify).is_err(),
        "a REVOKING lease is not active"
    );

    assert_accepted(&declare(&daemon, "ios-01", 3).await);
    let promoted =
        holder_lease(&daemon, "ios-01", "agent-rev-b").expect("raised capacity promotes");
    assert_eq!(promoted.phase, Some(v1::LeasePhase::Gate as i32));
    assert!(check(v1::LeasePhase::Gate).is_ok());
    shutdown(daemon);
}

#[tokio::test]
async fn capacity_arithmetic_never_overflows_in_acquire_or_promotion() {
    let dir = TestDir::new("lease-overflow");
    let daemon = open_seeded(&dir, clock());
    assert_accepted(&declare(&daemon, "huge", u32::MAX).await);
    let (full_id, full_fence) =
        lease_ref(&acquire_slots(&daemon, "huge", "agent-rev-a", u32::MAX, None, "").await);
    let queued = acquire(&daemon, "huge", "agent-rev-b", None, "").await;
    assert_eq!(
        phase(&queued),
        v1::ReceiptPhase::Accepted,
        "no room left: queue"
    );
    assert_accepted(&declare(&daemon, "huge", u32::MAX).await);
    assert!(holder_lease(&daemon, "huge", "agent-rev-b").is_none());
    assert_accepted(&release(&daemon, &full_id, full_fence).await);
    assert!(holder_lease(&daemon, "huge", "agent-rev-b").is_some());
    shutdown(daemon);
}

#[tokio::test]
async fn force_release_fences_revoking_without_promotion_and_fences_new_work() {
    let dir = TestDir::new("lease-revoking");
    let daemon = open_seeded(&dir, clock());
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;

    let held = lease(&daemon, &lease_id).expect("lease still occupies capacity");
    assert!(revoking(&held));
    assert_eq!(held.fence, fence);
    assert!(
        holder_lease(&daemon, RIG, "agent-rev-next").is_none(),
        "no promotion at force time"
    );
    assert_eq!(waiters(&daemon), 1);
    assert_eq!(
        outbox_state(&daemon, &format!("lease_revocation:{lease_id}:{fence}")).as_deref(),
        Some("pending")
    );

    assert_rejected(
        &release(&daemon, &lease_id, fence).await,
        IssueCode::GateBlocked,
    );
    assert_rejected(
        &release(&daemon, &lease_id, fence - 1).await,
        IssueCode::RevisionConflict,
    );
    assert_rejected(
        &acquire(&daemon, RIG, "agent-rev-a", None, "").await,
        IssueCode::GateBlocked,
    );
    let other = acquire(&daemon, RIG, "agent-rev-other", None, "").await;
    assert_eq!(
        phase(&other),
        v1::ReceiptPhase::Accepted,
        "other holders queue"
    );
    assert_eq!(waiters(&daemon), 2);
    daemon
        .register_process(owned(
            "proc-late",
            "agent-rev-a",
            900_090,
            90,
            ids::ENV_LOCAL,
        ))
        .await
        .expect_err("a REVOKING holder may not register new work");
    shutdown(daemon);
}

#[tokio::test]
async fn every_lease_bound_process_must_quiesce_before_promotion() {
    let dir = TestDir::new("lease-all-processes");
    let daemon = open_seeded(&dir, clock());
    let table = Table::default();
    table.spawn(900_001, 10);
    register(
        &daemon,
        "proc-old",
        "agent-rev-a",
        900_001,
        10,
        ids::ENV_LOCAL,
    )
    .await;
    register(
        &daemon,
        "proc-new",
        "agent-rev-a",
        900_002,
        20,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;

    let report = drain(&daemon, &table, false).await;
    assert_eq!(
        report.retries_pending, 1,
        "the older process was signalled and awaits its re-check"
    );
    assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));
    assert!(holder_lease(&daemon, RIG, "agent-rev-next").is_none());
    assert_eq!(table.killed(), vec![900_001]);
    assert!(
        pending_kills(&daemon).is_empty(),
        "one kill path: no side intents"
    );
    assert_eq!(
        (
            outbox_state(&daemon, &format!("lease_revocation:{lease_id}:{fence}")),
            ledger(&daemon, &format!("lease_revocation:{lease_id}:{fence}")),
        ),
        (Some("pending".into()), Some(("claimed".into(), None))),
        "retried in place: one row per fence"
    );
    assert_eq!(
        roster(&daemon, &format!("lease_revocation:{lease_id}:{fence}")),
        vec![(900_002, "Exited".into()), (900_001, "Alive".into())]
    );

    let report = drain(&daemon, &table, true).await;
    assert_eq!(report.retries_pending, 0);
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("several identities await the Owner")
    ));
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    assert_eq!(
        ledger(&daemon, &format!("lease_revocation:{lease_id}:{fence}")),
        Some(("settled".into(), Some("operator_quiesced".into())))
    );
    shutdown(daemon);
}

async fn force_as(
    daemon: &AkortDaemon,
    actor: &akort_daemon::Actor,
    lease_id: &str,
    fence: u64,
) -> tonic::Status {
    daemon
        .submit(
            actor,
            v1::ForceReleaseRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(local()),
                    expected_revision: 0,
                    device_id: actor.device.clone(),
                }),
                lease_id: lease_id.into(),
                fence,
                confirmation_ref: Some(v1::Ref {
                    kind: "operator".into(),
                    id: "confirm-1".into(),
                    ..Default::default()
                }),
                confirm_quiesced: true,
            },
        )
        .await
        .expect_err("only the owner may confirm quiescence")
}

#[tokio::test]
async fn only_the_owner_may_release_an_orphaned_fence() {
    let dir = TestDir::new("lease-orphan-owner");
    let daemon = open_seeded(&dir, clock());
    register(
        &daemon,
        "proc-gone",
        "agent-rev-a",
        900_700,
        100,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let table = Table::default();
    table.spawn(900_701, 300);
    drain(&daemon, &table, true).await;

    let device = akort_daemon::Actor::device("principal-owner", ids::DEVICE_PHONE);
    let denied = force_as(&daemon, &device, &lease_id, fence).await;
    assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{denied}");
    assert!(
        denied
            .message()
            .contains("owner-only command ForceReleaseRequest"),
        "{denied}"
    );

    let worker = ids::AGENT_MAP_VIEW;
    let (role, epoch, pin) = daemon.read(|s| {
        (
            s.get::<v1::Agent>(worker)
                .expect("fixture agent")
                .role_key
                .clone(),
            s.internal.missions[ids::MISSION_LIVE].owner_epoch,
            s.tables.pins.get(worker).map_or(0, |p| p.generation),
        )
    });
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked) VALUES ('tok-rev', ?1, ?2, ?3, ?4, ?5, 'digest', 0)",
            rusqlite::params![worker, role, ids::MISSION_LIVE, epoch as i64, pin as i64],
        )
        .expect("seed agent token");
    let agent = akort_daemon::Actor::agent(
        "tok-rev",
        worker,
        role.as_str(),
        ids::MISSION_LIVE,
        epoch,
        pin,
    );
    let denied = force_as(&daemon, &agent, &lease_id, fence).await;
    assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{denied}");
    assert!(
        denied
            .message()
            .contains("not authorized for ForceReleaseRequest"),
        "{denied}"
    );
    assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));

    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert!(
        table.killed().is_empty(),
        "nothing in the orphaned group is ever signalled"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn a_reused_pid_is_never_signalled() {
    let dir = TestDir::new("lease-reused");
    let daemon = open_seeded(&dir, clock());
    let table = Table::default();
    table.spawn(900_201, 999);
    table.spawn(900_202, 999);
    register(
        &daemon,
        "proc-kill",
        "agent-rev-z",
        900_201,
        10,
        ids::ENV_LOCAL,
    )
    .await;
    register(
        &daemon,
        "proc-holder",
        "agent-rev-a",
        900_202,
        20,
        ids::ENV_LOCAL,
    )
    .await;

    assert_eq!(
        phase(&kill_request(&daemon, "proc-kill", 10).await),
        v1::ReceiptPhase::Accepted
    );
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    drain(&daemon, &table, true).await;
    assert!(
        table.killed().is_empty(),
        "both pids now name different processes"
    );
    assert_eq!(
        ledger(&daemon, &kill_key(&daemon, "proc-kill")),
        Some(("settled".into(), Some("not_running".into())))
    );
    // Proven gone, yet the worker never releases: the Owner confirms.
    assert!(revoking(&lease(&daemon, &lease_id).expect("parked")));
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn a_direct_kill_retires_after_one_attempt_with_its_real_outcome() {
    let dir = TestDir::new("lease-kill-once");
    let daemon = open_seeded(&dir, clock());
    let table = Table::default();
    let cases = [
        ("proc-ok", 900_301, "signalled"),
        ("proc-fail", 900_302, "failed"),
        ("proc-unknown", 900_303, "unknown"),
        ("proc-gone", 900_304, "not_running"),
    ];
    for (id, pid, _) in cases {
        register(&daemon, id, "agent-rev-z", pid, 30, ids::ENV_LOCAL).await;
        if pid != 900_304 {
            table.spawn(pid, 30);
        }
        assert_eq!(
            phase(&kill_request(&daemon, id, 30).await),
            v1::ReceiptPhase::Accepted
        );
    }
    table.mark_unknown(900_303);
    table.stubborn.lock().unwrap().push(900_302);

    let report = drain(&daemon, &table, false).await;
    assert_eq!((report.processed, report.retries_pending), (4, 0));
    for (id, pid, outcome) in cases {
        let key = kill_key(&daemon, id);
        assert!(
            key.starts_with(&format!("kill:{id}:{pid}:procfs:30#")),
            "{key}"
        );
        assert_eq!(
            ledger(&daemon, &key),
            Some(("settled".into(), Some(outcome.into()))),
            "{id}"
        );
        assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("done"));
    }
    table.stubborn.lock().unwrap().clear();
    assert_eq!(drain(&daemon, &table, true).await.processed, 0, "no retry");
    assert_eq!(table.killed(), vec![900_301]);
    shutdown(daemon);
}

#[tokio::test]
async fn unknown_local_liveness_stays_fenced_without_operator_escape() {
    let dir = TestDir::new("lease-unknown");
    let daemon = open_seeded(&dir, clock());
    let table = Table::default();
    table.spawn(900_003, 3);
    table.mark_unknown(900_003);
    register(
        &daemon,
        "proc-rev-a",
        "agent-rev-a",
        900_003,
        3,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;

    for retries in [true, true] {
        assert_eq!(drain(&daemon, &table, retries).await.retries_pending, 1);
    }
    assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));
    assert!(pending_kills(&daemon).is_empty(), "unknown never kills");
    assert_eq!(
        outbox_state(&daemon, &format!("lease_revocation:{lease_id}:{fence}")).as_deref(),
        Some("pending"),
        "each unknown observation keeps a retry attempt"
    );
    assert_rejected(
        &force(&daemon, &lease_id, fence, true).await,
        IssueCode::GateBlocked,
    );
    assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));
    assert!(holder_lease(&daemon, RIG, "agent-rev-next").is_none());
    shutdown(daemon);
}

#[tokio::test]
async fn no_local_process_waits_for_confirm_quiesced_at_current_fence() {
    for (name, remote) in [("agent-only", false), ("remote", true)] {
        let dir = TestDir::new(&format!("lease-confirm-{name}"));
        let daemon = open_seeded(&dir, clock());
        if remote {
            register(
                &daemon,
                "proc-remote",
                "agent-rev-a",
                900_004,
                4,
                "env-studio",
            )
            .await;
        }
        let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
        let key = format!("lease_revocation:{lease_id}:{fence}");
        let table = Table::default();
        confirm_blocked(
            &daemon,
            &lease_id,
            fence,
            "an empty roster still needs a parked observation",
        )
        .await;

        assert_eq!(drain(&daemon, &table, true).await.retries_pending, 0);
        assert!(
            revoking(&lease(&daemon, &lease_id).expect("awaits the operator")),
            "{name}"
        );
        assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("done"));
        assert_eq!(ledger(&daemon, &key), Some(("claimed".into(), None)));
        let rearmed = force(&daemon, &lease_id, fence, false).await;
        assert_eq!(phase(&rearmed), v1::ReceiptPhase::Accepted, "{rearmed:?}");
        assert_eq!(payload(&daemon, &key)["parked"], serde_json::Value::Null);
        confirm_blocked(
            &daemon,
            &lease_id,
            fence,
            "a rearmed attempt has not parked yet",
        )
        .await;
        drain(&daemon, &table, false).await;
        let mut legacy = payload(&daemon, &key);
        legacy.as_object_mut().expect("payload").remove("parked");
        set_payload(&daemon, &key, &legacy);
        confirm_blocked(
            &daemon,
            &lease_id,
            fence,
            "a legacy roster starts unobserved",
        )
        .await;
        assert_accepted(&force(&daemon, &lease_id, fence, false).await);
        drain(&daemon, &table, false).await;

        assert_rejected(
            &force(&daemon, &lease_id, fence - 1, true).await,
            IssueCode::RevisionConflict,
        );
        assert!(lease(&daemon, &lease_id).is_some());
        assert_accepted(&force(&daemon, &lease_id, fence, true).await);
        assert!(lease(&daemon, &lease_id).is_none());
        assert_promoted(&daemon);
        assert_eq!(
            ledger(&daemon, &key),
            Some(("settled".into(), Some("operator_quiesced".into())))
        );
        shutdown(daemon);
    }
}

#[tokio::test]
async fn confirm_quiesced_rechecks_current_local_registrations() {
    let dir = TestDir::new("lease-confirm-recheck");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "lane-rev", "agent-rev-owner-a").await;
    register(
        &daemon,
        "proc-owner-b",
        "agent-rev-owner-b",
        900_401,
        41,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "lane-rev").await;
    let table = Table::default();
    table.spawn(900_401, 41);
    drain(&daemon, &table, true).await;
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("parked for the operator")
    ));

    set_owner(&daemon, "lane-rev", "agent-rev-owner-b").await;
    assert_rejected(
        &force(&daemon, &lease_id, fence, true).await,
        IssueCode::GateBlocked,
    );
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("a local process is now bound")
    ));

    // The way out: a plain ForceRelease re-arms the parked revocation onto the new roster.
    let rearmed = force(&daemon, &lease_id, fence, false).await;
    assert_eq!(phase(&rearmed), v1::ReceiptPhase::Accepted, "{rearmed:?}");
    drain(&daemon, &table, true).await;
    drain(&daemon, &table, false).await;
    assert_eq!(table.killed(), vec![900_401]);
    drain(&daemon, &table, true).await;
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("proven gone awaits the Owner")
    ));
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn each_retry_rebinds_processes_registered_to_the_current_owner() {
    let dir = TestDir::new("lease-rebind");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "lane-rebind", "agent-rev-owner-a").await;
    register(
        &daemon,
        "proc-a",
        "agent-rev-owner-a",
        900_601,
        61,
        ids::ENV_LOCAL,
    )
    .await;
    register(
        &daemon,
        "proc-b",
        "agent-rev-owner-b",
        900_602,
        62,
        ids::ENV_LOCAL,
    )
    .await;
    let table = Table::default();
    table.spawn(900_601, 61);
    table.spawn(900_602, 62);
    let (lease_id, fence) = forced_rig(&daemon, "lane-rebind").await;
    drain(&daemon, &table, false).await;
    assert_eq!(table.killed(), vec![900_601]);

    set_owner(&daemon, "lane-rebind", "agent-rev-owner-b").await;
    drain(&daemon, &table, true).await;
    drain(&daemon, &table, false).await;
    assert_eq!(
        table.killed(),
        vec![900_601, 900_602],
        "the new owner's process is lease-bound too"
    );
    drain(&daemon, &table, true).await;
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("two identities await the Owner")
    ));
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn a_crashed_claim_is_reclaimed_and_settled() {
    let dir = TestDir::new("lease-reclaim");
    let daemon = open_seeded(&dir, clock());
    register(
        &daemon,
        "proc-c",
        "agent-rev-a",
        900_501,
        51,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");

    let crashed = {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let signaler = Table::default();
            drain_process_effects(&daemon, &PanicHost, &signaler, true).await
        })
        .await
    };
    assert!(crashed.expect_err("worker crashed").is_panic());
    assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("claimed"));
    assert_eq!(ledger(&daemon, &key), Some(("claimed".into(), None)));

    let table = Table::default();
    drain(&daemon, &table, true).await;
    assert_eq!(
        claim_generation(&daemon, &key),
        2,
        "reclaimed under a new generation"
    );
    assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("done"));
    assert_eq!(ledger(&daemon, &key), Some(("claimed".into(), None)));
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("never seen alive: parked")
    ));
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn kill_process_commit_wakes_the_worker_without_a_timer() {
    let dir = TestDir::new("lease-wake");
    let daemon = open_seeded(&dir, clock());
    register(
        &daemon,
        "proc-wake-1",
        "agent-rev-a",
        900_011,
        11,
        ids::ENV_LOCAL,
    )
    .await;
    register(
        &daemon,
        "proc-wake-2",
        "agent-rev-a",
        900_012,
        12,
        ids::ENV_LOCAL,
    )
    .await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let table = Arc::new(Table {
        wake: Some(tx),
        ..Default::default()
    });
    table.spawn(900_011, 11);
    table.spawn(900_012, 12);
    let worker = spawn_process_effects_worker(daemon.clone(), table.clone(), table.clone());
    for (id, pid, start) in [("proc-wake-1", 900_011, 11), ("proc-wake-2", 900_012, 12)] {
        let receipt = kill_request(&daemon, id, start).await;
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted, "{receipt:?}");
        let signaled = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("commit notify woke the idle worker")
            .expect("signal");
        assert_eq!(signaled, pid);
    }
    daemon.shutdown();
    tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .expect("worker exits on shutdown")
        .expect("worker join");
}

#[cfg(target_os = "linux")]
#[test]
fn signal_verified_refuses_a_mismatched_identity_and_kills_the_verified_process() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    use akort_daemon::process::{ProcfsHost, signal_verified};

    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .expect("spawn sleep");
    let pid = child.id();
    let identity = ProcfsHost::start_identity(pid).expect("identity");
    let tree = ProcfsHost.topology(pid, &identity).expect("readable tree");
    assert!(tree.leads_group && !tree.has_children, "{tree:?}");
    let reused = format!("procfs:{}:1", ProcfsHost::boot_id().expect("boot id"));
    assert_eq!(
        ProcfsHost.topology(pid, &reused),
        None,
        "only for the verified identity"
    );

    assert_eq!(
        signal_verified(pid, &reused, rustix::process::Signal::KILL),
        SignalOutcome::NotRunning
    );
    assert_eq!(
        ProcfsHost.inspect(pid, &identity),
        Liveness::Alive,
        "never signalled"
    );

    assert_eq!(
        signal_verified(pid, &identity, rustix::process::Signal::KILL),
        SignalOutcome::Signaled
    );
    let status = child.wait().expect("reap");
    assert_eq!(status.signal(), Some(9));
}

#[tokio::test]
async fn mcp_lease_acquire_carries_phase_and_plan_node() {
    let dir = TestDir::new("lease-mcp-phase");
    let daemon = open_seeded(&dir, clock());
    assert_accepted(&declare(&daemon, "ios-01", 1).await);
    let node = ids::NODE_MOBILE_BUNDLE;
    let result = akort_daemon::mcp::dispatch_builtin_tool(
        &daemon,
        &owner(),
        "akort.lease_manage",
        serde_json::json!({
            "action": "acquire",
            "resource_key": "ios-01",
            "holder_id": "agent-rev-mcp",
            "phase": "verify",
            "plan_node_id": node,
        }),
    )
    .await
    .expect("mcp acquire");
    assert!(!result.is_error, "{:?}", result.payload);
    let lease = holder_lease(&daemon, "ios-01", "agent-rev-mcp").expect("granted");
    assert_eq!(lease.phase, Some(v1::LeasePhase::Verify as i32));
    assert_eq!(lease.plan_node_id, node);
    assert!(
        daemon
            .read(|s| require_phase_lease(s, ids::ENV_LOCAL, node, v1::LeasePhase::Verify))
            .is_ok()
    );
    let bad = akort_daemon::mcp::dispatch_builtin_tool(
        &daemon,
        &owner(),
        "akort.lease_manage",
        serde_json::json!({
            "action": "acquire",
            "resource_key": "ios-01",
            "holder_id": "agent-rev-mcp-2",
            "phase": "deploy",
        }),
    )
    .await;
    assert!(bad.is_err(), "unknown phase is rejected");
    shutdown(daemon);
}

#[tokio::test]
async fn mcp_contract_publish_is_served() {
    let dir = TestDir::new("lease-mcp-publish");
    let daemon = open_seeded(&dir, clock());
    let result = akort_daemon::mcp::dispatch_builtin_tool(
        &daemon,
        &owner(),
        "akort.contract_manage",
        serde_json::json!({
            "action": "publish",
            "node_id": ids::NODE_MOBILE_BUNDLE,
            "name": "bundle-api",
            "expected_version": 0,
            "signature_ref": { "kind": "artifacts", "id": "sig-1" },
        }),
    )
    .await
    .expect("mcp publish dispatch");
    assert!(!result.is_error, "{:?}", result.payload);
    let published = daemon.read(|s| {
        s.rows::<v1::Contract>()
            .values()
            .any(|c| c.name == "bundle-api" && c.version == 1)
    });
    assert!(published);
    shutdown(daemon);
}

/// Re-points `id` at a new pid the way the harness launcher does: a raw `processes` write, no `register_process`.
async fn relaunch_under_ref(daemon: &AkortDaemon, id: &str, agent: &str, pid: u32, start: u64) {
    let process = owned(id, agent, pid, start, ids::ENV_LOCAL);
    daemon
        .host(move |tx| {
            tx.put(process);
            Ok(())
        })
        .await
        .expect("host")
        .expect("relaunch");
}

#[tokio::test]
async fn a_replacement_pid_under_the_same_ref_is_bound_and_must_quiesce_before_settle() {
    let dir = TestDir::new("lease-ref-relaunch");
    let daemon = open_seeded(&dir, clock());
    let table = Table::default();
    table.spawn(900_801, 81);
    table.spawn(900_802, 82);
    register(
        &daemon,
        "proc-s",
        "agent-rev-a",
        900_801,
        81,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    relaunch_under_ref(&daemon, "proc-s", "agent-rev-a", 900_802, 82).await;
    table.stubborn.lock().unwrap().push(900_802);

    drain(&daemon, &table, false).await;
    assert_eq!(
        roster(&daemon, &format!("lease_revocation:{lease_id}:{fence}")),
        vec![(900_801, "Alive".into()), (900_802, "Alive".into())],
        "the new identity joins the roster beside the captured one"
    );
    assert_eq!(table.killed(), vec![900_801]);

    drain(&daemon, &table, true).await;
    assert!(
        revoking(&lease(&daemon, &lease_id).expect("still fenced")),
        "the captured pid is gone but the replacement is alive"
    );
    assert!(holder_lease(&daemon, RIG, "agent-rev-next").is_none());
    assert_rejected(
        &force(&daemon, &lease_id, fence, true).await,
        IssueCode::GateBlocked,
    );

    table.stubborn.lock().unwrap().clear();
    drain(&daemon, &table, true).await;
    assert_eq!(table.killed(), vec![900_801, 900_802]);
    drain(&daemon, &table, true).await;
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("two identities await the Owner")
    ));
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn a_captured_unknown_blocks_confirm_after_reassignment_and_a_moved_lane_or_fence_rejects() {
    let dir = TestDir::new("lease-confirm-union");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "lane-unk", "agent-rev-owner-a").await;
    register(
        &daemon,
        "proc-u",
        "agent-rev-owner-a",
        900_901,
        91,
        ids::ENV_LOCAL,
    )
    .await;
    let table = Table::default();
    table.spawn(900_901, 91);
    table.mark_unknown(900_901);
    let (lease_id, fence) = forced_rig(&daemon, "lane-unk").await;
    assert_eq!(drain(&daemon, &table, true).await.retries_pending, 1);

    set_owner(&daemon, "lane-unk", "agent-rev-owner-b").await;
    assert_rejected(
        &force(&daemon, &lease_id, fence, true).await,
        IssueCode::GateBlocked,
    );

    // The next attempt rebinds to the new owner but keeps the captured Unknown identity.
    assert_eq!(drain(&daemon, &table, true).await.retries_pending, 1);
    assert_rejected(
        &force(&daemon, &lease_id, fence, true).await,
        IssueCode::GateBlocked,
    );
    assert_rejected(
        &force(&daemon, &lease_id, fence - 1, true).await,
        IssueCode::RevisionConflict,
    );
    assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));
    assert!(holder_lease(&daemon, RIG, "agent-rev-next").is_none());
    assert!(table.killed().is_empty(), "unknown is never signalled");
    shutdown(daemon);
}

#[tokio::test]
async fn a_legacy_pre_pid_kill_key_still_decodes_and_drains() {
    let dir = TestDir::new("kill-legacy-key");
    let daemon = open_seeded(&dir, clock());
    let table = Table::default();
    table.spawn(903_000, 120);
    register(
        &daemon,
        "proc-legacy",
        "agent-rev-z",
        903_000,
        120,
        ids::ENV_LOCAL,
    )
    .await;
    let legacy_key = "kill:proc-legacy:procfs:120";
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
             VALUES (?1, 'kill_process', 'processes', 'proc-legacy', ?2, 'pending', 0)",
            rusqlite::params![
                legacy_key,
                br#"{"pid":903000,"start_identity":"procfs:120","origin":{"Request":{"attempt":0}}}"#.to_vec()
            ],
        )
        .expect("queue a legacy kill intent");

    drain(&daemon, &table, false).await;
    assert_eq!(table.killed(), vec![903_000]);
    drain(&daemon, &table, true).await;
    assert_eq!(
        ledger(&daemon, legacy_key),
        Some(("settled".into(), Some("signalled".into())))
    );
    assert_eq!(outbox_state(&daemon, legacy_key).as_deref(), Some("done"));
    shutdown(daemon);
}

#[tokio::test]
async fn confirm_reads_the_numerically_latest_attempt_past_nine() {
    // Fences written before in-place retries kept one row per attempt; `:9` sorts after `:10` as text.
    for (exited_at, unknown_at, accepted) in [(10, 9, true), (9, 10, false)] {
        let dir = TestDir::new(&format!("lease-attempt-order-{exited_at}"));
        let daemon = open_seeded(&dir, clock());
        register(
            &daemon,
            "proc-n",
            "agent-rev-a",
            905_000,
            50,
            ids::ENV_LOCAL,
        )
        .await;
        let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
        let base = format!("lease_revocation:{lease_id}:{fence}");
        let row = |attempt: u64, phase: serde_json::Value| {
            let body = serde_json::json!({
                "lease_id": lease_id, "fence": fence, "holder_id": "agent-rev-a", "holder_owner": "",
                "attempt": attempt,
                "roster": [{
                    "identity": {
                        "process_ref": "proc-n", "environment_id": ids::ENV_LOCAL, "pid": 905_000,
                        "start_identity": "procfs:50", "pgid": 905_000,
                    },
                    "phase": phase,
                    "observed": { "ownership_revision": 0, "fence": fence, "attempt": attempt },
                }],
                "parked": { "ownership_revision": 0, "fence": fence, "attempt": attempt },
            });
            serde_json::to_vec(&body).expect("encode")
        };
        let conn = rusqlite::Connection::open(daemon.database_path()).expect("ledger");
        conn.execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1",
            [&base],
        )
        .expect("retire attempt 0");
        for (attempt, phase) in [
            (exited_at, serde_json::json!({ "Exited": exited_at })),
            (unknown_at, serde_json::json!({ "Unknown": unknown_at })),
        ] {
            conn.execute(
                "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                 VALUES (?1, 'lease_revocation', 'leases', ?2, ?3, 'done', 0)",
                rusqlite::params![format!("{base}:{attempt}"), lease_id, row(attempt, phase)],
            )
            .expect("legacy attempt row");
        }
        let confirmed = force(&daemon, &lease_id, fence, true).await;
        if accepted {
            assert_accepted(&confirmed);
            assert!(lease(&daemon, &lease_id).is_none());
        } else {
            assert_rejected(&confirmed, IssueCode::GateBlocked);
            assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));
        }
        shutdown(daemon);
    }
}

#[tokio::test]
async fn legacy_binary_kill_and_json_revocation_payloads_decode_and_drain() {
    let dir = TestDir::new("legacy-payloads");
    let daemon = open_seeded(&dir, clock());
    let table = Table::default();
    table.spawn(906_000, 60);
    table.spawn(906_100, 61);
    table.spawn(906_101, 62);
    register(
        &daemon,
        "proc-bin",
        "agent-rev-z",
        906_000,
        60,
        ids::ENV_LOCAL,
    )
    .await;
    let binary_key = "kill:proc-bin:procfs:60";
    insert_intent(
        &daemon,
        binary_key,
        "kill_process",
        ("processes", "proc-bin"),
        &906_000u32.to_le_bytes(),
    );

    register(
        &daemon,
        "proc-r2",
        "agent-rev-a",
        906_100,
        61,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let base = format!("lease_revocation:{lease_id}:{fence}");
    let legacy = serde_json::json!({
        "lease_id": lease_id, "fence": fence, "attempt": 0, "holder_id": "agent-rev-a",
        "holder_owner": "",
        "processes": [{
            "process_ref": "proc-r2", "environment_id": ids::ENV_LOCAL, "pid": 906_100,
            "start_identity": "procfs:61", "known_members": [[906_101, "procfs:62"]],
        }],
    });
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1",
            rusqlite::params![base, serde_json::to_vec(&legacy).expect("encode")],
        )
        .expect("rewrite as a legacy payload");

    drain(&daemon, &table, false).await;
    assert_eq!(table.killed(), vec![906_000, 906_100, 906_101]);
    drain(&daemon, &table, true).await;
    assert_eq!(
        ledger(&daemon, binary_key),
        Some(("settled".into(), Some("signalled".into())))
    );
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("leader and member await the Owner")
    ));
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn a_legacy_member_kill_signals_exactly_its_target_within_its_fence() {
    let dir = TestDir::new("legacy-member-kill");
    let daemon = open_seeded(&dir, clock());
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let table = Table::default();
    // The member has a peer it must not reach; a second member's fence has moved on.
    table.spawn(913_000, 3);
    table.spawn(913_001, 4);
    table.spawn(913_100, 5);
    let member = |pid: u32, start: u64, at: u64| {
        let body = serde_json::json!({
            "pid": pid, "start_identity": format!("procfs:{start}"),
            "origin": { "Revocation": { "lease_id": lease_id, "fence": at, "attempt": 0 } },
        });
        serde_json::to_vec(&body).expect("encode")
    };
    let live = format!("kill:proc-m:913000:procfs:3@{lease_id}:{fence}:0");
    let stale = format!("kill:proc-s:913100:procfs:5@{lease_id}:{}:0", fence - 1);
    insert_intent(
        &daemon,
        &live,
        "kill_process",
        ("processes", "proc-m"),
        &member(913_000, 3, fence),
    );
    insert_intent(
        &daemon,
        &stale,
        "kill_process",
        ("processes", "proc-s"),
        &member(913_100, 5, fence - 1),
    );

    drain(&daemon, &table, false).await;
    drain(&daemon, &table, true).await;
    assert_eq!(
        table.killed(),
        vec![913_000],
        "never the target's new group"
    );
    assert_eq!(table.alive(), vec![913_001, 913_100]);
    assert_eq!(
        ledger(&daemon, &live),
        Some(("settled".into(), Some("signalled".into())))
    );
    assert_eq!(
        ledger(&daemon, &stale),
        Some(("settled".into(), Some("superseded".into())))
    );
    shutdown(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lane_reassigned_mid_attempt_is_re_observed_under_the_new_owner() {
    let dir = TestDir::new("lease-owner-mid-attempt");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "lane-mid", "agent-rev-owner-a").await;
    register(
        &daemon,
        "proc-mid",
        "agent-rev-owner-a",
        914_000,
        1,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "lane-mid").await;
    let table = Arc::new(Table::default());
    let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
    let mut paused = false;
    table.script(move |event, _| {
        if event == Event::Inspect(914_000) && !paused {
            paused = true;
            paused_tx.send(()).expect("paused");
            resume_rx.recv().expect("resume");
        }
    });
    let worker = {
        let (daemon, table) = (daemon.clone(), table.clone());
        tokio::spawn(async move {
            drain_process_effects(&daemon, table.as_ref(), table.as_ref(), true).await
        })
    };
    tokio::task::spawn_blocking(move || paused_rx.recv())
        .await
        .expect("join")
        .expect("attempt paused mid-observation");
    set_owner(&daemon, "lane-mid", "agent-rev-owner-b").await;
    resume_tx.send(()).expect("resume");
    let report = worker.await.expect("join").expect("drain");
    assert_eq!(report.retries_pending, 1, "re-observes under b");
    let key = format!("lease_revocation:{lease_id}:{fence}");
    let observed = |daemon: &AkortDaemon| {
        let body = payload(daemon, &key);
        (
            body["roster"][0]["phase"].clone(),
            body["roster"][0]["observed"].clone(),
            body["parked"].clone(),
        )
    };
    assert_eq!(
        observed(&daemon),
        (
            "Bound".into(),
            serde_json::Value::Null,
            serde_json::Value::Null
        ),
        "the observation made under a is discarded, never kept as a stale phase"
    );
    confirm_blocked(&daemon, &lease_id, fence, "a discarded observation").await;
    set_owner(&daemon, "lane-mid", "agent-rev-owner-a").await;
    confirm_blocked(&daemon, &lease_id, fence, "A→B→A mid-attempt").await;

    drain(&daemon, &table, false).await;
    let revision = daemon.read(|s| {
        s.get::<v1::PlanNode>("lane-mid")
            .expect("lane")
            .structural_revision
    });
    let stamp = serde_json::json!({ "ownership_revision": revision, "fence": fence, "attempt": 1 });
    assert_eq!(
        observed(&daemon),
        (serde_json::json!({ "Exited": 1 }), stamp.clone(), stamp)
    );
    // A→B→A over a parked observation: a's owner, fence and attempt all still match, its revision does not.
    set_owner(&daemon, "lane-mid", "agent-rev-owner-b").await;
    set_owner(&daemon, "lane-mid", "agent-rev-owner-a").await;
    confirm_blocked(&daemon, &lease_id, fence, "A→B→A after parking").await;
    let rearmed = force(&daemon, &lease_id, fence, false).await;
    assert_eq!(phase(&rearmed), v1::ReceiptPhase::Accepted, "{rearmed:?}");
    confirm_blocked(
        &daemon,
        &lease_id,
        fence,
        "a rearmed attempt has not parked",
    )
    .await;

    drain(&daemon, &table, false).await;
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn a_stream_of_notifications_never_delays_a_due_retry() {
    let dir = TestDir::new("lease-retry-deadline");
    let daemon = open_seeded(&dir, clock());
    register(&daemon, "proc-u", "agent-rev-a", 915_000, 5, ids::ENV_LOCAL).await;
    for i in 0..60u32 {
        register(
            &daemon,
            &format!("proc-noise-{i}"),
            "agent-rev-z",
            915_100 + i,
            u64::from(i),
            ids::ENV_LOCAL,
        )
        .await;
    }
    let (first_tx, mut first_rx) = tokio::sync::mpsc::unbounded_channel();
    let table = Arc::new(Table::default());
    table.spawn(915_000, 5);
    // Attempt 0 sees it alive and kills it; only the retry can prove it gone.
    table.script(move |event, _| {
        if event == Event::Signal(915_000) {
            let _ = first_tx.send(());
        }
    });
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    let worker = spawn_process_effects_worker(daemon.clone(), table.clone(), table.clone());
    tokio::time::timeout(Duration::from_secs(10), first_rx.recv())
        .await
        .expect("attempt 0 ran");

    let started = std::time::Instant::now();
    let parked = || outbox_state(&daemon, &key).as_deref() == Some("done");
    for i in 0..60u32 {
        if parked() {
            break;
        }
        let noise = kill_request(&daemon, &format!("proc-noise-{i}"), u64::from(i)).await;
        assert_eq!(phase(&noise), v1::ReceiptPhase::Accepted);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        parked(),
        "the due retry ran despite a notification every 50ms ({:?})",
        started.elapsed()
    );
    assert_eq!(roster(&daemon, &key), vec![(915_000, "Exited".into())]);
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("parked, not released")
    ));
    daemon.shutdown();
    tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .expect("worker exits on shutdown")
        .expect("worker join");
}

#[tokio::test]
async fn exited_or_reused_never_releases_until_the_owner_confirms() {
    let dir = TestDir::new("lease-no-auto-release");
    let daemon = open_seeded(&dir, clock());
    register(
        &daemon,
        "proc-one",
        "agent-rev-a",
        916_000,
        6,
        ids::ENV_LOCAL,
    )
    .await;
    register(
        &daemon,
        "proc-reused",
        "agent-rev-a",
        916_001,
        7,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    let table = Table::default();
    table.spawn(916_000, 6);
    table.spawn(916_001, 99);

    assert_eq!(drain(&daemon, &table, false).await.retries_pending, 1);
    assert_eq!(
        table.killed(),
        vec![916_000],
        "the reused pid is never signalled"
    );
    for _ in 0..2 {
        assert_eq!(drain(&daemon, &table, true).await.retries_pending, 0);
    }
    let mut phases = roster(&daemon, &key);
    phases.sort();
    assert_eq!(
        phases,
        vec![(916_000, "Exited".into()), (916_001, "Exited".into())]
    );
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("proven gone, still fenced")
    ));
    assert!(holder_lease(&daemon, RIG, "agent-rev-next").is_none());
    assert_eq!(waiters(&daemon), 1, "the waiter stays queued");
    assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("done"));
    assert_eq!(ledger(&daemon, &key), Some(("claimed".into(), None)));

    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    assert_eq!(waiters(&daemon), 0);
    assert_eq!(
        ledger(&daemon, &key),
        Some(("settled".into(), Some("operator_quiesced".into())))
    );
    shutdown(daemon);
}

#[tokio::test]
async fn a_legacy_singleton_blocks_confirm_until_re_observed() {
    let dir = TestDir::new("lease-legacy-singleton");
    let daemon = open_seeded(&dir, clock());
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    // The r1 shape: one identity keyed by holder_process_ref/pid, never a complete roster observation.
    let r1 = serde_json::json!({
        "lease_id": lease_id, "fence": fence, "attempt": 0, "holder_id": "agent-rev-a", "holder_owner": "",
        "holder_environment_id": "env-studio", "holder_process_ref": "proc-r1", "pid": 920_000,
        "start_identity": "procfs:1",
    });
    set_payload(&daemon, &key, &r1);
    assert_rejected(
        &force(&daemon, &lease_id, fence, true).await,
        IssueCode::GateBlocked,
    );
    assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));

    assert_eq!(
        drain(&daemon, &Table::default(), true)
            .await
            .retries_pending,
        0
    );
    assert_eq!(payload(&daemon, &key)["parked"]["attempt"], 0);
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn an_overflowed_roster_parks_for_the_owner_instead_of_retrying() {
    let dir = TestDir::new("lease-overflow-parks");
    let daemon = open_seeded(&dir, clock());
    register(&daemon, "proc-o", "agent-rev-a", 921_000, 1, ids::ENV_LOCAL).await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    let mut body = payload(&daemon, &key);
    body["overflow"] = true.into();
    set_payload(&daemon, &key, &body);

    let table = Table::default();
    assert_eq!(drain(&daemon, &table, true).await.retries_pending, 0);
    assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("done"));
    assert_eq!(payload(&daemon, &key)["overflow"], true);
    assert_eq!(
        drain(&daemon, &table, true).await.processed,
        0,
        "no retry loop"
    );
    assert!(revoking(&lease(&daemon, &lease_id).expect("parked")));
    // Unbound identities are the Owner's attestation; only a local Alive/Unknown would block.
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert!(lease(&daemon, &lease_id).is_none());
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn a_rearm_wakes_the_worker_without_a_timer() {
    let dir = TestDir::new("lease-rearm-wake");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "lane-wake", "agent-rev-owner-a").await;
    register(
        &daemon,
        "proc-b",
        "agent-rev-owner-b",
        918_000,
        8,
        ids::ENV_LOCAL,
    )
    .await;
    register(
        &daemon,
        "proc-idle",
        "agent-rev-z",
        918_100,
        9,
        ids::ENV_LOCAL,
    )
    .await;
    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel();
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let (idle_tx, mut idle_rx) = tokio::sync::mpsc::unbounded_channel();
    let table = Arc::new(Table {
        wake: Some(wake_tx),
        ..Default::default()
    });
    table.spawn(918_000, 8);
    let mut seen = false;
    table.script(move |event, _| match event {
        Event::Inspect(918_100) => {
            seen = true;
            let _ = seen_tx.send(());
        }
        Event::Idle if seen => {
            let _ = idle_tx.send(());
        }
        _ => {}
    });
    let (lease_id, fence) = forced_rig(&daemon, "lane-wake").await;
    drain(&daemon, &table, true).await;
    assert!(revoking(
        &lease(&daemon, &lease_id).expect("parked: owner a has no process")
    ));

    set_owner(&daemon, "lane-wake", "agent-rev-owner-b").await;
    // A pass that settles at once (its process is already gone) leaves the worker idle with no timer armed.
    let worker = spawn_process_effects_worker(daemon.clone(), table.clone(), table.clone());
    assert_eq!(
        phase(&kill_request(&daemon, "proc-idle", 9).await),
        v1::ReceiptPhase::Accepted
    );
    tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
        .await
        .expect("the worker ran a pass");
    // Idle after that pass: its row is retired and no wake is queued, so only the rearm's own notify can run the next.
    tokio::time::timeout(Duration::from_secs(10), idle_rx.recv())
        .await
        .expect("the worker went idle after the pass");
    assert_eq!(
        outbox_state(&daemon, &kill_key(&daemon, "proc-idle")).as_deref(),
        Some("done")
    );
    let rearmed = force(&daemon, &lease_id, fence, false).await;
    assert_eq!(phase(&rearmed), v1::ReceiptPhase::Accepted, "{rearmed:?}");
    let killed = tokio::time::timeout(Duration::from_secs(10), wake_rx.recv())
        .await
        .expect("the rearm commit woke the worker")
        .expect("signal");
    assert_eq!(killed, 918_000);
    daemon.shutdown();
    tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .expect("worker exits on shutdown")
        .expect("worker join");
}

#[tokio::test]
async fn a_single_live_non_leader_proven_gone_still_parks() {
    let dir = TestDir::new("lease-single-non-leader");
    let daemon = open_seeded(&dir, clock());
    register(
        &daemon,
        "proc-one",
        "agent-rev-a",
        923_000,
        3,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    let table = Table::default();
    table.spawn(923_000, 3);

    assert_eq!(drain(&daemon, &table, false).await.retries_pending, 1);
    assert_eq!(table.killed(), vec![923_000]);
    assert_eq!(drain(&daemon, &table, true).await.retries_pending, 0);
    assert_eq!(roster(&daemon, &key), vec![(923_000, "Exited".into())]);
    assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("done"));
    assert!(
        revoking(&lease(&daemon, &lease_id).expect("parked")),
        "one lone non-leader, seen alive then gone, still never auto-releases"
    );
    assert_eq!(waiters(&daemon), 1);
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn an_unreadable_row_degrades_the_fence_and_tags_the_owner_confirm() {
    let dir = TestDir::new("lease-degraded");
    let daemon = open_seeded(&dir, clock());
    register(
        &daemon,
        "proc-cap",
        "agent-rev-a",
        924_000,
        4,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    let table = Table::default();
    drain(&daemon, &table, true).await;
    // A parked, otherwise confirmable attempt sits beside a row whose bytes no longer decode.
    let parked = payload(&daemon, &key);
    assert_ne!(parked["parked"], serde_json::Value::Null);
    insert_intent(
        &daemon,
        &format!("{key}:1"),
        "lease_revocation",
        ("leases", &lease_id),
        &serde_json::to_vec(&parked).expect("encode"),
    );
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "UPDATE outbox SET state = 'done',
               payload = CASE WHEN intent_key = ?1 THEN x'00ff' ELSE payload END
             WHERE intent_key IN (?1, ?2)",
            rusqlite::params![key, format!("{key}:1")],
        )
        .expect("the current row becomes unreadable");
    confirm_blocked(&daemon, &lease_id, fence, "an unreadable row fails closed").await;
    // The registration now names a replacement; the historical identity lives only in the readable row.
    relaunch_under_ref(&daemon, "proc-cap", "agent-rev-a", 924_001, 5).await;
    table.spawn(924_001, 5);

    let rearmed = force(&daemon, &lease_id, fence, false).await;
    assert_eq!(phase(&rearmed), v1::ReceiptPhase::Accepted, "{rearmed:?}");
    assert_eq!(raw_payload(&daemon, &key), vec![0x00, 0xff], "bytes kept");
    let recovered = format!("{key}:recovered:1");
    assert_eq!(payload(&daemon, &recovered)["degraded"], true);
    let mut bound = roster(&daemon, &recovered);
    bound.sort();
    assert_eq!(
        bound,
        vec![(924_000, "Bound".into()), (924_001, "Bound".into())],
        "the historical identity is kept beside the replacement"
    );
    confirm_blocked(&daemon, &lease_id, fence, "no fresh parked observation yet").await;

    drain(&daemon, &table, false).await;
    assert_eq!(table.killed(), vec![924_001]);
    confirm_blocked(&daemon, &lease_id, fence, "the replacement was seen alive").await;
    drain(&daemon, &table, true).await;
    let confirmed = force(&daemon, &lease_id, fence, true).await;
    assert_accepted(&confirmed);
    assert_eq!(
        confirmed.result.as_ref().map(|r| r.kind.as_str()),
        Some("degraded:unreadable_roster"),
        "the Owner's attestation is explicit"
    );
    assert_eq!(
        ledger(&daemon, &recovered),
        Some((
            "settled".into(),
            Some("operator_quiesced:degraded:unreadable_roster".into())
        ))
    );
    assert_eq!(raw_payload(&daemon, &key), vec![0x00, 0xff]);
    assert_promoted(&daemon);
    shutdown(daemon);
}

#[tokio::test]
async fn a_rearm_recreates_a_missing_revocation_row() {
    let dir = TestDir::new("lease-recover-missing");
    let daemon = open_seeded(&dir, clock());
    register(&daemon, "proc-m", "agent-rev-a", 925_000, 5, ids::ENV_LOCAL).await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute("DELETE FROM outbox WHERE intent_key = ?1", [&key])
        .expect("lose the row");
    confirm_blocked(&daemon, &lease_id, fence, "no observation at all").await;

    let rearmed = force(&daemon, &lease_id, fence, false).await;
    assert_eq!(phase(&rearmed), v1::ReceiptPhase::Accepted, "{rearmed:?}");
    assert_eq!(outbox_state(&daemon, &key).as_deref(), Some("pending"));
    assert_eq!(roster(&daemon, &key), vec![(925_000, "Bound".into())]);
    drain(&daemon, &Table::default(), true).await;
    assert_accepted(&force(&daemon, &lease_id, fence, true).await);
    assert_promoted(&daemon);
    shutdown(daemon);
}

async fn kill_as(
    daemon: &AkortDaemon,
    actor: &akort_daemon::Actor,
    id: &str,
    start: u64,
    request_id: &str,
) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::KillProcessRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: request_id.into(),
                    target: Some(local()),
                    expected_revision: 0,
                    device_id: actor.device.clone(),
                }),
                process_ref: Some(v1::Ref {
                    kind: "processes".into(),
                    id: id.into(),
                    revision: 1,
                    environment_id: ids::ENV_LOCAL.into(),
                }),
                start_identity: format!("procfs:{start}"),
            },
        )
        .await
        .expect("kill process")
}

fn kill_rows(daemon: &AkortDaemon) -> i64 {
    count(
        daemon,
        "SELECT COUNT(*) FROM outbox WHERE kind = 'kill_process'",
    )
}

#[tokio::test]
async fn each_kill_command_runs_once_and_a_replay_runs_nothing() {
    let dir = TestDir::new("kill-per-command");
    let daemon = open_seeded(&dir, clock());
    register(&daemon, "proc-k", "agent-rev-z", 926_000, 6, ids::ENV_LOCAL).await;
    let table = Table::default();
    table.spawn(926_000, 6);
    table.stubborn.lock().unwrap().push(926_000);

    let (one, two) = (rid(), rid());
    let desktop = owner();
    // The same Owner principal on its paired phone: only the device differs.
    let phone = akort_daemon::Actor::owner_with("owner", ids::DEVICE_PHONE);
    let first = kill_as(&daemon, &desktop, "proc-k", 6, &one).await;
    assert_eq!(phase(&first), v1::ReceiptPhase::Accepted, "{first:?}");
    drain(&daemon, &table, false).await;
    let failed = kill_key(&daemon, "proc-k");
    assert_eq!(
        ledger(&daemon, &failed),
        Some(("settled".into(), Some("failed".into())))
    );

    let replay = kill_as(&daemon, &desktop, "proc-k", 6, &one).await;
    assert_eq!(phase(&replay), v1::ReceiptPhase::Accepted, "{replay:?}");
    assert_eq!(kill_rows(&daemon), 1, "a replay creates no second effect");
    assert_eq!(drain(&daemon, &table, true).await.processed, 0);

    table.stubborn.lock().unwrap().clear();
    // Another device reusing the same request id is another command: receipt replay is scoped per device.
    let other = kill_as(&daemon, &phone, "proc-k", 6, &one).await;
    assert_eq!(phase(&other), v1::ReceiptPhase::Accepted, "{other:?}");
    assert_eq!(
        kill_rows(&daemon),
        2,
        "the phone's command has its own effect"
    );
    let replay = kill_as(&daemon, &phone, "proc-k", 6, &one).await;
    assert_eq!(phase(&replay), v1::ReceiptPhase::Accepted, "{replay:?}");
    assert_eq!(
        kill_rows(&daemon),
        2,
        "a same-device replay schedules nothing"
    );
    drain(&daemon, &table, false).await;
    let signalled = kill_key(&daemon, "proc-k");
    assert_ne!(signalled, failed);
    assert_eq!(
        ledger(&daemon, &signalled),
        Some(("settled".into(), Some("signalled".into())))
    );
    assert_eq!(
        ledger(&daemon, &failed),
        Some(("settled".into(), Some("failed".into())))
    );
    assert_eq!(table.killed(), vec![926_000]);

    let second = kill_as(&daemon, &desktop, "proc-k", 6, &two).await;
    assert_eq!(phase(&second), v1::ReceiptPhase::Accepted, "{second:?}");
    drain(&daemon, &table, false).await;
    assert_eq!(kill_rows(&daemon), 3);
    assert_eq!(
        ledger(&daemon, &kill_key(&daemon, "proc-k")),
        Some(("settled".into(), Some("not_running".into())))
    );
    shutdown(daemon);
}

#[tokio::test]
async fn a_claim_decodes_the_payload_it_claims_not_the_listed_copy() {
    let dir = TestDir::new("kill-claim-reread");
    let daemon = open_seeded(&dir, clock());
    let table = Arc::new(Table::default());
    table.spawn(927_000, 7);
    table.spawn(927_100, 8);
    let kill = |pid: u32, start: u64| {
        serde_json::to_vec(
            &serde_json::json!({ "pid": pid, "start_identity": format!("procfs:{start}") }),
        )
        .expect("encode")
    };
    insert_intent(
        &daemon,
        "kill:a",
        "kill_process",
        ("processes", "proc-a"),
        &kill(927_000, 7),
    );
    insert_intent(
        &daemon,
        "kill:b",
        "kill_process",
        ("processes", "proc-b"),
        b"\x00\xff",
    );
    // While the pass works on `kill:a`, the already-listed `kill:b` is rewritten readable.
    let path = daemon.database_path().to_owned();
    let repaired = kill(927_100, 8);
    table.script(move |event, _| {
        if event == Event::Inspect(927_000) {
            rusqlite::Connection::open(&path)
                .expect("ledger")
                .execute(
                    "UPDATE outbox SET payload = ?1 WHERE intent_key = 'kill:b'",
                    [&repaired],
                )
                .expect("repair");
        }
    });
    drain(&daemon, table.as_ref(), false).await;
    assert_eq!(
        ledger(&daemon, "kill:b"),
        Some(("settled".into(), Some("signalled".into())))
    );
    assert_eq!(table.killed(), vec![927_000, 927_100]);
    shutdown(daemon);
}

#[cfg(target_os = "linux")]
mod scopes {
    use std::collections::BTreeSet;
    use std::os::fd::OwnedFd;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use akort_daemon::harness::pool::SessionKey;
    use akort_daemon::harness::session_store::{self, HandleState, LaunchMarker, SessionHandle};
    use akort_daemon::process::cgroup::{
        self, Created, Removal, RemovalFuture, ScopeFs, Undelegated, member_key,
    };
    use akort_daemon::process::revocation::{Effects, drain_effects};
    use akort_daemon::state::{LeaseScope, LeaseScopeState, ScopeParent};

    use super::*;

    /// An in-memory delegated subtree: `dirs` are the scopes present under the `leases` pinned as `parent`.
    struct FakeCgroups {
        parent: Mutex<ScopeParent>,
        dirs: Mutex<BTreeSet<String>>,
        made: Mutex<Vec<String>>,
        killed: Mutex<Vec<String>>,
        crash_after_rmdir: AtomicBool,
        failing_removals: AtomicUsize,
    }

    impl FakeCgroups {
        fn made(&self) -> Vec<String> {
            self.made.lock().unwrap().clone()
        }

        fn killed(&self) -> Vec<String> {
            self.killed.lock().unwrap().clone()
        }

        fn present(&self, scope_id: &str) -> bool {
            self.dirs.lock().unwrap().contains(scope_id)
        }
    }

    /// The fake, and the same fake as the worker's authority.
    fn fake() -> (Arc<FakeCgroups>, Arc<dyn ScopeFs>) {
        let fs = Arc::new(FakeCgroups {
            parent: Mutex::new(ScopeParent { dev: 7, ino: 42 }),
            dirs: Mutex::default(),
            made: Mutex::default(),
            killed: Mutex::default(),
            crash_after_rmdir: AtomicBool::new(false),
            failing_removals: AtomicUsize::new(0),
        });
        let authority: Arc<dyn ScopeFs> = fs.clone();
        (fs, authority)
    }

    fn undelegated() -> Arc<dyn ScopeFs> {
        Arc::new(Undelegated)
    }

    impl ScopeFs for FakeCgroups {
        fn create(&self, scope_id: &str) -> Result<Created, String> {
            self.made.lock().unwrap().push(scope_id.to_owned());
            let preexisting = !self.dirs.lock().unwrap().insert(scope_id.to_owned());
            Ok(Created {
                parent: self.parent.lock().unwrap().clone(),
                preexisting,
            })
        }

        fn remove<'a>(&'a self, parent: &'a ScopeParent, scope_id: &'a str) -> RemovalFuture<'a> {
            Box::pin(async move {
                if *parent != *self.parent.lock().unwrap() {
                    return Removal::ForeignParent;
                }
                if self.failing_removals.load(Ordering::SeqCst) > 0 {
                    self.failing_removals.fetch_sub(1, Ordering::SeqCst);
                    return Removal::Failed("EBUSY past the deadline".into());
                }
                if self.dirs.lock().unwrap().remove(scope_id) {
                    self.killed.lock().unwrap().push(scope_id.to_owned());
                }
                assert!(
                    !self.crash_after_rmdir.swap(false, Ordering::SeqCst),
                    "akortd crashed after rmdir, before the commit"
                );
                Removal::Gone
            })
        }

        fn open_procs(&self, _parent: &ScopeParent, _scope_id: &str) -> std::io::Result<OwnedFd> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    async fn drain_scoped(
        daemon: &AkortDaemon,
        fs: &Arc<dyn ScopeFs>,
        table: &Table,
    ) -> DrainReport {
        let effects = Effects {
            host: table,
            signaler: table,
            scopes: fs,
        };
        drain_effects(daemon, effects, true)
            .await
            .expect("drain process effects")
    }

    fn scope(daemon: &AkortDaemon, lease_id: &str) -> LeaseScope {
        daemon
            .read(|s| s.internal.lease_scopes.get(lease_id).cloned())
            .expect("lease scope")
    }

    fn effect_outcome(daemon: &AkortDaemon, key: &str) -> Option<String> {
        ledger(daemon, key).and_then(|row| row.1)
    }

    async fn queue_next(daemon: &AkortDaemon) {
        let queued = acquire(
            daemon,
            RIG,
            "agent-rev-next",
            Some(v1::LeasePhase::Verify),
            ids::NODE_MOBILE_BUNDLE,
        )
        .await;
        assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted, "{queued:?}");
    }

    async fn forced(daemon: &AkortDaemon, lease_id: &str, fence: u64) -> u64 {
        let forced = force(daemon, lease_id, fence, false).await;
        assert_eq!(phase(&forced), v1::ReceiptPhase::Accepted, "{forced:?}");
        assert_eq!(scope(daemon, lease_id).state, LeaseScopeState::Withdrawn);
        forced.revision
    }

    /// `holder` holds `rig`, its scope is made by `fs`, a VERIFY waiter queues, then the lease is forced REVOKING.
    async fn scoped_rig(
        daemon: &AkortDaemon,
        holder: &str,
        fs: &Arc<dyn ScopeFs>,
    ) -> (String, u64) {
        assert_accepted(&declare(daemon, RIG, 1).await);
        let (lease_id, fence) = lease_ref(&acquire(daemon, RIG, holder, None, "").await);
        drain_scoped(daemon, fs, &Table::default()).await;
        queue_next(daemon).await;
        let fence = forced(daemon, &lease_id, fence).await;
        (lease_id, fence)
    }

    /// The revocation parked for the Owner: lease REVOKING, intent done, ledger row still claimed; the Owner's
    /// confirm then releases it as before.
    async fn assert_owner_confirm(daemon: &AkortDaemon, lease_id: &str, fence: u64, why: &str) {
        let key = format!("lease_revocation:{lease_id}:{fence}");
        assert!(revoking(&lease(daemon, lease_id).expect(why)), "{why}");
        assert_eq!(outbox_state(daemon, &key).as_deref(), Some("done"), "{why}");
        assert_eq!(
            ledger(daemon, &key),
            Some(("claimed".into(), None)),
            "{why}"
        );
        assert_accepted(&force(daemon, lease_id, fence, true).await);
        assert!(lease(daemon, lease_id).is_none(), "{why}");
    }

    fn assert_auto_released(daemon: &AkortDaemon, lease_id: &str, fence: u64) {
        let key = format!("lease_revocation:{lease_id}:{fence}");
        assert!(
            lease(daemon, lease_id).is_none(),
            "released without the Owner"
        );
        assert_promoted(daemon);
        assert_eq!(
            ledger(daemon, &key),
            Some(("settled".into(), Some("auto_released".into())))
        );
        let scope = scope(daemon, lease_id);
        assert_eq!(scope.state, LeaseScopeState::Removed);
        assert!(scope.reservations.is_empty() && scope.members.is_empty());
    }

    async fn put_session(
        daemon: &AkortDaemon,
        agent: &str,
        state: HandleState,
        marker: LaunchMarker,
    ) {
        let handle = SessionHandle {
            key: SessionKey {
                agent_id: agent.into(),
                harness_key: "codex".into(),
                provider_key: "openai".into(),
                account_key: "acct".into(),
            },
            external_session_id: Some("ext".into()),
            state,
            process_gen: 1,
            session_gen: 1,
            resume_attempt_id: None,
            launch_marker: marker,
            control_channel_uri: None,
            process_group_token: None,
            session_bind_token: None,
            last_delivered_ordinal: 0,
            last_activity_ms: 0,
            checkpoint_ref: None,
        };
        daemon
            .host(move |tx| {
                session_store::put_handle(tx, &handle).map_err(|_| akort_daemon::error::invalid())
            })
            .await
            .expect("host tx")
            .expect("put session");
    }

    async fn reserve(daemon: &AkortDaemon, agent: &str, attempt: &str, joinable: bool) -> bool {
        let (agent, attempt) = (agent.to_owned(), attempt.to_owned());
        daemon
            .host(move |tx| Ok(cgroup::reserve(tx, &agent, &attempt, joinable)))
            .await
            .expect("host tx")
            .expect("reserve")
            .is_some()
    }

    /// Registers `process` and moves `attempt`'s reservation to its exact identity in one tx, as a launch commit does.
    async fn admit(daemon: &AkortDaemon, attempt: &str, process: v1::OwnedProcess) {
        let attempt = attempt.to_owned();
        daemon
            .host(move |tx| {
                cgroup::admit(tx, &attempt, &process);
                tx.put(process);
                Ok(())
            })
            .await
            .expect("host tx")
            .expect("admit");
    }

    #[tokio::test]
    async fn revoke_real_holder_at_original_fence_auto_releases() {
        use akort_daemon::process::ProcfsHost;
        use akort_daemon::process::revocation::PidfdKill;
        use std::io::BufRead;

        let Some(root) = cgroup::self_delegated_root() else {
            eprintln!("no writable delegated cgroup v2 subtree; skipped");
            return;
        };
        let scratch = root.join(format!("akort-lg-{}", std::process::id()));
        std::fs::create_dir(&scratch).expect("delegated scratch root");
        let fs: Arc<dyn ScopeFs> = Arc::new(cgroup::CgroupFs::new(&scratch));
        let dir = TestDir::new("lease-scope-real");
        let daemon = open_seeded(&dir, clock());
        let holder = "agent-real";

        assert_accepted(&declare(&daemon, RIG, 1).await);
        let (lease_id, fence) = lease_ref(&acquire(&daemon, RIG, holder, None, "").await);
        assert!(
            scope(&daemon, &lease_id).covered,
            "zero live processes at grant"
        );
        drain_scoped(&daemon, &fs, &Table::default()).await;
        let made = scope(&daemon, &lease_id);
        let parent = made.parent.clone().expect("mkdir recorded");
        let scope_dir = scratch.join("leases").join(&made.scope_id);
        assert!(scope_dir.is_dir());
        assert!(
            fs.open_procs(&parent, &made.scope_id).is_ok(),
            "the authority opens it"
        );

        assert!(reserve(&daemon, holder, "attempt-1", true).await);
        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                "echo 0 > \"$1/cgroup.procs\" || exit 1; sleep 300 & echo joined; exec sleep 300",
                "sh",
            ])
            .arg(&scope_dir)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn holder");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("joined");
        assert_eq!(line.trim(), "joined");
        let pid = child.id();
        let reaper = std::thread::spawn(move || child.wait());
        let mut process = owned("proc-real", holder, pid, 0, ids::ENV_LOCAL);
        process.start_identity = ProcfsHost::start_identity(pid).expect("identity");
        let key = member_key(pid, &process.start_identity);
        admit(&daemon, "attempt-1", process).await;
        let admitted = scope(&daemon, &lease_id);
        assert!(admitted.members.contains(&key) && admitted.reservations.is_empty());

        queue_next(&daemon).await;
        let fence = forced(&daemon, &lease_id, fence).await;
        let effects = Effects {
            host: &ProcfsHost,
            signaler: &PidfdKill,
            scopes: &fs,
        };
        drain_effects(&daemon, effects, true).await.expect("drain");
        assert!(
            reaper.join().expect("reaper").is_ok(),
            "cgroup.kill ended the tree"
        );
        assert!(!scope_dir.exists(), "rmdir after populated 0");
        if lease(&daemon, &lease_id).is_some() {
            // The attempt raced the reap (a zombie is still the identity); the next one proves it gone.
            drain_effects(&daemon, effects, true).await.expect("drain");
        }
        assert_auto_released(&daemon, &lease_id, fence);
        shutdown(daemon);
        let _ = std::fs::remove_dir(scratch.join("leases"));
        let _ = std::fs::remove_dir(&scratch);
    }

    #[tokio::test]
    async fn crash_after_rmdir_before_commit_boot_releases() {
        let dir = TestDir::new("lease-scope-crash");
        let (fs, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        let (lease_id, fence) = scoped_rig(&daemon, "agent-crash", &authority).await;
        let scope_id = scope(&daemon, &lease_id).scope_id;
        assert!(fs.present(&scope_id));

        fs.crash_after_rmdir.store(true, Ordering::SeqCst);
        let crashed = {
            let (daemon, authority) = (daemon.clone(), authority.clone());
            tokio::spawn(async move { drain_scoped(&daemon, &authority, &Table::default()).await })
                .await
        };
        assert!(crashed.expect_err("crashed").is_panic());
        assert!(!fs.present(&scope_id), "rmdir happened");
        assert_eq!(
            scope(&daemon, &lease_id).state,
            LeaseScopeState::Withdrawn,
            "never committed"
        );
        shutdown(daemon);

        let daemon = open_seeded(&dir, clock());
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_eq!(
            fs.killed().len(),
            1,
            "ENOENT proved it; nothing to kill again"
        );
        assert_auto_released(&daemon, &lease_id, fence);
        shutdown(daemon);
    }

    #[tokio::test]
    async fn a_failed_removal_retries_until_gone() {
        let dir = TestDir::new("lease-scope-retry");
        let (fs, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        let (lease_id, fence) = scoped_rig(&daemon, "agent-retry", &authority).await;
        let scope_id = scope(&daemon, &lease_id).scope_id;
        fs.failing_removals.store(1, Ordering::SeqCst);

        let report = drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_eq!(
            report.retries_pending, 1,
            "a failed removal is requeued, not parked"
        );
        assert!(revoking(&lease(&daemon, &lease_id).expect("still fenced")));
        assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Withdrawn);
        assert!(fs.present(&scope_id));

        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert!(!fs.present(&scope_id));
        assert_auto_released(&daemon, &lease_id, fence);
        shutdown(daemon);
    }

    #[tokio::test]
    async fn reopen_after_scope_removed_never_recreates() {
        let dir = TestDir::new("lease-scope-reopen");
        let (fs, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        let (lease_id, fence) = scoped_rig(&daemon, "agent-reopen", &authority).await;
        let scope_id = scope(&daemon, &lease_id).scope_id;
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_auto_released(&daemon, &lease_id, fence);
        shutdown(daemon);

        let daemon = open_seeded(&dir, clock());
        let create_key = format!("lease_scope:{scope_id}");
        rusqlite::Connection::open(daemon.database_path())
            .expect("ledger")
            .execute(
                "UPDATE outbox SET state = 'pending' WHERE intent_key = ?1",
                [&create_key],
            )
            .expect("replay the mkdir intent");
        drain_scoped(&daemon, &authority, &Table::default()).await;
        let made_again = fs.made().iter().filter(|id| **id == scope_id).count();
        assert_eq!(made_again, 1, "a removed scope is never made again");
        assert!(!fs.present(&scope_id));
        assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Removed);

        assert_accepted(&declare(&daemon, "other", 1).await);
        let (next, _) = lease_ref(&acquire(&daemon, "other", "agent-reopen", None, "").await);
        let fresh = scope(&daemon, &next).scope_id;
        assert_ne!(fresh, scope_id);
        assert!(
            !fresh.ends_with(scope_id.rsplit_once('-').unwrap().1),
            "seq is never reused"
        );
        shutdown(daemon);
    }

    #[tokio::test]
    async fn no_mkdir_after_withdrawal() {
        let dir = TestDir::new("lease-scope-withdrawn-first");
        let (fs, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        assert_accepted(&declare(&daemon, RIG, 1).await);
        let (lease_id, fence) = lease_ref(&acquire(&daemon, RIG, "agent-early", None, "").await);
        let scope_id = scope(&daemon, &lease_id).scope_id;
        queue_next(&daemon).await;
        let fence = forced(&daemon, &lease_id, fence).await;
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert!(fs.made().is_empty(), "withdrawn before the mkdir ran");
        assert_eq!(
            effect_outcome(&daemon, &format!("lease_scope:{scope_id}")).as_deref(),
            Some("skipped")
        );
        assert_owner_confirm(&daemon, &lease_id, fence, "never made").await;
        shutdown(daemon);
    }

    #[tokio::test]
    async fn preexisting_warm_tree_owner_confirm() {
        let dir = TestDir::new("lease-scope-warm");
        let (_, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        put_session(
            &daemon,
            "agent-warm",
            HandleState::Warm,
            LaunchMarker::Running,
        )
        .await;
        let (lease_id, fence) = scoped_rig(&daemon, "agent-warm", &authority).await;
        assert!(
            !scope(&daemon, &lease_id).covered,
            "a warm tree predates the scope"
        );
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Removed);
        assert_owner_confirm(&daemon, &lease_id, fence, "warm tree").await;
        shutdown(daemon);

        let dir = TestDir::new("lease-scope-preexisting-dir");
        let (fs, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        // The directory the next grant names already exists: an unowned tree.
        let seq = daemon.read(|s| s.internal.sequence);
        let taken = format!("lease-{:06}-{:06}", seq + 1, seq + 2);
        fs.dirs.lock().unwrap().insert(taken.clone());
        let (lease_id, fence) = scoped_rig(&daemon, "agent-dir", &authority).await;
        let collided = scope(&daemon, &lease_id);
        assert_eq!(collided.scope_id, taken);
        assert!(
            !collided.covered && collided.parent.is_none(),
            "never parented"
        );
        assert_eq!(
            effect_outcome(&daemon, &format!("lease_scope:{taken}")).as_deref(),
            Some("collided")
        );
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert!(
            fs.killed().is_empty() && fs.present(&taken),
            "never cgroup.kill an unowned tree"
        );
        assert_owner_confirm(&daemon, &lease_id, fence, "pre-existing directory").await;
        shutdown(daemon);
    }

    #[tokio::test]
    async fn multi_lease_owner_confirm() {
        let dir = TestDir::new("lease-scope-multi");
        let (_, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        assert_accepted(&declare(&daemon, "other", 1).await);
        let (first, _) = lease_ref(&acquire(&daemon, "other", "agent-multi", None, "").await);
        assert!(scope(&daemon, &first).covered);
        let (lease_id, fence) = scoped_rig(&daemon, "agent-multi", &authority).await;
        assert!(
            !scope(&daemon, &first).covered,
            "a second scoped lease uncovers both"
        );
        assert!(!scope(&daemon, &lease_id).covered);
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_owner_confirm(&daemon, &lease_id, fence, "second scoped lease").await;
        shutdown(daemon);
    }

    /// The grant proved the old owner cold; the new owner's warm session never was inside the scope.
    #[tokio::test]
    async fn coverage_is_void_after_lane_reassignment() {
        let dir = TestDir::new("lease-scope-reassigned");
        let (_, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        add_lane(&daemon, "lane-cov", "agent-cov-old").await;
        put_session(
            &daemon,
            "agent-cov-new",
            HandleState::Warm,
            LaunchMarker::Running,
        )
        .await;
        assert_accepted(&declare(&daemon, RIG, 1).await);
        let (lease_id, fence) = lease_ref(&acquire(&daemon, RIG, "lane-cov", None, "").await);
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert!(scope(&daemon, &lease_id).covered);

        set_owner(&daemon, "lane-cov", "agent-cov-new").await;
        assert!(
            !reserve(&daemon, "agent-cov-new", "attempt-new", true).await,
            "no join on a void proof"
        );
        queue_next(&daemon).await;
        let fence = forced(&daemon, &lease_id, fence).await;
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Removed);
        assert_owner_confirm(&daemon, &lease_id, fence, "reassigned lane").await;
        shutdown(daemon);
    }

    /// A reassignment makes an agent's covered scope overlap a lane scope the grant never saw.
    #[tokio::test]
    async fn a_reassignment_that_overlaps_scopes_voids_coverage() {
        let dir = TestDir::new("lease-scope-overlap");
        let (_, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        add_lane(&daemon, "lane-ov", "agent-ov-y").await;
        assert_accepted(&declare(&daemon, "other", 1).await);
        let (lane_lease, _) = lease_ref(&acquire(&daemon, "other", "lane-ov", None, "").await);
        let (lease_id, fence) = scoped_rig(&daemon, "agent-ov-x", &authority).await;
        assert!(scope(&daemon, &lane_lease).covered && scope(&daemon, &lease_id).covered);

        set_owner(&daemon, "lane-ov", "agent-ov-x").await;
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Removed);
        assert_owner_confirm(&daemon, &lease_id, fence, "overlapping scopes").await;
        shutdown(daemon);
    }

    /// A ref reused by a relaunch is not the identity that joined; its tree may live outside the scope.
    #[tokio::test]
    async fn membership_binds_the_exact_identity_not_the_ref() {
        let dir = TestDir::new("lease-scope-identity");
        let (_, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        let holder = "agent-ident";
        assert_accepted(&declare(&daemon, RIG, 1).await);
        let (lease_id, fence) = lease_ref(&acquire(&daemon, RIG, holder, None, "").await);
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert!(reserve(&daemon, holder, "attempt-1", true).await);
        let table = Table::default();
        table.spawn(900_801, 81);
        admit(
            &daemon,
            "attempt-1",
            owned("proc-ident", holder, 900_801, 81, ids::ENV_LOCAL),
        )
        .await;
        table.procs.lock().unwrap().remove(&900_801);
        table.spawn(900_802, 82);
        relaunch_under_ref(&daemon, "proc-ident", holder, 900_802, 82).await;

        queue_next(&daemon).await;
        let fence = forced(&daemon, &lease_id, fence).await;
        drain_scoped(&daemon, &authority, &table).await;
        assert_eq!(table.killed(), vec![900_802]);
        drain_scoped(&daemon, &authority, &table).await;
        assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Removed);
        assert_owner_confirm(&daemon, &lease_id, fence, "relaunched identity").await;
        shutdown(daemon);
    }

    #[tokio::test]
    async fn shared_host_owner_confirm() {
        let dir = TestDir::new("lease-scope-shared");
        let (_, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        assert_accepted(&declare(&daemon, RIG, 1).await);
        let (lease_id, fence) = lease_ref(&acquire(&daemon, RIG, "agent-shared", None, "").await);
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert!(scope(&daemon, &lease_id).covered);
        assert!(
            !reserve(&daemon, "agent-shared", "attempt-shared", false).await,
            "a shared host cannot join"
        );
        let shared = scope(&daemon, &lease_id);
        assert!(!shared.covered && shared.reservations.is_empty());
        queue_next(&daemon).await;
        let fence = forced(&daemon, &lease_id, fence).await;
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_owner_confirm(&daemon, &lease_id, fence, "shared host").await;
        shutdown(daemon);
    }

    #[tokio::test]
    async fn undelegated_owner_confirm() {
        let dir = TestDir::new("lease-scope-undelegated");
        let daemon = open_seeded(&dir, clock());
        let (lease_id, fence) = scoped_rig(&daemon, "agent-undelegated", &undelegated()).await;
        let unmade = scope(&daemon, &lease_id);
        assert!(unmade.covered && unmade.parent.is_none());
        assert_eq!(
            effect_outcome(&daemon, &format!("lease_scope:{}", unmade.scope_id)).as_deref(),
            Some("unmade")
        );
        drain_scoped(&daemon, &undelegated(), &Table::default()).await;
        assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Withdrawn);
        assert_owner_confirm(&daemon, &lease_id, fence, "undelegated").await;
        shutdown(daemon);
    }

    #[tokio::test]
    async fn authorized_unspawned_launch_blocks_coverage() {
        let dir = TestDir::new("lease-scope-unspawned");
        let daemon = open_seeded(&dir, clock());
        assert_accepted(&declare(&daemon, "pool", 8).await);
        let cases = [
            (
                "agent-cold",
                HandleState::Hibernated,
                LaunchMarker::Idle,
                true,
            ),
            (
                "agent-pre-spawn",
                HandleState::Resuming,
                LaunchMarker::PreSpawn,
                false,
            ),
            (
                "agent-spawning",
                HandleState::Resuming,
                LaunchMarker::Spawning,
                false,
            ),
            (
                "agent-resuming",
                HandleState::Resuming,
                LaunchMarker::Idle,
                false,
            ),
            (
                "agent-recovery",
                HandleState::RecoveryHold,
                LaunchMarker::Idle,
                false,
            ),
            (
                "agent-pre-closed",
                HandleState::Closed,
                LaunchMarker::PreSpawn,
                false,
            ),
        ];
        for (agent, state, marker, covered) in cases {
            put_session(&daemon, agent, state, marker).await;
            let (lease_id, _) = lease_ref(&acquire(&daemon, "pool", agent, None, "").await);
            assert_eq!(scope(&daemon, &lease_id).covered, covered, "{agent}");
        }
        shutdown(daemon);
    }

    #[tokio::test]
    async fn enoent_under_foreign_parent_owner_confirm() {
        let dir = TestDir::new("lease-scope-foreign");
        let (fs, authority) = fake();
        let daemon = open_seeded(&dir, clock());
        let (lease_id, fence) = scoped_rig(&daemon, "agent-foreign", &authority).await;
        let scope_id = scope(&daemon, &lease_id).scope_id;
        // `leases` under the current root is another directory, with no such scope.
        fs.dirs.lock().unwrap().remove(&scope_id);
        fs.parent.lock().unwrap().ino = 43;
        drain_scoped(&daemon, &authority, &Table::default()).await;
        assert_eq!(
            scope(&daemon, &lease_id).state,
            LeaseScopeState::Withdrawn,
            "ENOENT under a foreign parent proves nothing"
        );
        assert_owner_confirm(&daemon, &lease_id, fence, "foreign parent").await;
        shutdown(daemon);
    }

    /// L11b: a launch counts toward coverage only while it holds a durable, explicit scope authorization.
    mod launch {
        use std::future::Future;
        use std::io::BufRead;
        use std::path::{Path, PathBuf};
        use std::pin::Pin;

        use akort_daemon::Io;
        use akort_daemon::containment::{
            ContainedChild, ContainmentError, ContainmentMode, ContainmentPolicy, SpawnIo,
            WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained,
            probe_containment_available, spawn_contained,
        };
        use akort_daemon::harness::hibernation::{
            HibernationError, Hibernator, ResumeStep, WakeOutcome,
        };
        use akort_daemon::harness::memory::FakeSampler;
        use akort_daemon::harness::pool::{
            FakeAdapter, LaunchContract, LaunchSpec, PoolError, Prepared, ReattachRefused,
            Reattached, RuntimeAdapter, RuntimeClass, SessionBinding, SessionLaunch,
            TerminateOutcome,
        };
        use akort_daemon::harness::session_store::TurnFence;
        use akort_daemon::harness::workspace::{LaunchSpecSource, WorkspaceError};
        use akort_daemon::process::ProcfsHost;
        use akort_daemon::process::revocation::PidfdKill;
        use akort_daemon::state::DaemonState;

        use super::*;

        /// What the fake scope's `cgroup.procs` does with the launcher's write.
        enum Procs {
            /// `/dev/null`: accepted.
            Accepts,
            /// A read-only handle: refused, so the launcher exits before `J`.
            Refuses,
            /// A FIFO whose buffer is full: the write blocks, so no `J` ever arrives.
            Blocks(OwnedFd),
        }

        /// The in-memory scopes, with a stand-in `cgroup.procs`.
        struct LaunchCgroups {
            inner: Arc<FakeCgroups>,
            procs: Procs,
        }

        impl ScopeFs for LaunchCgroups {
            fn create(&self, scope_id: &str) -> Result<Created, String> {
                self.inner.create(scope_id)
            }

            fn remove<'a>(
                &'a self,
                parent: &'a ScopeParent,
                scope_id: &'a str,
            ) -> RemovalFuture<'a> {
                self.inner.remove(parent, scope_id)
            }

            fn open_procs(
                &self,
                _parent: &ScopeParent,
                scope_id: &str,
            ) -> std::io::Result<OwnedFd> {
                if !self.inner.present(scope_id) {
                    return Err(std::io::ErrorKind::NotFound.into());
                }
                let open = |write: bool| {
                    std::fs::OpenOptions::new()
                        .read(!write)
                        .write(write)
                        .open("/dev/null")
                        .map(OwnedFd::from)
                };
                match &self.procs {
                    Procs::Accepts => open(true),
                    Procs::Refuses => open(false),
                    Procs::Blocks(writer) => writer.try_clone(),
                }
            }
        }

        fn launch_cgroups(procs: Procs) -> Arc<dyn ScopeFs> {
            let (inner, _) = fake();
            Arc::new(LaunchCgroups { inner, procs })
        }

        /// A FIFO's blocking write end with its buffer already full (the reader and filler stay open with it).
        fn full_fifo(dir: &Path) -> (OwnedFd, Vec<OwnedFd>) {
            use rustix::fs::{Mode, OFlags};
            let path = dir.join("procs.fifo");
            let made = std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .expect("mkfifo");
            assert!(made.success());
            let flags = OFlags::CLOEXEC | OFlags::NONBLOCK;
            let reader =
                rustix::fs::open(&path, OFlags::RDONLY | flags, Mode::empty()).expect("reader");
            let filler =
                rustix::fs::open(&path, OFlags::WRONLY | flags, Mode::empty()).expect("filler");
            while rustix::io::write(&filler, &[0u8; 4096]).is_ok() {}
            let writer = rustix::fs::open(&path, OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty())
                .expect("writer");
            (writer, vec![reader, filler])
        }

        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Mode {
            /// Promises `Contained` and launches through bubblewrap.
            Contained,
            /// Promises `Contained`, but bubblewrap is missing and the policy allows the uncontained fallback.
            FallsBack,
            /// Promises `Contained`, then spawns its own process and never looks at the join.
            IgnoresJoin,
            /// Promises `Contained` and fails with no proof the launch never started.
            Ambiguous,
            /// Promises `Contained`, joins, and is killed before bubblewrap releases its program.
            DiesAfterJoin,
            /// Promises nothing (a shared or uncontained host): its tree runs outside any scope.
            Uncovered,
        }

        #[derive(Clone, Copy, PartialEq)]
        enum Stage {
            BeforeLaunch,
            AfterLaunch,
        }

        type Hook = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

        /// A `claude`-keyed per-session adapter whose launches are real `sleep` trees.
        struct ScopedAdapter {
            inner: FakeAdapter,
            mode: Mode,
            root: PathBuf,
            pause: Option<(Stage, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
            on_prepare: Option<Hook>,
            children: Mutex<Vec<ContainedChild>>,
        }

        impl ScopedAdapter {
            fn build(label: &str, mode: Mode) -> Self {
                let id = uuid::Uuid::now_v7().simple().to_string();
                let root = PathBuf::from(format!("/tmp/akl-{label}-{}", &id[id.len() - 8..]));
                std::fs::create_dir_all(root.join("worktree")).expect("worktree");
                std::fs::create_dir_all(root.join("state")).expect("state");
                Self {
                    inner: FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess),
                    mode,
                    root,
                    pause: None,
                    on_prepare: None,
                    children: Mutex::default(),
                }
            }

            fn new(label: &str, mode: Mode) -> Arc<Self> {
                Arc::new(Self::build(label, mode))
            }

            fn paused(
                label: &str,
                mode: Mode,
                stage: Stage,
            ) -> (
                Arc<Self>,
                Arc<tokio::sync::Notify>,
                Arc<tokio::sync::Notify>,
            ) {
                let (entered, gate) = (Arc::default(), Arc::default());
                let mut adapter = Self::build(label, mode);
                adapter.pause = Some((stage, Arc::clone(&entered), Arc::clone(&gate)));
                (Arc::new(adapter), entered, gate)
            }

            fn worktree(&self) -> PathBuf {
                std::fs::canonicalize(self.root.join("worktree")).expect("worktree")
            }

            async fn pause_at(&self, stage: Stage) {
                if let Some((at, entered, gate)) = &self.pause
                    && *at == stage
                {
                    entered.notify_one();
                    gate.notified().await;
                }
            }

            /// Claude's mapping: a join refusal is not itself proof (only the join evidence is); anything else is
            /// a blanket refusal, which the join evidence must still outrank.
            fn mapped(error: ContainmentError) -> PoolError {
                match error {
                    ContainmentError::JoinRefused { .. } => PoolError::Launch(error.to_string()),
                    other => PoolError::LaunchRefused(other.to_string()),
                }
            }

            fn launch(&self, key: &SessionKey, spec: &LaunchSpec) -> Result<u32, PoolError> {
                let sock_dir = ensure_agent_socket_dir(&self.root.join("state"), &key.agent_id)
                    .map_err(Self::mapped)?;
                let policy = match self.mode {
                    Mode::FallsBack => ContainmentPolicy::new()
                        .with_bwrap_binary("/nonexistent/bwrap")
                        .with_allow_uncontained_local_workers(true),
                    _ => ContainmentPolicy::new(),
                };
                let sandbox = WorkerSandboxSpec::new(&key.agent_id, self.worktree(), sock_dir)
                    .with_scope_join(spec.scope_join.clone());
                let io = SpawnIo {
                    stdin: std::process::Stdio::null(),
                    stdout: std::process::Stdio::piped(),
                    stderr: std::process::Stdio::null(),
                };
                let mut child = launch_contained(
                    &policy,
                    &sandbox,
                    "/bin/sh",
                    &["-c", "sleep 300 & echo forked; exec sleep 300"],
                    io,
                )
                .map_err(Self::mapped)?;
                let stdout = child
                    .child
                    .stdout
                    .take()
                    .expect("stdout")
                    .into_owned_fd()
                    .expect("fd");
                let mut line = String::new();
                std::io::BufReader::new(std::fs::File::from(stdout))
                    .read_line(&mut line)
                    .expect("forked");
                assert_eq!(
                    line.trim(),
                    "forked",
                    "the provider's own descendant exists"
                );
                let pid = child.child.id().expect("pid");
                self.children.lock().unwrap().push(child);
                Ok(pid)
            }

            fn die_after_join(&self, key: &SessionKey, spec: &LaunchSpec) -> PoolError {
                let sock_dir = ensure_agent_socket_dir(&self.root.join("state"), &key.agent_id)
                    .expect("socket dir");
                let sandbox = WorkerSandboxSpec::new(&key.agent_id, self.worktree(), sock_dir)
                    .with_scope_join(spec.scope_join.clone());
                let policy = ContainmentPolicy::new();
                let pending = spawn_contained(&policy, &sandbox, "true", &[""], SpawnIo::piped())
                    .expect("joined");
                drop(pending);
                PoolError::NeverRan("exited before signalling readiness".into())
            }

            fn spawn_outside(&self) -> u32 {
                let child = tokio::process::Command::new("sleep")
                    .arg("300")
                    .process_group(0)
                    .spawn()
                    .expect("spawn");
                let pid = child.id().expect("pid");
                let mode = ContainmentMode::UncontainedOverride;
                self.children
                    .lock()
                    .unwrap()
                    .push(ContainedChild { child, mode });
                pid
            }

            fn pids(&self) -> Vec<u32> {
                let children = self.children.lock().unwrap();
                children.iter().filter_map(|c| c.child.id()).collect()
            }
        }

        impl Drop for ScopedAdapter {
            fn drop(&mut self) {
                for child in self.children.lock().unwrap().iter() {
                    child.kill_process_group();
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        impl RuntimeAdapter for ScopedAdapter {
            fn adapter_key(&self) -> &'static str {
                self.inner.adapter_key()
            }

            fn runtime_class(&self) -> RuntimeClass {
                self.inner.runtime_class()
            }

            fn launch_contract(&self) -> LaunchContract {
                match self.mode {
                    Mode::Uncovered => LaunchContract::Uncovered,
                    _ => LaunchContract::Contained,
                }
            }

            fn prepare<'a>(
                &'a self,
                key: &'a SessionKey,
                spec: &'a LaunchSpec,
            ) -> Io<'a, Result<Prepared, PoolError>> {
                Box::pin(async move {
                    if let Some(hook) = &self.on_prepare {
                        hook().await;
                    }
                    self.inner.prepare(key, spec).await
                })
            }

            fn spawn<'a>(
                &'a self,
                key: &'a SessionKey,
                spec: &'a LaunchSpec,
                binding: &'a SessionBinding,
            ) -> Io<'a, Result<SessionLaunch, PoolError>> {
                Box::pin(async move {
                    self.pause_at(Stage::BeforeLaunch).await;
                    let pid = match self.mode {
                        Mode::Contained | Mode::FallsBack => self.launch(key, spec)?,
                        Mode::IgnoresJoin | Mode::Uncovered => self.spawn_outside(),
                        Mode::DiesAfterJoin => return Err(self.die_after_join(key, spec)),
                        Mode::Ambiguous => {
                            return Err(PoolError::Launch("exit status unknown".into()));
                        }
                    };
                    self.pause_at(Stage::AfterLaunch).await;
                    let base = self.inner.spawn(key, spec, binding).await?;
                    Ok(SessionLaunch {
                        pid: Some(pid),
                        start_identity: Some(ProcfsHost::start_identity(pid).expect("identity")),
                        ..base
                    })
                })
            }

            fn resume<'a>(
                &'a self,
                key: &'a SessionKey,
                spec: &'a LaunchSpec,
                _external_session_id: &'a str,
                binding: &'a SessionBinding,
            ) -> Io<'a, Result<SessionLaunch, PoolError>> {
                self.spawn(key, spec, binding)
            }

            fn reattach<'a>(
                &'a self,
                key: &'a SessionKey,
                binding: &'a SessionBinding,
            ) -> Io<'a, Result<Reattached, ReattachRefused>> {
                self.inner.reattach(key, binding)
            }

            fn terminate<'a>(
                &'a self,
                launch: &'a SessionLaunch,
            ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
                self.inner.terminate(launch)
            }
        }

        struct Specs(PathBuf);

        impl LaunchSpecSource for Specs {
            fn launch_spec(
                &self,
                _state: &DaemonState,
                _key: &SessionKey,
            ) -> Result<LaunchSpec, WorkspaceError> {
                Ok(LaunchSpec {
                    cwd: self.0.clone(),
                    ..LaunchSpec::default()
                })
            }
        }

        /// The bubblewrap these launches need, or a logged skip.
        fn bwrap(name: &str) -> bool {
            match probe_containment_available(&ContainmentPolicy::new()) {
                Ok(_) => true,
                Err(error) => {
                    eprintln!("SKIP {name}: bubblewrap unavailable: {error}");
                    false
                }
            }
        }

        fn session(agent: &str) -> SessionKey {
            SessionKey {
                agent_id: agent.into(),
                harness_key: "claude".into(),
                provider_key: "anthropic".into(),
                account_key: "acct".into(),
            }
        }

        fn hibernator(
            daemon: &Arc<AkortDaemon>,
            fs: &Arc<dyn ScopeFs>,
            adapter: &Arc<ScopedAdapter>,
        ) -> Hibernator {
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock(),
                Arc::new(ProcfsHost),
            )
            .with_launch_specs(Arc::new(Specs(adapter.worktree())))
            .with_adapter("claude", adapter.clone() as Arc<dyn RuntimeAdapter>)
            .with_scope_fs(fs.clone())
        }

        async fn pin(daemon: &AkortDaemon, agent: &str) -> TurnFence {
            let key = session(agent);
            daemon
                .host(move |tx| {
                    session_store::put_live_pin(tx, &key);
                    Ok(session_store::turn_fence(tx, &key.agent_id))
                })
                .await
                .expect("host tx")
                .expect("pin")
        }

        /// `agent` holds a made, covered scope on `RIG` and the live pin of its `claude` session.
        async fn scoped_holder(
            daemon: &AkortDaemon,
            fs: &Arc<dyn ScopeFs>,
            agent: &str,
        ) -> (String, u64, TurnFence) {
            assert_accepted(&declare(daemon, RIG, 1).await);
            let (lease_id, fence) = lease_ref(&acquire(daemon, RIG, agent, None, "").await);
            drain_scoped(daemon, fs, &Table::default()).await;
            let made = scope(daemon, &lease_id);
            assert!(made.covered && made.parent.is_some(), "{made:?}");
            (lease_id, fence, pin(daemon, agent).await)
        }

        async fn handle(daemon: &AkortDaemon, agent: &str) -> SessionHandle {
            let key = session(agent);
            daemon
                .host(move |tx| Ok(session_store::load(tx.sql, &key)))
                .await
                .expect("host tx")
                .expect("load")
                .expect("store")
                .expect("handle")
        }

        async fn recorded(daemon: &AkortDaemon, agent: &str) -> Option<v1::OwnedProcess> {
            let key = session(agent);
            daemon
                .host(move |tx| Ok(session_store::session_process(tx, &key)))
                .await
                .expect("host tx")
                .expect("process")
        }

        fn resumed(outcome: Result<WakeOutcome, HibernationError>) -> SessionLaunch {
            match outcome {
                Ok(WakeOutcome::Resumed { launch, .. }) => launch,
                other => panic!("launch did not commit warm: {other:?}"),
            }
        }

        /// Forces `lease_id` REVOKING and drains its revocation, which auto-releases or waits for the Owner, who
        /// then confirms: either way the lease is gone and its scope settled.
        async fn revoke_and_confirm(
            daemon: &AkortDaemon,
            fs: &Arc<dyn ScopeFs>,
            lease_id: &str,
            fence: u64,
        ) {
            queue_next(daemon).await;
            let fence = forced(daemon, lease_id, fence).await;
            drain_scoped(daemon, fs, &Table::default()).await;
            if lease(daemon, lease_id).is_some() {
                assert_owner_confirm(daemon, lease_id, fence, "revoked mid-launch").await;
            }
            assert!(lease(daemon, lease_id).is_none());
        }

        #[tokio::test]
        async fn join_success_moves_reservation_to_member() {
            if !bwrap("join_success_moves_reservation_to_member") {
                return;
            }
            let dir = TestDir::new("lease-scope-join");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-join";
            let (lease_id, _, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("join", Mode::Contained);

            let launch = resumed(
                hibernator(&daemon, &fs, &adapter)
                    .launch_fresh(&session(agent), turn)
                    .await,
            );
            let pid = launch.pid.expect("pid");
            let admitted = scope(&daemon, &lease_id);
            assert_eq!(
                admitted.members,
                BTreeSet::from([member_key(pid, launch.start_identity.as_deref().unwrap())]),
                "the exact launched identity, credited only after the launcher's J"
            );
            assert!(admitted.reservations.is_empty() && admitted.covered);
            assert_eq!(recorded(&daemon, agent).await.map(|p| p.pid), Some(pid));
            shutdown(daemon);
        }

        #[tokio::test]
        async fn a_refused_join_reverts_the_launch_and_its_reservation() {
            if !bwrap("a_refused_join_reverts_the_launch_and_its_reservation") {
                return;
            }
            let dir = TestDir::new("lease-scope-join-refused");
            let fs = launch_cgroups(Procs::Refuses);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-refused";
            let (lease_id, _, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("refused", Mode::Contained);

            let refused = hibernator(&daemon, &fs, &adapter)
                .launch_fresh(&session(agent), turn)
                .await;
            assert!(
                matches!(&refused, Err(HibernationError::Pool(PoolError::LaunchRefused(reason))) if reason.contains("join refused")),
                "{refused:?}"
            );
            let reverted = handle(&daemon, agent).await;
            assert_eq!(
                (reverted.state, reverted.launch_marker),
                (HandleState::Closed, LaunchMarker::Idle)
            );
            let unjoined = scope(&daemon, &lease_id);
            assert!(unjoined.reservations.is_empty() && unjoined.members.is_empty());
            assert!(unjoined.covered, "nothing ran, nothing escaped");
            assert!(recorded(&daemon, agent).await.is_none());
            shutdown(daemon);
        }

        /// A launcher known dead after it joined, before its program was released, ran nothing: no hold.
        #[tokio::test]
        async fn a_launch_that_died_after_its_join_is_reverted() {
            if !bwrap("a_launch_that_died_after_its_join_is_reverted") {
                return;
            }
            let dir = TestDir::new("lease-scope-died-joined");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-died-joined";
            let (lease_id, _, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("died-joined", Mode::DiesAfterJoin);

            let failed = hibernator(&daemon, &fs, &adapter)
                .launch_fresh(&session(agent), turn)
                .await;
            assert!(
                matches!(&failed, Err(HibernationError::Pool(PoolError::NeverRan(_)))),
                "{failed:?}"
            );
            assert_eq!(handle(&daemon, agent).await.state, HandleState::Closed);
            let after = scope(&daemon, &lease_id);
            assert!(after.reservations.is_empty() && after.members.is_empty());
            shutdown(daemon);
        }

        /// W7a #1: the uncontained fallback never joins, so it never runs under a contained authorization.
        #[tokio::test]
        async fn an_uncontained_fallback_refuses_its_join_before_exec() {
            let dir = TestDir::new("lease-scope-fallback");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-fallback";
            let (lease_id, _, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("fallback", Mode::FallsBack);

            let refused = hibernator(&daemon, &fs, &adapter)
                .launch_fresh(&session(agent), turn)
                .await;
            assert!(
                matches!(&refused, Err(HibernationError::Pool(PoolError::LaunchRefused(reason))) if reason.contains("needs bubblewrap")),
                "{refused:?}"
            );
            assert!(adapter.pids().is_empty(), "the worker never ran");
            let reverted = handle(&daemon, agent).await;
            assert_eq!(reverted.state, HandleState::Closed);
            let untouched = scope(&daemon, &lease_id);
            assert!(untouched.reservations.is_empty() && untouched.members.is_empty());
            shutdown(daemon);
        }

        /// W7a #1/#3: a launch that cannot keep its tree in a scope uncovers it durably before `prepare` runs.
        #[tokio::test]
        async fn an_uncovered_launch_uncovers_before_prepare() {
            let dir = TestDir::new("lease-scope-uncovered");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-shared";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut adapter = ScopedAdapter::build("uncovered", Mode::Uncovered);
            adapter.on_prepare = Some({
                let (daemon, seen, lease_id) = (daemon.clone(), seen.clone(), lease_id.clone());
                Arc::new(move || {
                    let covered = scope(&daemon, &lease_id).covered;
                    seen.lock().unwrap().push(covered);
                    Box::pin(async {})
                })
            });
            let adapter = Arc::new(adapter);

            resumed(
                hibernator(&daemon, &fs, &adapter)
                    .launch_fresh(&session(agent), turn)
                    .await,
            );
            assert_eq!(
                *seen.lock().unwrap(),
                vec![false],
                "uncovered before any host could start"
            );
            let shared = scope(&daemon, &lease_id);
            assert!(shared.reservations.is_empty() && shared.members.is_empty());
            queue_next(&daemon).await;
            let fence = forced(&daemon, &lease_id, fence).await;
            drain_scoped(&daemon, &fs, &Table::default()).await;
            assert_owner_confirm(&daemon, &lease_id, fence, "a shared host").await;
            shutdown(daemon);
        }

        /// W7a #3: a grant racing `prepare` already sees the fresh launch's reserved row and stays uncovered.
        #[tokio::test]
        async fn a_grant_during_prepare_sees_the_launch_in_flight() {
            let dir = TestDir::new("lease-scope-grant-race");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-race";
            assert_accepted(&declare(&daemon, RIG, 1).await);
            let turn = pin(&daemon, agent).await;
            let granted = Arc::new(Mutex::new(Vec::new()));
            let mut adapter = ScopedAdapter::build("grant-race", Mode::Uncovered);
            adapter.on_prepare = Some({
                let (daemon, granted) = (daemon.clone(), granted.clone());
                Arc::new(move || {
                    let (daemon, granted) = (daemon.clone(), granted.clone());
                    Box::pin(async move {
                        if granted.lock().unwrap().is_empty() {
                            let (lease_id, _) =
                                lease_ref(&acquire(&daemon, RIG, "agent-race", None, "").await);
                            let covered = scope(&daemon, &lease_id).covered;
                            granted.lock().unwrap().push(covered);
                        }
                    })
                })
            });
            let adapter = Arc::new(adapter);

            resumed(
                hibernator(&daemon, &fs, &adapter)
                    .launch_fresh(&session(agent), turn)
                    .await,
            );
            assert_eq!(
                *granted.lock().unwrap(),
                vec![false],
                "the grant saw a launch in flight"
            );
            shutdown(daemon);
        }

        /// W7a #2: a reservation neither admitted nor proven reverted keeps the revocation with the Owner.
        #[tokio::test]
        async fn an_unresolved_reservation_blocks_auto_release() {
            let dir = TestDir::new("lease-scope-unresolved");
            let (_, authority) = fake();
            let daemon = open_seeded(&dir, clock());
            let holder = "agent-unresolved";
            assert_accepted(&declare(&daemon, RIG, 1).await);
            let (lease_id, fence) = lease_ref(&acquire(&daemon, RIG, holder, None, "").await);
            drain_scoped(&daemon, &authority, &Table::default()).await;
            assert!(reserve(&daemon, holder, "attempt-unresolved", true).await);
            queue_next(&daemon).await;
            let fence = forced(&daemon, &lease_id, fence).await;
            drain_scoped(&daemon, &authority, &Table::default()).await;
            assert_eq!(scope(&daemon, &lease_id).state, LeaseScopeState::Removed);
            assert_owner_confirm(&daemon, &lease_id, fence, "an unresolved launch").await;
            shutdown(daemon);
        }

        /// W7a #4: `admit` refuses a reservation the revocation voided instead of silently crediting the identity.
        #[tokio::test]
        async fn admit_refuses_a_voided_reservation() {
            let dir = TestDir::new("lease-scope-admit-void");
            let (_, authority) = fake();
            let daemon = open_seeded(&dir, clock());
            let holder = "agent-admit-void";
            assert_accepted(&declare(&daemon, RIG, 1).await);
            let (lease_id, fence) = lease_ref(&acquire(&daemon, RIG, holder, None, "").await);
            drain_scoped(&daemon, &authority, &Table::default()).await;
            assert!(reserve(&daemon, holder, "attempt-void", true).await);
            queue_next(&daemon).await;
            forced(&daemon, &lease_id, fence).await;
            let process = owned("proc-void", holder, 900_901, 91, ids::ENV_LOCAL);
            let admitted = daemon
                .host(move |tx| Ok(cgroup::admit(tx, "attempt-void", &process)))
                .await
                .expect("host tx")
                .expect("admit");
            assert!(!admitted, "a Withdrawn scope admits nothing");
            let voided = scope(&daemon, &lease_id);
            assert!(voided.members.is_empty() && voided.reservations.contains("attempt-void"));
            shutdown(daemon);
        }

        /// W7a #2: an error with no proof invalidates its exact pinned scope even once it is Withdrawn.
        #[tokio::test]
        async fn an_ambiguous_failure_invalidates_its_withdrawn_scope() {
            let dir = TestDir::new("lease-scope-ambiguous");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-ambiguous";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let (adapter, entered, gate) =
                ScopedAdapter::paused("ambiguous", Mode::Ambiguous, Stage::BeforeLaunch);
            let launching = {
                let hibernator = hibernator(&daemon, &fs, &adapter);
                tokio::spawn(async move {
                    hibernator
                        .launch_fresh(&session("agent-ambiguous"), turn)
                        .await
                })
            };
            entered.notified().await;
            queue_next(&daemon).await;
            let fence = forced(&daemon, &lease_id, fence).await;
            gate.notify_one();
            assert!(launching.await.expect("task").is_err());

            let held = handle(&daemon, agent).await;
            assert_eq!(
                (held.state, held.launch_marker),
                (HandleState::RecoveryHold, LaunchMarker::Spawning),
                "identity unknown: the hold keeps the launch marker"
            );
            let pinned = scope(&daemon, &lease_id);
            assert_eq!(pinned.state, LeaseScopeState::Withdrawn);
            assert_eq!(
                pinned.reservations,
                BTreeSet::from([held.resume_attempt_id.expect("attempt")])
            );
            assert!(
                !pinned.covered,
                "the withdrawn scope it was pinned to is invalidated"
            );
            drain_scoped(&daemon, &fs, &Table::default()).await;
            assert_owner_confirm(&daemon, &lease_id, fence, "an ambiguous launch").await;
            shutdown(daemon);
        }

        /// W7a P2: a launcher that never acknowledges is a durable hold even when the adapter calls it a refusal.
        #[tokio::test]
        async fn an_unacknowledged_join_holds_and_keeps_its_reservation() {
            if !bwrap("an_unacknowledged_join_holds_and_keeps_its_reservation") {
                return;
            }
            let dir = TestDir::new("lease-scope-unacked");
            let (writer, _open) = full_fifo(dir.path());
            let fs = launch_cgroups(Procs::Blocks(writer));
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-unacked";
            let (lease_id, _, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("unacked", Mode::Contained);

            let failed = hibernator(&daemon, &fs, &adapter)
                .launch_fresh(&session(agent), turn)
                .await;
            assert!(
                matches!(&failed, Err(HibernationError::Pool(PoolError::LaunchRefused(reason))) if reason.contains("unacknowledged")),
                "{failed:?}"
            );
            let held = handle(&daemon, agent).await;
            assert_eq!(
                (held.state, held.launch_marker),
                (HandleState::RecoveryHold, LaunchMarker::Spawning)
            );
            let pinned = scope(&daemon, &lease_id);
            assert_eq!(
                pinned.reservations,
                BTreeSet::from([held.resume_attempt_id.expect("attempt")])
            );
            assert!(!pinned.covered);
            shutdown(daemon);
        }

        #[tokio::test]
        async fn a_launch_that_ignores_its_join_uncovers_the_scope() {
            let dir = TestDir::new("lease-scope-join-ignored");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-ignored";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("ignored", Mode::IgnoresJoin);

            let launch = resumed(
                hibernator(&daemon, &fs, &adapter)
                    .launch_fresh(&session(agent), turn)
                    .await,
            );
            let outside = scope(&daemon, &lease_id);
            assert!(
                !outside.covered && outside.members.is_empty(),
                "no acknowledgement, no membership: {outside:?}"
            );
            assert_eq!(recorded(&daemon, agent).await.map(|p| p.pid), launch.pid);
            queue_next(&daemon).await;
            let fence = forced(&daemon, &lease_id, fence).await;
            drain_scoped(&daemon, &fs, &Table::default()).await;
            assert_owner_confirm(&daemon, &lease_id, fence, "a launch outside its scope").await;
            shutdown(daemon);
        }

        /// W7a r2: a launch issued a reservation that returns without `J` after the Owner completed its revocation
        /// finds the reservation gone; that reads as voided, never as unscoped, so it is held and never published.
        #[tokio::test]
        async fn a_late_unacknowledged_launch_after_owner_confirm_is_held() {
            let dir = TestDir::new("lease-scope-late-noack");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-late-noack";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let (adapter, entered, gate) =
                ScopedAdapter::paused("late-noack", Mode::IgnoresJoin, Stage::AfterLaunch);
            let launching = {
                let hibernator = hibernator(&daemon, &fs, &adapter);
                tokio::spawn(async move {
                    hibernator
                        .launch_fresh(&session("agent-late-noack"), turn)
                        .await
                })
            };
            entered.notified().await;
            revoke_and_confirm(&daemon, &fs, &lease_id, fence).await;
            assert!(
                scope(&daemon, &lease_id).reservations.is_empty(),
                "settled away"
            );
            gate.notify_one();

            let refused = launching.await.expect("task");
            assert!(refused.is_err(), "never published: {refused:?}");
            let held = handle(&daemon, agent).await;
            assert_eq!(held.state, HandleState::RecoveryHold);
            let pid = adapter.pids()[0];
            assert_eq!(
                recorded(&daemon, agent).await.map(|p| p.pid),
                Some(pid),
                "identity kept for recovery"
            );
            shutdown(daemon);
        }

        /// W7a r2: an unacknowledged launch still authorized at registration is rechecked at warm publication.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_unacknowledged_launch_revoked_before_warm_is_held() {
            let dir = TestDir::new("lease-scope-noack-warm");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-noack-warm";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("noack-warm", Mode::IgnoresJoin);
            let hook = {
                let (daemon, fs, lease_id) = (daemon.clone(), fs.clone(), lease_id.clone());
                Arc::new(move |step: ResumeStep| {
                    if step == ResumeStep::LaunchRecorded {
                        let (daemon, fs, lease_id) = (daemon.clone(), fs.clone(), lease_id.clone());
                        tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(async move {
                                assert!(
                                    !scope(&daemon, &lease_id).covered,
                                    "invalidated, still authorized"
                                );
                                revoke_and_confirm(&daemon, &fs, &lease_id, fence).await;
                            })
                        });
                    }
                })
            };
            let refused = hibernator(&daemon, &fs, &adapter)
                .with_resume_hook(hook)
                .launch_fresh(&session(agent), turn)
                .await;
            assert!(refused.is_err(), "never published: {refused:?}");
            assert_eq!(
                handle(&daemon, agent).await.state,
                HandleState::RecoveryHold
            );
            assert!(
                recorded(&daemon, agent).await.is_some(),
                "identity kept for recovery"
            );
            shutdown(daemon);
        }

        /// W7a #4: a revocation completed between the join and registration voids the launch even after the lease is gone.
        #[tokio::test]
        async fn a_revocation_before_registration_holds_the_launch() {
            if !bwrap("a_revocation_before_registration_holds_the_launch") {
                return;
            }
            let dir = TestDir::new("lease-scope-void-register");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-void-register";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let (adapter, entered, gate) =
                ScopedAdapter::paused("void-register", Mode::Contained, Stage::AfterLaunch);
            let launching = {
                let hibernator = hibernator(&daemon, &fs, &adapter);
                tokio::spawn(async move {
                    hibernator
                        .launch_fresh(&session("agent-void-register"), turn)
                        .await
                })
            };
            entered.notified().await;
            revoke_and_confirm(&daemon, &fs, &lease_id, fence).await;
            gate.notify_one();

            let refused = launching.await.expect("task");
            assert!(refused.is_err(), "never published: {refused:?}");
            let held = handle(&daemon, agent).await;
            assert_eq!(held.state, HandleState::RecoveryHold);
            let pid = adapter.pids()[0];
            assert_eq!(
                recorded(&daemon, agent).await.map(|p| p.pid),
                Some(pid),
                "identity kept for recovery"
            );
            shutdown(daemon);
        }

        /// W7a #4: a revocation completed between registration and warm voids publication.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_revocation_before_warm_holds_the_launch() {
            if !bwrap("a_revocation_before_warm_holds_the_launch") {
                return;
            }
            let dir = TestDir::new("lease-scope-void-warm");
            let fs = launch_cgroups(Procs::Accepts);
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-void-warm";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("void-warm", Mode::Contained);
            let hook = {
                let (daemon, fs, lease_id) = (daemon.clone(), fs.clone(), lease_id.clone());
                Arc::new(move |step: ResumeStep| {
                    if step == ResumeStep::LaunchRecorded {
                        let (daemon, fs, lease_id) = (daemon.clone(), fs.clone(), lease_id.clone());
                        tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(async move {
                                assert!(!scope(&daemon, &lease_id).members.is_empty(), "admitted");
                                revoke_and_confirm(&daemon, &fs, &lease_id, fence).await;
                            })
                        });
                    }
                })
            };
            let refused = hibernator(&daemon, &fs, &adapter)
                .with_resume_hook(hook)
                .launch_fresh(&session(agent), turn)
                .await;
            assert!(refused.is_err(), "never published: {refused:?}");
            let held = handle(&daemon, agent).await;
            assert_eq!(held.state, HandleState::RecoveryHold);
            assert!(
                recorded(&daemon, agent).await.is_some(),
                "identity kept for recovery"
            );
            shutdown(daemon);
        }

        /// The test's delegated scratch root, or a logged skip.
        fn real_scopes(name: &str) -> Option<(PathBuf, Arc<dyn ScopeFs>)> {
            if !bwrap(name) {
                return None;
            }
            let Some(root) = cgroup::self_delegated_root() else {
                eprintln!("SKIP {name}: no writable delegated cgroup v2 subtree");
                return None;
            };
            let scratch = root.join(format!("akort-{name}-{}", std::process::id()));
            std::fs::create_dir(&scratch).expect("delegated scratch root");
            Some((scratch.clone(), Arc::new(cgroup::CgroupFs::new(scratch))))
        }

        fn drop_scratch(scratch: &Path) {
            if let Ok(entries) = std::fs::read_dir(scratch.join("leases")) {
                for entry in entries.flatten() {
                    let _ = std::fs::remove_dir(entry.path());
                }
            }
            let _ = std::fs::remove_dir(scratch.join("leases"));
            let _ = std::fs::remove_dir(scratch);
        }

        fn descendants(pid: u32) -> Vec<u32> {
            let mut all = vec![pid];
            let mut next = 0;
            while next < all.len() {
                let pid = all[next];
                next += 1;
                let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                    .unwrap_or_default();
                all.extend(
                    children
                        .split_whitespace()
                        .filter_map(|c| c.parse::<u32>().ok()),
                );
            }
            all
        }

        /// Gone, or a zombie its exit left for a reaper: no longer running.
        fn not_running(pid: u32) -> bool {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
                stat.rsplit_once(") ")
                    .is_some_and(|(_, rest)| rest.starts_with('Z'))
            })
        }

        #[tokio::test]
        async fn real_contained_launch_and_descendants_land_in_the_scope() {
            let Some((scratch, fs)) = real_scopes("join-e2e") else {
                return;
            };
            let dir = TestDir::new("lease-scope-join-real");
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-real-join";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let adapter = ScopedAdapter::new("e2e", Mode::Contained);

            let launch = resumed(
                hibernator(&daemon, &fs, &adapter)
                    .launch_fresh(&session(agent), turn)
                    .await,
            );
            let pid = launch.pid.expect("pid");
            let made = scope(&daemon, &lease_id);
            let tree = descendants(pid);
            let sleeps: Vec<u32> = tree
                .iter()
                .copied()
                .filter(|p| {
                    std::fs::read_to_string(format!("/proc/{p}/comm"))
                        .is_ok_and(|c| c.trim() == "sleep")
                })
                .collect();
            assert_eq!(
                sleeps.len(),
                2,
                "the provider and the descendant it forked: {tree:?}"
            );
            let suffix = format!("/leases/{}", made.scope_id);
            for member in &tree {
                let cgroup =
                    std::fs::read_to_string(format!("/proc/{member}/cgroup")).expect("live");
                let path = cgroup
                    .lines()
                    .find_map(|l| l.strip_prefix("0::"))
                    .unwrap_or_default();
                assert!(path.ends_with(&suffix), "{member} of {tree:?} is in {path}");
            }
            assert!(
                made.members
                    .contains(&member_key(pid, launch.start_identity.as_deref().unwrap()))
            );

            queue_next(&daemon).await;
            let fence = forced(&daemon, &lease_id, fence).await;
            let effects = Effects {
                host: &ProcfsHost,
                signaler: &PidfdKill,
                scopes: &fs,
            };
            drain_effects(&daemon, effects, true).await.expect("drain");
            assert!(
                !scratch.join("leases").join(&made.scope_id).exists(),
                "rmdir followed populated 0"
            );
            // The killed leader stays a zombie (its identity alive) until reaped; the next attempt then proves it gone.
            let children = std::mem::take(&mut *adapter.children.lock().unwrap());
            for mut contained in children {
                let reaped =
                    tokio::time::timeout(Duration::from_secs(10), contained.child.wait()).await;
                assert!(
                    reaped.is_ok_and(|status| status.is_ok()),
                    "cgroup.kill ended the tree"
                );
            }
            for member in &tree {
                assert!(not_running(*member), "{member} of {tree:?} survived");
            }
            if lease(&daemon, &lease_id).is_some() {
                drain_effects(&daemon, effects, true).await.expect("drain");
            }
            assert_auto_released(&daemon, &lease_id, fence);
            shutdown(daemon);
            drop(adapter);
            drop_scratch(&scratch);
        }

        #[tokio::test]
        async fn late_join_after_kill_is_killed_or_refused() {
            let Some((scratch, fs)) = real_scopes("late-join") else {
                return;
            };
            let dir = TestDir::new("lease-scope-late-join");
            let daemon = open_seeded(&dir, clock());
            let agent = "agent-late";
            let (lease_id, fence, turn) = scoped_holder(&daemon, &fs, agent).await;
            let (adapter, entered, gate) =
                ScopedAdapter::paused("late", Mode::Contained, Stage::BeforeLaunch);
            let launching = {
                let hibernator = hibernator(&daemon, &fs, &adapter);
                tokio::spawn(
                    async move { hibernator.launch_fresh(&session("agent-late"), turn).await },
                )
            };
            entered.notified().await;
            let reserved = scope(&daemon, &lease_id);
            assert_eq!(
                reserved.reservations.len(),
                1,
                "its cgroup.procs is open, unjoined"
            );

            queue_next(&daemon).await;
            let fence = forced(&daemon, &lease_id, fence).await;
            drain_scoped(&daemon, &fs, &Table::default()).await;
            assert!(!scratch.join("leases").join(&reserved.scope_id).exists());

            gate.notify_one();
            let refused = launching.await.expect("launch task");
            assert!(
                matches!(
                    &refused,
                    Err(HibernationError::Pool(PoolError::LaunchRefused(_)))
                ),
                "a write into the removed scope is refused: {refused:?}"
            );
            assert!(
                adapter.pids().is_empty(),
                "nothing launched past the launcher"
            );
            let reverted = handle(&daemon, agent).await;
            assert_eq!(
                (reverted.state, reverted.launch_marker),
                (HandleState::Closed, LaunchMarker::Idle)
            );
            assert!(recorded(&daemon, agent).await.is_none());
            // The reservation was unresolved when the scope went, so the revocation waited for the Owner.
            assert_owner_confirm(&daemon, &lease_id, fence, "a launch in flight at removal").await;
            shutdown(daemon);
            drop(adapter);
            drop_scratch(&scratch);
        }
    }
}

/// A revocation row SQLite stores as TEXT never stalls the shared drain: it settles `undecodable` with its bytes kept,
/// another holder's kill still runs, and the Owner's rearm recovers the fence as degraded.
#[tokio::test]
async fn a_text_typed_revocation_row_never_stalls_the_drain_or_rejects_the_rearm() {
    let dir = TestDir::new("lease-text-row");
    let daemon = open_seeded(&dir, clock());
    register(
        &daemon,
        "proc-txt",
        "agent-rev-a",
        926_000,
        6,
        ids::ENV_LOCAL,
    )
    .await;
    register(
        &daemon,
        "proc-other",
        "agent-rev-z",
        926_001,
        6,
        ids::ENV_LOCAL,
    )
    .await;
    let (lease_id, fence) = forced_rig(&daemon, "agent-rev-a").await;
    let key = format!("lease_revocation:{lease_id}:{fence}");
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "UPDATE outbox SET payload = 'unreadable' WHERE intent_key = ?1",
            [&key],
        )
        .expect("the row becomes TEXT");
    let table = Table::default();
    table.spawn(926_001, 6);
    assert_eq!(
        phase(&kill_request(&daemon, "proc-other", 6).await),
        v1::ReceiptPhase::Accepted
    );

    let report = drain_process_effects(&daemon, &table, &table, true).await;
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(
        table.killed(),
        vec![926_001],
        "another holder's kill still runs"
    );
    assert_eq!(
        ledger(&daemon, &key),
        Some(("settled".into(), Some("undecodable".into())))
    );
    let typed: String = ledger_conn(&daemon)
        .query_row(
            "SELECT typeof(payload) FROM outbox WHERE intent_key = ?1",
            [&key],
            |row| row.get(0),
        )
        .expect("row");
    assert_eq!(typed, "text", "bytes kept");
    confirm_blocked(&daemon, &lease_id, fence, "an unreadable row fails closed").await;

    let rearmed = force(&daemon, &lease_id, fence, false).await;
    assert_eq!(phase(&rearmed), v1::ReceiptPhase::Accepted, "{rearmed:?}");
    let recovered = format!("{key}:recovered:1");
    assert_eq!(payload(&daemon, &recovered)["degraded"], true);
    drain(&daemon, &table, true).await;
    let confirmed = force(&daemon, &lease_id, fence, true).await;
    assert_accepted(&confirmed);
    assert_eq!(
        confirmed.result.as_ref().map(|r| r.kind.as_str()),
        Some("degraded:unreadable_roster")
    );
    assert_promoted(&daemon);
    shutdown(daemon);
}
