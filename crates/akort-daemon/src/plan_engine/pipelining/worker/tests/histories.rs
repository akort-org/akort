//! Upstream histories without a computed baseline, each followed through its way out to a finished lane.

use akort_proto::v1::IssueCode;

use super::super::super::gate;
use super::*;
use crate::daemon::Actor;
use crate::plan_engine::review_gates;
use crate::plan_engine::verify::{self, AttemptOutcome, VerifyConfig};
use crate::state::DaemonState;

const Q: &str = "q";

fn meta(daemon: &AkortDaemon) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        target: Some(v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            node_id: Some(N.to_owned()),
            ..Default::default()
        }),
        expected_revision: daemon
            .read(|s| s.get::<v1::PlanNode>(N).map_or(0, |node| node.revision)),
        device_id: Actor::owner().device,
    })
}

fn code(receipt: &v1::Receipt) -> Option<IssueCode> {
    let code = receipt.issue.as_ref()?.code.expect("an issue has a code");
    Some(IssueCode::try_from(code).expect("known code"))
}

impl Lane {
    /// Adds the speculative upstream `q`.
    async fn also(&self, base_sha: &str, final_sha: Option<&str>) {
        let dep = dep(base_sha, final_sha);
        let done = final_sha.is_some();
        self.tx(move |tx| {
            node(tx, Q)?;
            tx.internal().nodes.modify(Q, |meta| meta.done = done);
            store::put_upstream(tx, N, Q, Upstream::Speculative(dep))
        })
        .await;
    }

    /// Replaces what `p` was marked and finished at.
    async fn history(&mut self, base_sha: &str, final_sha: &str) {
        (self.c1, self.f1) = (base_sha.to_owned(), final_sha.to_owned());
        let dep = dep(base_sha, Some(final_sha));
        self.tx(move |tx| store::put_upstream(tx, N, P, Upstream::Speculative(dep)))
            .await;
    }

    /// Grants the lane `paths`, needs no PR of it, and asks for a verification of its tip.
    async fn ask_verify(&self, baseline: Option<&str>, paths: &[&str]) -> Option<IssueCode> {
        let paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        self.tx(move |tx| {
            let mut own = live_node(tx, N)?;
            own.requires_pr = Some(false);
            tx.put(own);
            for path in paths {
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &format!("repo:{path}"), 1)),
                    repo_id: "repo".to_owned(),
                    canonical_path: path,
                    holder_lane_id: N.to_owned(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await;
        let request = v1::PlanVerifyLaneRequest {
            meta: meta(&self.daemon),
            baseline_ref: baseline.map(|id| v1::Ref {
                kind: "refs".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            }),
            head_sha: self.repo.tip(N),
        };
        let receipt = self.daemon.submit(&Actor::owner(), request).await;
        code(&receipt.expect("submit"))
    }

    /// Runs the one queued verification attempt.
    async fn verified(&self) -> AttemptOutcome {
        let config = VerifyConfig::default();
        let attempt = verify::run_one(&self.daemon, &config, verify::StopAt::Settled);
        within(attempt).await.expect("run").expect("an attempt")
    }

    /// Verifies the settled tip against `baseline`, approves it and finishes the lane.
    async fn finish(&self, baseline: &str, paths: &[&str]) {
        assert_eq!(self.ask_verify(Some(baseline), paths).await, None);
        let outcome = self.verified().await;
        assert!(outcome.passed, "{:?}", outcome.reason);
        self.drain().await;
        let request = v1::ReviewSubmitRequest {
            meta: meta(&self.daemon),
            reviewed_sha: self.clean_tip(),
            review_slot_id: "slot".to_owned(),
            review_generation: self.node().review_generation,
            verdict: Some(v1::ReviewVerdict {
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            }),
            ..Default::default()
        };
        let receipt = self.daemon.submit(&Actor::owner(), request).await;
        assert_eq!(code(&receipt.expect("submit")), None);
        let blockers = self
            .tx(|tx| {
                Ok(review_gates::mark_done_blockers(
                    tx.state(),
                    tx.sql(),
                    tx.env,
                    N,
                ))
            })
            .await;
        assert_eq!(blockers.expect("blockers"), []);
        let request = v1::MarkDoneRequest {
            meta: meta(&self.daemon),
            ..Default::default()
        };
        let receipt = self.daemon.submit(&Actor::owner(), request).await;
        assert_eq!(code(&receipt.expect("submit")), None);
        assert!(self.daemon.read(|s| s.internal.nodes[N].done));
    }

    async fn change_owner(&self, to: &str) {
        let request = v1::EditNodeRequest {
            meta: meta(&self.daemon),
            patch_ref: Some(v1::Ref {
                kind: "owner".to_owned(),
                id: to.to_owned(),
                ..Default::default()
            }),
        };
        let receipt = self.daemon.submit(&Actor::owner(), request).await;
        assert_eq!(code(&receipt.expect("submit")), None);
    }

    fn assert_refused_with(&self, id: &str, parts: &[&str]) {
        let ReconcileState::NeedsReconcile(record) = self.dep(id).state else {
            panic!("{id} is not refused: {:?}", self.dep(id).state);
        };
        assert_eq!(record.reason, ReconcileReason::NoSafeBase, "{record:?}");
        for part in parts {
            assert!(record.detail.contains(part), "{part}: {}", record.detail);
        }
    }

    /// Settled on its own checkout without any stored baseline.
    fn assert_settled_without_baseline(&self, ids: &[&str]) {
        let tip = self.clean_tip();
        for id in ids {
            assert!(self.dep(id).state.settled(), "{id}: {:?}", self.dep(id));
            assert_eq!(self.dep(id).proof.expect("proof").tip, tip);
        }
        assert_eq!((self.baseline(), self.launch_baseline()), (None, None));
    }

    fn launch_baseline(&self) -> Option<String> {
        let read = |s: &DaemonState| s.internal.pipelining.launch_baseline(N).map(str::to_owned);
        self.daemon.read(read)
    }
}

/// `p` finishes at the commit before its mark, which added `p.txt`.
async fn rewound() -> Lane {
    let mut lane = Lane::with(&[("n.txt", "n\n")], &[]).await;
    let (c1, f1) = (lane.c1.clone(), lane.repo.tip("main"));
    lane.history(&c1, &f1).await;
    lane
}

async fn rebase_away(lane: &Lane) {
    lane.git(&["rebase", "-q", "--onto", &lane.f1, &lane.c1]);
    lane.ask(None).await;
    lane.drain().await;
}

#[tokio::test]
async fn a_rewound_upstream_settles_only_after_the_rebase() {
    let lane = rewound().await;
    let rebase = format!("git rebase --onto {} {}", lane.f1, lane.c1);
    for merged in [false, true] {
        if merged {
            // The merge that helps everywhere else changes nothing here.
            lane.git(&["merge", "-q", "--no-edit", &lane.f1]);
        }
        lane.ask(None).await;
        lane.drain().await;
        lane.assert_refused_with(P, &[&rebase]);
        assert_eq!(lane.clean_tip(), lane.c2);
        assert_eq!(lane.baseline(), None);
        assert_eq!(lane.launch_baseline(), Some(lane.c1.clone()));
    }

    rebase_away(&lane).await;
    lane.assert_settled_without_baseline(&[P]);
    assert!(!lane.tree.join("p.txt").exists(), "withdrawn upstream file");
    let omitted = lane.ask_verify(None, &["n.txt"]).await;
    assert_eq!(omitted, Some(IssueCode::InvalidArgument));
    lane.finish(&lane.f1, &["n.txt"]).await;
}

#[tokio::test]
async fn a_bump_seen_before_the_rebase_can_still_be_acknowledged() {
    let lane = rewound().await;
    let mut row = lane.dep(P);
    row.consumed_contracts = BTreeMap::from([("api".to_owned(), 1)]);
    lane.tx(move |tx| {
        store::put_upstream(tx, N, P, Upstream::Speculative(row))?;
        bumps::publish(tx, 2);
        Ok(())
    })
    .await;
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.dep(P).bump.expect("seen").observed_tip, lane.c2);

    rebase_away(&lane).await;
    let rebased = lane.clean_tip();
    assert_eq!(lane.dep(P).bump.expect("seen").observed_tip, rebased);
    let adapted = lane.repo.commit(&lane.tree, &[]);
    lane.ask(bumps::request(&adapted, bumps::bump(1, 2))).await;
    lane.drain().await;
    assert_eq!(lane.dep(P).consumed_contracts["api"], 2);
    lane.assert_settled_without_baseline(&[P]);
}

#[tokio::test]
async fn an_adopted_lane_with_a_rewound_upstream_leaves_its_adoption_first() {
    let lane = rewound().await;
    lane.also(&lane.repo.tip("main"), None).await;
    let c2 = lane.c2.clone();
    lane.tx(move |tx| adopt(tx, &c2)).await;
    rebase_away(&lane).await;
    let way_out = ["edit_node", "owner", "reconcile_upstream", "baseline_ref"];
    lane.assert_refused_with(P, &way_out);
    lane.assert_refused_with(P, &[&lane.f1]);
    assert_eq!(lane.baseline(), None);

    lane.change_owner("someone-else").await;
    lane.change_owner(ADOPTER).await;
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_settled_without_baseline(&[P]);
    let omitted = lane.ask_verify(None, &["n.txt"]).await;
    assert_eq!(omitted, Some(IssueCode::InvalidArgument));
    assert_eq!(lane.ask_verify(Some(&lane.f1), &[]).await, None);
    assert!(lane.verified().await.passed);
}

/// `q` was built on `p`'s mark and finished after merging `p`'s final, so it shares two bases with the lane.
async fn diamond() -> (Lane, String) {
    let lane = Lane::with(&[("q.txt", "q\n")], &[("p.txt", "final\n")]).await;
    let q1 = lane.c2.clone();
    let q = lane.repo.dir().join("wt q");
    let shown = q.to_str().expect("utf8").to_owned();
    lane.repo.git(
        lane.repo.main(),
        &["worktree", "add", "-q", "-b", Q, &shown, &q1],
    );
    lane.repo.commit(&lane.tree, &[("n.txt", "n\n")]);
    lane.also(&q1, None).await;
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_settled_at(&lane.clean_tip());
    assert!(lane.baseline().is_some(), "one upstream is absorbed");

    lane.repo.git(&q, &["merge", "-q", "--no-edit", &lane.f1]);
    let qf = lane.repo.commit(&q, &[("q.txt", "q2\n")]);
    let row = dep(&q1, Some(&qf));
    lane.tx(move |tx| store::put_upstream(tx, N, Q, Upstream::Speculative(row)))
        .await;
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_refused_with(Q, &[&format!("git merge {qf}")]);
    (lane, qf)
}

#[tokio::test]
async fn a_diamond_lands_after_a_manual_merge_with_a_named_baseline() {
    let (mut lane, qf) = diamond().await;
    lane.git(&["merge", "-q", "--no-edit", &qf]);
    lane.ask(None).await;
    lane.drain().await;
    lane.restart();
    // The baseline that held only `p`'s change is gone, so nothing can fall back to it.
    lane.assert_settled_without_baseline(&[P, Q]);
    let omitted = lane.ask_verify(None, &["n.txt"]).await;
    assert_eq!(omitted, Some(IssueCode::InvalidArgument));
    lane.finish(&qf, &[]).await;
}

#[tokio::test]
async fn an_adopted_diamond_is_blocked_until_the_adoption_ends() {
    let (lane, qf) = diamond().await;
    let c2 = lane.c2.clone();
    lane.tx(move |tx| adopt(tx, &c2)).await;
    let enforced = lane.baseline();
    lane.git(&["merge", "-q", "--no-edit", &qf]);
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_refused_with(Q, &["edit_node", "owner", "reconcile_upstream"]);
    assert_eq!(lane.baseline(), enforced, "still enforced");

    lane.change_owner("someone-else").await;
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_settled_without_baseline(&[P, Q]);
    let omitted = lane.ask_verify(None, &["n.txt"]).await;
    assert_eq!(omitted, Some(IssueCode::InvalidArgument));
    lane.finish(&qf, &[]).await;
}

#[tokio::test]
async fn a_file_and_a_directory_of_one_name_leave_no_generated_path_behind() {
    let lane = Lane::with(&[("n.txt", "n\n")], &[("entry", "file\n")]).await;
    let q = lane.repo.worktree_at(Q, &lane.c1);
    let qf = lane.repo.commit(&q, &[("entry/child", "child\n")]);
    lane.also(&lane.c1, Some(&qf)).await;
    // The lane keeps the directory.
    lane.git(&["merge", "-q", "-s", "ours", "--no-edit", &lane.f1]);
    lane.git(&["merge", "-q", "--no-edit", &qf]);
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_settled_without_baseline(&[P, Q]);
    let grants = ["n.txt", "entry", "entry/child"];
    let omitted = lane.ask_verify(None, &grants).await;
    assert_eq!(omitted, Some(IssueCode::InvalidArgument));
    lane.finish(&qf, &[]).await;
}

/// Commits files the lane holds no grant for, exactly as C1 had them, and is verified without naming a baseline.
async fn verified_against_c1(lane: &Lane, restored: &[(&str, &str)]) {
    let head = lane.repo.commit(&lane.tree, restored);
    assert_eq!(lane.ask_verify(None, &["n.txt"]).await, None);
    let outcome = lane.verified().await;
    assert!(outcome.passed, "{:?}", outcome.reason);
    assert_eq!(lane.attested(), Some(head));
}

#[tokio::test]
async fn evidence_against_a_withdrawn_mark_does_not_survive_the_settle() {
    let lane = rewound().await;
    lane.git(&["rebase", "-q", "--onto", &lane.f1, &lane.c1]);
    let restored = [("p.txt", "p\n"), (".gitignore", "*.log\n")];
    verified_against_c1(&lane, &restored).await;
    lane.drain().await;
    lane.assert_settled_without_baseline(&[P]);
    assert_eq!(lane.attested(), None, "C1 hides the restored files");
    let blocked = lane.daemon.read(|s| gate::blockers(s, "env", N));
    let reasons: Vec<&str> = blocked.iter().map(|b| b.reason_code.as_str()).collect();
    assert!(reasons.contains(&"verification_missing"), "{reasons:?}");

    assert_eq!(lane.ask_verify(Some(&lane.f1), &[]).await, None);
    let reason = lane.verified().await.reason.expect("refused");
    assert!(reason.starts_with("OUT_OF_SCOPE:"), "{reason}");
}

#[tokio::test]
async fn an_attempt_claimed_before_the_settle_cannot_bring_its_evidence_back() {
    let lane = rewound().await;
    lane.git(&["rebase", "-q", "--onto", &lane.f1, &lane.c1]);
    let restored = [("p.txt", "p\n"), (".gitignore", "*.log\n")];
    lane.repo.commit(&lane.tree, &restored);
    assert_eq!(lane.ask_verify(None, &["n.txt"]).await, None);
    let config = VerifyConfig::default();
    let claimed = verify::run_one(&lane.daemon, &config, verify::StopAt::ManifestDurable);
    let passed = within(claimed).await.expect("run").expect("an attempt");
    assert!(passed.passed, "{:?}", passed.reason);
    lane.tx(|tx| {
        hooks::enqueue(tx, N, None);
        Ok(())
    })
    .await;
    lane.drain().await;
    lane.assert_settled_without_baseline(&[P]);

    let late = verify::sweep_orphans(&lane.daemon, &config, lane.daemon.now());
    within(late)
        .await
        .expect("the claimed attempt settles late");
    assert_eq!(lane.attested(), None);
}

#[tokio::test]
async fn evidence_against_c1_does_not_survive_an_upstream_merged_by_hand() {
    let lane = Lane::disjoint().await;
    lane.git(&["merge", "-q", "--no-edit", &lane.f1]);
    // Undoes upstream's change, which only a baseline at F1 shows.
    verified_against_c1(&lane, &[("p.txt", "p\n")]).await;
    lane.drain().await;
    let tip = lane.clean_tip();
    lane.assert_settled_at(&tip);
    assert_eq!(lane.baseline().map(|b| b.sha), Some(lane.f1.clone()));
    assert_eq!(lane.attested(), None);
    assert_eq!(lane.ask_verify(None, &[]).await, None);
    let reason = lane.verified().await.reason;
    assert_eq!(reason.as_deref(), Some("OUT_OF_SCOPE:p.txt"));
}

#[tokio::test]
async fn one_verification_after_the_settle_is_enough() {
    let lane = rewound().await;
    rebase_away(&lane).await;
    lane.assert_settled_without_baseline(&[P]);
    for text in ["one more\n", "and another\n"] {
        let head = lane.repo.commit(&lane.tree, &[("n.txt", text)]);
        assert_eq!(lane.ask_verify(Some(&lane.f1), &["n.txt"]).await, None);
        assert!(lane.verified().await.passed);
        lane.drain().await;
        lane.assert_settled_without_baseline(&[P]);
        assert_eq!(lane.attested(), Some(head), "a new proof retires nothing");
    }
}
