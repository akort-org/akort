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
    format!("pr-{SLUG}-{number}")
}

/// Links PR `number` through the production command, then records what the forge says of it.
fn link(tx: &mut Tx, number: u64, head: &str, queue: v1::MergeQueueState) {
    let request = v1::LinkPrRequest {
        meta: lane_meta(0),
        repo_id: SLUG.to_owned(),
        number,
    };
    akort_daemon_plan_engine::pr_links::link_pr(tx, &request).unwrap();
    update_pr(tx, &pr_id(number), |pr| {
        pr.head_sha = head.to_owned();
        pr.queue_state = Some(queue as i32);
        true
    });
}

fn lane_meta(expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            node_id: Some(LANE.to_owned()),
            ..Default::default()
        }),
        expected_revision,
        ..Default::default()
    })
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

fn check(tx: &mut Tx, number: u64, head: &str, status: CheckStatus) {
    observe_check(tx, &pr_id(number), "build", head, status).unwrap();
}

/// The seeded lane, obliged and with its evidence at HEAD, but without a PR.
fn unlinked_lane(tx: &mut Tx) {
    clear_lane_blockers(tx);
    oblige(tx, HEAD);
    tx.remove::<v1::PullRequest>(PR);
    let checks: Vec<String> = tx.rows::<v1::PrCheck>().keys().cloned().collect();
    for id in checks {
        tx.remove::<v1::PrCheck>(&id);
    }
}

/// An obliged lane with PR `old` merged at `old_head` and PR `next` open at HEAD, where all its evidence is.
async fn obliged_lane(
    (old, next, old_head): (u64, u64, &'static str),
) -> (Scratch, Arc<AkortDaemon>, Arc<MemoryVault>) {
    let fixture = seeded("land-follow-up").await;
    edit(&fixture.1, move |tx| {
        unlinked_lane(tx);
        link(tx, old, old_head, v1::MergeQueueState::Merged);
        link(tx, next, HEAD, v1::MergeQueueState::NotQueued);
        check(tx, next, HEAD, CheckStatus::Success);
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
            check(tx, next, HEAD, CheckStatus::Failure);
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
            check(tx, next, HEAD, CheckStatus::Success)
        })
        .await;
        retry_stage(&daemon, format!("{}:2", key(next, HEAD))).await;
        drain(&daemon, &forge, &vault).await;
        assert_eq!(stages(&daemon, next, HEAD), [Some(OK); 3], "{case:?}");
        assert!(lane_done(&daemon), "{case:?}");
        assert!(forge.merges.lock().unwrap().is_empty());
    }
}

async fn mark_done(daemon: &AkortDaemon) -> bool {
    let decided = daemon.host(|tx| {
        let node = tx.get::<v1::PlanNode>(LANE).cloned().unwrap();
        let request = v1::MarkDoneRequest {
            meta: lane_meta(node.revision),
            attestation: None,
        };
        crate::plan_engine::mark_done(tx, &request).map(drop)
    });
    decided.await.unwrap().is_ok()
}

/// `old` merged at HEAD with every kind of evidence but a closed gate; `next` then merged outside akort with a red check.
#[tokio::test]
async fn an_old_landing_never_finishes_the_lane_after_the_follow_up_merged() {
    for (old, next) in [(248, 249), (249, 248)] {
        for next_head in [HEAD, "c0ffee9"] {
            let case = format!("{old} {next} {next_head}");
            let (_s, daemon, vault) = seeded("land-old-retry").await;
            edit(&daemon, move |tx| {
                unlinked_lane(tx);
                link(tx, old, HEAD, v1::MergeQueueState::Merged);
                check(tx, old, HEAD, CheckStatus::Failure);
                stage_landing(tx, old, HEAD);
            })
            .await;
            let forge = Recorder::default();
            drain(&daemon, &forge, &vault).await;
            let merged_only = [Some(OK), Some(OK), Some(FAILED)];
            assert_eq!(stages(&daemon, old, HEAD), merged_only, "{case}");

            edit(&daemon, move |tx| {
                check(tx, old, HEAD, CheckStatus::Success);
                link(tx, next, next_head, v1::MergeQueueState::Merged);
                check(tx, next, next_head, CheckStatus::Failure);
            })
            .await;
            retry_stage(&daemon, format!("{}:2", key(old, HEAD))).await;
            drain(&daemon, &forge, &vault).await;
            assert_eq!(stages(&daemon, old, HEAD), merged_only, "{case}");
            assert!(!mark_done(&daemon).await, "{case}");
            assert!(!lane_done(&daemon), "{case}");

            edit(&daemon, move |tx| {
                check(tx, next, next_head, CheckStatus::Success)
            })
            .await;
            let verified = next_head == HEAD;
            assert_eq!(mark_done(&daemon).await, verified, "{case}");
            assert_eq!(lane_done(&daemon), verified, "{case}");
            assert!(forge.merges.lock().unwrap().is_empty());
        }
    }
}

/// Both PRs are open and `next` is current when the merge of `old` comes through.
#[tokio::test]
async fn an_open_old_pr_is_never_merged_but_a_merge_under_way_is_recorded() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Old {
        Waiting,
        Calling,
        QueuedAtForge,
        /// The merge call failed in a way that leaves open whether the forge performed it.
        Unanswered {
            merged: bool,
        },
    }
    for old in [
        Old::Waiting,
        Old::Calling,
        Old::QueuedAtForge,
        Old::Unanswered { merged: true },
        Old::Unanswered { merged: false },
    ] {
        let (_s, daemon, vault) = seeded("land-old-open").await;
        edit(&daemon, |tx| {
            unlinked_lane(tx);
            link(tx, 248, HEAD, v1::MergeQueueState::NotQueued);
            check(tx, 248, HEAD, CheckStatus::Success);
            stage_landing(tx, 248, HEAD);
        })
        .await;
        let forge = Recorder::default();
        let mut call = None;
        let answer = match old {
            Old::QueuedAtForge => Some(Ok(ForgeMergeOutcome::Queued)),
            Old::Unanswered { .. } => Some(Err(ForgeError::Transient("HTTP 502".into()))),
            Old::Waiting | Old::Calling => None,
        };
        if let Some(answer) = answer {
            forge.merge_answers.lock().unwrap().push(answer);
            drain(&daemon, &forge, &vault).await;
        } else if old == Old::Calling {
            let open = |sql: &rusqlite::Connection| open_forge_rows(sql).map_err(Into::into);
            let row = daemon.query_ledger(open).await.unwrap().remove(0);
            let prepared = daemon.host(move |tx| prepare_landing(tx, &row));
            let Prep::Run(job) = prepared.await.unwrap().unwrap() else {
                panic!("the landing should reach the forge");
            };
            call = Some(job);
        }
        edit(&daemon, |tx| {
            link(tx, 249, "c0ffee9", v1::MergeQueueState::NotQueued)
        })
        .await;
        let sent = forge.merges.lock().unwrap().len();
        let performed = old != Old::Unanswered { merged: false };
        *forge.pull_answer.lock().unwrap() = Some(ForgePr {
            state: if performed {
                ForgePrState::Merged
            } else {
                ForgePrState::Open
            },
            head_sha: HEAD.to_owned(),
            checks: Ok(Vec::new()),
        });
        if let Some(job) = call {
            let merged = Ok(ForgeMergeOutcome::Merged);
            let settled = daemon.host(move |tx| settle_merge(tx, &job, merged));
            assert_eq!(settled.await.unwrap().unwrap(), Step::Failed);
        }
        drain(&daemon, &forge, &vault).await;
        let merged = daemon.read(|s| {
            let pr = s.get::<v1::PullRequest>(&pr_id(248)).unwrap();
            pr.queue_state == Some(v1::MergeQueueState::Merged as i32)
        });
        assert_eq!(merged, performed && old != Old::Waiting, "{old:?}");
        let expected = match old {
            Old::Waiting => [Some(FAILED); 3],
            Old::Unanswered { merged: false } => [Some(OK), Some(FAILED), Some(P as i32)],
            _ => [Some(OK), Some(OK), Some(FAILED)],
        };
        assert_eq!(stages(&daemon, 248, HEAD), expected, "{old:?}");
        assert_eq!(forge.merges.lock().unwrap().len(), sent, "{old:?}");
        assert!(!lane_done(&daemon), "{old:?}");
        let row = outbox_state(&daemon, &key(248, HEAD)).await;
        assert_eq!(row.as_deref(), Some("done"), "{old:?}");
    }
}

/// An ordinary lane: only a removed node, whose gate is empty, loses its landing.
#[tokio::test]
async fn a_landing_of_a_removed_node_is_never_merged() {
    for (removed, done) in [(true, true), (false, true), (false, false)] {
        let (_s, daemon, vault) = seeded("land-removed-node").await;
        stage(&daemon, HEAD, [P, P, P]).await;
        edit(&daemon, move |tx| {
            tx.internal().nodes.modify(LANE, |meta| meta.done = done);
            if removed {
                tx.remove::<v1::PlanNode>(LANE);
                tx.internal().nodes.remove(LANE);
            }
        })
        .await;
        let forge = Recorder::default();
        let merged = Ok(ForgeMergeOutcome::Merged);
        forge.merge_answers.lock().unwrap().push(merged);
        drain(&daemon, &forge, &vault).await;
        let sent = forge.merges.lock().unwrap().len();
        assert_eq!(
            sent,
            usize::from(!removed),
            "removed {removed}, done {done}"
        );
        let expected = if removed { FAILED } else { OK };
        assert_eq!(stage_states(&daemon, HEAD), [Some(expected); 3]);
    }
}

/// `#248` is current when its merge is sent; the order then loses `#249` before the forge's answer is recorded.
#[tokio::test]
async fn a_merge_already_sent_is_recorded_but_never_finishes_a_lane_with_a_corrupt_order() {
    use crate::plan_engine::pipelining::{Upstream, store};
    for obliged in [true, false] {
        for answered in [true, false] {
            let case = format!("obliged {obliged}, answered {answered}");
            let (_s, daemon, vault) = seeded("land-corrupt-order").await;
            edit(&daemon, move |tx| {
                unlinked_lane(tx);
                if !obliged {
                    store::put_upstream(tx, LANE, UPSTREAM, Upstream::AfterDone).unwrap();
                }
                link(tx, 249, "c0ffee9", v1::MergeQueueState::NotQueued);
                link(tx, 248, HEAD, v1::MergeQueueState::NotQueued);
                check(tx, 248, HEAD, CheckStatus::Success);
                stage_landing(tx, 248, HEAD);
            })
            .await;
            let forge = Recorder::default();
            let mut call = None;
            if answered {
                let open = |sql: &rusqlite::Connection| open_forge_rows(sql).map_err(Into::into);
                let row = daemon.query_ledger(open).await.unwrap().remove(0);
                let prepared = daemon.host(move |tx| prepare_landing(tx, &row));
                let Prep::Run(job) = prepared.await.unwrap().unwrap() else {
                    panic!("the landing should reach the forge");
                };
                call = Some(job);
            } else {
                let lost = Err(ForgeError::Transient("HTTP 502".into()));
                forge.merge_answers.lock().unwrap().push(lost);
                drain(&daemon, &forge, &vault).await;
            }
            let sent = forge.merges.lock().unwrap().len();
            edit(&daemon, |tx| {
                let orders = &mut tx.internal().lane_pr_order;
                orders.insert(LANE.to_owned(), vec![pr_id(248)]);
            })
            .await;
            *forge.pull_answer.lock().unwrap() = Some(ForgePr {
                state: ForgePrState::Merged,
                head_sha: HEAD.to_owned(),
                checks: Ok(Vec::new()),
            });
            if let Some(job) = call {
                let merged = Ok(ForgeMergeOutcome::Merged);
                let settled = daemon.host(move |tx| settle_merge(tx, &job, merged));
                assert_eq!(settled.await.unwrap().unwrap(), Step::Failed, "{case}");
            }
            drain(&daemon, &forge, &vault).await;
            let recorded = [Some(OK), Some(OK), Some(FAILED)];
            assert_eq!(stages(&daemon, 248, HEAD), recorded, "{case}");
            retry_stage(&daemon, format!("{}:2", key(248, HEAD))).await;
            drain(&daemon, &forge, &vault).await;
            assert_eq!(stages(&daemon, 248, HEAD), recorded, "{case}");

            let queue = |number| {
                let state = |s: &crate::state::DaemonState| {
                    s.get::<v1::PullRequest>(&pr_id(number))?.queue_state
                };
                daemon.read(state)
            };
            assert_eq!(queue(248), Some(v1::MergeQueueState::Merged as i32));
            assert_eq!(queue(249), Some(v1::MergeQueueState::NotQueued as i32));
            assert_eq!(forge.merges.lock().unwrap().len(), sent, "{case}");
            assert!(!lane_done(&daemon), "{case}");
        }
    }
}
