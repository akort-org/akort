mod credentials;
mod files;
mod follow_up;
mod landing;
mod obliged;
mod ordinary;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_plan_engine::pr_sync::test_support::{set_queue, update_pr};
use akort_daemon_plan_engine::pr_sync::*;
use akort_daemon_runtime::bound::forge_outbox::{drain_default_github_outbox, drain_forge_outbox};
use akort_daemon_runtime::mesh::SecretVault;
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
        let answer = self.approve_answer.lock().unwrap().clone();
        Box::pin(async move { answer.map_or(Ok(()), Err) })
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
