use super::overview::parse_location;
use super::*;
use gpui::AssetSource;

#[test]
fn prs_icons_exist_in_assets() {
    let assets = akort_ui_kit::assets::AkortAssets;
    for name in [
        "ban",
        "bell",
        "chevron-right",
        "circle-check",
        "circle-x",
        "clock",
        "file-diff",
        "file-plus",
        "flag",
        "flask-conical",
        "git-pull-request",
        "list-checks",
        "loader",
        "message-square",
        "triangle-alert",
        "x",
    ] {
        let path = components::icon_path(name);
        assert!(
            assets.load(&path).unwrap().is_some(),
            "missing prs icon: {path}"
        );
    }
}

#[test]
fn follow_up_kind_labels_are_human_readable() {
    assert_eq!(
        follow_up_kind_label(Some(v1::FollowUpKind::CorrectnessEdge as i32)),
        "Edge case"
    );
    assert_eq!(
        follow_up_kind_label(Some(v1::FollowUpKind::TestGap as i32)),
        "Missing test"
    );
    assert_eq!(
        follow_up_kind_label(Some(v1::FollowUpKind::Invariant as i32)),
        "Invariant"
    );
    assert_eq!(
        follow_up_kind_label(Some(v1::FollowUpKind::Cleanup as i32)),
        "Cleanup"
    );
    assert_eq!(follow_up_kind_label(None), "Follow-up");
}

#[test]
fn resolve_pr_lane_id_binds_to_actual_pr_lane() {
    let snap = akort_client::StoreSnapshot::default();
    let pr_bound = v1::PullRequest {
        lane_id: "node-custom-lane".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        resolve_pr_lane_id(&snap, &pr_bound).as_deref(),
        Some("node-custom-lane")
    );

    let pr_unbound = v1::PullRequest::default();
    assert_eq!(resolve_pr_lane_id(&snap, &pr_unbound), None);
}

#[test]
fn approval_badge_requires_matching_head_sha() {
    let approved = v1::PullRequest {
        head_sha: "abc1234".to_owned(),
        approved_head_sha: Some("abc1234".to_owned()),
        ..Default::default()
    };
    assert!(is_pr_approved_at_head(&approved));

    let stale = v1::PullRequest {
        head_sha: "def5678".to_owned(),
        approved_head_sha: Some("abc1234".to_owned()),
        ..Default::default()
    };
    assert!(!is_pr_approved_at_head(&stale));
    assert_eq!(PR_APPROVED_BADGE_LABEL, "Approved locally");
    assert_eq!(
        pr_approved_tooltip("abc1234"),
        "Approved locally at head abc1234"
    );
}

#[test]
fn land_lane_readiness_requires_affirmative_ready_lane_gate() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let pr = v1::PullRequest {
        lane_id: "node-custom".to_owned(),
        head_sha: "abc1234".to_owned(),
        unresolved_count: 0,
        ..Default::default()
    };

    let absent_gate = akort_client::StoreSnapshot::default();
    let err = land_lane_readiness(&absent_gate, Some(&pr), Some("node-custom"))
        .expect_err("absent lane gate must never be treated as ready");
    assert!(err.contains("not verified"));

    let mut blocked_gates = BTreeMap::new();
    blocked_gates.insert(
        "node-custom".to_owned(),
        v1::LaneGate {
            eligible: false,
            blocker_count: 2,
            head_sha: "abc1234".to_owned(),
            ..Default::default()
        },
    );
    let blocked_snap = akort_client::StoreSnapshot {
        lane_gates: Arc::new(blocked_gates),
        ..Default::default()
    };
    let err = land_lane_readiness(&blocked_snap, Some(&pr), Some("node-custom"))
        .expect_err("ineligible gate must block");
    assert!(err.contains("2 failing gate checks"));

    let mut stale_gates = BTreeMap::new();
    stale_gates.insert(
        "node-custom".to_owned(),
        v1::LaneGate {
            eligible: true,
            blocker_count: 0,
            head_sha: "old9999".to_owned(),
            ..Default::default()
        },
    );
    let stale_snap = akort_client::StoreSnapshot {
        lane_gates: Arc::new(stale_gates),
        ..Default::default()
    };
    let err = land_lane_readiness(&stale_snap, Some(&pr), Some("node-custom"))
        .expect_err("stale gate head must block");
    assert!(err.contains("stale"));

    let mut ready_gates = BTreeMap::new();
    ready_gates.insert(
        "node-custom".to_owned(),
        v1::LaneGate {
            eligible: true,
            blocker_count: 0,
            head_sha: "abc1234".to_owned(),
            ..Default::default()
        },
    );
    let ready_snap = akort_client::StoreSnapshot {
        lane_gates: Arc::new(ready_gates),
        ..Default::default()
    };
    assert_eq!(
        land_lane_readiness(&ready_snap, Some(&pr), Some("node-custom")),
        Ok("abc1234".to_owned())
    );
}

#[test]
fn project_pr_review_narrative_projects_guide_sections_and_red_before_green() {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    let snapshot = akort_client::StoreSnapshot {
        pr_guides: Arc::new(BTreeMap::from([(
            "g1".to_owned(),
            v1::GuideEntry {
                pr_id: "pr-1".to_owned(),
                ordinal: 0,
                title: "Marker".to_owned(),
                summary: "Keeps marker".to_owned(),
                quote: Some(v1::CodeQuote {
                    path: "src/map.rs".to_owned(),
                    start_line: 10,
                    end_line: 12,
                    ..Default::default()
                }),
                red_before_green: Some(v1::RedBeforeGreen {
                    test_command: "cargo test".to_owned(),
                    test_ids: vec!["t1".to_owned()],
                    red_at_sha: "aaa".to_owned(),
                    red_exit_code: 1,
                    green_at_sha: "bbb".to_owned(),
                    green_exit_code: 0,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )])),
        stale_pr_guides: Arc::new(BTreeSet::from(["pr-1".to_owned()])),
        ..Default::default()
    };
    let pr = v1::PullRequest {
        head_sha: "bbb1234".to_owned(),
        ..Default::default()
    };
    let view = project_pr_review_narrative(&snapshot, Some(&pr), "pr-1", None);
    assert!(view.stale);
    assert_eq!(view.sections.len(), 1);
    assert_eq!(
        view.sections[0].quote_location.as_deref(),
        Some("src/map.rs:10-12")
    );
    assert!(view.sections[0].has_witness);
    assert_eq!(view.witnesses.len(), 1);
    assert!(view.witnesses[0].verified);
    assert!(!view.witnesses[0].matches_pr_head);
    assert_eq!(view.witnesses[0].tests_passed, None);

    let short_pr = v1::PullRequest {
        head_sha: "bb".to_owned(),
        ..Default::default()
    };
    let short_view = project_pr_review_narrative(&snapshot, Some(&short_pr), "pr-1", None);
    assert!(!short_view.witnesses[0].matches_pr_head);
}

#[test]
fn project_pr_review_narrative_enriches_matching_attestation() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let witness = v1::RedBeforeGreen {
        test_command: "cargo test".to_owned(),
        test_ids: vec!["t1".to_owned()],
        red_at_sha: "aaa".to_owned(),
        red_exit_code: 1,
        green_at_sha: "bbb".to_owned(),
        green_exit_code: 0,
        ..Default::default()
    };
    let snapshot = akort_client::StoreSnapshot {
        pr_guides: Arc::new(BTreeMap::from([(
            "g1".to_owned(),
            v1::GuideEntry {
                pr_id: "pr-1".to_owned(),
                title: "Marker".to_owned(),
                red_before_green: Some(witness.clone()),
                ..Default::default()
            },
        )])),
        ..Default::default()
    };
    let attestation = v1::LaneAttestation {
        head_sha: "bbb".to_owned(),
        diffstat: "1 file +2 -1".to_owned(),
        tests_passed: 7,
        tests_failed: 1,
        red_before_green: Some(witness.clone()),
        ..Default::default()
    };
    let view = project_pr_review_narrative(&snapshot, None, "pr-1", Some(&attestation));
    assert_eq!(view.witnesses.len(), 1);
    assert_eq!(view.witnesses[0].tests_passed, Some(7));
    assert_eq!(view.witnesses[0].tests_failed, Some(1));

    let snapshot_empty = akort_client::StoreSnapshot::default();
    let view = project_pr_review_narrative(&snapshot_empty, None, "pr-1", Some(&attestation));
    assert_eq!(view.witnesses.len(), 1);
    assert_eq!(view.witnesses[0].tests_passed, Some(7));
}

#[test]
fn resolve_pr_owner_agent_never_falls_back_to_fixture_map_view() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const LEGACY_FIXTURE_AGENT: &str = "agent-map-view";

    let mut agents = BTreeMap::new();
    agents.insert(
        LEGACY_FIXTURE_AGENT.to_owned(),
        v1::Agent {
            title: "Map view".to_owned(),
            ..Default::default()
        },
    );
    agents.insert(
        "agent-live".to_owned(),
        v1::Agent {
            title: "Worker".to_owned(),
            ..Default::default()
        },
    );

    let mut plan_nodes = BTreeMap::new();
    plan_nodes.insert(
        "node-unowned".to_owned(),
        v1::PlanNode {
            owner: String::new(),
            ..Default::default()
        },
    );
    plan_nodes.insert(
        "node-stale-owner".to_owned(),
        v1::PlanNode {
            owner: "agent-missing".to_owned(),
            ..Default::default()
        },
    );
    plan_nodes.insert(
        "node-live-owner".to_owned(),
        v1::PlanNode {
            owner: "agent-live".to_owned(),
            ..Default::default()
        },
    );

    let snap = akort_client::StoreSnapshot {
        agents: Arc::new(agents),
        plan_nodes: Arc::new(plan_nodes),
        ..Default::default()
    };

    assert_eq!(resolve_pr_owner_agent(&snap, None), None);
    assert_eq!(resolve_pr_owner_agent(&snap, Some("node-unknown")), None);
    assert_eq!(resolve_pr_owner_agent(&snap, Some("node-unowned")), None);
    assert_eq!(
        resolve_pr_owner_agent(&snap, Some("node-stale-owner")),
        None
    );
    assert_eq!(
        resolve_pr_owner_agent(&snap, Some("node-live-owner")).as_deref(),
        Some("agent-live")
    );
}

#[test]
fn collection_refresh_is_single_flight_and_coalesces_dirty_updates() {
    let mut cache = CollectionRefreshCache::default();
    assert!(cache.claim("env-1", PrCollectionKind::Checks, "pr-10", "sha1:1:0"));
    assert!(cache.is_loading("env-1", PrCollectionKind::Checks, "pr-10"));
    assert!(
        !cache.claim("env-1", PrCollectionKind::Checks, "pr-10", "sha1:1:0"),
        "second concurrent claim for same fingerprint must be deduplicated"
    );
    assert!(
        !cache.claim("env-1", PrCollectionKind::Checks, "pr-10", "sha2:2:0"),
        "fingerprint change while in flight sets dirty without spawning a second concurrent RPC"
    );
    assert!(
        cache.complete("env-1", PrCollectionKind::Checks, "pr-10", "sha1:1:0", true),
        "completion reports dirty flag so caller runs one coalesced follow-up"
    );
    assert!(cache.claim("env-1", PrCollectionKind::Checks, "pr-10", "sha2:2:0"));
    assert!(!cache.complete("env-1", PrCollectionKind::Checks, "pr-10", "sha2:2:0", true));
    assert!(
        !cache.claim("env-1", PrCollectionKind::Checks, "pr-10", "sha2:2:0"),
        "unchanged fingerprint must not re-fetch on snapshot ticks"
    );
    cache.mark_dirty("env-1", PrCollectionKind::Checks, "pr-10");
    assert!(cache.claim("env-1", PrCollectionKind::Checks, "pr-10", "sha2:2:0"));
}

#[test]
fn should_fetch_pr_guide_and_lane_inspection_do_not_loop_across_revisions() {
    let mut state = PrFetchState::default();
    assert!(state.should_fetch_pr_guide("env-1", "pr-1", "abc1234", false, false));
    assert!(state.claim_pr_guide_fetch("env-1", "pr-1", "abc1234", false));
    assert!(!state.claim_pr_guide_fetch("env-1", "pr-1", "abc1234", false));
    assert!(
        !state.should_fetch_pr_guide("env-1", "pr-1", "abc1234", false, false),
        "repeated render checks at the same head/staleness must not loop"
    );
    assert!(state.should_fetch_pr_guide("env-1", "pr-1", "abc1234", false, true));
    assert!(state.should_fetch_pr_guide("env-1", "pr-1", "deadbeef", false, false));
    assert!(!state.should_fetch_pr_guide("env-1", "pr-1", "deadbeef", true, false));
    assert!(!state.should_fetch_pr_guide("env-1", "", "deadbeef", false, true));
    state.release_pr_guide_fetch("env-1", "pr-1", "abc1234", false);
    assert!(state.should_fetch_pr_guide("env-1", "pr-1", "abc1234", false, false));

    assert!(state.should_fetch_lane_inspection("env-a", "lane-1", "head1", 3, 2));
    assert!(state.claim_lane_inspection_fetch("env-a", "lane-1", "head1", 3, 2));
    assert!(!state.should_fetch_lane_inspection("env-a", "lane-1", "head1", 3, 2));
    assert!(!state.claim_lane_inspection_fetch("env-a", "lane-1", "head1", 3, 2));
    assert!(state.should_fetch_lane_inspection("env-b", "lane-1", "head1", 3, 2));
    assert!(state.should_fetch_lane_inspection("env-a", "lane-1", "head2", 3, 2));
    assert!(state.should_fetch_lane_inspection("env-a", "lane-1", "head1", 4, 2));
    assert!(state.should_fetch_lane_inspection("env-a", "lane-1", "head1", 3, 3));
    state.release_lane_inspection_fetch("env-a", "lane-1", "head1", 3, 2);
    assert!(state.should_fetch_lane_inspection("env-a", "lane-1", "head1", 3, 2));
}

#[test]
fn lane_inspection_cache_is_env_scoped_and_none_clears_some() {
    let mut state = PrFetchState::default();
    let attestation = v1::LaneAttestation {
        head_sha: "head-1".to_owned(),
        tests_passed: 5,
        tests_failed: 0,
        ..Default::default()
    };
    state.record_lane_attestation("env-a", "lane-1", Some(attestation));
    assert!(state.cached_lane_attestation("env-a", "lane-1").is_some());
    assert!(state.cached_lane_attestation("env-b", "lane-1").is_none());
    state.record_lane_attestation("env-a", "lane-1", None);
    assert!(
        state.cached_lane_attestation("env-a", "lane-1").is_none(),
        "newer None attestation must clear a cached Some"
    );
}

#[test]
fn diffstat_checks_threads_and_hunk_diff_parsing_derive_from_live_rows() {
    let f1 = v1::ChangedFile {
        path: "crates/billing/src/ledger.rs".to_owned(),
        additions: 19,
        deletions: 4,
        ..Default::default()
    };
    let f2 = v1::ChangedFile {
        path: "crates/billing/tests/ledger.rs".to_owned(),
        additions: 31,
        deletions: 2,
        ..Default::default()
    };
    let stat = compute_pr_diffstat(&[&f1, &f2]);
    assert_eq!(stat.file_count, 2);
    assert_eq!(stat.additions, 50);
    assert_eq!(stat.deletions, 6);
    assert_eq!(format_pr_diffstat(&stat), "2 files · +50 −6");

    let hunk = v1::Hunk {
        file_id: "file-ledger".to_owned(),
        ordinal: 0,
        old_start: 40,
        old_lines: 3,
        new_start: 40,
        new_lines: 5,
        ..Default::default()
    };
    let patch = "@@ -40,3 +40,5 @@ fn post_entry\n let a = 1;\n-let b = old();\n+let b = checked();\n+let c = b + a;\n return c;\n";
    let lines = parse_hunk_diff_lines(&hunk, patch);
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0].kind, DiffKind::Context);
    assert_eq!(lines[0].new_line, Some(40));
    assert_eq!(lines[1].kind, DiffKind::Removed);
    assert_eq!(lines[1].old_line, Some(41));
    assert_eq!(lines[2].kind, DiffKind::Added);
    assert_eq!(lines[2].new_line, Some(41));
    assert_eq!(lines[3].kind, DiffKind::Added);
    assert_eq!(lines[3].new_line, Some(42));
    assert_eq!(default_hunk_quote_range(&hunk, &lines), (41, 42));
    assert_eq!(
        format_pr_code_quote("crates/billing/src/ledger.rs", 41, 42, "deadbeef").as_deref(),
        Some("[quote crates/billing/src/ledger.rs:41-42 @ deadbeef]")
    );
}

#[test]
fn guide_file_links_split_the_path_from_its_line_range() {
    assert_eq!(
        parse_location("src/map.rs:87-89"),
        ("src/map.rs", Some((87, 89)))
    );
    assert_eq!(
        parse_location("src/map.rs:12"),
        ("src/map.rs", Some((12, 12)))
    );
    assert_eq!(parse_location("src/map.rs"), ("src/map.rs", None));
    assert_eq!(parse_location("odd:name.rs"), ("odd:name.rs", None));
}
