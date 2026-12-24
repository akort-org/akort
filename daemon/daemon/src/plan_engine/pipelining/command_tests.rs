use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::Duration;

use super::super::git::test_support::Repo;
use super::super::{Intent, ReconcileState, SpeculativeDep, Upstream};
use super::*;
use crate::daemon::DaemonConfig;
use crate::fixture::ids as seeded;
use crate::mcp::{McpTokenAuthority, MintTokenSpec};
use crate::state::NodeMeta;

const P: &str = "node-p";
const N: &str = "node-n";

struct Fixture {
    daemon: Arc<AkortDaemon>,
    repo: Repo,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

impl Fixture {
    /// PR-less nodes `P` and `N` in a mission bound to a fresh repository.
    async fn new() -> Self {
        let repo = Repo::new();
        let config = DaemonConfig::new(repo.dir().join("state")).with_atlas_seed();
        let daemon = AkortDaemon::open(config).expect("open daemon");
        let fixture = Self { daemon, repo };
        fixture
            .run(|tx| {
                for id in [P, N] {
                    let meta = NodeMeta {
                        mission_id: seeded::MISSION_LIVE.into(),
                        repo_id: "atlas-app".into(),
                        ..Default::default()
                    };
                    tx.internal().nodes.insert(id.into(), meta);
                    tx.put(v1::PlanNode {
                        id: id.into(),
                        revision: 1,
                        requires_pr: Some(false),
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await;
        fixture.bind(fixture.repo.main()).await;
        fixture
    }

    async fn run<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        let done = self.daemon.host(body).await.expect("host");
        done.expect("host body")
    }

    async fn bind(&self, root: &Path) {
        let root = root.to_str().expect("utf8").to_owned();
        self.run(move |tx| {
            let mission = tx.get::<v1::Mission>(seeded::MISSION_LIVE);
            let project = mission.expect("seeded mission").project_id.clone();
            tx.sql()
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, 'now')
                     ON CONFLICT(project_id) DO UPDATE SET repo_root = excluded.repo_root",
                    [&project, &root],
                )
                .expect("bind");
            Ok(())
        })
        .await;
    }

    fn meta(&self, actor: &Actor, node_id: &str) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: actor.device.clone(),
            target: Some(v1::Target {
                environment_id: self.daemon.environment_id().to_owned(),
                mission_id: Some(seeded::MISSION_LIVE.into()),
                node_id: Some(node_id.into()),
                ..Default::default()
            }),
            expected_revision: 0,
        })
    }

    fn mark(&self, head: &str, branch: Option<&str>) -> MarkCodeReadyRequest {
        MarkCodeReadyRequest {
            meta: self.meta(&Actor::owner(), P),
            head_sha: head.into(),
            branch: branch.map(str::to_owned),
        }
    }

    fn reconcile(&self) -> v1::ReconcileUpstreamRequest {
        v1::ReconcileUpstreamRequest {
            meta: self.meta(&Actor::owner(), N),
        }
    }

    async fn submit<C: Command>(&self, request: C) -> v1::Receipt {
        let submitted = self.daemon.submit(&Actor::owner(), request).await;
        submitted.expect("receipt")
    }

    fn stored(&self) -> Option<CodeReady> {
        self.daemon
            .read(|state| state.internal.pipelining.nodes.get(P).cloned())
    }

    fn revision(&self, node_id: &str) -> u64 {
        self.daemon
            .read(|state| state.get::<v1::PlanNode>(node_id).expect("node").revision)
    }

    /// `N` launched on `P` marked at `base`, working on `branch`.
    async fn speculate(&self, base: &str, branch: &str) {
        let (base, branch) = (base.to_owned(), branch.to_owned());
        self.run(move |tx| {
            let lane = CodeReady {
                code_ready: true,
                sha: base.clone(),
                branch: Some(branch),
                final_sha: None,
            };
            store::put_mark(tx, N, lane)?;
            let dep = SpeculativeDep {
                base_sha: base,
                consumed_contracts: BTreeMap::new(),
                final_sha: None,
                proof: None,
                bump: None,
                state: ReconcileState::None,
            };
            store::put_upstream(tx, N, P, Upstream::Speculative(dep))
        })
        .await;
    }
}

fn phase(receipt: &v1::Receipt) -> v1::ReceiptPhase {
    receipt.phase.expect("phase").try_into().expect("known")
}

/// `(issue code, blocker kind)` of a recorded rejection.
fn refused(receipt: &v1::Receipt) -> (v1::IssueCode, String) {
    let issue = receipt.issue.as_ref().expect("rejection");
    let kind = issue.blockers.as_ref().map(|blocker| blocker.kind.clone());
    let code = issue.code.expect("code").try_into().expect("known");
    (code, kind.unwrap_or_default())
}

#[tokio::test]
async fn a_mark_records_the_commit_and_the_branch_it_found() {
    let fx = Fixture::new().await;
    let lane = fx.repo.worktree("lane-p");
    let head = fx.repo.commit(&lane, &[("p.txt", "p\n")]);
    let expected = CodeReady {
        code_ready: true,
        sha: head.clone(),
        branch: Some("lane-p".into()),
        final_sha: None,
    };

    let receipt = fx.submit(fx.mark(&head, None)).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    assert_eq!(fx.stored(), Some(expected.clone()));
    assert_eq!((receipt.revision, fx.revision(P)), (2, 2));

    for branch in ["lane-p", "refs/heads/lane-p"] {
        let again = fx.submit(fx.mark(&head, Some(branch))).await;
        assert_eq!(phase(&again), v1::ReceiptPhase::Completed);
        assert_eq!(fx.revision(P), 2, "an equal mark writes nothing");
    }

    let next = fx.repo.commit(&lane, &[("p.txt", "p2\n")]);
    fx.submit(fx.mark(&next, Some("lane-p"))).await;
    let moved = CodeReady {
        sha: next,
        ..expected
    };
    assert_eq!(fx.stored(), Some(moved));
}

#[tokio::test]
async fn a_mark_that_git_does_not_confirm_is_refused_by_kind() {
    let fx = Fixture::new().await;
    let lane = fx.repo.worktree("lane-p");
    let old = fx.repo.tip("main");
    let head = fx.repo.commit(&lane, &[("p.txt", "p\n")]);
    // Two worktrees at one commit leave the branch ambiguous.
    fx.repo.worktree("twin");
    let gate = v1::IssueCode::GateBlocked;
    let absent = "f".repeat(40);
    for (sha, branch, kind) in [
        (&absent, None, COMMIT_MISSING),
        (&old, Some("lane-p"), BRANCH_MOVED),
        (&head, Some("nope"), BRANCH_UNRESOLVED),
        (&head, Some("lane-p~0"), BRANCH_UNRESOLVED),
        (&old, None, BRANCH_UNRESOLVED),
    ] {
        let receipt = fx.submit(fx.mark(sha, branch)).await;
        assert_eq!(refused(&receipt), (gate, kind.to_owned()), "{branch:?}");
    }
    let short = fx.submit(fx.mark(&head[..12], None)).await;
    assert_eq!(refused(&short).0, v1::IssueCode::InvalidArgument);

    let mut stale = fx.mark(&head, None);
    stale.meta.as_mut().expect("meta").expected_revision = 7;
    let stale = fx.submit(stale).await;
    assert_eq!(refused(&stale).0, v1::IssueCode::RevisionConflict);

    fx.bind(&fx.repo.dir().join("absent")).await;
    let unreadable = fx.submit(fx.mark(&head, None)).await;
    assert_eq!(refused(&unreadable), (gate, GIT_FAILED.to_owned()));

    fx.run(|tx| {
        tx.internal().nodes.entry(P.into()).or_default().done = true;
        Ok(())
    })
    .await;
    let done = fx.submit(fx.mark(&head, None)).await;
    assert_eq!(refused(&done), (gate, "plan_nodes".to_owned()));
    assert_eq!((fx.stored(), fx.revision(P)), (None, 1));
}

#[tokio::test]
async fn a_node_that_lands_by_pr_may_leave_its_branch_to_the_pr() {
    let fx = Fixture::new().await;
    fx.run(|tx| {
        let mut node = live_node(tx, P)?;
        node.requires_pr = Some(true);
        tx.put(node);
        Ok(())
    })
    .await;
    fx.repo.worktree("twin");
    let head = fx.repo.tip("main");
    let receipt = fx.submit(fx.mark(&head, None)).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    assert_eq!(fx.stored().expect("mark").branch, None);
}

#[tokio::test]
async fn a_replay_returns_the_old_receipt_after_the_branch_moved() {
    let fx = Fixture::new().await;
    let lane = fx.repo.worktree("lane-p");
    let head = fx.repo.commit(&lane, &[("p.txt", "p\n")]);
    let request = fx.mark(&head, Some("lane-p"));
    let first = fx.submit(request.clone()).await;
    assert_eq!(phase(&first), v1::ReceiptPhase::Completed);

    fx.repo.commit(&lane, &[("p.txt", "p2\n")]);
    assert_eq!(fx.submit(request).await, first);
    let fresh = fx.submit(fx.mark(&head, Some("lane-p"))).await;
    assert_eq!(refused(&fresh).1, BRANCH_MOVED);
}

#[tokio::test]
async fn a_caller_outside_the_subtree_is_denied_before_any_git() {
    let fx = Fixture::new().await;
    // Reading this repository's config blocks, so a call that returns has run no git in it.
    let blocked = fx.repo.dir().join("blocked");
    std::fs::create_dir_all(blocked.join(".git")).expect("dir");
    let made = StdCommand::new("mkfifo")
        .arg(blocked.join(".git/config"))
        .status();
    assert!(made.expect("mkfifo").success());
    std::fs::write(blocked.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write");
    for name in ["objects", "refs"] {
        std::fs::create_dir(blocked.join(".git").join(name)).expect("dir");
    }
    fx.bind(&blocked).await;
    let head = "a".repeat(40);
    let hangs = fx.submit(fx.mark(&head, None));
    let hangs = tokio::time::timeout(Duration::from_secs(1), hangs).await;
    assert!(hangs.is_err(), "the control call must reach git");

    let pin = fx.daemon.read(|state| {
        let pin = state.get::<v1::Pin>(seeded::AGENT_LOCATION_STREAM);
        pin.expect("seeded pin").generation
    });
    let spec = MintTokenSpec {
        agent_id: seeded::AGENT_LOCATION_STREAM.into(),
        role_key: "lead".into(),
        mission_id: seeded::MISSION_LIVE.into(),
        owner_epoch: 1,
        pin_generation: pin,
    };
    let authority = McpTokenAuthority::new().expect("authority");
    let minted = authority.mint_agent_token(&fx.daemon, spec).await;
    let lead = Actor::agent(
        minted.expect("mint").token_id,
        seeded::AGENT_LOCATION_STREAM,
        "lead",
        seeded::MISSION_LIVE,
        1,
        pin,
    );
    let mut mark = fx.mark(&head, None);
    mark.meta = fx.meta(&lead, P);
    let mut reconcile = fx.reconcile();
    reconcile.meta = fx.meta(&lead, N);
    let calls = async {
        [
            fx.daemon.submit(&lead, mark).await,
            fx.daemon.submit(&lead, reconcile).await,
        ]
    };
    let denied = tokio::time::timeout(Duration::from_secs(20), calls).await;
    for denied in denied.expect("denied without waiting for git") {
        let status = denied.expect_err("outside the subtree");
        assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status}");
        assert!(status.message().contains("own subtree"), "{status}");
    }
}

#[tokio::test]
async fn facts_read_through_another_binding_or_locator_are_not_used() {
    let fx = Fixture::new().await;
    let lane = fx.repo.worktree("lane-n");
    let head = fx.repo.commit(&lane, &[("n.txt", "n\n")]);
    fx.speculate(&fx.repo.tip("main"), "lane-n").await;

    let tip = read_tip(&fx.daemon, N).await;
    let TipAdmission::Tip { tip: read, .. } = &tip else {
        panic!("unresolved: {tip:?}");
    };
    assert_eq!(read, &head);
    let request = fx.reconcile();
    let (stale_tip, stale_request) = (tip.clone(), request.clone());
    let conflict = fx
        .run(move |tx| {
            let mut node = live_node(tx, N)?;
            node.worktree_ref = Some(tx.make_ref("worktree", "/elsewhere", 0));
            tx.put(node.clone());
            let refused = decide_reconcile(tx, &stale_request, stale_tip);
            node.worktree_ref = None;
            tx.put(node);
            Ok(refused.expect_err("another locator").code())
        })
        .await;
    assert_eq!(conflict, Some(v1::IssueCode::RevisionConflict));

    let mark = fx.mark(&head, Some("lane-n"));
    let admission = admit_code_ready(&fx.daemon, &mark).await;
    let other = Repo::new();
    fx.bind(other.main()).await;
    let codes = fx
        .run(move |tx| {
            let marked = decide_code_ready(tx, &mark, admission).expect_err("rebound");
            let reconciled = decide_reconcile(tx, &request, tip).expect_err("rebound");
            Ok([marked.code(), reconciled.code()])
        })
        .await;
    assert_eq!(codes, [Some(v1::IssueCode::RevisionConflict); 2]);
}

#[tokio::test]
async fn a_failed_read_names_what_it_tried_and_conflicts_once_that_changed() {
    let fx = Fixture::new().await;
    fx.speculate(&fx.repo.tip("main"), "gone").await;
    let failed = read_tip(&fx.daemon, N).await;
    let TipAdmission::Unresolved { repo, locator, .. } = &failed else {
        panic!("the branch does not exist: {failed:?}");
    };
    assert_eq!(repo.as_ref().expect("repo").repo_root, fx.repo.main());
    assert_eq!(locator, &Some(Locator::Branch("gone".to_owned())));

    let other = Repo::new();
    let request = fx.reconcile();
    let (again, retried) = (request.clone(), failed.clone());
    let accepted = fx
        .run(move |tx| decide_reconcile(tx, &again, retried).map(|_| ()))
        .await;
    assert_eq!(accepted, (), "an unread tip still queues a run");
    fx.bind(other.main()).await;
    let conflict = fx
        .run(move |tx| {
            let refused = decide_reconcile(tx, &request, failed);
            Ok(refused.expect_err("rebound").code())
        })
        .await;
    assert_eq!(conflict, Some(v1::IssueCode::RevisionConflict));
}

#[tokio::test]
async fn reconcile_completes_at_once_for_a_lane_that_owes_nothing() {
    let fx = Fixture::new().await;
    let receipt = fx.submit(fx.reconcile()).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    assert_eq!(receipt.result.expect("result").kind, "plan_nodes");
    let mark_done = v1::MarkDoneRequest {
        meta: fx.meta(&Actor::owner(), N),
        attestation: None,
    };
    let admitted = admit_mark_done(&fx.daemon, &Actor::owner(), &mark_done).await;
    assert_eq!(admitted, TipAdmission::NotNeeded);
}

#[tokio::test]
async fn the_explicit_intent_carries_the_tip_this_call_read() {
    let fx = Fixture::new().await;
    let lane = fx.repo.worktree("lane-n");
    let head = fx.repo.commit(&lane, &[("n.txt", "n\n")]);
    fx.speculate(&fx.repo.tip("main"), "lane-n").await;

    let request = fx.reconcile();
    let receipt = fx.submit(request.clone()).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted, "{receipt:?}");
    let result = receipt.result.clone().expect("result");
    assert_eq!(result.kind, RECONCILE_RESULT);

    fx.repo.commit(&lane, &[("n.txt", "n2\n")]);
    assert_eq!(
        fx.submit(request).await,
        receipt,
        "a replay enqueues nothing"
    );
    let rows = fx
        .run(|tx| {
            let sql = "SELECT intent_key, payload FROM outbox WHERE kind = ?1";
            let mut rows = tx.sql().prepare(sql).expect("prepare");
            let rows = rows.query_map([super::super::RECONCILE_KIND], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            });
            Ok(rows
                .expect("query")
                .collect::<Result<Vec<_>, _>>()
                .expect("rows"))
        })
        .await;
    let [(key, payload)] = rows.as_slice() else {
        panic!("expected one intent, found {}", rows.len());
    };
    assert_eq!(key, &result.id);
    let intent: Intent = serde_json::from_slice(payload).expect("intent");
    let expected = ExplicitRequest {
        tip: Some(head),
        bumps: BTreeMap::new(),
    };
    assert_eq!(intent.explicit, Some(expected));
}

/// Earlier releases digested a hand-written type; a retry across the upgrade must still find its receipt.
#[test]
fn the_reconcile_request_keeps_its_ledger_identity() {
    #[derive(Clone, PartialEq, prost::Message)]
    struct Earlier {
        #[prost(message, optional, tag = "1")]
        meta: Option<v1::CommandMeta>,
    }
    let meta = Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        device_id: "desktop-local".into(),
        target: Some(v1::Target {
            node_id: Some(N.into()),
            ..Default::default()
        }),
        expected_revision: 3,
    });
    let earlier = prost::Message::encode_to_vec(&Earlier { meta: meta.clone() });
    let request = v1::ReconcileUpstreamRequest { meta };
    assert_eq!(request.idempotency_bytes(), earlier);
    assert_eq!(
        <v1::ReconcileUpstreamRequest as Command>::METHOD,
        "ReconcileUpstreamRequest"
    );
}
