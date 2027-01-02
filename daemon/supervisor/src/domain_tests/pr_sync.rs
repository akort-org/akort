mod credentials;
mod files;
mod follow_up;
mod landing;
mod obliged;
mod ordinary;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use akort_daemon_kernel::Io;
use akort_daemon_mission::mission::{AgentDispatch, AgentRunner, DispatchAck, DispatchError};
use akort_daemon_plan_engine::pr_sync::test_support::{set_queue, update_pr};
use akort_daemon_plan_engine::pr_sync::*;
use akort_daemon_runtime::bound::forge_outbox::{
    drain_default_github_outbox, drain_forge_outbox, has_active_poller,
};
use akort_daemon_runtime::mesh::SecretVault;
use akort_daemon_runtime::mesh::credentials::CredentialConfig;
use akort_daemon_runtime::mesh::vault::MemoryVault;
use akort_proto::v1::{self, CheckStatus};
use rusqlite::{OptionalExtension, params};

use crate::DaemonConfig;
use crate::daemon::AkortDaemon;
use crate::ledger::bump;
use crate::pr_poller::{
    PrSync, forge_credential_status, observe_with_files, provision_forge_tokens,
};
use crate::storage::Tx;
use crate::test_support::{StillClock, still_pending};

const TOKEN: &str = "ghp_UNITprovisioned0123456789";

const LANE: &str = crate::fixture::ids::NODE_MAP_VIEW;

const PR: &str = crate::fixture::ids::PR_248;

const HEAD: &str = crate::fixture::ids::HEAD_248;

const SLUG: &str = "acme/atlas-app";

#[derive(Default)]
struct Recorder {
    merges: std::sync::Mutex<Vec<(String, u64, String)>>,
    approvals: std::sync::Mutex<Vec<String>>,
    merge_answers: std::sync::Mutex<Vec<Result<ForgeMergeOutcome, ForgeError>>>,
    approve_answer: std::sync::Mutex<Option<ForgeError>>,
    pull_answer: std::sync::Mutex<Option<ForgePr>>,
    /// Signalled when an approval reaches the forge, which answers once it gets `approving`.
    arrived: tokio::sync::Notify,
    approving: tokio::sync::Mutex<()>,
}

impl ForgeClient for Recorder {
    fn pull_request<'a>(
        &'a self,
        _: &'a ForgeToken,
        _: &'a str,
        _: u64,
    ) -> crate::Io<'a, Result<ForgePr, ForgeError>> {
        let answer = self
            .pull_answer
            .lock()
            .unwrap()
            .clone()
            .ok_or(ForgeError::NotFound);
        Box::pin(async move { answer })
    }

    fn merge_pr<'a>(
        &'a self,
        _: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
        head_sha: &'a str,
    ) -> crate::Io<'a, Result<ForgeMergeOutcome, ForgeError>> {
        self.merges
            .lock()
            .unwrap()
            .push((repo_id.to_owned(), number, head_sha.to_owned()));
        let answer = self.merge_answers.lock().unwrap().remove(0);
        Box::pin(async move { answer })
    }

    fn approve_pr<'a>(
        &'a self,
        _: &'a ForgeToken,
        _: &'a str,
        _: u64,
        head_sha: &'a str,
    ) -> crate::Io<'a, Result<(), ForgeError>> {
        self.approvals.lock().unwrap().push(head_sha.to_owned());
        self.arrived.notify_one();
        Box::pin(async move {
            let _answering = self.approving.lock().await;
            let answer = self.approve_answer.lock().unwrap().clone();
            answer.map_or(Ok(()), Err)
        })
    }
}

async fn seeded(label: &str) -> (Scratch, Arc<AkortDaemon>, Arc<MemoryVault>) {
    let scratch = Scratch::new(label);
    let daemon =
        crate::domain_tests::open(DaemonConfig::new(scratch.0.join("state")).with_atlas_seed())
            .unwrap();
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(
            &token_key(GITHUB),
            akort_daemon_plan_engine::pr_sync::vault_record("env:GH_TOKEN", TOKEN).as_bytes(),
        )
        .await
        .unwrap();
    (scratch, daemon, vault)
}

async fn edit(daemon: &AkortDaemon, f: impl FnOnce(&mut Tx) + Send + 'static) {
    daemon
        .host(move |tx| {
            f(tx);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

fn landing_key(head: &str) -> String {
    format!("land:{SLUG}:248:{head}")
}

/// Triages the seed's follow-up findings and passes its checks, so the lane has no landing blocker.
fn clear_lane_blockers(tx: &mut Tx) {
    let findings: Vec<String> = tx.rows::<v1::Finding>().keys().cloned().collect();
    for id in findings {
        tx.remove::<v1::Finding>(&id);
    }
    let checks: Vec<v1::PrCheck> = tx.rows::<v1::PrCheck>().values().cloned().collect();
    for mut check in checks {
        check.status = Some(CheckStatus::Success as i32);
        bump(&mut check.r#ref);
        tx.put(check);
    }
}

/// Points the PR at a GitHub slug, clears the lane's blockers and stages a landing at `head` with the given stage states.
async fn stage(daemon: &AkortDaemon, head: &str, states: [v1::LandingStageState; 3]) {
    let key = landing_key(head);
    let head = head.to_owned();
    edit(daemon, move |tx| {
        clear_lane_blockers(tx);
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        pr.repo_id = SLUG.to_owned();
        tx.put(pr);
        let kinds = [
            v1::LandingStageKind::Verify,
            v1::LandingStageKind::Merge,
            v1::LandingStageKind::Cleanup,
        ];
        for (ordinal, (kind, state)) in kinds.into_iter().zip(states).enumerate() {
            let id = format!("{key}:{ordinal}");
            tx.put(v1::LandingStage {
                r#ref: Some(tx.make_ref("landing_stages", &id, 1)),
                lane_id: LANE.to_owned(),
                repo_id: SLUG.to_owned(),
                kind: Some(kind as i32),
                state: Some(state as i32),
                head_sha: head.clone(),
                receipt_ref: None,
            });
        }
        tx.enqueue(
            key.clone(),
            OUTBOX_KIND_LAND_LANE,
            ("plan_nodes", LANE),
            head.as_bytes().to_vec(),
        );
    })
    .await;
}

fn stage_states(daemon: &AkortDaemon, head: &str) -> Vec<Option<i32>> {
    let key = landing_key(head);
    daemon.read(move |s| {
        (0..3)
            .map(|i| {
                s.get::<v1::LandingStage>(&format!("{key}:{i}"))
                    .and_then(|stage| stage.state)
            })
            .collect()
    })
}

async fn outbox_state(daemon: &AkortDaemon, key: &str) -> Option<String> {
    let key = key.to_owned();
    daemon
        .query_ledger(move |sql| {
            sql.query_row(
                "SELECT state FROM outbox WHERE intent_key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
        .await
        .unwrap()
}

fn queue_state(daemon: &AkortDaemon) -> Option<i32> {
    daemon.read(|s| s.get::<v1::PullRequest>(PR).and_then(|pr| pr.queue_state))
}

const P: v1::LandingStageState = v1::LandingStageState::Pending;

const OK: i32 = v1::LandingStageState::Succeeded as i32;

const FAILED: i32 = v1::LandingStageState::Failed as i32;

const UPSTREAM: &str = crate::fixture::ids::NODE_POSITION_EVENT;

const FULL_HEAD: &str = "b21a4dcb21a4dcb21a4dcb21a4dcb21a4dcb21a4";

/// Gives the lane one settled speculative dep, proven at `head`.
fn oblige(tx: &mut Tx, head: &str) {
    use crate::plan_engine::pipelining::{Proof, ReconcileState, SpeculativeDep, Upstream, store};
    let base = "1".repeat(40);
    let dep = SpeculativeDep {
        base_sha: base.clone(),
        consumed_contracts: BTreeMap::new(),
        final_sha: Some(base.clone()),
        proof: Some(Proof {
            upstream_sha: base,
            tip: head.to_owned(),
        }),
        bump: None,
        state: ReconcileState::Clean,
    };
    store::put_upstream(tx, LANE, UPSTREAM, Upstream::Speculative(dep)).unwrap();
}

fn fail_a_check(tx: &mut Tx) {
    let mut check = tx
        .rows::<v1::PrCheck>()
        .values()
        .find(|check| check.pr_id == PR)
        .cloned()
        .unwrap();
    check.status = Some(CheckStatus::Failure as i32);
    bump(&mut check.r#ref);
    tx.put(check);
}

fn lane_done(daemon: &AkortDaemon) -> bool {
    daemon.read(|s| s.internal.nodes[LANE].done)
}

async fn drain(daemon: &AkortDaemon, forge: &Recorder, vault: &MemoryVault) {
    drain_forge_outbox(daemon, forge, vault).await.unwrap();
}

async fn retry_stage(daemon: &AkortDaemon, id: String) {
    daemon
        .host(move |tx| {
            let request = v1::RetryLandingRequest {
                meta: Some(v1::CommandMeta {
                    target: Some(v1::Target {
                        node_id: Some(LANE.to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                stage_receipt: Some(tx.make_ref("landing_stages", &id, 0)),
            };
            crate::plan_engine::retry_landing(tx, &request).map(drop)
        })
        .await
        .unwrap()
        .unwrap();
}

/// Real time that bounds every wait; it only ever elapses when a test is about to fail.
const LIMIT: Duration = Duration::from_secs(90);

const INTERVAL: Duration = Duration::from_secs(3_600);

async fn within<T>(work: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(LIMIT, work).await;
    done.expect("finished within the limit")
}

fn approval() -> Vec<u8> {
    let payload = ForgeApprovePayload {
        pr_id: PR.to_owned(),
        head_sha: HEAD.to_owned(),
    };
    serde_json::to_vec(&payload).unwrap()
}

/// Approves the PR, as the command does it.
async fn approve(daemon: &AkortDaemon, key: &'static str) {
    edit(daemon, move |tx| {
        update_pr(tx, PR, |pr| {
            pr.repo_id = SLUG.to_owned();
            pr.approved_head_sha = Some(HEAD.to_owned());
            true
        });
        tx.enqueue(key, OUTBOX_KIND_FORGE_APPROVE, ("prs", PR), approval());
        tx.wake_outbox();
    })
    .await;
}

fn poll(
    daemon: &Arc<AkortDaemon>,
    forge: &Arc<Recorder>,
    vault: Arc<MemoryVault>,
) -> tokio::task::JoinHandle<()> {
    let sync = Arc::new(PrSync::new(forge.clone(), vault));
    crate::pr_poller::spawn(daemon.clone(), sync, INTERVAL)
}

fn approvals(forge: &Recorder) -> usize {
    forge.approvals.lock().unwrap().len()
}

async fn stop(daemon: &AkortDaemon, task: tokio::task::JoinHandle<()>) {
    daemon.shutdown();
    within(task).await.expect("the task ends");
}

#[tokio::test(start_paused = true)]
async fn work_committed_between_read_and_wait_runs() {
    let clock = StillClock::hold();
    let (_s, daemon, vault) = seeded("wake-between").await;
    approve(&daemon, "first").await;
    let forge = Arc::new(Recorder::default());
    let answering = forge.approving.lock().await;
    let task = poll(&daemon, &forge, vault);
    within(forge.arrived.notified()).await;
    // The drain has read its rows and is sending the first, so only a wake can tell it of this one.
    approve(&daemon, "second").await;
    assert_eq!(approvals(&forge), 1);
    drop(answering);
    within(forge.arrived.notified()).await;
    assert_eq!(approvals(&forge), 2);
    assert_eq!(clock.passed(), Duration::ZERO);
    stop(&daemon, task).await;
}

#[tokio::test(start_paused = true)]
async fn rows_from_an_earlier_process_run_at_start_without_a_wake() {
    let clock = StillClock::hold();
    let (scratch, daemon, vault) = seeded("wake-restart").await;
    approve(&daemon, "before").await;
    daemon.shutdown();
    drop(daemon);
    let daemon = crate::domain_tests::open(DaemonConfig::new(scratch.0.join("state"))).unwrap();
    let forge = Arc::new(Recorder::default());
    let task = poll(&daemon, &forge, vault);
    within(forge.arrived.notified()).await;
    assert_eq!(clock.passed(), Duration::ZERO);
    stop(&daemon, task).await;
}

async fn until_done(daemon: &AkortDaemon, key: &str) {
    within(async { while outbox_state(daemon, key).await.as_deref() != Some("done") {} }).await;
}

/// Lets a new poller send the one row it finds at start, and then wait.
async fn warm_up(daemon: &AkortDaemon, mut poller: Pin<&mut impl Future<Output = ()>>) {
    tokio::select! {
        () = poller.as_mut() => panic!("the poller ended"),
        () = until_done(daemon, "first") => {}
    }
    // The writer answers in order, so after each commit the poller has the answer it waited for.
    for _ in 0..3 {
        assert!(still_pending(poller.as_mut()).await, "the poller ended");
        edit(daemon, |_| {}).await;
    }
    assert!(still_pending(poller).await, "the poller ended");
}

/// A row nobody can send: the drain that reads it retires it without the forge.
#[tokio::test(start_paused = true)]
async fn every_forge_kind_wakes_the_poller_before_its_tick() {
    let clock = StillClock::hold();
    let (_s, daemon, vault) = seeded("wake-kinds").await;
    approve(&daemon, "first").await;
    let sync = PrSync::new(Arc::new(Recorder::default()), vault);
    let mut poller = pin!(crate::pr_poller::run(&daemon, &sync, INTERVAL));
    warm_up(&daemon, poller.as_mut()).await;
    let kinds = [
        "land_lane",
        "retry_landing",
        "forge_reply",
        "forge_resolve",
        "forge_approve",
    ];
    let mut woke = 0;
    for kind in kinds {
        edit(&daemon, move |tx| {
            tx.enqueue(kind, kind, ("prs", PR), Vec::new());
        })
        .await;
        tokio::select! {
            () = poller.as_mut() => panic!("the poller ended"),
            () = until_done(&daemon, kind) => woke += 1,
        }
    }
    assert_eq!(clock.passed(), Duration::ZERO);
    assert_eq!((woke, FORGE_OUTBOX_KINDS.len()), (5, 5));
    println!("variants: {woke}");
}

#[derive(Default)]
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_daemon_in_the_process_is_not_woken() {
    let clock = StillClock::hold();
    let (_a, daemon, vault) = seeded("wake-one").await;
    let (_b, other, other_vault) = seeded("wake-other").await;
    approve(&daemon, "first").await;
    approve(&other, "first").await;
    let sync = PrSync::new(Arc::new(Recorder::default()), vault);
    let other_sync = PrSync::new(Arc::new(Recorder::default()), other_vault);
    let mut poller = pin!(crate::pr_poller::run(&daemon, &sync, INTERVAL));
    let mut idle = pin!(crate::pr_poller::run(&other, &other_sync, INTERVAL));
    warm_up(&daemon, poller.as_mut()).await;
    warm_up(&other, idle.as_mut()).await;
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    let polled = idle.as_mut().poll(&mut Context::from_waker(&waker));
    assert!(polled.is_pending());

    approve(&daemon, "second").await;
    tokio::select! {
        () = poller => panic!("the poller ended"),
        () = until_done(&daemon, "second") => {}
    }
    assert!(!woken.0.load(Ordering::SeqCst), "another daemon's commit");
    approve(&other, "second").await;
    assert!(woken.0.load(Ordering::SeqCst), "its own commit");
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_failed_send_is_tried_again_at_the_poll_interval() {
    let clock = StillClock::hold();
    let (_s, daemon, vault) = seeded("wake-retry").await;
    approve(&daemon, "limited").await;
    let forge = Arc::new(Recorder::default());
    *forge.approve_answer.lock().unwrap() = Some(ForgeError::RateLimited {
        after: None,
        until: None,
    });
    let task = poll(&daemon, &forge, vault);
    within(forge.arrived.notified()).await;
    within(async { while outbox_state(&daemon, "limited").await.as_deref() != Some("pending") {} })
        .await;
    *forge.approve_answer.lock().unwrap() = None;
    tokio::time::advance(INTERVAL - Duration::from_millis(1)).await;
    for _ in 0..8 {
        let limited = outbox_state(&daemon, "limited").await;
        assert_eq!(limited.as_deref(), Some("pending"));
    }
    assert_eq!(approvals(&forge), 1);
    tokio::time::advance(Duration::from_millis(1)).await;
    within(forge.arrived.notified()).await;
    assert_eq!(clock.passed(), INTERVAL);
    stop(&daemon, task).await;
}

struct NoTurns;

impl AgentRunner for NoTurns {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        panic!("no agent has work: {}", intent.intent_key)
    }
}

/// The PR's repository has no GitHub remote, so the send ends before the network.
#[tokio::test]
async fn the_default_github_drain_still_sends_without_a_poller() {
    let scratch = Scratch::new("default-drain");
    let vault = Arc::new(MemoryVault::new());
    let token = vault_record("env:GH_TOKEN", TOKEN);
    vault
        .put(&token_key(GITHUB), token.as_bytes())
        .await
        .unwrap();
    let credentials = CredentialConfig {
        vault: Some(vault),
        ..Default::default()
    };
    let config = DaemonConfig::new(scratch.0.join("state")).with_credentials(credentials);
    let daemon = crate::domain_tests::open(config).unwrap();
    assert!(!has_active_poller(&daemon));
    let worker = daemon.spawn_agent_outbox_worker(Arc::new(NoTurns)).unwrap();
    within(daemon.outbox_worker_parked()).await;

    edit(&daemon, |tx| {
        tx.put(v1::PullRequest {
            r#ref: Some(tx.make_ref("prs", PR, 1)),
            repo_id: "no-remote".to_owned(),
            number: 1,
            head_sha: HEAD.to_owned(),
            approved_head_sha: Some(HEAD.to_owned()),
            ..Default::default()
        });
        tx.enqueue("sent", OUTBOX_KIND_FORGE_APPROVE, ("prs", PR), approval());
        tx.wake_outbox();
    })
    .await;
    within(async {
        while outbox_state(&daemon, "sent").await.as_deref() != Some("done") {
            daemon.outbox_worker_parked().await;
        }
    })
    .await;
    stop(&daemon, worker).await;
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let dir = base.join(format!("akort-pr-sync-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn token_file(&self, contents: &str) -> String {
        let path = self.0.join("token");
        std::fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path.to_str().unwrap().to_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
