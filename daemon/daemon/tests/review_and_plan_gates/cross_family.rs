#![allow(unused_imports)]

use super::common::*;
use akort_daemon::AkortDaemon;
use akort_daemon::fixture::ids;
use akort_daemon::plan_engine::review_gates;
use akort_daemon::v1;
use akort_daemon::v1::IssueCode;

fn route(harness: &str, model: &str, pool: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: harness.into(),
        model_key: model.into(),
        pool_key: pool.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

fn claude() -> v1::RouteTarget {
    route(
        ids::HARNESS_CLAUDE,
        ids::MODEL_CLAUDE_OPUS,
        ids::POOL_CLAUDE,
    )
}

fn codex() -> v1::RouteTarget {
    route(ids::HARNESS_CODEX, ids::MODEL_GPT5, ids::POOL_CODEX_ATLAS)
}

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    f: impl FnOnce(&mut akort_daemon::storage::Tx) -> R + Send + 'static,
) -> R {
    daemon
        .host(move |tx| Ok(f(tx)))
        .await
        .expect("host")
        .expect("host decide")
}

/// Re-pins `agent` onto `route`, keeping its generation and account.
async fn repin(daemon: &AkortDaemon, agent: &'static str, route: v1::RouteTarget) {
    host(daemon, move |tx| {
        let mut pin = tx.get::<v1::Pin>(agent).cloned().expect("pin");
        pin.route = Some(route);
        tx.put(pin);
    })
    .await;
}

/// A `reviewer`-role policy: `primary` at ordinal 0 and `fallback` at ordinal 1, both quota-triggered.
async fn reviewer_policy(
    daemon: &AkortDaemon,
    primary: v1::RouteTarget,
    fallback: v1::RouteTarget,
) {
    host(daemon, move |tx| {
        let r#ref = Some(tx.make_ref("policies", "policy-reviewers", 1));
        let chain = Some(v1::FallbackChain {
            r#ref: Some(tx.make_ref("fallback_chains", "chain-reviewers", 1)),
            entry_count: 1,
        });
        tx.put(v1::FallbackPolicy {
            r#ref,
            scope: Some(v1::fallback_policy::Scope::RoleKey("reviewer".into())),
            primary: Some(primary),
            chain,
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: true,
                ..Default::default()
            }),
            failback: Some(v1::FailbackPolicy::FailbackManual as i32),
        });
        let r#ref = Some(tx.make_ref("fallback_entries", "chain-reviewers/1", 1));
        tx.put(v1::FallbackEntry {
            r#ref,
            ordinal: 1,
            route: Some(fallback),
            trigger_override: None,
        });
    })
    .await;
}

fn review_spawn(pool_hint: Option<&str>) -> v1::SpawnRequest {
    v1::SpawnRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: rid(),
            target: Some(v1::Target {
                mission_id: Some(ids::MISSION_LIVE.into()),
                ..local()
            }),
            expected_revision: 0,
            device_id: owner().device,
        }),
        parent_id: ids::AGENT_COORDINATOR.into(),
        role_key: "reviewer".into(),
        action: Some(v1::SpawnAction::RequestReview as i32),
        lane_id: ids::NODE_MAP_VIEW.into(),
        head_sha: "sha-1".into(),
        route_ref: pool_hint.map(|pool| v1::Ref {
            kind: "pool".into(),
            id: pool.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn spawn(daemon: &AkortDaemon, request: v1::SpawnRequest) -> v1::Receipt {
    daemon.submit(&owner(), request).await.expect("spawn")
}

fn pinned_harness(daemon: &AkortDaemon, agent: &str) -> Option<String> {
    daemon.read(|s| {
        s.get::<v1::Pin>(agent)
            .and_then(|pin| pin.route.as_ref())
            .map(|route| route.harness_key.clone())
    })
}

fn blocker_kind(receipt: &v1::Receipt) -> Option<String> {
    receipt
        .issue
        .as_ref()
        .and_then(|i| i.blockers.as_ref())
        .map(|b| b.kind.clone())
}

#[tokio::test]
async fn same_family_policy_candidate_is_skipped_for_a_new_reviewer() {
    let dir = TestDir::new("xfam-policy");
    let daemon = open_seeded(&dir, clock());
    // The lane owner (author) runs on codex/openai; the policy's primary is the same family.
    reviewer_policy(&daemon, codex(), claude()).await;
    let spawned = spawn(&daemon, review_spawn(None)).await;
    assert_accepted(&spawned);
    let reviewer = spawned.result.expect("reviewer").id;
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
}

#[tokio::test]
async fn no_cross_family_candidate_is_waiting_on_cross_family_quota() {
    let dir = TestDir::new("xfam-none");
    let daemon = open_seeded(&dir, clock());
    // The author moves onto the coordinator's family, so the inherited parent route is same-family.
    repin(&daemon, ids::AGENT_MAP_VIEW, claude()).await;
    let agents = daemon.read(|s| s.tables.agents.len());
    let blocked = spawn(&daemon, review_spawn(None)).await;
    assert_rejected(&blocked, IssueCode::GateBlocked);
    assert_eq!(
        blocker_kind(&blocked).as_deref(),
        Some(review_gates::WAITING_ON_CROSS_FAMILY_QUOTA)
    );
    assert_eq!(
        daemon.read(|s| s.tables.agents.len()),
        agents,
        "nothing spawned"
    );
}

#[tokio::test]
async fn same_family_warm_reviewer_is_not_reused() {
    let dir = TestDir::new("xfam-warm");
    let daemon = open_seeded(&dir, clock());
    let first = spawn(&daemon, review_spawn(None)).await;
    assert_accepted(&first);
    let warm = first.result.expect("reviewer").id;
    assert_eq!(
        pinned_harness(&daemon, &warm).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
    // The author switches to the warm reviewer's family; round 2 must get a fresh cross-family reviewer.
    repin(&daemon, ids::AGENT_MAP_VIEW, claude()).await;
    let second = spawn(&daemon, review_spawn(Some(ids::POOL_CODEX_ATLAS))).await;
    assert_accepted(&second);
    let fresh = second.result.expect("reviewer").id;
    assert_ne!(fresh, warm);
    assert_eq!(
        pinned_harness(&daemon, &fresh).as_deref(),
        Some(ids::HARNESS_CODEX)
    );
    let (warm_binding, fresh_round) = daemon.read(|s| {
        (
            s.internal.agents[&warm].review_binding.clone(),
            s.internal.agents[&fresh]
                .review_binding
                .as_ref()
                .map(|b| b.round),
        )
    });
    assert!(
        warm_binding.is_none(),
        "the same-family reviewer loses the slot"
    );
    assert_eq!(fresh_round, Some(2));
}

#[tokio::test]
async fn manual_route_switch_rejects_a_same_family_account_for_a_reviewer() {
    let dir = TestDir::new("xfam-switch");
    let daemon = open_seeded(&dir, clock());
    let spawned = spawn(&daemon, review_spawn(None)).await;
    let reviewer = spawned.result.expect("reviewer").id;
    let generation = daemon.read(|s| s.get::<v1::Pin>(&reviewer).map_or(0, |p| p.generation));
    let switch = |target_route: v1::RouteTarget| v1::SetAgentRouteRequest {
        meta: meta(entity(&reviewer), 0),
        agent_id: reviewer.clone(),
        target_route: Some(target_route),
        context_policy: Some(v1::ContextPolicy::Keep as i32),
        apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
        expected_generation: generation,
        target_account_key: None,
    };
    let rejected = daemon
        .submit(&owner(), switch(codex()))
        .await
        .expect("switch");
    assert_rejected(&rejected, IssueCode::GateBlocked);
    assert_eq!(
        blocker_kind(&rejected).as_deref(),
        Some(review_gates::WAITING_ON_CROSS_FAMILY_QUOTA)
    );
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
}

#[tokio::test]
async fn quota_rollover_never_falls_back_onto_the_authors_family() {
    let dir = TestDir::new("xfam-rollover");
    let daemon = open_seeded(&dir, clock());
    reviewer_policy(&daemon, claude(), codex()).await;
    let spawned = spawn(&daemon, review_spawn(None)).await;
    let reviewer = spawned.result.expect("reviewer").id;
    let (generation, account) = daemon.read(|s| {
        let pin = s.get::<v1::Pin>(&reviewer).expect("pin");
        (pin.generation, pin.account_key.clone())
    });
    // No other claude account admits, so Tier 1 has nothing and Tier 2 offers only the same-family codex entry.
    host(&daemon, move |tx| {
        let others: Vec<v1::Account> = tx
            .rows::<v1::Account>()
            .values()
            .filter(|a| a.harness_key == ids::HARNESS_CLAUDE && ref_id(a) != account)
            .cloned()
            .collect();
        for mut other in others {
            other.status = Some(v1::AccountLifecycleStatus::AccountStatusDisabled as i32);
            tx.put(other);
        }
    })
    .await;
    let outcome = daemon
        .report_provider_error(
            &reviewer,
            generation,
            v1::ProviderError {
                class: Some(v1::ErrorClass::MacroQuotaExhausted as i32),
                resets_at: Some(akort_daemon::clock::ts(akort_daemon::fixture::at(13, 0))),
                reason_code: "weekly_cap".into(),
                ..Default::default()
            },
        )
        .await
        .expect("quota report");
    match outcome {
        akort_daemon::scheduler::ErrorOutcome::Applied { pin, .. } => assert!(pin.is_none()),
        akort_daemon::scheduler::ErrorOutcome::Stale => panic!("report applies"),
    }
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
    assert_eq!(
        daemon.read(|s| s.get::<v1::Agent>(&reviewer).and_then(|a| a.state)),
        Some(v1::AgentState::Queued as i32)
    );
}

fn ref_id(account: &v1::Account) -> String {
    account
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default()
}

fn neon() -> v1::RouteTarget {
    route(
        ids::HARNESS_ANTIGRAVITY,
        ids::MODEL_NEON,
        ids::POOL_ANTIGRAVITY,
    )
}

fn waiting_on(rejection: &v1::Receipt, author: &str) {
    assert_rejected(rejection, IssueCode::GateBlocked);
    let blockers = rejection
        .issue
        .as_ref()
        .and_then(|i| i.blockers.as_ref())
        .expect("typed blockers");
    assert_eq!(blockers.kind, review_gates::WAITING_ON_CROSS_FAMILY_QUOTA);
    assert_eq!(blockers.id, author);
}

fn spec_review_spawn(pool_hint: &str) -> v1::SpawnRequest {
    v1::SpawnRequest {
        role_key: "spec_reviewer".into(),
        action: Some(v1::SpawnAction::RequestSpecReview as i32),
        head_sha: String::new(),
        ..review_spawn(Some(pool_hint))
    }
}

#[tokio::test]
async fn ownerless_spec_review_routes_by_the_spawning_parents_family() {
    let dir = TestDir::new("xfam-spec-parent");
    let daemon = open_seeded(&dir, clock());
    host(&daemon, |tx| {
        let mut node = tx
            .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
            .cloned()
            .expect("node");
        node.owner = String::new();
        tx.put(node);
    })
    .await;
    assert_eq!(
        pinned_harness(&daemon, ids::AGENT_COORDINATOR).as_deref(),
        Some(ids::HARNESS_CLAUDE),
        "the spawning parent runs on claude"
    );
    let agents = daemon.read(|s| s.tables.agents.len());
    let same = spawn(&daemon, spec_review_spawn(ids::POOL_CLAUDE)).await;
    waiting_on(&same, ids::AGENT_COORDINATOR);
    assert_eq!(daemon.read(|s| s.tables.agents.len()), agents);
    let other = spawn(&daemon, spec_review_spawn(ids::POOL_CODEX_ATLAS)).await;
    assert_accepted(&other);
    let reviewer = other.result.expect("spec reviewer").id;
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CODEX)
    );
}

#[tokio::test]
async fn pool_hint_branch_skips_a_same_family_hint() {
    let dir = TestDir::new("xfam-pool-hint");
    let daemon = open_seeded(&dir, clock());
    // The lane owner runs on codex: a codex pool hint is the author's family, a claude hint is not.
    let same = spawn(&daemon, review_spawn(Some(ids::POOL_CODEX_ATLAS))).await;
    waiting_on(&same, ids::AGENT_MAP_VIEW);
    let other = spawn(&daemon, review_spawn(Some(ids::POOL_CLAUDE))).await;
    assert_accepted(&other);
    let reviewer = other.result.expect("reviewer").id;
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
}

#[tokio::test]
async fn cross_family_cooldown_rejects_a_fresh_spawn_instead_of_queueing_it() {
    let dir = TestDir::new("xfam-cooldown-spawn");
    let daemon = open_seeded(&dir, clock());
    // The cross-family route (the parent's claude pool) exists, but every account in it is cooling down.
    host(&daemon, |tx| {
        let claude_accounts: Vec<v1::Account> = tx
            .rows::<v1::Account>()
            .values()
            .filter(|a| a.harness_key == ids::HARNESS_CLAUDE)
            .cloned()
            .collect();
        for mut account in claude_accounts {
            account.status = Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32);
            account.resets_at = Some(akort_daemon::clock::ts(akort_daemon::fixture::at(13, 0)));
            tx.put(account);
        }
    })
    .await;
    let agents = daemon.read(|s| s.tables.agents.len());
    let blocked = spawn(&daemon, review_spawn(None)).await;
    waiting_on(&blocked, ids::AGENT_MAP_VIEW);
    assert_eq!(
        daemon.read(|s| s.tables.agents.len()),
        agents,
        "no queued reviewer is left behind"
    );
}

#[tokio::test]
async fn tier1_rollover_skips_a_same_family_account_and_leaves_a_readable_wait() {
    let dir = TestDir::new("xfam-tier1");
    let daemon = open_seeded(&dir, clock());
    let spawned = spawn(&daemon, review_spawn(None)).await;
    let reviewer = spawned.result.expect("reviewer").id;
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
    // The author joins the reviewer's family; the pool still holds another healthy claude account.
    repin(&daemon, ids::AGENT_MAP_VIEW, claude()).await;
    let (generation, account) = daemon.read(|s| {
        let pin = s.get::<v1::Pin>(&reviewer).expect("pin");
        (pin.generation, pin.account_key.clone())
    });
    let outcome = daemon
        .report_provider_error(
            &reviewer,
            generation,
            v1::ProviderError {
                class: Some(v1::ErrorClass::MacroQuotaExhausted as i32),
                resets_at: Some(akort_daemon::clock::ts(akort_daemon::fixture::at(13, 0))),
                reason_code: "weekly_cap".into(),
                ..Default::default()
            },
        )
        .await
        .expect("quota report");
    match outcome {
        akort_daemon::scheduler::ErrorOutcome::Applied { pin, .. } => assert!(pin.is_none()),
        akort_daemon::scheduler::ErrorOutcome::Stale => panic!("report applies"),
    }
    let (pin, agent) = daemon.read(|s| {
        (
            s.get::<v1::Pin>(&reviewer).cloned().expect("pin"),
            s.get::<v1::Agent>(&reviewer).cloned().expect("agent"),
        )
    });
    assert_eq!((pin.generation, pin.account_key), (generation, account));
    assert_eq!(agent.state, Some(v1::AgentState::Queued as i32));
    let wait = agent.overlay.and_then(|o| o.error).expect("wait overlay");
    assert_eq!(
        wait.reason_code,
        review_gates::WAITING_ON_CROSS_FAMILY_QUOTA
    );
    assert_eq!(wait.class, Some(v1::ErrorClass::MacroQuotaExhausted as i32));
}

#[tokio::test]
async fn a_green_report_keeps_the_cross_family_wait_until_a_route_recovers() {
    let dir = TestDir::new("xfam-green-wait");
    let daemon = open_seeded(&dir, clock());
    let spawned = spawn(&daemon, review_spawn(None)).await;
    let reviewer = spawned.result.expect("reviewer").id;
    repin(&daemon, ids::AGENT_MAP_VIEW, claude()).await;
    let (generation, account) = daemon.read(|s| {
        let pin = s.get::<v1::Pin>(&reviewer).expect("pin");
        (pin.generation, pin.account_key.clone())
    });
    daemon
        .report_provider_error(
            &reviewer,
            generation,
            v1::ProviderError {
                class: Some(v1::ErrorClass::MacroQuotaExhausted as i32),
                resets_at: Some(akort_daemon::clock::ts(akort_daemon::fixture::at(13, 0))),
                reason_code: "weekly_cap".into(),
                ..Default::default()
            },
        )
        .await
        .expect("quota report");
    let wait = |daemon: &AkortDaemon| {
        daemon.read(|s| {
            s.get::<v1::Agent>(&reviewer)
                .and_then(|a| a.overlay.clone())
                .and_then(|o| o.error)
                .map(|e| e.reason_code)
        })
    };
    let waiting = Some(review_gates::WAITING_ON_CROSS_FAMILY_QUOTA.to_owned());
    assert_eq!(wait(&daemon), waiting);

    // The account is still cooling down and every reachable route is the author's family: green clears nothing.
    daemon.report_green(&account).await.expect("green");
    assert_eq!(wait(&daemon), waiting, "the wait outlives a green report");

    // The author moves to another family, so the reviewer's own route admits again.
    repin(&daemon, ids::AGENT_MAP_VIEW, codex()).await;
    daemon.report_green(&account).await.expect("green");
    assert_eq!(wait(&daemon), None, "a recovered route clears the wait");
}

#[tokio::test]
async fn failback_will_not_return_a_reviewer_to_a_same_family_primary() {
    let dir = TestDir::new("xfam-failback");
    let daemon = open_seeded(&dir, clock());
    reviewer_policy(&daemon, claude(), neon()).await;
    let spawned = spawn(&daemon, review_spawn(None)).await;
    let reviewer = spawned.result.expect("reviewer").id;
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
    // The reviewer sits on the fallback while its author moves onto the primary's family.
    let on_fallback = reviewer.clone();
    host(&daemon, move |tx| {
        let mut pin = tx.get::<v1::Pin>(&on_fallback).cloned().expect("pin");
        pin.route = Some(neon());
        tx.put(pin);
        tx.internal()
            .agents
            .get_mut(&on_fallback)
            .expect("agent meta")
            .route_ordinal = 1;
    })
    .await;
    repin(&daemon, ids::AGENT_MAP_VIEW, claude()).await;
    end_turn(&daemon, &reviewer).await.expect("settle the turn");
    let generation = daemon.read(|s| s.get::<v1::Pin>(&reviewer).map_or(0, |p| p.generation));
    let rejected = daemon
        .submit(
            &owner(),
            v1::FailbackRequest {
                meta: meta(entity(&reviewer), 0),
                pin_generation: generation,
            },
        )
        .await
        .expect("failback");
    waiting_on(&rejected, ids::AGENT_MAP_VIEW);
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_ANTIGRAVITY)
    );
}

#[tokio::test]
async fn deferred_switch_into_a_same_family_route_settles_with_the_typed_wait() {
    let dir = TestDir::new("xfam-deferred");
    let daemon = open_seeded(&dir, clock());
    let spawned = spawn(&daemon, review_spawn(None)).await;
    let reviewer = spawned.result.expect("reviewer").id;
    let generation = daemon.read(|s| s.get::<v1::Pin>(&reviewer).map_or(0, |p| p.generation));
    // Cross-family when requested: the author runs on codex and the target is neon.
    let queued = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&reviewer), 0),
                agent_id: reviewer.clone(),
                target_route: Some(neon()),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: generation,
                target_account_key: None,
            },
        )
        .await
        .expect("next-turn switch");
    assert_eq!(
        queued.phase,
        Some(v1::ReceiptPhase::Accepted as i32),
        "{queued:?}"
    );
    // By the turn boundary the author has moved onto the target's family.
    repin(&daemon, ids::AGENT_MAP_VIEW, neon()).await;
    let applied = end_turn(&daemon, &reviewer).await.expect("turn boundary");
    assert!(applied.is_none(), "the switch is not applied");
    assert_eq!(
        pinned_harness(&daemon, &reviewer).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
    let settled = match daemon
        .get_receipt(
            &owner(),
            v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: owner().device,
                client_request_id: queued.client_request_id.clone(),
            },
        )
        .await
        .expect("receipt lookup")
        .lookup
    {
        Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
        other => panic!("expected the settled receipt, got {other:?}"),
    };
    waiting_on(&settled, ids::AGENT_MAP_VIEW);
}

#[tokio::test]
async fn resolve_review_binds_structural_revision_and_review_generation() {
    let dir = TestDir::new("xfam-binding");
    let daemon = open_seeded(&dir, clock());
    let spawned = spawn(&daemon, review_spawn(None)).await;
    let reviewer = spawned.result.expect("reviewer").id;
    let (binding, node) = daemon.read(|s| {
        (
            s.internal.agents[&reviewer]
                .review_binding
                .clone()
                .expect("binding"),
            s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                .cloned()
                .expect("node"),
        )
    });
    assert_ne!(
        node.review_generation, 0,
        "fixture must make the copy observable"
    );
    assert_eq!(binding.review_generation, node.review_generation);
    assert_eq!(binding.structural_revision, node.structural_revision);
}

async fn add(daemon: &AkortDaemon, id: &str) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: id.into(),
                kind: Some(v1::PlanNodeKind::Build as i32),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add node");
}

async fn approve(daemon: &AkortDaemon, id: &str) {
    let generation = plan_node(daemon, id).review_generation;
    let receipt = daemon
        .submit(
            &owner(),
            v1::ReviewSubmitRequest {
                meta: meta(node(id), node_revision(daemon, id)),
                reviewed_sha: "abc1234".into(),
                review_slot_id: format!("slot-{id}"),
                review_generation: generation,
                review_round: 0,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::Approve as i32),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("approve");
    assert_accepted(&receipt);
}

async fn grant(daemon: &AkortDaemon, id: &str, path: &str) {
    let version = plan_node(daemon, id).ownership_version;
    let receipt = daemon
        .submit(
            &owner(),
            v1::GrantFilesRequest {
                meta: meta(node(id), 0),
                repo_id: "atlas-app".into(),
                ownership_version: version,
                paths: vec![path.into()],
                batch_ref: None,
            },
        )
        .await
        .expect("grant");
    assert_accepted(&receipt);
}

fn plan_node(daemon: &AkortDaemon, id: &str) -> v1::PlanNode {
    daemon.read(|s| s.get::<v1::PlanNode>(id).cloned().expect("node"))
}

async fn delta(
    daemon: &AkortDaemon,
    id: &str,
    review_generation: u64,
    decision: v1::DeltaDecision,
) -> v1::Receipt {
    let structural_revision = plan_node(daemon, id).structural_revision;
    daemon
        .submit(
            &owner(),
            v1::ReviewDeltaRequest {
                meta: meta(node(id), 0),
                structural_revision,
                review_generation,
                decision: Some(decision as i32),
            },
        )
        .await
        .expect("review delta")
}

fn approved(node: &v1::PlanNode) -> bool {
    node.verdict == Some(v1::Verdict::Approve as i32)
}

#[tokio::test]
async fn review_delta_cas_rejects_a_stale_review_generation() {
    let dir = TestDir::new("delta-cas");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "cas").await;
    approve(&daemon, "cas").await;
    let generation = plan_node(&daemon, "cas").review_generation;
    let stale = delta(&daemon, "cas", generation + 1, v1::DeltaDecision::Approve).await;
    assert_rejected(&stale, IssueCode::RevisionConflict);
    assert!(approved(&plan_node(&daemon, "cas")));
}

#[tokio::test]
async fn review_delta_keeps_approval_for_a_disjoint_ownership_addition() {
    let dir = TestDir::new("delta-disjoint");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "disjoint").await;
    add(&daemon, "neighbour").await;
    grant(&daemon, "neighbour", "src/neighbour").await;
    approve(&daemon, "disjoint").await;
    grant(&daemon, "disjoint", "src/disjoint/new.rs").await;
    let before = plan_node(&daemon, "disjoint");
    assert_accepted(
        &delta(
            &daemon,
            "disjoint",
            before.review_generation,
            v1::DeltaDecision::Approve,
        )
        .await,
    );
    let after = plan_node(&daemon, "disjoint");
    assert!(approved(&after));
    assert_eq!(after.review_generation, before.review_generation);
    let meta = daemon.read(|s| s.internal.nodes["disjoint"].clone());
    assert_eq!(meta.last_approve_generation, Some(before.review_generation));
    assert_eq!(
        meta.approved_ownership_version,
        Some(meta.ownership_version)
    );
}

#[tokio::test]
async fn review_delta_invalidates_an_overlapping_ownership_addition() {
    let dir = TestDir::new("delta-overlap");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "overlap").await;
    add(&daemon, "holder").await;
    grant(&daemon, "holder", "src/shared").await;
    approve(&daemon, "overlap").await;
    let version = plan_node(&daemon, "overlap").ownership_version;
    let overlapping = daemon
        .submit(
            &owner(),
            v1::GrantFilesRequest {
                meta: meta(node("overlap"), 0),
                repo_id: "atlas-app".into(),
                ownership_version: version,
                paths: vec!["src/shared/a.rs".into()],
                batch_ref: None,
            },
        )
        .await
        .expect("overlapping grant");
    assert_rejected(&overlapping, IssueCode::GateBlocked);
    grant(&daemon, "overlap", "src/own/a.rs").await;
    let before = plan_node(&daemon, "overlap");
    assert_accepted(
        &delta(
            &daemon,
            "overlap",
            before.review_generation,
            v1::DeltaDecision::Approve,
        )
        .await,
    );
    let after = plan_node(&daemon, "overlap");
    assert!(
        approved(&after),
        "only the disjoint addition reached the delta"
    );
    assert_eq!(after.review_generation, before.review_generation);
}

#[tokio::test]
async fn review_delta_invalidates_when_an_added_lock_was_released() {
    let dir = TestDir::new("delta-released");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "released").await;
    approve(&daemon, "released").await;
    let version = plan_node(&daemon, "released").ownership_version;
    let granted = daemon
        .submit(
            &owner(),
            v1::GrantFilesRequest {
                meta: meta(node("released"), 0),
                repo_id: "atlas-app".into(),
                ownership_version: version,
                paths: vec!["src/released/a.rs".into()],
                batch_ref: None,
            },
        )
        .await
        .expect("grant");
    assert_accepted(&granted);
    let released = daemon
        .submit(
            &owner(),
            v1::ReleaseFilesRequest {
                meta: meta(node("released"), 0),
                grant_ref: granted.result.clone(),
                repo_id: String::new(),
                ownership_version: 0,
            },
        )
        .await
        .expect("release");
    assert_accepted(&released);
    let before = plan_node(&daemon, "released");
    assert_accepted(
        &delta(
            &daemon,
            "released",
            before.review_generation,
            v1::DeltaDecision::Approve,
        )
        .await,
    );
    let after = plan_node(&daemon, "released");
    assert_eq!(after.verdict, None);
    assert_eq!(after.review_generation, before.review_generation + 1);
}

#[tokio::test]
async fn review_delta_reject_requires_re_review() {
    let dir = TestDir::new("delta-reject");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "rejected").await;
    approve(&daemon, "rejected").await;
    let before = plan_node(&daemon, "rejected");
    assert_accepted(
        &delta(
            &daemon,
            "rejected",
            before.review_generation,
            v1::DeltaDecision::Reject,
        )
        .await,
    );
    let after = plan_node(&daemon, "rejected");
    assert_eq!(after.verdict, None);
    assert_eq!(after.review_generation, before.review_generation + 1);
}

fn review_delta_request(daemon: &AkortDaemon, id: &str, device: String) -> v1::ReviewDeltaRequest {
    let current = plan_node(daemon, id);
    v1::ReviewDeltaRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: rid(),
            target: Some(node(id)),
            expected_revision: 0,
            device_id: device,
        }),
        structural_revision: current.structural_revision,
        review_generation: current.review_generation,
        decision: Some(v1::DeltaDecision::Approve as i32),
    }
}

/// An authenticated actor for an existing fixture or spawned agent, with a ledger token like a real session.
pub(super) fn agent_actor(daemon: &AkortDaemon, agent: &str) -> akort_daemon::Actor {
    let (role, epoch, pin) = daemon.read(|s| {
        (
            s.get::<v1::Agent>(agent).expect("agent").role_key.clone(),
            s.internal.missions[ids::MISSION_LIVE].owner_epoch,
            s.tables.pins.get(agent).map_or(0, |p| p.generation),
        )
    });
    let token = format!("tok-{agent}");
    rusqlite::Connection::open(daemon.database_path())
        .expect("ledger")
        .execute(
            "INSERT OR IGNORE INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'digest', 0)",
            rusqlite::params![token, agent, role, ids::MISSION_LIVE, epoch as i64, pin as i64],
        )
        .expect("seed agent token");
    akort_daemon::Actor::agent(token, agent, role, ids::MISSION_LIVE, epoch, pin)
}

/// Requests a code (`spec == false`) or spec review of `lane` from the coordinator and returns the bound reviewer.
pub(super) async fn bound_reviewer(
    daemon: &AkortDaemon,
    lane: &str,
    slot: Option<&str>,
    spec: bool,
) -> String {
    let (role, action) = if spec {
        ("spec_reviewer", v1::SpawnAction::RequestSpecReview)
    } else {
        ("reviewer", v1::SpawnAction::RequestReview)
    };
    let receipt = spawn(
        daemon,
        v1::SpawnRequest {
            role_key: role.into(),
            action: Some(action as i32),
            lane_id: lane.into(),
            head_sha: if spec { String::new() } else { "sha-1".into() },
            review_slot_id: slot.unwrap_or_default().into(),
            route_ref: None,
            ..review_spawn(None)
        },
    )
    .await;
    assert_accepted(&receipt);
    receipt.result.expect("reviewer").id
}

/// Submits `verdict` on `lane` exactly as `reviewer`'s current binding allows, through authz.
pub(super) async fn bound_submit(
    daemon: &AkortDaemon,
    reviewer: &str,
    lane: &str,
    verdict: v1::Verdict,
    blocking_findings: Vec<v1::FindingInput>,
) -> Result<v1::Receipt, tonic::Status> {
    let actor = agent_actor(daemon, reviewer);
    let binding = daemon.read(|s| {
        s.internal.agents[reviewer]
            .review_binding
            .clone()
            .expect("binding")
    });
    let current = plan_node(daemon, lane);
    daemon
        .submit(
            &actor,
            v1::ReviewSubmitRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(node(lane)),
                    expected_revision: current.revision,
                    device_id: actor.device.clone(),
                }),
                reviewed_sha: if binding.head_sha.is_empty() {
                    "spec-sha".into()
                } else {
                    binding.head_sha.clone()
                },
                review_slot_id: binding.review_slot_id.clone(),
                review_generation: current.review_generation,
                review_round: binding.round,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(verdict as i32),
                    blocking_findings,
                    ..Default::default()
                }),
            },
        )
        .await
}

fn review_rounds(daemon: &AkortDaemon, id: &str) -> u32 {
    daemon.read(|s| s.internal.nodes[id].review_rounds)
}

fn p1(id: &str, code_kind: v1::CodeKind) -> v1::FindingInput {
    v1::FindingInput {
        severity: Some(v1::Severity::P1 as i32),
        summary: "bug".into(),
        affected_node_id: id.into(),
        code_kind: Some(code_kind as i32),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_paired_device_may_not_review_delta() {
    let dir = TestDir::new("delta-device");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "dev").await;
    approve(&daemon, "dev").await;
    let device = akort_daemon::Actor::device("principal-owner", ids::DEVICE_PHONE);
    let request = review_delta_request(&daemon, "dev", device.device.clone());
    let denied = daemon.submit(&device, request).await.expect_err("denied");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{denied}");
}

#[tokio::test]
async fn a_paired_device_may_not_review_submit() {
    let dir = TestDir::new("submit-device");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "dev-submit").await;
    let device = akort_daemon::Actor::device("principal-owner", ids::DEVICE_PHONE);
    let current = plan_node(&daemon, "dev-submit");
    let denied = daemon
        .submit(
            &device,
            v1::ReviewSubmitRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(node("dev-submit")),
                    expected_revision: current.revision,
                    device_id: device.device.clone(),
                }),
                reviewed_sha: "abc1234".into(),
                review_slot_id: "slot-dev".into(),
                review_generation: current.review_generation,
                review_round: 1,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::Approve as i32),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect_err("denied");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{denied}");
    let after = plan_node(&daemon, "dev-submit");
    assert_eq!((after.verdict, after.review_count), (None, 0));
}

#[tokio::test]
async fn only_root_among_agents_may_review_delta() {
    let dir = TestDir::new("delta-agents");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "agents").await;
    approve(&daemon, "agents").await;
    let worker = agent_actor(&daemon, ids::AGENT_MAP_VIEW);
    let request = review_delta_request(&daemon, "agents", worker.device.clone());
    let denied = daemon.submit(&worker, request).await.expect_err("denied");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{denied}");
    let root = agent_actor(&daemon, ids::AGENT_COORDINATOR);
    let request = review_delta_request(&daemon, "agents", root.device.clone());
    assert_accepted(&daemon.submit(&root, request).await.expect("root delta"));
}

#[tokio::test]
async fn root_may_not_review_delta_a_node_of_another_mission() {
    let dir = TestDir::new("delta-cross-mission");
    let daemon = open_seeded(&dir, clock());
    daemon
        .plan_add_node(
            ids::MISSION_SEARCH,
            "atlas-app",
            v1::PlanNode {
                id: "foreign".into(),
                kind: Some(v1::PlanNodeKind::Build as i32),
                ..Default::default()
            },
        )
        .await
        .expect("add foreign node");
    approve(&daemon, "foreign").await;
    let before = plan_node(&daemon, "foreign");
    let root = agent_actor(&daemon, ids::AGENT_COORDINATOR);
    let mut request = review_delta_request(&daemon, "foreign", root.device.clone());
    request.decision = Some(v1::DeltaDecision::Reject as i32);
    let denied = daemon.submit(&root, request).await.expect_err("denied");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{denied}");
    assert_eq!(plan_node(&daemon, "foreign"), before);
    let owner_request = review_delta_request(&daemon, "foreign", owner().device);
    assert_accepted(
        &daemon
            .submit(&owner(), owner_request)
            .await
            .expect("owner delta"),
    );
}

#[tokio::test]
async fn a_spec_review_recheck_passes_authz_and_submit_alike() {
    let dir = TestDir::new("spec-recheck");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "spec").await;
    let reviewer = bound_reviewer(&daemon, "spec", None, true).await;
    let first = bound_submit(
        &daemon,
        &reviewer,
        "spec",
        v1::Verdict::RequestChanges,
        vec![],
    );
    assert_accepted(&first.await.expect("round 1"));
    let rebound = bound_reviewer(&daemon, "spec", None, true).await;
    assert_eq!(rebound, reviewer, "the warm spec reviewer is re-bound");
    let binding = daemon.read(|s| {
        s.internal.agents[&reviewer]
            .review_binding
            .clone()
            .expect("binding")
    });
    assert_eq!((binding.round, binding.admitted_review_id), (2, None));
    let recheck = bound_submit(&daemon, &reviewer, "spec", v1::Verdict::Approve, vec![]);
    assert_accepted(&recheck.await.expect("round 2"));
    assert_eq!(review_rounds(&daemon, "spec"), 2);
}

#[tokio::test]
async fn an_upgraded_node_seeds_its_rounds_from_review_history() {
    let dir = TestDir::new("rounds-seed");
    let daemon = open_seeded(&dir, clock());
    assert_eq!(plan_node(&daemon, ids::NODE_MAP_VIEW).review_count, 2);
    assert_eq!(review_rounds(&daemon, ids::NODE_MAP_VIEW), 0);
    let reviewer = bound_reviewer(&daemon, ids::NODE_MAP_VIEW, None, false).await;
    let third = bound_submit(
        &daemon,
        &reviewer,
        ids::NODE_MAP_VIEW,
        v1::Verdict::Approve,
        vec![],
    )
    .await
    .expect("submit");
    assert_rejected(&third, IssueCode::GateBlocked);
    assert_eq!(
        blocker_kind(&third).as_deref(),
        Some(review_gates::REVIEW_ROUND_CAP)
    );
}

#[tokio::test]
async fn an_owner_review_spends_no_reviewer_round() {
    let dir = TestDir::new("rounds-owner");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "owned").await;
    approve(&daemon, "owned").await;
    assert_eq!(review_rounds(&daemon, "owned"), 0);
    let reviewer = bound_reviewer(&daemon, "owned", None, false).await;
    let first = bound_submit(&daemon, &reviewer, "owned", v1::Verdict::Approve, vec![]);
    assert_accepted(&first.await.expect("submit"));
    assert_eq!(review_rounds(&daemon, "owned"), 1);
}

#[tokio::test]
async fn a_same_binding_retry_does_not_consume_a_round() {
    let dir = TestDir::new("rounds-retry");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "retry").await;
    let reviewer = bound_reviewer(&daemon, "retry", None, false).await;
    let first = bound_submit(
        &daemon,
        &reviewer,
        "retry",
        v1::Verdict::RequestChanges,
        vec![],
    );
    assert_accepted(&first.await.expect("round 1"));
    let retry = bound_submit(
        &daemon,
        &reviewer,
        "retry",
        v1::Verdict::RequestChanges,
        vec![],
    )
    .await
    .expect("retry");
    assert_rejected(&retry, IssueCode::RevisionConflict);
    let winner = retry
        .issue
        .as_ref()
        .and_then(|i| i.winner.clone())
        .expect("winner");
    assert_eq!(winner.kind, review_gates::REVIEW_ROUND_ALREADY_ADMITTED);
    assert_eq!(review_rounds(&daemon, "retry"), 1);
    let fresh = bound_reviewer(&daemon, "retry", Some("slot-fresh"), false).await;
    assert_ne!(fresh, reviewer);
    let second = bound_submit(
        &daemon,
        &fresh,
        "retry",
        v1::Verdict::RequestChanges,
        vec![],
    );
    assert_accepted(&second.await.expect("fresh reviewer"));
    assert_eq!(
        review_rounds(&daemon, "retry"),
        2,
        "a fresh reviewer never resets the count"
    );
}

#[tokio::test]
async fn an_unspecified_p1_does_not_unlock_a_third_round() {
    let dir = TestDir::new("rounds-unspecified");
    let daemon = open_seeded(&dir, clock());
    add(&daemon, "third").await;
    for round in 1..=2 {
        let reviewer =
            bound_reviewer(&daemon, "third", Some(&format!("slot-{round}")), false).await;
        let blocking = vec![p1("third", v1::CodeKind::Unspecified)];
        let submit = bound_submit(
            &daemon,
            &reviewer,
            "third",
            v1::Verdict::RequestChanges,
            blocking,
        );
        assert_accepted(&submit.await.expect("free round"));
    }
    let edit = daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node("third"), node_revision(&daemon, "third")),
                patch_ref: Some(v1::Ref {
                    kind: "review_round_override".into(),
                    id: "needs a third look".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("override");
    assert_accepted(&edit);
    let reviewer = bound_reviewer(&daemon, "third", Some("slot-3"), false).await;
    let capped = bound_submit(
        &daemon,
        &reviewer,
        "third",
        v1::Verdict::RequestChanges,
        vec![],
    )
    .await
    .expect("third round");
    assert_rejected(&capped, IssueCode::GateBlocked);
    assert_eq!(
        blocker_kind(&capped).as_deref(),
        Some(review_gates::REVIEW_ROUND_CAP)
    );
}
