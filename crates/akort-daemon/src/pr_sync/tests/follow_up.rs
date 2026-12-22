//! A lane whose first PR merged too early lands through a follow-up PR.

use super::*;

/// `(old, next, head of old)`; the numbers come in both orders, and `old` may share its head with `next`.
const PAIRS: [(u64, u64, &str); 4] = [
    (248, 249, HEAD),
    (249, 248, HEAD),
    (248, 249, "c0ffee9"),
    (249, 248, "c0ffee9"),
];

fn pr_id(number: u64) -> String {
    format!("pr-{number}")
}

fn key(number: u64, head: &str) -> String {
    format!("land:{SLUG}:{number}:{head}")
}

fn stage_landing(tx: &mut Tx, number: u64, head: &str) {
    let key = key(number, head);
    let kinds = [
        v1::LandingStageKind::Verify,
        v1::LandingStageKind::Merge,
        v1::LandingStageKind::Cleanup,
    ];
    for (ordinal, kind) in kinds.into_iter().enumerate() {
        tx.put(v1::LandingStage {
            r#ref: Some(tx.make_ref("landing_stages", &format!("{key}:{ordinal}"), 1)),
            lane_id: LANE.to_owned(),
            repo_id: SLUG.to_owned(),
            kind: Some(kind as i32),
            state: Some(P as i32),
            head_sha: head.to_owned(),
            receipt_ref: None,
        });
    }
    tx.enqueue(
        key,
        OUTBOX_KIND_LAND_LANE,
        ("plan_nodes", LANE),
        head.as_bytes().to_vec(),
    );
}

fn check_next(tx: &mut Tx, next: u64, status: CheckStatus) {
    observe_check(tx, &pr_id(next), "build", HEAD, status).unwrap();
}

/// An obliged lane with PR `old` merged at `old_head` and PR `next` open at HEAD, where all its evidence is.
async fn obliged_lane(
    (old, next, old_head): (u64, u64, &'static str),
) -> (Scratch, Arc<AkortDaemon>, Arc<MemoryVault>) {
    let fixture = seeded("land-follow-up").await;
    edit(&fixture.1, move |tx| {
        clear_lane_blockers(tx);
        oblige(tx, HEAD);
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        tx.remove::<v1::PullRequest>(PR);
        let checks: Vec<String> = tx.rows::<v1::PrCheck>().keys().cloned().collect();
        for id in checks {
            tx.remove::<v1::PrCheck>(&id);
        }
        pr.repo_id = SLUG.to_owned();
        for (number, head, queue) in [
            (old, old_head, v1::MergeQueueState::Merged),
            (next, HEAD, v1::MergeQueueState::NotQueued),
        ] {
            pr.r#ref = Some(tx.make_ref("prs", &pr_id(number), 1));
            pr.number = number;
            pr.head_sha = head.to_owned();
            pr.queue_state = Some(queue as i32);
            tx.put(pr.clone());
        }
        check_next(tx, next, CheckStatus::Success);
    })
    .await;
    fixture
}

fn stages(daemon: &AkortDaemon, number: u64, head: &str) -> Vec<Option<i32>> {
    let key = key(number, head);
    daemon.read(move |s| {
        (0..3)
            .map(|i| s.get::<v1::LandingStage>(&format!("{key}:{i}"))?.state)
            .collect()
    })
}

#[tokio::test]
async fn a_superseded_landing_records_its_merge_and_only_the_follow_up_lands_the_lane() {
    for case @ (old, next, old_head) in PAIRS {
        let (_s, daemon, vault) = obliged_lane(case).await;
        edit(&daemon, move |tx| stage_landing(tx, old, old_head)).await;
        let forge = Recorder::default();
        drain(&daemon, &forge, &vault).await;
        let recorded = vec![Some(FAILED), Some(OK), Some(FAILED)];
        assert_eq!(stages(&daemon, old, old_head), recorded, "{case:?}");
        retry_stage(&daemon, format!("{}:2", key(old, old_head))).await;
        drain(&daemon, &forge, &vault).await;
        assert_eq!(stages(&daemon, old, old_head), recorded, "{case:?}");
        assert!(!lane_done(&daemon), "{case:?}");
        assert!(forge.merges.lock().unwrap().is_empty());

        edit(&daemon, move |tx| stage_landing(tx, next, HEAD)).await;
        let merged = Ok(ForgeMergeOutcome::Merged);
        forge.merge_answers.lock().unwrap().push(merged);
        drain(&daemon, &forge, &vault).await;
        let merges = forge.merges.lock().unwrap().clone();
        assert_eq!(merges, [(SLUG.to_owned(), next, HEAD.to_owned())]);
        assert!(lane_done(&daemon), "{case:?}");
        assert_eq!(stages(&daemon, next, HEAD), [Some(OK); 3], "{case:?}");
        assert_eq!(stages(&daemon, old, old_head), recorded, "{case:?}");
        let row = outbox_state(&daemon, &key(next, HEAD)).await;
        assert_eq!(row.as_deref(), Some("done"));
    }
}

#[tokio::test]
async fn a_follow_up_merged_outside_finishes_by_retry_once_its_own_checks_pass() {
    for case @ (_, next, _) in PAIRS {
        let (_s, daemon, vault) = obliged_lane(case).await;
        edit(&daemon, move |tx| {
            check_next(tx, next, CheckStatus::Failure);
            set_queue(tx, &pr_id(next), v1::MergeQueueState::Merged);
            stage_landing(tx, next, HEAD);
        })
        .await;
        let forge = Recorder::default();
        drain(&daemon, &forge, &vault).await;
        let open = [Some(OK), Some(OK), Some(FAILED)];
        assert_eq!(stages(&daemon, next, HEAD), open, "{case:?}");
        assert!(!lane_done(&daemon), "{case:?}");

        edit(&daemon, move |tx| {
            check_next(tx, next, CheckStatus::Success)
        })
        .await;
        retry_stage(&daemon, format!("{}:2", key(next, HEAD))).await;
        drain(&daemon, &forge, &vault).await;
        assert_eq!(stages(&daemon, next, HEAD), [Some(OK); 3], "{case:?}");
        assert!(lane_done(&daemon), "{case:?}");
        assert!(forge.merges.lock().unwrap().is_empty());
    }
}
