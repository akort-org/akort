use super::*;

#[test]
fn pr_check_id_matches_daemon_and_upsert_bumps_revision_keeping_log() {
    for (pr_id, name) in [("pr-a", "b-ci"), ("pr-a-b", "ci"), ("pr-92", "build")] {
        assert_eq!(
            pr_check_id(pr_id, name),
            akort_daemon_plan_engine::pr_sync::check_id(pr_id, name)
        );
    }
    assert_ne!(pr_check_id("pr-a", "b-ci"), pr_check_id("pr-a-b", "ci"));

    let mut world = World {
        env_id: "env".into(),
        ..Default::default()
    };
    world.add_check("pr-a", "b-ci", "h1", v1::CheckStatus::Failure, "ci.log");
    world.add_check("pr-a-b", "ci", "h1", v1::CheckStatus::Success, "");
    assert_eq!(world.pr_checks.len(), 2);
    let id = pr_check_id("pr-a", "b-ci");
    assert_eq!(ref_rev(&world.pr_checks[&id].r#ref), 1);

    world.add_check("pr-a", "b-ci", "h2", v1::CheckStatus::Success, "");
    let check = &world.pr_checks[&id];
    assert_eq!(
        (
            check.r#ref.as_ref().map(|r| (r.kind.as_str(), r.revision)),
            check.head_sha.as_str(),
            check
                .log_ref
                .as_ref()
                .map(|r| (r.kind.as_str(), r.id.as_str())),
        ),
        (Some((PR_CHECK_KIND, 2)), "h2", Some((LOG_KIND, "ci.log")))
    );
    let settled_at = check.completed_at;
    assert!(settled_at.is_some());
    world.now += chrono::Duration::minutes(1);

    world.add_check("pr-a", "b-ci", "h2", v1::CheckStatus::Success, "");
    assert_eq!(world.pr_checks[&id].completed_at, settled_at);

    for (rev, status) in [
        (4, v1::CheckStatus::Running),
        (5, v1::CheckStatus::Failure),
        (6, v1::CheckStatus::Pending),
    ] {
        world.add_check("pr-a", "b-ci", "h2", status, "");
        let check = &world.pr_checks[&id];
        assert_ne!(check.completed_at, settled_at, "{status:?}");
        assert_eq!(
            (
                ref_rev(&check.r#ref),
                check.completed_at.is_some(),
                check.log_ref.as_ref().map(|r| r.id.as_str()),
            ),
            (rev, status == v1::CheckStatus::Failure, Some("ci.log")),
            "{status:?}"
        );
    }
}

#[test]
fn atlas_seed_keeps_the_running_check_completed_at() {
    use super::super::atlas;
    let mut world = World::default();
    atlas::seed(&mut world);
    let id = pr_check_id(atlas::PR_92, atlas::BEACON_FAILING_CHECK);
    let check = &world.pr_checks[&id];
    assert_eq!(check.status, Some(v1::CheckStatus::Running as i32));
    assert_eq!(check.completed_at, ts(atlas::epoch_time()));
}
