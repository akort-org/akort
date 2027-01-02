use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Utc;

use super::super::evaluate::roots;
use super::super::recover::{dir_entries, sweep_files};
use super::super::spool::{
    PUBLISH_FAULTS, RECOVERY_EVENTS, journal_path, read_journal, spool_path,
};
use super::*;
use crate::daemon::{Actor, DaemonConfig};
use crate::plan_engine::verify::{
    DiffCounts, MANIFEST_MEDIA_TYPE, attempt_row, manifest_path, plan_verify_lane,
    read_manifest_counts, settle_attempt, sweep_orphans,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("akort-verify-{label}-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sh_git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

fn commit_all(repo: &Path, message: &str) -> String {
    sh_git(repo, &["add", "-A"]);
    sh_git(repo, &["commit", "-q", "-m", message]);
    sh_git(repo, &["rev-parse", "HEAD"])
}

/// base: `a.txt` (6 lines); head: renamed to `b.txt` with one line edited.
fn rename_repo(root: &Path) -> (PathBuf, String, String) {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    sh_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\ntwo\nthree\nfour\nfive\nsix\n").expect("write");
    let base = commit_all(&repo, "base");
    fs::remove_file(repo.join("a.txt")).expect("rm");
    fs::write(repo.join("b.txt"), "one\ntwo\nTHREE\nfour\nfive\nsix\n").expect("write");
    let head = commit_all(&repo, "head");
    (repo, base, head)
}

fn config(root: &Path) -> VerifyConfig {
    VerifyConfig {
        snapshot_root: Some(root.join("verify/wt")),
        manifest_root: Some(root.join("verify/manifests")),
        ..VerifyConfig::default()
    }
}

fn spec(repo: &Path, base: &str, head: &str) -> AttemptSpec {
    AttemptSpec {
        attempt_id: uuid::Uuid::now_v7().to_string(),
        repo: Some(repo.to_owned()),
        base: base.to_owned(),
        head: head.to_owned(),
        scope: PathScope::Unrestricted,
        commands: Vec::new(),
        budget: None,
    }
}

fn shell(script: &str) -> VerifyCommand {
    VerifyCommand {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: Vec::new(),
    }
}

fn manifest_lines(config: &VerifyConfig, outcome: &AttemptOutcome) -> Vec<serde_json::Value> {
    let path = manifest_path(config, &outcome.manifest.digest).expect("path");
    fs::read_to_string(path)
        .expect("manifest")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect()
}

/// Bounds every wait; it only ever elapses when a test is about to fail.
async fn within<T>(work: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(Duration::from_secs(60), work).await;
    done.expect("finished within the limit")
}

const LANE: &str = "lane-verify";
const REPO_ID: &str = "repo-verify";

/// A daemon with mission → project → repo binding, the lane, and FileLocks on both rename paths.
async fn verify_daemon(
    root: &Path,
    repo: &Path,
    exclusive_resource: Option<&str>,
) -> Arc<AkortDaemon> {
    let config = DaemonConfig::new(root.join("state"));
    verify_daemon_with(config, repo, exclusive_resource).await
}

async fn verify_daemon_with(
    config: DaemonConfig,
    repo: &Path,
    exclusive_resource: Option<&str>,
) -> Arc<AkortDaemon> {
    let daemon = crate::daemon::test_support::template::open(config).expect("open daemon");
    let (repo, resource) = (
        repo.display().to_string(),
        exclusive_resource.map(str::to_owned),
    );
    daemon
        .host(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", "mission-verify", 1)),
                project_id: "project-verify".into(),
                owner_epoch: 1,
                ..Default::default()
            });
            tx.internal().missions.insert(
                "mission-verify".into(),
                crate::state::MissionMeta {
                    owner_epoch: 1,
                    ..Default::default()
                },
            );
            tx.sql
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES ('project-verify', ?1, 'now')",
                    params![repo],
                )
                .map_err(sql_error)?;
            crate::plan_engine::add_node(
                tx,
                "mission-verify",
                REPO_ID,
                v1::PlanNode {
                    id: LANE.into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    exclusive_resource: resource,
                    ..Default::default()
                },
            )?;
            for path in ["a.txt", "b.txt"] {
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:{path}"), 1)),
                    repo_id: REPO_ID.into(),
                    canonical_path: path.into(),
                    holder_lane_id: LANE.into(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    daemon
}

fn verify_request(daemon: &AkortDaemon, base: &str, head: &str) -> v1::PlanVerifyLaneRequest {
    v1::PlanVerifyLaneRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().to_owned(),
                node_id: Some(LANE.into()),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: Actor::owner().device,
        }),
        baseline_ref: Some(v1::Ref {
            kind: "baselines".into(),
            id: base.into(),
            ..Default::default()
        }),
        head_sha: head.into(),
    }
}

async fn verify(daemon: &AkortDaemon, base: &str, head: &str) -> String {
    let receipt = daemon
        .submit(&Actor::owner(), verify_request(daemon, base, head))
        .await
        .expect("submit");
    assert!(receipt.issue.is_none(), "{receipt:?}");
    receipt.result.expect("attestation ref").id
}

fn attestation(daemon: &AkortDaemon) -> crate::state::Attestation {
    daemon.read(|state| {
        state.internal.nodes[LANE]
            .attestation
            .clone()
            .expect("attestation")
    })
}

fn evidence_revision(daemon: &AkortDaemon) -> u64 {
    daemon.read(|state| {
        state
            .get::<v1::PlanNode>(LANE)
            .expect("node")
            .evidence_revision
    })
}

async fn outbox_state(daemon: &AkortDaemon, attempt_id: &str) -> String {
    let key = intent_key(attempt_id);
    crate::internal::store(daemon)
        .read_sql(move |sql| {
            Ok(sql.query_row(
                "SELECT state FROM outbox WHERE intent_key = ?1",
                params![key],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("outbox row")
}

fn settlement(outcome: &AttemptOutcome, claim_generation: u64) -> Settlement {
    Settlement {
        claim_generation,
        manifest: outcome.manifest.clone(),
        failed_entries: outcome.failed_entries.clone(),
        failed_entries_total: outcome.failed_entries_total,
    }
}

async fn decide_state(
    daemon: &AkortDaemon,
) -> (String, Vec<u8>, Vec<(String, String, i64, Vec<u8>)>) {
    use prost::Message;
    let (meta, node) = daemon.read(|state| {
        (
            serde_json::to_string(&state.internal.nodes[LANE]).expect("meta"),
            state
                .get::<v1::PlanNode>(LANE)
                .expect("node")
                .encode_to_vec(),
        )
    });
    let outbox = crate::internal::store(daemon)
        .read_sql(|sql| {
            let mut statement = sql.prepare(
                "SELECT intent_key, state, claim_generation, payload FROM outbox ORDER BY intent_key",
            )?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("outbox");
    (meta, node, outbox)
}

/// Records a live adoption of the lane by `owner` at `sha` with its stamp, as `AdoptAgent` does.
async fn adopt(daemon: &AkortDaemon, owner: &str, sha: &str, dirty: &[&str]) {
    let (owner, sha) = (owner.to_owned(), sha.to_owned());
    let dirty: Vec<String> = dirty.iter().map(|path| (*path).to_owned()).collect();
    let live = daemon
        .host(move |tx| {
            let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
            node.owner = owner.clone();
            tx.put(node);
            tx.internal().node_design_adoption.insert(
                LANE.into(),
                crate::state::NodeDesignAdoption {
                    adopted_at_sha: Some(sha),
                    adopted_by: Some(owner),
                    dirty_snapshot: dirty,
                    ..Default::default()
                },
            );
            tx.sql
                .execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, '1:')",
                    params![format!("adopt.owner_epoch.{LANE}")],
                )
                .map_err(sql_error)?;
            crate::plan_engine::has_live_adoption_with_stamp(
                tx.state(),
                tx.sql,
                "mission-verify",
                LANE,
            )
        })
        .await
        .expect("host")
        .expect("adopt");
    assert!(live, "the seeded adoption must be live with a valid stamp");
}

fn owe(tx: &mut Tx, base: &str) -> Result<(), Rejection> {
    use crate::plan_engine::pipelining::{ReconcileState, SpeculativeDep, Upstream, store};
    let dep = SpeculativeDep {
        base_sha: base.to_owned(),
        consumed_contracts: Default::default(),
        final_sha: None,
        proof: None,
        bump: None,
        state: ReconcileState::None,
    };
    store::put_upstream(tx, LANE, "upstream", Upstream::Speculative(dep))
}

async fn store_baseline(daemon: &AkortDaemon, sha: &str, conflicts: &[&str]) {
    let baseline = crate::plan_engine::pipelining::ReconcileBaseline {
        sha: sha.to_owned(),
        conflicts: conflicts.iter().map(|path| (*path).to_owned()).collect(),
    };
    daemon
        .host(move |tx| crate::plan_engine::pipelining::store::put_baseline(tx, LANE, baseline))
        .await
        .expect("host")
        .expect("baseline");
}

#[tokio::test]
async fn attempts_bind_the_tuple_and_settle_strictly_by_attempt_id() {
    let root = TempDir::new("tuple");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let first = verify(&daemon, &base, &head).await;
    let bound = attestation(&daemon);
    assert_eq!(bound.attempt_id, first);
    assert_eq!(
        (
            bound.head_sha.as_str(),
            bound.baseline_id.as_str(),
            bound.repo_id.as_str()
        ),
        (head.as_str(), base.as_str(), REPO_ID)
    );
    assert_eq!(bound.policy_hash, super::super::policy_hash(None));
    assert_eq!(bound.commands_hash, super::super::commands_hash(&[]));
    assert_eq!(
        (bound.evidence_revision, evidence_revision(&daemon)),
        (1, 1)
    );

    let retry = verify(&daemon, &base, &head).await;
    assert_ne!(retry, first, "a same-SHA retry mints a new attempt");
    assert_eq!(
        evidence_revision(&daemon),
        1,
        "same head, grant and policy keep evidence_revision"
    );
    assert_eq!(
        outbox_state(&daemon, &first).await,
        "done",
        "the superseded intent is retired"
    );
    let (lane, stale) = (LANE.to_owned(), first.clone());
    let rejected = daemon
        .host(move |tx| settle_attempt(tx, &lane, &stale, true))
        .await
        .expect("host");
    assert_eq!(
        rejected.expect_err("stale").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    let unknown = daemon
        .host(|tx| settle_attempt(tx, LANE, "unknown", true))
        .await
        .expect("host");
    assert_eq!(
        unknown.expect_err("unknown").code(),
        Some(v1::IssueCode::StaleTurn)
    );

    let config = config(&root.0);
    let outcome = run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(outcome.attempt_id, retry);
    let settled = attestation(&daemon);
    assert_eq!(settled.passed, Some(true));
    assert_eq!(
        settled.diffstat,
        Some(DiffCounts {
            files: 1,
            added: 1,
            removed: 1
        })
    );
    assert_eq!(
        (settled.failed_entries.len(), settled.failed_entries_total),
        (0, 0)
    );
    assert_eq!(settled.artifact_ref.as_deref(), Some(retry.as_str()));
    let artifact = daemon
        .read(|state| state.get::<v1::Artifact>(&retry).cloned())
        .expect("artifact");
    assert_eq!(
        (artifact.digest, artifact.media_type.as_str()),
        (outcome.manifest.digest, MANIFEST_MEDIA_TYPE)
    );
    assert_eq!(outbox_state(&daemon, &retry).await, "done");
    assert!(
        run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("idle")
            .is_none()
    );

    let (_, _, next_head) = {
        fs::write(repo.join("b.txt"), "one\ntwo\nTHREE\nfour\nfive\nSIX\n").expect("write");
        (0, 0, commit_all(&repo, "next"))
    };
    verify(&daemon, &base, &next_head).await;
    assert_eq!(
        evidence_revision(&daemon),
        2,
        "a head change bumps evidence_revision"
    );
    daemon.shutdown();
}

mod attempts;
#[cfg(unix)]
mod doc_shutdown;
mod doc_staleness;
mod lifecycle;
#[cfg(unix)]
mod placed;
mod wakes;
