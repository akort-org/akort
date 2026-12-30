use super::super::git::test_support::Repo;
use super::super::{Intent, UnlockOn};
use super::test_support::{Fixture, N, P};
use super::*;
use crate::fixture::ids::MISSION_LIVE;
use crate::plan_engine::pipelining::test_support::put_edge_policy;
use crate::plan_engine::{add_edge, node_launchable};
use crate::state::ref_id;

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

/// `P` lands by PR, has `pr-1` and `pr-2` on branch `lane-p`, and unlocks `N` when it is code-ready.
/// Returns a commit two other branches are at, and the tip of `lane-p`.
async fn pr_lane(fx: &Fixture) -> (String, String) {
    let lane = fx.repo.worktree("lane-p");
    let old = fx.repo.tip("main");
    let head = fx.repo.commit(&lane, &[("p.txt", "p\n")]);
    fx.repo.worktree("twin");
    fx.run(|tx| {
        let mut node = live_node(tx, P)?;
        node.requires_pr = Some(true);
        tx.put(node);
        for id in ["pr-1", "pr-2"] {
            tx.put(v1::PullRequest {
                r#ref: Some(tx.make_ref("prs", id, 1)),
                lane_id: P.into(),
                branch: "lane-p".into(),
                ..Default::default()
            });
        }
        let edge = add_edge(tx, P, N, "")?;
        put_edge_policy(tx, &ref_id(&edge.r#ref), UnlockOn::CodeReady)
    })
    .await;
    set_order(fx, &["pr-1", "pr-2"]).await;
    (old, head)
}

/// An empty `order` removes the record.
async fn set_order(fx: &Fixture, order: &[&str]) {
    let order: Vec<String> = order.iter().map(|id| (*id).to_owned()).collect();
    fx.run(move |tx| {
        let orders = &mut tx.internal().lane_pr_order;
        if order.is_empty() {
            orders.remove(P);
        } else {
            orders.insert(P.into(), order);
        }
        Ok(())
    })
    .await;
}

fn downstream_open(fx: &Fixture) -> bool {
    fx.daemon.read(|state| {
        let node = state.get::<v1::PlanNode>(N).expect("node");
        node_launchable(state, MISSION_LIVE, node)
    })
}

#[tokio::test]
async fn a_lane_with_a_corrupt_pr_order_is_never_marked() {
    let fx = Fixture::new().await;
    let (old, head) = pr_lane(&fx).await;
    let before = fx.revision(P);
    let gate = v1::IssueCode::GateBlocked;
    let moved = fx.submit(fx.mark(&old, None)).await;
    assert_eq!(refused(&moved), (gate, BRANCH_MOVED.to_owned()));

    let orders: [&[&str]; 4] = [&[], &["pr-1"], &["pr-1", "pr-1"], &["pr-1", "pr-3"]];
    for order in orders {
        set_order(&fx, order).await;
        for (sha, branch) in [(&old, None), (&head, None), (&head, Some("lane-p"))] {
            let receipt = fx.submit(fx.mark(sha, branch)).await;
            let corrupt = (gate, PR_ORDER_CORRUPT.to_owned());
            assert_eq!(refused(&receipt), corrupt, "{order:?} {branch:?}");
        }
        assert_eq!((fx.stored(), fx.revision(P)), (None, before), "{order:?}");
        assert!(!downstream_open(&fx), "{order:?}");
    }

    set_order(&fx, &["pr-1", "pr-2"]).await;
    let receipt = fx.submit(fx.mark(&head, None)).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    assert!(downstream_open(&fx), "a good order opens the edge");
}

#[tokio::test]
async fn a_pr_order_corrupt_on_either_side_of_admission_refuses_the_mark() {
    let fx = Fixture::new().await;
    let (_, head) = pr_lane(&fx).await;
    let before = fx.revision(P);
    let good: &[&str] = &["pr-1", "pr-2"];
    let corrupt: &[&str] = &["pr-1"];
    for (admitted, written) in [(good, corrupt), (corrupt, good)] {
        set_order(&fx, admitted).await;
        let mark = fx.mark(&head, Some("lane-p"));
        let admission = admit_code_ready(&fx.daemon, &mark).await;
        assert_eq!(admission.branch.is_ok(), admitted == good);
        set_order(&fx, written).await;
        let decided = fx
            .daemon
            .host(move |tx| decide_code_ready(tx, &mark, admission).map(drop));
        let refused = decided.await.expect("host").expect_err("corrupt order");
        let kind = refused.issue().blockers.as_ref().map(|b| b.kind.as_str());
        assert_eq!(kind, Some(PR_ORDER_CORRUPT), "{admitted:?}");
        assert_eq!(
            (fx.stored(), fx.revision(P)),
            (None, before),
            "{admitted:?}"
        );
        assert!(!downstream_open(&fx), "{admitted:?}");
    }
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
