//! Landings of a lane with several PRs and no speculative obligation, through `link_pr` and `land_lane`.

use super::*;

const MERGED: Result<ForgeMergeOutcome, ForgeError> = Ok(ForgeMergeOutcome::Merged);

fn meta(tx: &Tx) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            node_id: Some(LANE.to_owned()),
            ..Default::default()
        }),
        expected_revision: tx.get::<v1::PlanNode>(LANE).unwrap().revision,
        ..Default::default()
    })
}

/// Links PR `number`, green at `head`.
fn link(tx: &mut Tx, number: u64, head: &'static str) {
    let request = v1::LinkPrRequest {
        meta: meta(tx),
        repo_id: SLUG.to_owned(),
        number,
    };
    akort_daemon_plan_engine::pr_links::link_pr(tx, &request).unwrap();
    let id = format!("pr-{SLUG}-{number}");
    update_pr(tx, &id, |pr| {
        pr.head_sha = head.to_owned();
        true
    });
    observe_check(tx, &id, "build", head, CheckStatus::Success).unwrap();
}

fn land(tx: &mut Tx) {
    let request = v1::LandLaneRequest {
        meta: meta(tx),
        head_sha: HEAD.to_owned(),
        ..Default::default()
    };
    crate::plan_engine::land_lane(tx, &request).unwrap();
}

/// The seeded lane, landable at HEAD but without a PR.
fn unlink_all(tx: &mut Tx) {
    clear_lane_blockers(tx);
    tx.remove::<v1::PullRequest>(PR);
    let checks: Vec<String> = tx.rows::<v1::PrCheck>().keys().cloned().collect();
    for id in checks {
        tx.remove::<v1::PrCheck>(&id);
    }
}

/// Drains the forge outbox and returns the numbers it asked the forge to merge.
async fn merged(daemon: &AkortDaemon, vault: &MemoryVault) -> Vec<u64> {
    let forge = Recorder::default();
    forge.merge_answers.lock().unwrap().push(MERGED);
    drain_forge_outbox(daemon, &forge, vault).await.unwrap();
    let merges = forge.merges.lock().unwrap();
    merges.iter().map(|(_, number, _)| *number).collect()
}

#[tokio::test]
async fn a_finished_lane_still_lands_its_first_pr_when_a_later_one_is_linked() {
    let (_s, daemon, vault) = seeded("land-ordinary-late").await;
    edit(&daemon, |tx| {
        unlink_all(tx);
        link(tx, 90, HEAD);
        land(tx);
    })
    .await;
    assert_eq!(merged(&daemon, &vault).await, [90]);
    assert!(daemon.read(|s| s.internal.nodes[LANE].done));

    edit(&daemon, |tx| {
        link(tx, 10, HEAD);
        link(tx, 20, HEAD);
        land(tx);
    })
    .await;
    assert_eq!(merged(&daemon, &vault).await, [10]);
}

/// The landing was accepted for `#20`; `#10` then takes its place as the lane's first PR.
#[tokio::test]
async fn a_landing_never_acts_on_a_pr_its_key_does_not_name() {
    for other_head in [HEAD, "c0ffee9"] {
        let (_s, daemon, vault) = seeded("land-ordinary-other").await;
        edit(&daemon, move |tx| {
            unlink_all(tx);
            link(tx, 20, HEAD);
            land(tx);
            link(tx, 10, other_head);
        })
        .await;
        assert_eq!(merged(&daemon, &vault).await, [0; 0], "{other_head}");
        let (stages, done) = daemon.read(|s| {
            let state = |i| {
                let id = format!("land:{SLUG}:20:{HEAD}:{i}");
                s.get::<v1::LandingStage>(&id).unwrap().state
            };
            ([0, 1, 2].map(state), s.internal.nodes[LANE].done)
        });
        assert_eq!(stages, [Some(FAILED); 3], "{other_head}");
        assert!(!done, "{other_head}");
    }
}
