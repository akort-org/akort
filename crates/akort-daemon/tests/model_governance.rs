// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4B §1: strict model and quota governance over the 0012 approval tables.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use akort_daemon::routing::governance::{
    self, ApprovalChoice, ApprovalRequester, ApprovalScope, ApprovalTuple, ApprovedDispatch,
    ChainEntry, DispatchKind, ExecutedModelCheck, ExecutedModelMismatch, GovernanceDecision,
    GovernanceError, GovernanceInput, LiveAccount, NO_REASONING_EFFORT, RejectReason, SpawnBypass,
};
use akort_daemon::state::{AccountEndpoint, SecretRef};
use akort_daemon::storage::migrate_through;
use akort_proto::v1;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

const SCARCE: &str = "gpt-6.3-astra";
const ACCOUNT: &str = "acct-codex-1";
const OTHER_ACCOUNT: &str = "acct-codex-2";
const NOW: i64 = 1_800_000_000_000;

fn db() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open");
    migrate_through(&mut conn, i64::MAX).expect("migrate");
    for (account, provider_account) in [(ACCOUNT, "user-1"), (OTHER_ACCOUNT, "user-2")] {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority,
               refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES (?1, 'codex', ?2, 'local', 0, 'local_harness', ?3, ?4, ?4)",
            params![account, provider_account, format!("/state/accounts/codex/{account}"), NOW],
        )
        .expect("seed account");
    }
    conn
}

fn bump_generation(conn: &Connection, account: &str) {
    conn.execute(
        "UPDATE account_sources SET generation = generation + 1, home_path = home_path || '-rotated'
         WHERE account_id = ?1",
        params![account],
    )
    .expect("bump generation");
}

/// Live dispatch state the test mutates between evaluate and dispatch.
struct Live {
    eligible: Cell<bool>,
    quota: Cell<Option<u8>>,
    fingerprint: RefCell<Option<String>>,
}

impl Live {
    fn healthy() -> Self {
        Self {
            eligible: Cell::new(true),
            quota: Cell::new(Some(80)),
            fingerprint: RefCell::new(None),
        }
    }
}

impl governance::LiveDispatchState for Live {
    fn account(&self, _account_id: &str) -> LiveAccount {
        LiveAccount {
            eligible: self.eligible.get(),
            remaining_quota_pct: self.quota.get(),
            endpoint_fingerprint: self.fingerprint.borrow().clone(),
        }
    }
}

fn route(model: &str, effort: Option<&str>) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: "env-local".into(),
        harness_key: "codex".into(),
        model_key: model.into(),
        pool_key: "pool-codex".into(),
        effort_key: effort.map(str::to_owned),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

fn input<'a>(
    kind: DispatchKind,
    route: &'a v1::RouteTarget,
    account: &'a str,
) -> GovernanceInput<'a> {
    GovernanceInput {
        kind,
        requester: ApprovalRequester {
            mission_id: "mission-1",
            agent_id: "agent-1",
        },
        role: "implementer",
        route,
        adapter_key: "codex",
        dispatch_account_key: account,
        endpoint_fingerprint: None,
        chain_entry: ChainEntry::Standard,
        standard_primary_model: Some("gpt-6.2"),
    }
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().expect("object").clone()
}

fn tuple(route: &v1::RouteTarget, account: &str) -> ApprovalTuple {
    ApprovalTuple::new(route, "codex", account, None, 1, 1).expect("tuple")
}

fn needs(decision: GovernanceDecision) -> (String, ApprovalTuple) {
    match decision {
        GovernanceDecision::NeedsOwnerApproval {
            approval_id, tuple, ..
        } => (approval_id, tuple),
        other => panic!("expected NeedsOwnerApproval, got {other:?}"),
    }
}

fn admitted(decision: GovernanceDecision) -> ApprovedDispatch {
    match decision {
        GovernanceDecision::Admit {
            approval: Some(approval),
        } => approval,
        other => panic!("expected an approved Admit, got {other:?}"),
    }
}

/// Evaluates, approves the pending binding as the owner, and returns the admitted grant.
fn approve(conn: &Connection, input: &GovernanceInput<'_>, live: &Live) -> ApprovedDispatch {
    let (approval_id, tuple) =
        needs(governance::evaluate(conn, input, live, NOW).expect("evaluate"));
    governance::decide_approval(conn, input.role, &approval_id, &tuple, true, "owner", NOW)
        .expect("approve");
    admitted(governance::evaluate(conn, input, live, NOW).expect("evaluate"))
}

#[test]
fn direct_model_provider_and_effort_overrides_are_blocked() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    for key in [
        "model",
        "provider",
        "effort",
        "model_key",
        "effort_key",
        "reasoning_effort",
        "provider_key",
        "model_id",
        "modelId",
        "MODEL",
        "harness_key",
        "account_key",
    ] {
        let err =
            governance::check_spawn_args(&args(json!({ key: "x", "task": "t" })), &advertised)
                .expect_err("override is blocked");
        assert_eq!(err, SpawnBypass::OverrideKey(key.to_owned()), "{key}");
    }
    assert_eq!(
        governance::check_spawn_args(
            &args(
                json!({ "task": "t", "role_key": "custom", "route_ref": { "kind": "pool", "id": "pool-codex" } })
            ),
            &advertised
        ),
        Ok(())
    );
}

#[test]
fn nested_overrides_are_blocked_at_any_depth() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    for (raw, key) in [
        (
            json!({ "route_ref": { "kind": "pool", "id": "pool-codex", "model_key": SCARCE } }),
            "model_key",
        ),
        (json!({ "instances": [{ "modelId": SCARCE }] }), "modelId"),
        (
            json!({ "stages": [{ "checks": [{ "Reasoning_Effort": "max" }] }] }),
            "Reasoning_Effort",
        ),
        (
            json!({ "instances": [[{ "provider": "openai" }]] }),
            "provider",
        ),
    ] {
        assert_eq!(
            governance::check_spawn_args(&args(raw.clone()), &advertised),
            Err(SpawnBypass::OverrideKey(key.into())),
            "{raw}"
        );
    }
}

#[test]
fn unadvertised_or_unknown_route_ref_shapes_are_blocked() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    for kind in ["pool", "pools"] {
        assert_eq!(
            governance::check_spawn_args(
                &args(json!({ "route_ref": { "kind": kind, "id": "pool-astra-scarce" } })),
                &advertised,
            ),
            Err(SpawnBypass::UnadvertisedPool("pool-astra-scarce".into()))
        );
        assert_eq!(
            governance::check_spawn_args(
                &args(json!({ "route_ref": { "kind": kind, "id": "pool-codex" } })),
                &advertised,
            ),
            Ok(()),
            "{kind}"
        );
    }
    for raw in [
        json!(["pools", "pool-astra"]),
        json!(["pool", "pool-codex"]),
        json!("pool-astra"),
        json!({ "kind": "Pool", "id": "pool-codex" }),
        json!({ "id": "pool-codex" }),
        json!({ "kind": "pool", "id": "pool-codex", "extra": 1 }),
        json!({ "kind": "pool", "id": 7 }),
        json!({ "kind": "pool", "id": "pool-codex", "revision": -1 }),
    ] {
        assert_eq!(
            governance::check_spawn_args(&args(json!({ "route_ref": raw.clone() })), &advertised),
            Err(SpawnBypass::UnsupportedRouteRef),
            "{raw}"
        );
    }
}

#[test]
fn the_typed_guard_authorizes_decoded_positional_refs() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    let positional = v1::Ref {
        kind: "pools".into(),
        id: "pool-astra".into(),
        ..Default::default()
    };
    assert_eq!(
        governance::authorize_route_ref(Some(&positional), &advertised),
        Err(SpawnBypass::UnadvertisedPool("pool-astra".into()))
    );
    let padded = v1::Ref {
        kind: "pool".into(),
        id: " pool-codex".into(),
        ..Default::default()
    };
    assert!(governance::authorize_route_ref(Some(&padded), &advertised).is_err());
    let other_kind = v1::Ref {
        kind: "agents".into(),
        id: "pool-codex".into(),
        ..Default::default()
    };
    assert_eq!(
        governance::authorize_route_ref(Some(&other_kind), &advertised),
        Err(SpawnBypass::UnsupportedRouteRef)
    );
    assert_eq!(governance::authorize_route_ref(None, &advertised), Ok(()));
}

#[test]
fn scarce_model_needs_owner_approval_bound_to_the_exact_tuple() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let decision = governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate");
    let GovernanceDecision::NeedsOwnerApproval {
        approval_id,
        tuple,
        choices,
        scope,
    } = decision
    else {
        panic!("scarce model must wait for the owner: {decision:?}");
    };
    assert_eq!(tuple.selected_model(), SCARCE);
    assert_eq!(tuple.reasoning_effort(), "high");
    assert_eq!(tuple.account_id(), ACCOUNT);
    assert_eq!(tuple.account_generation(), 1);
    assert_eq!(tuple.policy_revision(), governance::DEFAULT_POLICY_REVISION);
    assert!(tuple.route_spec().contains("pool-codex"));
    assert!(tuple.route_spec().contains("ROUTE_EXECUTION_MODE"));
    assert_eq!(scope, ApprovalScope::Once);
    assert_eq!(
        choices,
        vec![
            ApprovalChoice::AllowThis {
                model: SCARCE.into(),
                effort: "high".into()
            },
            ApprovalChoice::UseStandard {
                role: "implementer".into(),
                primary_model: "gpt-6.2".into()
            },
        ]
    );
    let stored: (String, String, String, String, i64, i64, String) = conn
        .query_row(
            "SELECT role, route_spec, selected_model, account_id, account_generation,
                    policy_revision, state FROM model_approval_bindings WHERE approval_id = ?1",
            params![approval_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .expect("pending binding");
    assert_eq!(
        stored,
        (
            "implementer".into(),
            tuple.route_spec().to_owned(),
            SCARCE.into(),
            ACCOUNT.into(),
            1,
            governance::DEFAULT_POLICY_REVISION as i64,
            "pending".into(),
        )
    );
    let again = needs(governance::evaluate(&conn, &launch, &live, NOW).expect("re-evaluate"));
    assert_eq!(again.0, approval_id, "a pending request is not duplicated");

    governance::decide_approval(
        &conn,
        "implementer",
        &approval_id,
        &tuple,
        true,
        "owner",
        NOW,
    )
    .expect("approve");
    let other_effort = route_with_effort(SCARCE, "low");
    assert!(matches!(
        governance::evaluate(
            &conn,
            &input(DispatchKind::FreshLaunch, &other_effort, ACCOUNT),
            &live,
            NOW
        )
        .expect("evaluate"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
    let grant = admitted(governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"));
    assert_eq!(grant.approval_id, approval_id);
    assert_eq!(grant.tuple, tuple);
}

fn route_with_effort(model: &str, effort: &str) -> v1::RouteTarget {
    route(model, Some(effort))
}

#[test]
fn ordinary_models_admit_without_approval() {
    let conn = db();
    let route = route("gpt-6.2", None);
    assert_eq!(
        governance::evaluate(
            &conn,
            &input(DispatchKind::FreshLaunch, &route, ACCOUNT),
            &Live::healthy(),
            NOW
        )
        .expect("evaluate"),
        GovernanceDecision::Admit { approval: None }
    );
}

#[test]
fn policy_revision_bump_invalidates_a_prior_approval() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let grant = approve(&conn, &launch, &live);
    governance::put_policy(&conn, "implementer", SCARCE, true, None, NOW).expect("policy");
    let (fresh, tuple) = needs(governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"));
    assert_ne!(fresh, grant.approval_id);
    assert!(tuple.policy_revision() > governance::DEFAULT_POLICY_REVISION);
    assert!(
        governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW).is_err(),
        "a stale approval never dispatches"
    );
}

#[test]
fn account_generation_bump_invalidates_a_prior_approval() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let grant = approve(&conn, &launch, &live);
    bump_generation(&conn, ACCOUNT);
    let (fresh, tuple) = needs(governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"));
    assert_ne!(fresh, grant.approval_id);
    assert_eq!(tuple.account_generation(), 2);
    assert!(governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW).is_err());
}

#[test]
fn f196_f226_absent_and_empty_effort_share_a_reserved_sentinel() {
    let absent = route(SCARCE, None);
    let empty = route(SCARCE, Some(""));
    assert_eq!(tuple(&absent, ACCOUNT), tuple(&empty, ACCOUNT));
    assert_eq!(
        tuple(&absent, ACCOUNT).reasoning_effort(),
        NO_REASONING_EFFORT
    );
    assert!(NO_REASONING_EFFORT.starts_with('<'));
    assert_ne!(
        tuple(&route(SCARCE, Some("none")), ACCOUNT),
        tuple(&absent, ACCOUNT),
        "a real effort named none never aliases the absent effort"
    );
    for refused in ["  ", " high", NO_REASONING_EFFORT] {
        assert!(
            ApprovalTuple::new(&route(SCARCE, Some(refused)), "codex", ACCOUNT, None, 1, 1)
                .is_err(),
            "{refused:?}"
        );
    }

    let conn = db();
    let live = Live::healthy();
    let grant = approve(
        &conn,
        &input(DispatchKind::FreshLaunch, &absent, ACCOUNT),
        &live,
    );
    assert_eq!(
        admitted(
            governance::evaluate(
                &conn,
                &input(DispatchKind::Retry, &empty, ACCOUNT),
                &live,
                NOW
            )
            .expect("evaluate")
        ),
        grant,
        "an approval for an absent effort covers the empty effort"
    );
}

#[test]
fn f222_route_spec_binds_execution_mode_and_exact_identifiers() {
    let local = route(SCARCE, None);
    let mut remote = local.clone();
    remote.execution_mode = Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32);
    assert_ne!(tuple(&local, ACCOUNT), tuple(&remote, ACCOUNT));
    let mut unset = local.clone();
    unset.execution_mode = None;
    assert_ne!(tuple(&local, ACCOUNT), tuple(&unset, ACCOUNT));
    for padded in [
        ApprovalTuple::new(&route(" gpt-6.2", None), "codex", ACCOUNT, None, 1, 1),
        ApprovalTuple::new(&local, "codex", " acct", None, 1, 1),
        ApprovalTuple::new(&local, "codex ", ACCOUNT, None, 1, 1),
    ] {
        assert!(matches!(padded, Err(GovernanceError::InvalidTuple(_))));
    }
    let mut padded_pool = local.clone();
    padded_pool.pool_key = "pool-codex ".into();
    assert!(ApprovalTuple::new(&padded_pool, "codex", ACCOUNT, None, 1, 1).is_err());
    let conn = db();
    let padded_route = route("gpt-6.2 ", None);
    assert!(
        governance::evaluate(
            &conn,
            &input(DispatchKind::FreshLaunch, &padded_route, ACCOUNT),
            &Live::healthy(),
            NOW
        )
        .is_err(),
        "ungated dispatches are exact too"
    );
}

#[test]
fn local_v1_tuples_bind_the_dispatched_account_and_endpoint_not_aliases() {
    let endpoint = AccountEndpoint {
        url: "https://gpu.internal/v1".into(),
        secret: Some(SecretRef::Env("VLLM_KEY".into())),
    };
    let fingerprint = governance::endpoint_fingerprint(&endpoint);
    let mut local = route("qwen4-35b-a3b", None);
    local.harness_key = "studio-alias".into();
    local.pool_key = "pool-alias".into();
    let bind = |route: &v1::RouteTarget, fp: &str| {
        ApprovalTuple::new(
            route,
            governance::LOCAL_V1_ADAPTER,
            "acct-vllm-7",
            Some(fp),
            1,
            1,
        )
        .expect("tuple")
    };
    let tuple = bind(&local, &fingerprint);
    assert_eq!(tuple.account_id(), "acct-vllm-7");
    assert!(tuple.route_spec().contains("acct-vllm-7"));
    assert!(!tuple.route_spec().contains("pool-alias"));
    assert!(!tuple.route_spec().contains("VLLM_KEY"));
    let mut renamed = local.clone();
    renamed.pool_key = "another-alias".into();
    assert_eq!(tuple, bind(&renamed, &fingerprint));
    let moved = AccountEndpoint {
        url: "https://gpu2.internal/v1".into(),
        ..endpoint
    };
    assert_ne!(
        tuple,
        bind(&local, &governance::endpoint_fingerprint(&moved)),
        "an endpoint change under the same key stales the approval"
    );
    assert!(
        ApprovalTuple::new(
            &local,
            governance::LOCAL_V1_ADAPTER,
            "acct-vllm-7",
            None,
            1,
            1
        )
        .is_err()
    );
}

#[test]
fn f190_the_resolved_account_is_rechecked_on_every_new_pin() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let grant = approve(
        &conn,
        &input(DispatchKind::FreshLaunch, &route, ACCOUNT),
        &live,
    );
    for kind in [DispatchKind::Failover, DispatchKind::SetAgentRoute] {
        let (fresh, tuple) = needs(
            governance::evaluate(&conn, &input(kind, &route, OTHER_ACCOUNT), &live, NOW)
                .expect("evaluate"),
        );
        assert_ne!(fresh, grant.approval_id, "{kind:?}");
        assert_eq!(tuple.account_id(), OTHER_ACCOUNT);
    }
    assert!(
        governance::recheck_before_dispatch(
            &conn,
            &input(DispatchKind::Failover, &route, OTHER_ACCOUNT),
            &live,
            Some(&grant),
            NOW
        )
        .is_err(),
        "an approval never carries to another account"
    );
    bump_generation(&conn, ACCOUNT);
    assert!(matches!(
        governance::evaluate(
            &conn,
            &input(DispatchKind::Retry, &route, ACCOUNT),
            &live,
            NOW
        )
        .expect("evaluate"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
}

#[test]
fn quota_floor_holds_the_spawn_in_owner_approval() {
    let conn = db();
    governance::put_policy(&conn, "implementer", "gpt-6.2", false, Some(25), NOW).expect("policy");
    let route = route("gpt-6.2", Some("medium"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let live = Live::healthy();
    live.quota.set(Some(10));
    needs(governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"));
    live.quota.set(None);
    assert!(
        matches!(
            governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"),
            GovernanceDecision::NeedsOwnerApproval { .. }
        ),
        "an unknown remaining quota fails closed"
    );
    live.quota.set(Some(60));
    assert_eq!(
        governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"),
        GovernanceDecision::Admit { approval: None }
    );
    live.quota.set(Some(0));
    assert_eq!(
        governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::HardCap)
    );
}

#[test]
fn f221_dispatch_rechecks_live_quota_and_eligibility() {
    let conn = db();
    governance::put_policy(&conn, "implementer", "gpt-6.2", false, Some(25), NOW).expect("policy");
    let route = route("gpt-6.2", None);
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let live = Live::healthy();
    assert_eq!(
        governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"),
        GovernanceDecision::Admit { approval: None }
    );
    live.quota.set(Some(5));
    assert!(
        matches!(
            governance::recheck_before_dispatch(&conn, &launch, &live, None, NOW),
            Err(GovernanceError::Stale)
        ),
        "quota fell under the floor between evaluate and dispatch"
    );
    live.quota.set(Some(80));
    live.eligible.set(false);
    assert!(matches!(
        governance::recheck_before_dispatch(&conn, &launch, &live, None, NOW),
        Err(GovernanceError::Rejected(RejectReason::AccountIneligible))
    ));
    live.eligible.set(true);
    governance::recheck_before_dispatch(&conn, &launch, &live, None, NOW).expect("healthy again");
    conn.execute(
        "UPDATE account_sources SET enabled = 0 WHERE account_id = ?1",
        params![ACCOUNT],
    )
    .expect("disable");
    assert!(
        matches!(
            governance::recheck_before_dispatch(&conn, &launch, &live, None, NOW),
            Err(GovernanceError::Rejected(RejectReason::AccountIneligible))
        ),
        "a disabled account_sources row is ineligible for ungated dispatch too"
    );
}

#[test]
fn f224_a_denial_does_not_block_a_fresh_request() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let (denied, denied_tuple) =
        needs(governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"));
    governance::decide_approval(
        &conn,
        launch.role,
        &denied,
        &denied_tuple,
        false,
        "owner",
        NOW,
    )
    .expect("deny");
    let (fresh, _) = needs(governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"));
    assert_ne!(fresh, denied);
    assert!(
        governance::decide_approval(
            &conn,
            launch.role,
            &denied,
            &denied_tuple,
            true,
            "owner",
            NOW
        )
        .is_err(),
        "a decision is final"
    );
}

#[test]
fn f224_an_id_paired_with_another_cards_tuple_cannot_approve() {
    let conn = db();
    let live = Live::healthy();
    let high = route(SCARCE, Some("high"));
    let low = route_with_effort(SCARCE, "low");
    let high_launch = input(DispatchKind::FreshLaunch, &high, ACCOUNT);
    let low_launch = input(DispatchKind::FreshLaunch, &low, ACCOUNT);
    let (high_id, high_tuple) =
        needs(governance::evaluate(&conn, &high_launch, &live, NOW).expect("evaluate"));
    let (_, low_tuple) =
        needs(governance::evaluate(&conn, &low_launch, &live, NOW).expect("evaluate"));
    assert!(matches!(
        governance::decide_approval(
            &conn,
            "implementer",
            &high_id,
            &low_tuple,
            true,
            "owner",
            NOW
        ),
        Err(GovernanceError::Stale)
    ));
    assert!(matches!(
        governance::decide_approval(&conn, "reviewer", &high_id, &high_tuple, true, "owner", NOW),
        Err(GovernanceError::Stale)
    ));
    assert!(
        matches!(
            governance::evaluate(&conn, &high_launch, &live, NOW).expect("evaluate"),
            GovernanceDecision::NeedsOwnerApproval { .. }
        ),
        "the mismatched decisions changed nothing"
    );
    governance::decide_approval(
        &conn,
        "implementer",
        &high_id,
        &high_tuple,
        true,
        "owner",
        NOW,
    )
    .expect("the card's own tuple approves");
}

fn local_v1_launch<'a>(route: &'a v1::RouteTarget, fingerprint: &'a str) -> GovernanceInput<'a> {
    let mut launch = input(DispatchKind::FreshLaunch, route, ACCOUNT);
    launch.adapter_key = governance::LOCAL_V1_ADAPTER;
    launch.endpoint_fingerprint = Some(fingerprint);
    launch
}

#[test]
fn f222_an_endpoint_round_trip_with_generation_bumps_leaves_the_approval_stale() {
    let conn = db();
    let live = Live::healthy();
    let endpoint = |url: &str| AccountEndpoint {
        url: url.into(),
        secret: Some(SecretRef::Env("VLLM_KEY".into())),
    };
    let a = governance::endpoint_fingerprint(&endpoint("https://gpu-a.internal/v1"));
    let b = governance::endpoint_fingerprint(&endpoint("https://gpu-b.internal/v1"));
    let route = route(SCARCE, None);
    *live.fingerprint.borrow_mut() = Some(a.clone());
    let grant = approve(&conn, &local_v1_launch(&route, &a), &live);
    *live.fingerprint.borrow_mut() = Some(b.clone());
    bump_generation(&conn, ACCOUNT);
    *live.fingerprint.borrow_mut() = Some(a.clone());
    bump_generation(&conn, ACCOUNT);
    let back = local_v1_launch(&route, &a);
    assert!(matches!(
        governance::recheck_before_dispatch(&conn, &back, &live, Some(&grant), NOW),
        Err(GovernanceError::Stale)
    ));
    let (_, fresh) = needs(governance::evaluate(&conn, &back, &live, NOW).expect("evaluate"));
    assert_eq!(fresh.account_generation(), 3);
}

#[test]
fn f222_a_live_endpoint_differing_from_the_tuple_fails_the_recheck() {
    let conn = db();
    let live = Live::healthy();
    let a = governance::endpoint_fingerprint(&AccountEndpoint {
        url: "https://gpu-a.internal/v1".into(),
        secret: None,
    });
    let route = route(SCARCE, None);
    let launch = local_v1_launch(&route, &a);
    *live.fingerprint.borrow_mut() = Some(a.clone());
    let grant = approve(&conn, &launch, &live);
    *live.fingerprint.borrow_mut() = Some("moved-endpoint".into());
    assert!(matches!(
        governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW),
        Err(GovernanceError::Rejected(RejectReason::EndpointChanged))
    ));
    *live.fingerprint.borrow_mut() = None;
    assert!(
        governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW).is_err(),
        "an unknown live endpoint fails closed"
    );
    *live.fingerprint.borrow_mut() = Some(a.clone());
    governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW)
        .expect("the endpoint the approval saw");
}

#[test]
fn f224_recheck_requires_the_exact_handed_approval() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let grant = approve(&conn, &launch, &live);
    let wrong_id = ApprovedDispatch {
        approval_id: "not-the-grant".into(),
        ..grant.clone()
    };
    let wrong_tuple = ApprovedDispatch {
        tuple: tuple(&route_with_effort(SCARCE, "low"), ACCOUNT),
        ..grant.clone()
    };
    for forged in [&wrong_id, &wrong_tuple] {
        assert!(matches!(
            governance::recheck_before_dispatch(&conn, &launch, &live, Some(forged), NOW),
            Err(GovernanceError::Stale)
        ));
    }
    governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW)
        .expect("the handed grant dispatches");
}

#[test]
fn f217_fallback_provenance_is_its_own_input() {
    let conn = db();
    let live = Live::healthy();
    let route = route("gpt-6.2", None);
    let mut fresh = input(DispatchKind::Failover, &route, ACCOUNT);
    fresh.chain_entry = ChainEntry::FallbackOnly {
        failover_eligible: false,
    };
    assert_eq!(
        governance::evaluate(&conn, &fresh, &live, NOW).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::FallbackOnly),
        "the dispatch kind alone never unlocks a fallback-only entry"
    );
    for kind in [
        DispatchKind::Retry,
        DispatchKind::WarmReuse,
        DispatchKind::Failover,
    ] {
        let mut eligible = input(kind, &route, ACCOUNT);
        eligible.chain_entry = ChainEntry::FallbackOnly {
            failover_eligible: true,
        };
        assert_eq!(
            governance::evaluate(&conn, &eligible, &live, NOW).expect("evaluate"),
            GovernanceDecision::Admit { approval: None },
            "{kind:?}"
        );
    }
}

#[test]
fn recheck_before_dispatch_consumes_the_approval_exactly_once() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let launch = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    let grant = approve(&conn, &launch, &live);
    governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW)
        .expect("first dispatch");
    let state: String = conn
        .query_row(
            "SELECT state FROM model_approval_bindings WHERE approval_id = ?1",
            params![grant.approval_id],
            |r| r.get(0),
        )
        .expect("state");
    assert_eq!(state, "used");
    assert!(matches!(
        governance::recheck_before_dispatch(&conn, &launch, &live, Some(&grant), NOW),
        Err(GovernanceError::Stale)
    ));
    assert!(matches!(
        governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
    assert!(
        governance::recheck_before_dispatch(&conn, &launch, &live, None, NOW).is_err(),
        "an approval-gated route never dispatches without one"
    );
}

/// A dispatch step that propagates verification with `?`, as the integrate lane will.
fn deliver(
    conn: &Connection,
    authorized: &GovernanceInput<'_>,
    executed: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    let check = governance::verify_executed_model(conn, authorized, executed)?;
    Ok(check)
}

fn strict_mismatch(result: Result<ExecutedModelCheck, GovernanceError>) -> ExecutedModelMismatch {
    match result {
        Err(GovernanceError::ExecutedModelMismatch(mismatch)) => *mismatch,
        other => panic!("strict mismatch must fail closed through ?, got {other:?}"),
    }
}

#[test]
fn f223_executed_model_ids_compare_exactly_with_derived_strictness() {
    let conn = db();
    let route = route(SCARCE, Some("high"));
    let tuple = tuple(&route, ACCOUNT);
    let mut reviewer = input(DispatchKind::WarmReviewer, &route, ACCOUNT);
    reviewer.role = "reviewer";
    assert_eq!(
        deliver(&conn, &reviewer, SCARCE).expect("verify"),
        ExecutedModelCheck::Matches
    );
    let err = strict_mismatch(deliver(&conn, &reviewer, "gpt-5-mini"));
    assert_eq!(err.role, "reviewer");
    assert_eq!(err.authorized_model, SCARCE);
    assert_eq!(err.executed_model, "gpt-5-mini");
    assert_eq!(err.route_spec, tuple.route_spec());
    assert_eq!(err.account_id, ACCOUNT);
    assert_eq!(err.reasoning_effort, "high");
    for executed in ["GPT-6.3-ASTRA", " gpt-6.3-astra", ""] {
        strict_mismatch(deliver(&conn, &reviewer, executed));
    }
    let gated = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    strict_mismatch(deliver(&conn, &gated, "gpt-5-mini"));
    let plain_route = route_with_effort("gpt-6.2", "high");
    let plain = input(DispatchKind::FreshLaunch, &plain_route, ACCOUNT);
    let ExecutedModelCheck::Surfaced(surfaced) =
        deliver(&conn, &plain, "gpt-5-mini").expect("a non-strict role proceeds")
    else {
        panic!("a non-strict role surfaces the discrepancy");
    };
    assert_eq!(surfaced.executed_model, "gpt-5-mini");
}

#[test]
fn f225_padded_policy_keys_are_rejected_everywhere() {
    let conn = db();
    for (role, model) in [
        (" implementer", SCARCE),
        ("implementer", "gpt-6.2 "),
        ("", SCARCE),
    ] {
        assert!(governance::put_policy(&conn, role, model, true, None, NOW).is_err());
        assert!(governance::load_policy(&conn, role, model).is_err());
    }
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM model_approval_policies", [], |r| {
            r.get(0)
        })
        .expect("count");
    assert_eq!(count, 0, "nothing padded is stored");
    let route = route(SCARCE, None);
    let mut padded_role = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    padded_role.role = "implementer ";
    assert!(governance::evaluate(&conn, &padded_role, &Live::healthy(), NOW).is_err());
}

#[test]
fn one_gate_covers_every_dispatch_kind() {
    for kind in DispatchKind::ALL {
        let conn = db();
        let live = Live::healthy();
        let route = route(SCARCE, Some("high"));
        let gated = input(kind, &route, ACCOUNT);
        let grant = approve(&conn, &gated, &live);
        governance::recheck_before_dispatch(&conn, &gated, &live, Some(&grant), NOW)
            .unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        assert!(
            governance::recheck_before_dispatch(&conn, &gated, &live, Some(&grant), NOW).is_err(),
            "{kind:?} reuses a consumed approval"
        );
    }
    assert!(DispatchKind::ALL.contains(&DispatchKind::WarmReuse));
    assert!(DispatchKind::ALL.contains(&DispatchKind::WarmReviewer));
    assert!(DispatchKind::ALL.contains(&DispatchKind::Retry));
    assert!(DispatchKind::ALL.contains(&DispatchKind::Failover));
}
