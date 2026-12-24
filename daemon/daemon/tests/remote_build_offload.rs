//! Gate B8 (`remote_build_offload`): Pattern B commands from an origin to the peer running its lane,
//! over the real mesh transport (TLS + IK loopback, `peer_router`, the real `RunRemoteCommand` handler,
//! writer admission and the receipt ledger).
//!
//! Acceptance (both, each test binary alone in its own delegated scope):
//! `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='systemd-run --user --scope --quiet -p Delegate=yes
//! -p MemoryMax=4G -p MemorySwapMax=0 -p OOMPolicy=continue --' RUSTUP_TOOLCHAIN=1.100.1 timeout 600
//! cargo test -p akort-daemon --features mesh-test-hooks --test remote_build_offload -- --test-threads=1`
//! and the same runner with `-p akort-daemon-lanes -p akort-daemon-runtime -p akort-daemon-plan-engine
//! --features mesh-test-hooks --lib -- --test-threads=1 --include-ignored mesh::lane_process mesh::git
//! mesh::worktree_pool mesh::quarantine mesh::bundle mesh::dispatch mesh::promotion mesh::peer_lane
//! mesh::remote_command mesh::policy adopt_evidence_tests`
//! (scoped: other tracks' ignored tests need hardware such as a keyring).
//!
//! §(d) `remote_build_offload` bullets proven here:
//! - Lease + fence tuple + exec with captured output: `a_dropped_ack_retry_never_reexecs_and_output_is_logged`.
//! - A dropped-ack retry does not re-exec (an exec counter proves it): the same test.
//! - A handler ended right after the exec claim commits still runs once; the retry observes that run:
//!   `a_response_dropped_after_the_exec_claim_still_runs_once_and_the_retry_observes_it`.
//! - A crash at `after_exec_reserve` gives `ExecUncertain` and never reruns:
//!   `a_crash_after_exec_reserve_is_uncertain_and_never_reruns`.
//! - `ReleaseLease` is idempotent: `release_lease_replays_instead_of_failing`.
//!
//! §(d) bullets proven by `#[ignore]`-free lib tests run in the same acceptance command:
//! - Wrong peer, stale fence, revoked pin and a foreign request id are refused before any reservation:
//!   `mesh::remote_command::tests::the_route_refuses_wrong_peer_stale_fence_revoked_pin_and_foreign_request_ids`.
//! - Reopen marks unproven runs `exec_uncertain`: `mesh::remote_command::tests::reopen_marks_unproven_runs_uncertain_and_never_reruns_them`.
//!
//! Proven here as well: the `LogChunk` tail under a real `DeviceReadProof` from a device paired to the
//! peer B over real TLS, through the real handler and policy layer, in ordinal order, with a wrong-scope
//! and an expired proof refused: `a_paired_device_tails_remote_command_logs_under_a_read_proof`.
#![cfg(all(target_os = "linux", feature = "mesh-test-hooks"))]

mod common;
#[path = "support/lane_gate.rs"]
mod lane_gate;

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon::daemon::Actor;
use akort_daemon::mesh::failpoint::Point;
use akort_daemon::mesh::host_keys::TLS_SERVER_NAME;
use akort_daemon::mesh::pairing::{self};
use akort_daemon::mesh::read_auth;
use akort_daemon::mesh::{ConnCtx, peer_router, remote_command};
use akort_daemon::server::{CREDENTIAL_HEADER, DEVICE_HEADER};
use akort_daemon::{PeerTransport, v1};
use akort_mesh::canon::{self, JoinerKind};
use akort_mesh::pake::{self, PakeKeys, Role, Spake2};
use akort_mesh::tls::{self, ClockMs, SpkiPolicy};
use akort_proto::v1::environment_service_client::EnvironmentServiceClient;
use akort_proto::v1::peer_mesh_service_client::PeerMeshServiceClient;
use ed25519_dalek::SigningKey;
use hyper_util::rt::TokioIo;
use lane_gate::{A, B, Dispatched, Gate, Node, Side, WAIT};
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_stream::StreamExt;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};

struct Lane {
    gate: Gate,
    dispatched: Dispatched,
    dispatch_id: String,
    fence: u64,
    tree: PathBuf,
    lease: (String, u64),
}

fn peer_meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: common::rid(),
        target: Some(common::target(B)),
        expected_revision: 0,
        device_id: format!("peer:{A}"),
    })
}

/// A's `EnvironmentService` client over the real dial path to B.
async fn env_client(gate: &Gate) -> EnvironmentServiceClient<Channel> {
    let session = peer_router::peer_session(&gate.a.daemon, B)
        .await
        .expect("peer session");
    EnvironmentServiceClient::new(session.channel)
}

fn acquire_request(holder: &str) -> v1::AcquireLeaseRequest {
    v1::AcquireLeaseRequest {
        meta: peer_meta(),
        resource_key: "cargo-build".into(),
        holder_id: holder.into(),
        slots: 1,
        phase: None,
        plan_node_id: String::new(),
    }
}

fn lease_of(receipt: &v1::Receipt) -> (String, u64) {
    common::assert_accepted(receipt);
    let lease = receipt.result.clone().expect("lease ref");
    assert_eq!(lease.kind, "leases");
    (lease.id, lease.revision)
}

/// A running lane on B for `A`; no lease held yet.
async fn start_lane() -> Lane {
    let gate = Gate::new("sleep 600").await;
    let dispatched = gate.dispatch("lane-1").await;
    let id = dispatched.dispatch_id.clone();
    gate.until_peer(&id, "state = 'running'").await;
    let (fence, slot): (i64, String) = gate
        .b
        .daemon
        .query_ledger({
            let id = id.clone();
            move |sql| {
                Ok(sql.query_row(
                    "SELECT dispatch_fence, slot_id FROM dispatch_worktrees WHERE dispatch_id = ?1 AND state = 'running'",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            }
        })
        .await
        .expect("running lane on B");
    let index = slot.split_once(':').expect("slot id").0.to_owned();
    let tree = gate
        .b
        .dir
        .path()
        .join(format!("work/pools/repo1/trusted/pool-{index}/tree"));
    Lane {
        gate,
        dispatch_id: id,
        dispatched,
        fence: fence as u64,
        tree,
        lease: (String::new(), 0),
    }
}

/// A long-running lane on B for `A`, plus a lease on B that A acquired for the dispatch over the peer RPC.
async fn running_lane() -> Lane {
    let mut lane = start_lane().await;
    let receipt = env_client(&lane.gate)
        .await
        .acquire_lease(acquire_request(&lane.dispatch_id))
        .await
        .expect("AcquireLease over the peer RPC")
        .into_inner();
    lane.lease = lease_of(&receipt);
    lane
}

fn is_refusal(outcome: &Result<v1::Receipt, Status>) -> bool {
    match outcome {
        Err(_) => true,
        Ok(receipt) => {
            receipt.issue.is_some() || receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
        }
    }
}

impl Lane {
    fn request(&self, command_id: &str, script: &str) -> v1::RunRemoteCommandRequest {
        v1::RunRemoteCommandRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: remote_command::command_request_id(A, command_id),
                target: Some(common::target(B)),
                expected_revision: 0,
                device_id: format!("peer:{A}"),
            }),
            command_id: command_id.into(),
            dispatch_id: self.dispatch_id.clone(),
            lane_id: "lane-1".into(),
            dispatch_fence: self.fence,
            lease_id: self.lease.0.clone(),
            lease_fence: self.lease.1,
            command_label: "build".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        }
    }

    /// The origin's call over the real dial path.
    async fn run(&self, request: v1::RunRemoteCommandRequest) -> Result<v1::Receipt, Status> {
        run_over(self.gate.a.daemon.clone(), request).await
    }

    async fn command_state(&self, command_id: &str) -> Option<String> {
        let id = command_id.to_owned();
        self.gate
            .b
            .daemon
            .query_ledger(move |sql| {
                use rusqlite::OptionalExtension;
                Ok(sql
                    .query_row(
                        "SELECT state FROM remote_commands WHERE command_id = ?1",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?)
            })
            .await
            .expect("command row")
    }

    async fn command_col<T: rusqlite::types::FromSql + Send + 'static>(
        &self,
        command_id: &str,
        column: &str,
    ) -> T {
        let (id, query) = (
            command_id.to_owned(),
            format!("SELECT {column} FROM remote_commands WHERE command_id = ?1"),
        );
        self.gate
            .b
            .daemon
            .query_ledger(move |sql| Ok(sql.query_row(&query, [id], |r| r.get(0))?))
            .await
            .expect("command column")
    }

    /// No commit notifier exists for `remote_commands`, so this is a bounded poll of one row.
    async fn until_command(&self, command_id: &str, cond: &str) {
        let (id, query) = (
            command_id.to_owned(),
            format!("SELECT COUNT(*) FROM remote_commands WHERE command_id = ?1 AND ({cond})"),
        );
        for _ in 0..400 {
            let id = id.clone();
            let query = query.clone();
            let hits: i64 = self
                .gate
                .b
                .daemon
                .query_ledger(move |sql| Ok(sql.query_row(&query, [id], |r| r.get(0))?))
                .await
                .expect("command count");
            if hits > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "{command_id} never satisfied: {cond}\n{}",
            self.gate.dump().await
        );
    }

    /// Bounded wait for the background exec to record its proven exit.
    async fn exited(&self, command_id: &str) {
        self.until_command(command_id, "state = 'exited'").await;
    }

    /// The command's identity is recorded and its process is live in its own cgroup.
    async fn live(&self, command_id: &str) {
        self.until_command(
            command_id,
            "state = 'running' AND sandbox_proc_state = 'running' AND sandbox_exited_at_ms IS NULL",
        )
        .await;
    }

    async fn cgroup_path(&self, command_id: &str) -> PathBuf {
        PathBuf::from(
            self.command_col::<String>(command_id, "sandbox_cgroup_path")
                .await,
        )
    }

    fn runs(&self) -> usize {
        self.file("runs.txt").lines().count()
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.tree.join(name)).unwrap_or_default()
    }

    /// Frees the lane so no lane cgroup outlives the test.
    async fn finish(&self) {
        self.gate.finish(&self.dispatched).await;
    }
}

async fn run_over(
    origin: Arc<akort_daemon::AkortDaemon>,
    request: v1::RunRemoteCommandRequest,
) -> Result<v1::Receipt, Status> {
    let mut client = peer_router::peer_client(&origin, B).await?;
    Ok(client.run_remote_command(request).await?.into_inner())
}

fn populated(cgroup: &Path) -> bool {
    std::fs::read_to_string(cgroup.join("cgroup.events"))
        .is_ok_and(|events| events.lines().any(|line| line == "populated 1"))
}

#[tokio::test]
async fn a_dropped_ack_retry_never_reexecs_and_output_is_logged() {
    let lane = running_lane().await;
    let request = lane.request("c1", "echo x >> runs.txt; echo built-ok");
    let first = lane.run(request.clone()).await.expect("reserved");
    // The ack is "dropped": the origin retries the identical request.
    let again = lane.run(request).await.expect("replayed");
    assert_eq!(first.result, again.result, "the retry replays its receipt");
    lane.exited("c1").await;
    assert_eq!(lane.runs(), 1, "exactly one exec");
    let logged: Vec<u8> = lane
        .gate
        .b
        .daemon
        .query_ledger(|sql| {
            let mut st = sql.prepare(
                "SELECT body FROM remote_command_logs WHERE command_id = 'c1' ORDER BY ordinal",
            )?;
            let bodies: Vec<Vec<u8>> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            Ok(bodies.concat())
        })
        .await
        .expect("logs");
    assert!(
        String::from_utf8_lossy(&logged).contains("built-ok"),
        "captured output: {:?}",
        String::from_utf8_lossy(&logged)
    );
    lane.finish().await;
}

#[tokio::test]
async fn a_crash_after_exec_reserve_is_uncertain_and_never_reruns() {
    let mut lane = running_lane().await;
    lane.gate
        .b
        .daemon
        .mesh()
        .failpoints()
        .crash(Point::RemoteCommandAfterExecReserve);
    let request = lane.request("c2", "echo x >> runs.txt");
    assert!(
        lane.run(request.clone()).await.is_err(),
        "B crashed after the reservation"
    );
    assert_eq!(
        lane.command_state("c2").await.as_deref(),
        Some("exec_reserved")
    );

    lane.gate.restart_peer().await;
    assert_eq!(
        lane.command_state("c2").await.as_deref(),
        Some("exec_uncertain")
    );
    lane.run(request)
        .await
        .expect("the retry replays its receipt");
    assert_eq!(
        lane.command_state("c2").await.as_deref(),
        Some("exec_uncertain")
    );
    assert_eq!(lane.runs(), 0, "an uncertain command never runs");
}

#[tokio::test]
async fn release_lease_replays_instead_of_failing() {
    let lane = running_lane().await;
    let release = v1::ReleaseLeaseRequest {
        meta: peer_meta(),
        lease_id: lane.lease.0.clone(),
        fence: lane.lease.1,
    };
    let mut client = env_client(&lane.gate).await;
    let first = client
        .release_lease(release.clone())
        .await
        .expect("ReleaseLease over the peer RPC")
        .into_inner();
    common::assert_accepted(&first);
    let again = client
        .release_lease(release)
        .await
        .expect("replay")
        .into_inner();
    assert_eq!(first, again, "a repeated release replays the same receipt");
    lane.finish().await;
}

// ---------------------------------------------------------------------------------------------
// P2 B: the lease over the peer RPC.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_lease_is_acquired_and_released_over_the_peer_rpc_and_gates_exec() {
    let lane = start_lane().await;
    let mut client = env_client(&lane.gate).await;

    let foreign = client
        .acquire_lease(acquire_request("not-a-dispatch-of-this-peer"))
        .await
        .expect_err("a holder that is not the peer's own dispatch is refused");
    assert_eq!(foreign.code(), Code::PermissionDenied, "{foreign}");

    let acquire = acquire_request(&lane.dispatch_id);
    let first = client
        .acquire_lease(acquire.clone())
        .await
        .expect("acquire")
        .into_inner();
    let (lease_id, fence) = lease_of(&first);
    let replay = client
        .acquire_lease(acquire)
        .await
        .expect("acquire replay")
        .into_inner();
    assert_eq!(first, replay, "a repeated acquire replays its receipt");
    let held_again = client
        .acquire_lease(acquire_request(&lane.dispatch_id))
        .await
        .expect("a second acquire for the same holder")
        .into_inner();
    assert_eq!(
        lease_of(&held_again),
        (lease_id.clone(), fence),
        "the holder keeps one lease per resource"
    );

    let lane = Lane {
        lease: (lease_id.clone(), fence),
        ..lane
    };
    lane.run(lane.request("c-held", "echo x >> runs.txt"))
        .await
        .expect("a held lease admits the command");
    lane.exited("c-held").await;
    assert_eq!(lane.runs(), 1);

    let stale = v1::ReleaseLeaseRequest {
        meta: peer_meta(),
        lease_id: lease_id.clone(),
        fence: fence + 1,
    };
    let stale = client
        .release_lease(stale)
        .await
        .map(tonic::Response::into_inner);
    assert!(
        is_refusal(&stale),
        "a release at a stale fence is refused: {stale:?}"
    );

    let release = v1::ReleaseLeaseRequest {
        meta: peer_meta(),
        lease_id,
        fence,
    };
    let released = client
        .release_lease(release.clone())
        .await
        .expect("release")
        .into_inner();
    common::assert_accepted(&released);
    let replayed = client
        .release_lease(release)
        .await
        .expect("release replay")
        .into_inner();
    assert_eq!(released, replayed, "a repeated release replays its receipt");

    let after = lane
        .run(lane.request("c-after", "echo x >> runs.txt"))
        .await;
    assert!(
        is_refusal(&after),
        "a released lease admits nothing: {after:?}"
    );
    assert_eq!(lane.command_state("c-after").await, None, "never reserved");
    assert_eq!(lane.runs(), 1, "no exec after the release");
    lane.gate.finish(&lane.dispatched).await;
}

// ---------------------------------------------------------------------------------------------
// #3: a rejected or replayed exec never runs.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_conflicting_request_for_a_reserved_command_never_execs_its_argv() {
    let lane = running_lane().await;
    lane.gate
        .b
        .daemon
        .mesh()
        .failpoints()
        .crash(Point::RemoteCommandAfterExecReserve);
    let original = lane.request("c-conflict", "echo original >> runs.txt");
    assert!(
        lane.run(original.clone()).await.is_err(),
        "B crashed after the reservation"
    );
    assert_eq!(
        lane.command_state("c-conflict").await.as_deref(),
        Some("exec_reserved")
    );

    // Same command and request id, a different argv: an idempotency conflict.
    let evil = lane.request("c-conflict", "echo evil >> runs.txt; echo evil > evil.txt");
    let outcome = lane.run(evil).await;
    assert!(
        is_refusal(&outcome),
        "the conflicting request is refused: {outcome:?}"
    );
    // The claim runs inside the handler, so a claimed conflict would already be `running`.
    assert_eq!(
        lane.command_state("c-conflict").await.as_deref(),
        Some("exec_reserved"),
        "a rejected request never claims the reservation"
    );

    lane.run(original).await.expect("the original replays");
    lane.exited("c-conflict").await;
    assert_eq!(
        lane.file("runs.txt"),
        "original\n",
        "only the reserved argv ran"
    );
    assert_eq!(lane.file("evil.txt"), "", "the conflicting argv never ran");
    lane.finish().await;
}

#[tokio::test]
async fn a_replayed_receipt_after_lease_release_never_execs() {
    let lane = running_lane().await;
    lane.gate
        .b
        .daemon
        .mesh()
        .failpoints()
        .crash(Point::RemoteCommandAfterExecReserve);
    let request = lane.request("c-released", "echo x >> runs.txt");
    assert!(
        lane.run(request.clone()).await.is_err(),
        "B crashed after the reservation"
    );
    assert_eq!(
        lane.command_state("c-released").await.as_deref(),
        Some("exec_reserved")
    );

    let released = env_client(&lane.gate)
        .await
        .release_lease(v1::ReleaseLeaseRequest {
            meta: peer_meta(),
            lease_id: lane.lease.0.clone(),
            fence: lane.lease.1,
        })
        .await
        .expect("release")
        .into_inner();
    common::assert_accepted(&released);

    let replay = lane.run(request).await.expect("the receipt replays");
    common::assert_accepted(&replay);
    // The claim runs inside the handler, so an exec right would already be `running`.
    assert_eq!(
        lane.command_state("c-released").await.as_deref(),
        Some("exec_reserved"),
        "a replay never claims once the lease is released"
    );
    lane.finish().await;
    assert_eq!(
        lane.command_state("c-released").await.as_deref(),
        Some("failed"),
        "the lane's drain settles the unclaimed reservation"
    );
    assert_eq!(lane.runs(), 0, "never exec'd");
}

// ---------------------------------------------------------------------------------------------
// #4: Pattern B outlives neither its lane nor the slot.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn cancel_kills_attached_commands_before_the_cancel_ack_and_slot_release() {
    let lane = running_lane().await;
    let id = lane.dispatch_id.clone();
    lane.run(lane.request("c-long", "echo x >> runs.txt; exec sleep 600"))
        .await
        .expect("reserved");
    lane.live("c-long").await;
    let cgroup = lane.cgroup_path("c-long").await;
    assert!(populated(&cgroup), "the command runs in its own cgroup");

    let hold = lane.gate.lanes.hold_before_settle_terminal(&id);
    lane.gate.cancel(&lane.dispatched).await;
    tokio::time::timeout(WAIT, hold.reached())
        .await
        .expect("the lane reached its exit barrier");

    assert!(!populated(&cgroup), "the command cgroup was killed first");
    assert!(
        lane.command_col::<Option<i64>>("c-long", "sandbox_exited_at_ms")
            .await
            .is_some(),
        "the command's exit is proven before the lane settles"
    );
    assert!(
        !lane_gate::TERMINAL.contains(&lane.gate.peer_state(&id).await.as_str()),
        "the lane is not terminal yet"
    );
    assert_eq!(
        lane.gate
            .peer_col::<Option<i64>>(&id, "slot_released_at_ms")
            .await,
        None,
        "the slot is still held"
    );
    assert_eq!(
        lane.gate.origin_state(&id).await,
        "cancel_requested",
        "no CancelAck reached the origin"
    );
    assert_eq!(
        lane.gate
            .origin_col::<Option<i64>>(&id, "peer_exit_proven_at_ms")
            .await,
        None
    );

    hold.release();
    lane.gate
        .until_origin(
            &id,
            "state = 'cancelled' AND peer_exit_proven_at_ms IS NOT NULL",
        )
        .await;
    lane.gate.settled(&id).await;
    lane.gate
        .until_peer(&id, "slot_released_at_ms IS NOT NULL")
        .await;
    let exited_at = lane
        .command_col::<i64>("c-long", "sandbox_exited_at_ms")
        .await;
    let proven_at = lane
        .gate
        .origin_col::<i64>(&id, "peer_exit_proven_at_ms")
        .await;
    assert!(
        proven_at >= exited_at,
        "E3 {proven_at} is never earlier than the command's exit {exited_at}"
    );
    assert!(
        matches!(
            lane.command_state("c-long").await.as_deref(),
            Some("exited" | "failed")
        ),
        "the command settled with the lane"
    );
}

#[tokio::test]
async fn reopen_proves_command_exit_including_legacy_rows_before_lane_slot_recovery() {
    let mut lane = running_lane().await;
    let id = lane.dispatch_id.clone();
    for command in ["c-bound", "c-legacy"] {
        lane.run(lane.request(command, "exec sleep 600"))
            .await
            .unwrap_or_else(|e| panic!("{command}: {e}"));
        lane.live(command).await;
    }
    let cgroups = [
        lane.cgroup_path("c-bound").await,
        lane.cgroup_path("c-legacy").await,
    ];
    assert!(cgroups.iter().all(|cgroup| populated(cgroup)));
    // A row from before commands were bound to a lane and slot.
    lane.gate
        .b
        .daemon
        .host(|tx| {
            tx.sql()
                .execute(
                    "UPDATE remote_commands SET dispatch_id = NULL, slot_claim = NULL
                     WHERE command_id = 'c-legacy'",
                    [],
                )
                .map(drop)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::InvalidArgument))
        })
        .await
        .expect("host")
        .expect("legacy row");

    lane.gate.restart_peer().await;

    for cgroup in &cgroups {
        assert!(!populated(cgroup), "{cgroup:?} was killed at reopen");
    }
    lane.gate
        .until_peer(&id, "slot_released_at_ms IS NOT NULL")
        .await;
    let released_at = lane.gate.peer_col::<i64>(&id, "slot_released_at_ms").await;
    for command in ["c-bound", "c-legacy"] {
        let exited_at = lane
            .command_col::<Option<i64>>(command, "sandbox_exited_at_ms")
            .await
            .unwrap_or_else(|| panic!("{command}: exit unproven when the slot was released"));
        assert!(
            exited_at <= released_at,
            "{command}: exit {exited_at} precedes the slot release {released_at}"
        );
        assert_eq!(
            lane.command_state(command).await.as_deref(),
            Some("exec_uncertain"),
            "{command} is never re-run"
        );
    }
    lane.gate.settled(&id).await;
}

/// B2: reopen proves the lane exited but not an attached command. Before readiness the lane leaves
/// `running`, so a new command and a renewal are refused while it has no supervisor; once the command's
/// exit is provable the tick settles the lane, frees its slot and the origin gets the exit proof (E3).
#[tokio::test]
async fn a_lane_with_an_unproven_command_after_reopen_admits_nothing_until_the_tick_proves_it() {
    let mut lane = running_lane().await;
    let id = lane.dispatch_id.clone();
    lane.run(lane.request("c-done", "true"))
        .await
        .expect("reserved");
    lane.exited("c-done").await;
    let ghost = lane
        .cgroup_path("c-done")
        .await
        .parent()
        .expect("runs root")
        .join("run-cmd-ghost-b2-gate");
    let boot_id: String = lane.command_col("c-done", "sandbox_boot_id").await;
    let (path, fence, lease) = (
        ghost.to_string_lossy().into_owned(),
        lane.fence as i64,
        lane.lease.clone(),
    );
    let lane_id = id.clone();
    lane.gate
        .b
        .daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                       dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim,
                       sandbox_cgroup_path, sandbox_shim_pid, sandbox_start_identity, sandbox_boot_id, sandbox_proc_state)
                     VALUES ('c-ghost', '', 'lane-1', ?1, 1, ?2, ?3, ?4, 'running', 0, ?5, '', ?6, 1, 'gone', ?7, 'running')",
                    rusqlite::params![A, fence, lease.0, lease.1 as i64, lane_id, path, boot_id],
                )
                .map(drop)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::InvalidArgument))
        })
        .await
        .expect("host")
        .expect("a command whose cgroup vanished without a recorded exit");

    lane.gate.restart_peer().await;
    assert_eq!(lane.gate.peer_state(&id).await, "stopping");
    let refused = lane
        .run(lane.request("c-after", "echo x >> runs.txt"))
        .await;
    assert!(is_refusal(&refused), "admitted: {refused:?}");
    assert_eq!(lane.command_state("c-after").await, None);
    assert_eq!(lane.runs(), 0, "no command ran after reopen");
    let mut client = peer_router::peer_client(&lane.gate.a.daemon, B)
        .await
        .expect("client");
    let until = lane.gate.b.daemon.mesh().clock().now_ms() + 3_600_000;
    let renewed = client
        .renew_dispatch_lease(v1::RenewDispatchLeaseRequest {
            meta: peer_meta(),
            dispatch_id: id.clone(),
            dispatch_fence: lane.fence,
            lease_expires_at: Some(canon::timestamp_from_ms(until as u64).expect("timestamp")),
        })
        .await;
    assert_eq!(
        renewed.map(drop).map_err(|status| status.code()),
        Err(Code::FailedPrecondition),
        "a lane without a supervisor is not renewed"
    );
    assert_eq!(
        lane.gate
            .peer_col::<Option<i64>>(&id, "slot_released_at_ms")
            .await,
        None,
        "the slot is kept while the command is unproven"
    );

    std::fs::create_dir(&ghost).expect("the command's cgroup is reachable again");
    lane.gate
        .tick(Side::Peer, akort_daemon::mesh::host_keys::SWEEP_INTERVAL);
    lane.gate
        .until_peer(&id, "state = 'expired' AND slot_released_at_ms IS NOT NULL")
        .await;
    lane.gate
        .until_origin(&id, "peer_exit_proven_at_ms IS NOT NULL")
        .await;
    lane.gate.settled(&id).await;
}

// ---------------------------------------------------------------------------------------------
// P2 B: a response dropped for real after the reservation.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_response_dropped_after_the_reservation_execs_exactly_once_on_retry() {
    let lane = running_lane().await;
    let points = lane.gate.b.daemon.mesh().failpoints();
    let barrier = points.barrier(Point::RemoteCommandAfterExecReserve);
    let request = lane.request("c-drop", "echo x >> runs.txt");
    let origin = lane.gate.a.daemon.clone();
    let call = tokio::spawn(run_over(origin, request.clone()));
    tokio::time::timeout(WAIT, barrier.reached())
        .await
        .expect("B reserved the command and parked");
    assert_eq!(
        lane.command_state("c-drop").await.as_deref(),
        Some("exec_reserved")
    );
    // The origin's call dies with its response unread (the h2 stream is reset).
    call.abort();
    assert!(call.await.expect_err("aborted").is_cancelled());
    points.clear(Point::RemoteCommandAfterExecReserve);

    let retried = lane
        .run(request)
        .await
        .expect("the retry replays its receipt");
    common::assert_accepted(&retried);
    lane.exited("c-drop").await;
    // A handler that outlived the drop must lose the claim.
    barrier.release();
    assert_eq!(
        lane.runs(),
        1,
        "exactly one exec across the drop and the retry"
    );
    lane.finish().await;
}

// ---------------------------------------------------------------------------------------------
// B1: a response dropped after the `exec_reserved → running` claim committed.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_response_dropped_after_the_exec_claim_still_runs_once_and_the_retry_observes_it() {
    let lane = running_lane().await;
    // A crash point ends B's handler future right after the claim commits: a dropped RPC at that instant.
    lane.gate
        .b
        .daemon
        .mesh()
        .failpoints()
        .crash(Point::RemoteCommandAfterExecClaim);
    let request = lane.request("c-claimed", "echo x >> runs.txt");
    assert!(
        lane.run(request.clone()).await.is_err(),
        "the handler ended before replying"
    );
    assert_ne!(
        lane.command_state("c-claimed").await.as_deref(),
        Some("exec_reserved"),
        "the claim committed"
    );

    lane.exited("c-claimed").await;
    let retried = lane
        .run(request)
        .await
        .expect("the retry replays its receipt");
    common::assert_accepted(&retried);
    assert_eq!(
        lane.command_state("c-claimed").await.as_deref(),
        Some("exited"),
        "the retry observes the same run"
    );
    assert_eq!(
        lane.runs(),
        1,
        "exactly one exec across the drop and the retry"
    );
    lane.finish().await;
}

// ---------------------------------------------------------------------------------------------
// A device paired to B (T11's pairing and read-proof pieces, QR only).
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct Pinned([u8; 32]);

impl SpkiPolicy for Pinned {
    fn accepts(&self, spki: &[u8; 32], _now_ms: u64) -> bool {
        *spki == self.0
    }
}

type ClientTls = tokio_rustls::client::TlsStream<TcpStream>;

async fn channel_over<S>(io: S) -> Channel
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let slot = Arc::new(parking_lot::Mutex::new(Some(io)));
    tonic::transport::Endpoint::from_static("http://akort-gate.invalid")
        .connect_with_connector(tower::service_fn(move |_: http::Uri| {
            let io = slot.lock().take();
            async move {
                io.map(TokioIo::new)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "one stream only"))
            }
        }))
        .await
        .expect("h2 over the pinned stream")
}

/// One direct `h2` connection to a node: the SPKI it observed, its RFC 9266 exporter, and the channel.
struct Conn {
    spki: [u8; 32],
    exporter: [u8; 32],
    channel: Channel,
}

impl Conn {
    async fn to(node: &Node) -> Self {
        let clock: ClockMs = Arc::new(|| 0);
        let provider = tls::crypto_provider();
        let verifier =
            tls::PinnedVerifier::with_clock(Arc::new(Pinned(node.spki())), &provider, clock);
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("tls13")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        config.alpn_protocols = vec![tls::ALPN_H2.to_vec()];
        config.enable_early_data = false;
        config.resumption = rustls::client::Resumption::disabled();
        let addr: SocketAddr = node.addr;
        let tcp = TcpStream::connect(addr).await.expect("tcp");
        let name = rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME).expect("server name");
        let stream: ClientTls = TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .expect("pinned tls");
        let cert = stream.get_ref().1.peer_certificates().expect("peer cert")[0].clone();
        Self {
            spki: tls::spki_sha256(&cert).expect("spki"),
            exporter: tls::tls_exporter(stream.get_ref().1).expect("exporter"),
            channel: channel_over(stream).await,
        }
    }

    fn env(&self) -> EnvironmentServiceClient<Channel> {
        EnvironmentServiceClient::new(self.channel.clone())
    }

    fn mesh(&self) -> PeerMeshServiceClient<Channel> {
        PeerMeshServiceClient::new(self.channel.clone())
    }

    fn h_cg(&self) -> [u8; 32] {
        canon::h_cg(canon::GatewayBinding::TlsExporter(&self.exporter))
    }
}

#[derive(Clone)]
struct Device {
    id: String,
    key: SigningKey,
    noise: [u8; 32],
    bearer: Option<String>,
}

fn device_keys(id: &str, seed: u8) -> Device {
    Device {
        id: id.into(),
        key: SigningKey::from_bytes(&[seed; 32]),
        noise: [seed.wrapping_add(100); 32],
        bearer: None,
    }
}

fn as_device<T>(body: T, device: &Device) -> Request<T> {
    let mut request = Request::new(body);
    let headers = request.metadata_mut();
    headers.insert(DEVICE_HEADER, device.id.parse().expect("device header"));
    headers.insert(
        CREDENTIAL_HEADER,
        device
            .bearer
            .as_deref()
            .expect("device bearer")
            .parse()
            .expect("credential header"),
    );
    request
}

fn open_result(keys: &PakeKeys, response: &v1::PairFinishResponse) -> v1::PairingResult {
    let plain = keys
        .open_from_peer(&response.result_ciphertext)
        .expect("open result");
    v1::PairingResult::decode(plain.as_slice()).expect("result")
}

/// Pairs `device` with `node` by QR over a fresh pinned connection, granting `scopes`.
async fn pair(node: &Node, mut device: Device, scopes: &[&str]) -> Device {
    let conn = Conn::to(node).await;
    let created = pairing::create_offer(
        &node.daemon,
        &Actor::owner(),
        &ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
        v1::CreatePairingOfferRequest {
            joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
            requested_scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        },
    )
    .await
    .expect("create offer");
    let qr = created.qr.expect("qr");
    let join = v1::PairingJoin {
        joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
        device: Some(v1::DeviceIdentity {
            device_id: device.id.clone(),
            label: "Phone".into(),
            platform_key: "ios".into(),
            ..Default::default()
        }),
        ed25519_pub: device.key.verifying_key().to_bytes().to_vec(),
        noise_x25519_pub: device.noise.to_vec(),
        ..Default::default()
    };
    let w = pake::password_scalar(&qr.secret, &pake::pake_salt_qr(&qr.offer_id)).expect("w");
    let (spake, p_a) = Spake2::start(Role::Joiner, &w).expect("pA");
    let started = conn
        .env()
        .pair_start(v1::PairStartRequest {
            offer: Some(v1::pair_start_request::Offer::OfferId(qr.offer_id.clone())),
            p_a,
        })
        .await
        .expect("start")
        .into_inner();
    let context = started.context.expect("context");
    let aad = pairing::pair_aad(&context, &conn.spki, &conn.exporter).expect("aad");
    let keys = spake
        .finish(
            &pake::identity_a(JoinerKind::Device),
            &pake::identity_b(&context.origin_env_id),
            &started.p_b,
            &aad,
        )
        .and_then(|keys| keys.verify_peer_confirmation(&started.c_b).map(|()| keys))
        .expect("cB verifies");
    let finish = v1::PairFinishRequest {
        offer_id: context.offer_id.clone(),
        attempt_id: started.attempt_id,
        c_a: keys.confirm_mine.to_vec(),
        join_ciphertext: keys
            .take_sealer()
            .and_then(|sealer| sealer.seal(&join.encode_to_vec()))
            .expect("seal")
            .into_bytes(),
    };
    let response = conn
        .env()
        .pair_finish(finish)
        .await
        .expect("finish")
        .into_inner();
    device.bearer = open_result(&keys, &response).bearer;
    device
}

/// A device's `DeviceReadProof` for `StreamRemoteCommandLogs` on B, valid over `[issued, expires]` ms.
fn logs_proof(
    device: &Device,
    request: &v1::RemoteCommandLogRequest,
    scope: [u8; 32],
    binding: [u8; 32],
    nonce: &[u8],
    (issued, expires): (u64, u64),
) -> v1::DeviceReadProof {
    let request_sha256 = remote_command::logs_request_sha256(request);
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &device.id,
        principal_id: "owner",
        destination_env_id: B,
        method: remote_command::LOGS_METHOD,
        request_sha256: &request_sha256,
        subscription_id: None,
        interest_scope_digest: &scope,
        channel_binding_hash: &binding,
        read_nonce: nonce,
        issued_at_ms: issued,
        expires_at_ms: expires,
    });
    v1::DeviceReadProof {
        device_id: device.id.clone(),
        principal_id: "owner".into(),
        destination_env_id: B.into(),
        subscription_id: None,
        interest_scope_digest: scope.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: nonce.to_vec(),
        issued_at: canon::timestamp_from_ms(issued).ok(),
        expires_at: canon::timestamp_from_ms(expires).ok(),
        device_ed25519_sig: canon::sign(&device.key, &message).to_vec(),
        method: remote_command::LOGS_METHOD.into(),
        request_sha256: request_sha256.to_vec(),
    }
}

#[tokio::test]
async fn a_paired_device_tails_remote_command_logs_under_a_read_proof() {
    let lane = running_lane().await;
    let b = &lane.gate.b;
    let phone = pair(b, device_keys("phone", 3), &["read", "logs"]).await;

    lane.run(lane.request("c-logs", "echo line-one; echo line-two"))
        .await
        .expect("reserved");
    lane.exited("c-logs").await;
    let (owner_epoch, dispatch_fence): (i64, i64) = b
        .daemon
        .query_ledger(|sql| {
            Ok(sql.query_row(
                "SELECT owner_epoch, dispatch_fence FROM remote_commands WHERE command_id = 'c-logs'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .expect("fence");
    let request = v1::RemoteCommandLogRequest {
        command_id: "c-logs".into(),
        owner_epoch: owner_epoch as u64,
        dispatch_fence: dispatch_fence as u64,
        after_ordinal: 0,
        read_proof: None,
    };
    let scope = read_auth::remote_command_logs_scope_digest(B, &request);
    let now = u64::try_from(b.daemon.mesh().clock().now_ms()).expect("now");

    let conn = Conn::to(b).await;
    // Challenges serve relayed reads; a device on its own TLS connection proves over that exporter (h_cg).
    let challenge = conn
        .env()
        .issue_read_challenge(as_device(
            v1::IssueReadChallengeRequest {
                device_id: phone.id.clone(),
                destination_env_id: B.into(),
            },
            &phone,
        ))
        .await
        .expect_err("a direct TLS device is not issued a relay challenge");
    assert_eq!(challenge.code(), Code::PermissionDenied, "{challenge}");

    let stream = |proof: v1::DeviceReadProof| {
        let conn = &conn;
        let phone = &phone;
        let request = v1::RemoteCommandLogRequest {
            read_proof: Some(proof),
            ..request.clone()
        };
        async move {
            conn.mesh()
                .stream_remote_command_logs(as_device(request, phone))
                .await
        }
    };

    let other = v1::RemoteCommandLogRequest {
        command_id: "some-other-command".into(),
        ..request.clone()
    };
    let wrong_scope = logs_proof(
        &phone,
        &request,
        read_auth::remote_command_logs_scope_digest(B, &other),
        conn.h_cg(),
        &[1; 16],
        (now, now + 60_000),
    );
    let Err(err) = stream(wrong_scope).await else {
        panic!("a wrong-scope proof must be refused");
    };
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert_eq!(
        err.message(),
        "read proof interest scope is not the subscribed scope"
    );

    let expired = logs_proof(
        &phone,
        &request,
        scope,
        conn.h_cg(),
        &[2; 16],
        (now - 120_000, now - 60_000),
    );
    let Err(err) = stream(expired).await else {
        panic!("an expired proof must be refused");
    };
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert_eq!(err.message(), "read proof expired");

    let valid = logs_proof(
        &phone,
        &request,
        scope,
        conn.h_cg(),
        &[3; 16],
        (now, now + 60_000),
    );
    let mut chunks = stream(valid).await.expect("tail").into_inner();
    let mut ordinals = Vec::new();
    let mut body = Vec::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(20), chunks.next())
        .await
        .expect("the tail ends once the command is drained")
    {
        let chunk = chunk.expect("chunk");
        assert_eq!(chunk.process_id, "c-logs");
        assert_eq!(
            (chunk.owner_epoch, chunk.dispatch_fence),
            (owner_epoch as u64, dispatch_fence as u64)
        );
        ordinals.push(chunk.ordinal);
        body.extend(chunk.data);
    }
    assert!(!ordinals.is_empty(), "the tail delivered chunks");
    assert!(
        ordinals.windows(2).all(|pair| pair[0] < pair[1]),
        "ordinal order: {ordinals:?}"
    );
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.find("line-one")
            .is_some_and(|one| text.find("line-two").is_some_and(|two| one < two)),
        "output in order: {text:?}"
    );
    lane.finish().await;
}

// ---------------------------------------------------------------------------------------------
// #14 and P2 B: the live tail is event-driven and rechecked at emission.
// ---------------------------------------------------------------------------------------------

/// Prints `one`, then blocks on the `go` file in the lane tree before printing `two`.
const LIVE: &str = "echo one; while [ ! -e go ]; do sleep 0.1; done; echo two";

/// A log tail over a direct pinned TLS connection, under a read proof that lives for `ttl_ms`.
async fn tail(
    lane: &Lane,
    phone: &Device,
    command_id: &str,
    ttl_ms: u64,
) -> (Conn, tonic::Streaming<v1::LogChunk>) {
    let b = &lane.gate.b;
    let id = command_id.to_owned();
    let (owner_epoch, dispatch_fence): (i64, i64) = b
        .daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT owner_epoch, dispatch_fence FROM remote_commands WHERE command_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .expect("fence");
    let request = v1::RemoteCommandLogRequest {
        command_id: command_id.into(),
        owner_epoch: owner_epoch as u64,
        dispatch_fence: dispatch_fence as u64,
        after_ordinal: 0,
        read_proof: None,
    };
    let scope = read_auth::remote_command_logs_scope_digest(B, &request);
    let now = u64::try_from(b.daemon.mesh().clock().now_ms()).expect("now");
    let conn = Conn::to(b).await;
    let proof = logs_proof(
        phone,
        &request,
        scope,
        conn.h_cg(),
        &[7; 16],
        (now, now + ttl_ms),
    );
    let stream = conn
        .mesh()
        .stream_remote_command_logs(as_device(
            v1::RemoteCommandLogRequest {
                read_proof: Some(proof),
                ..request
            },
            phone,
        ))
        .await
        .expect("tail")
        .into_inner();
    (conn, stream)
}

type Item = Option<Result<v1::LogChunk, Status>>;

/// The next frame; the tail is event-driven, so a hit on the bound is a failure.
async fn next_frame(chunks: &mut tonic::Streaming<v1::LogChunk>) -> Item {
    tokio::time::timeout(Duration::from_secs(20), chunks.next())
        .await
        .expect("the tail produced a frame or ended")
}

/// Reads frames until `body` contains `needle`.
async fn read_until(chunks: &mut tonic::Streaming<v1::LogChunk>, needle: &str) -> String {
    let mut body = String::new();
    while !body.contains(needle) {
        let chunk = next_frame(chunks)
            .await
            .unwrap_or_else(|| panic!("the tail ended before {needle:?}: {body:?}"))
            .expect("chunk");
        body.push_str(&String::from_utf8_lossy(&chunk.data));
    }
    body
}

/// Drains the stream; returns the text of every delivered frame and how the stream ended.
async fn drain(chunks: &mut tonic::Streaming<v1::LogChunk>) -> (String, Option<Status>) {
    let mut body = String::new();
    loop {
        match next_frame(chunks).await {
            None => return (body, None),
            Some(Ok(chunk)) => body.push_str(&String::from_utf8_lossy(&chunk.data)),
            Some(Err(status)) => return (body, Some(status)),
        }
    }
}

fn open_gate(lane: &Lane) {
    std::fs::write(lane.tree.join("go"), b"").expect("release the command");
}

#[tokio::test]
async fn a_live_tail_follows_a_running_command_as_it_appends() {
    let lane = running_lane().await;
    let phone = pair(&lane.gate.b, device_keys("phone", 3), &["read", "logs"]).await;
    lane.run(lane.request("c-live", LIVE))
        .await
        .expect("reserved");
    let (_conn, mut chunks) = tail(&lane, &phone, "c-live", 60_000).await;

    let first = read_until(&mut chunks, "one").await;
    assert!(!first.contains("two"), "{first:?}");
    assert_eq!(
        lane.command_state("c-live").await.as_deref(),
        Some("running"),
        "the first line arrived while the command was still running"
    );

    open_gate(&lane);
    let mut ordinals = Vec::new();
    let (rest, ended) = {
        let mut body = String::new();
        loop {
            match next_frame(&mut chunks).await {
                None => break (body, None),
                Some(Ok(chunk)) => {
                    ordinals.push(chunk.ordinal);
                    body.push_str(&String::from_utf8_lossy(&chunk.data));
                }
                Some(Err(status)) => break (body, Some(status)),
            }
        }
    };
    assert!(
        ended.is_none(),
        "a drained command ends the tail cleanly: {ended:?}"
    );
    assert!(rest.contains("two"), "the later line was pushed: {rest:?}");
    assert!(
        ordinals.windows(2).all(|pair| pair[0] < pair[1]),
        "ordinal order: {ordinals:?}"
    );
    lane.exited("c-live").await;
    lane.finish().await;
}

#[tokio::test]
async fn a_chunk_queued_before_expiry_is_dropped_at_emission() {
    let lane = running_lane().await;
    let phone = pair(&lane.gate.b, device_keys("phone", 3), &["read", "logs"]).await;
    lane.run(lane.request("c-expiry", LIVE))
        .await
        .expect("reserved");
    let (_conn, mut chunks) = tail(&lane, &phone, "c-expiry", 60_000).await;
    read_until(&mut chunks, "one").await;

    // The proof lapses with the command still running; the next line is appended after expiry.
    lane.gate.tick(Side::Peer, Duration::from_secs(61));
    open_gate(&lane);
    let (delivered, ended) = drain(&mut chunks).await;
    assert!(
        !delivered.contains("two"),
        "no chunk is emitted past expiry: {delivered:?}"
    );
    let ended = ended.expect("the tail ends with an error, not a clean close");
    assert_eq!(ended.code(), Code::PermissionDenied, "{ended}");
    assert_eq!(ended.message(), "log read authorization ended");
    lane.exited("c-expiry").await;
    lane.finish().await;
}

#[tokio::test]
async fn revocation_mid_stream_drops_queued_chunks() {
    let lane = running_lane().await;
    let phone = pair(&lane.gate.b, device_keys("phone", 3), &["read", "logs"]).await;
    lane.run(lane.request("c-revoke", LIVE))
        .await
        .expect("reserved");
    let (_conn, mut chunks) = tail(&lane, &phone, "c-revoke", 60_000).await;
    read_until(&mut chunks, "one").await;

    lane.gate
        .b
        .daemon
        .host(|tx| akort_daemon::mesh::revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    open_gate(&lane);
    let (delivered, ended) = drain(&mut chunks).await;
    assert!(
        !delivered.contains("two"),
        "no chunk is emitted after the revoke: {delivered:?}"
    );
    if let Some(status) = ended {
        assert_eq!(status.code(), Code::PermissionDenied, "{status}");
    }
    lane.exited("c-revoke").await;
    lane.finish().await;
}
