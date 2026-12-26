// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4B §1: strict model and quota governance over the 0012 approval tables.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_daemon::fixture::ids;
use akort_daemon::harness::hibernation::Hibernator;
use akort_daemon::harness::memory::FakeSampler;
use akort_daemon::harness::pool::{
    FakeAdapter, LaunchSpec, RuntimeAdapter, RuntimeClass, RuntimeTable, SessionBinding,
    SessionKey, TurnAttempt, TurnOutcome,
};
use akort_daemon::harness::runner::PoolRunner;
use akort_daemon::harness::session_store as store;
use akort_daemon::harness::settle::{Settled, TurnLedger};
use akort_daemon::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_daemon::mcp::advisories::{CallUsage, SampleSession, UsageSample};
use akort_daemon::mcp::{McpTokenAuthority, MintTokenSpec, dispatch_builtin_tool};
use akort_daemon::mission::{AgentDispatch, AgentDispatchAction, AgentRunner, DispatchError};
use akort_daemon::process::ProcfsHost;
use akort_daemon::routing::endpoints::reconcile_route_endpoints;
use akort_daemon::routing::governance::{
    self, ApprovalChoice, ApprovalRequester, ApprovalScope, ApprovalTuple, ApprovedDispatch,
    ChainEntry, DispatchKind, EffectivePolicy, ExecutedModelCheck, ExecutedModelMismatch,
    GovernanceDecision, GovernanceError, GovernanceInput, LiveAccount, NO_REASONING_EFFORT,
    RejectReason, SpawnBypass,
};
use akort_daemon::scheduler::InFlight;
use akort_daemon::state::{AccountEndpoint, AccountMeta, AgentMeta, SecretRef};
use akort_daemon::storage::{
    IMPLICIT_MODEL_POLICY_REVISION, ResolvedSpawn, consume_model_approval, migrate_through,
};
use akort_daemon::{Actor, AkortDaemon, DaemonConfig, v1};
use prost::Message;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use crate::common;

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
    sub_percent: Cell<bool>,
    fingerprint: RefCell<Option<String>>,
}

impl Live {
    fn healthy() -> Self {
        Self {
            eligible: Cell::new(true),
            quota: Cell::new(Some(80)),
            sub_percent: Cell::new(false),
            fingerprint: RefCell::new(None),
        }
    }
}

impl governance::LiveDispatchState for Live {
    fn account(&self, _account_id: &str) -> LiveAccount {
        LiveAccount {
            eligible: self.eligible.get(),
            remaining_quota_pct: self.quota.get(),
            sub_percent_remaining: self.sub_percent.get(),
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
    let high = claude_route(SCARCE, Some("high"));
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
    authorized: &GovernanceInput<'_>,
    executed: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    let policy = governance::EffectivePolicy::default_for(&authorized.route.model_key);
    let check = governance::verify_executed_model(authorized, &policy, executed)?;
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
    let _conn = db();
    let route = route(SCARCE, Some("high"));
    let tuple = tuple(&route, ACCOUNT);
    let mut reviewer = input(DispatchKind::WarmReviewer, &route, ACCOUNT);
    reviewer.role = "reviewer";
    assert_eq!(
        deliver(&reviewer, SCARCE).expect("verify"),
        ExecutedModelCheck::Matches
    );
    let err = strict_mismatch(deliver(&reviewer, "gpt-5-mini"));
    assert_eq!(err.role, "reviewer");
    assert_eq!(err.authorized_model, SCARCE);
    assert_eq!(err.executed_model, "gpt-5-mini");
    assert_eq!(err.route_spec, tuple.route_spec());
    assert_eq!(err.account_id, ACCOUNT);
    assert_eq!(err.reasoning_effort, "high");
    for executed in ["GPT-6.3-ASTRA", " gpt-6.3-astra", ""] {
        strict_mismatch(deliver(&reviewer, executed));
    }
    let gated = input(DispatchKind::FreshLaunch, &route, ACCOUNT);
    strict_mismatch(deliver(&gated, "gpt-5-mini"));
    let plain_route = route_with_effort("gpt-6.2", "high");
    let plain = input(DispatchKind::FreshLaunch, &plain_route, ACCOUNT);
    let ExecutedModelCheck::Surfaced(surfaced) =
        deliver(&plain, "gpt-5-mini").expect("a non-strict role proceeds")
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

fn input_for<'a>(
    kind: DispatchKind,
    route: &'a v1::RouteTarget,
    account: &'a str,
    mission_id: &'a str,
    agent_id: &'a str,
    role: &'a str,
) -> GovernanceInput<'a> {
    GovernanceInput {
        kind,
        requester: ApprovalRequester {
            mission_id,
            agent_id,
        },
        role,
        route,
        adapter_key: "codex",
        dispatch_account_key: account,
        endpoint_fingerprint: None,
        chain_entry: ChainEntry::Standard,
        standard_primary_model: Some("gpt-6.2"),
    }
}

#[tokio::test]
async fn f184_agent_pool_hints_are_rejected_with_a_role_chain_or_unadvertised_while_owner_spawns_work()
 {
    use akort_daemon::mcp::McpError;

    let dir = common::TestDir::new("gov-f184");
    let daemon = common::open_seeded(&dir, common::clock());
    let coordinator_pin_gen = daemon.read(|s| {
        s.get::<v1::Pin>(ids::AGENT_COORDINATOR)
            .map(|pin| pin.generation)
            .unwrap_or(1)
    });
    let authority = McpTokenAuthority::new().expect("authority");
    let minted = authority
        .mint_agent_token(
            &daemon,
            MintTokenSpec {
                agent_id: ids::AGENT_COORDINATOR.into(),
                role_key: "coordinator".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: coordinator_pin_gen,
            },
        )
        .await
        .expect("mint");
    let agent = authority
        .verify_agent_token(&daemon, minted.bearer())
        .await
        .expect("verify");

    let spawn_as_agent = |route_ref: Option<v1::Ref>, action: v1::SpawnAction| {
        let agent = agent.clone();
        let daemon = daemon.clone();
        async move {
            let mut meta = common::meta(common::local(), 0).expect("meta");
            meta.device_id = agent.device.clone();
            daemon
                .submit(
                    &agent,
                    v1::SpawnRequest {
                        meta: Some(meta),
                        parent_id: ids::AGENT_COORDINATOR.into(),
                        role_key: "lead".into(),
                        action: Some(action as i32),
                        task_text: Some("do the thing".into()),
                        route_ref,
                        ..Default::default()
                    },
                )
                .await
                .expect("submit")
        }
    };

    let other_pool = Some(v1::Ref {
        kind: "pools".into(),
        id: ids::POOL_CODEX_ATLAS.into(),
        ..Default::default()
    });
    let wrong_via_mcp = dispatch_builtin_tool(
        &daemon,
        &agent,
        "akort.spawn_lead",
        json!({
            "task": "x",
            "route_ref": { "kind": "pool", "id": ids::POOL_CODEX_ATLAS }
        }),
    )
    .await
    .expect_err("agent may not hint another pool");
    assert!(matches!(wrong_via_mcp, McpError::PermissionDenied(_)));
    let wrong_via_submit = spawn_as_agent(other_pool.clone(), v1::SpawnAction::SpawnLead).await;
    common::assert_rejected(&wrong_via_submit, v1::IssueCode::PermissionDenied);

    let matching = serde_json::json!({
        "task": "x",
        "route_ref": { "kind": "pool", "id": ids::POOL_CLAUDE }
    });
    let allowed_before_chain =
        dispatch_builtin_tool(&daemon, &agent, "akort.spawn_lead", matching.clone())
            .await
            .expect("parent pool hint passes before a role chain");
    assert_eq!(allowed_before_chain.payload["phase"], "accepted");

    daemon
        .host(|tx| {
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", "policy-lead", 1)),
                scope: Some(v1::fallback_policy::Scope::RoleKey("lead".into())),
                primary: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CLAUDE.into(),
                    model_key: ids::MODEL_CLAUDE_OPUS.into(),
                    pool_key: ids::POOL_CLAUDE.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("put lead policy");

    let refused_after_chain =
        dispatch_builtin_tool(&daemon, &agent, "akort.spawn_lead", matching.clone())
            .await
            .expect_err("a configured role chain advertises no pool hint");
    assert!(matches!(refused_after_chain, McpError::PermissionDenied(_)));
    let refused_submit_after_chain = spawn_as_agent(
        Some(v1::Ref {
            kind: "pool".into(),
            id: ids::POOL_CLAUDE.into(),
            ..Default::default()
        }),
        v1::SpawnAction::SpawnLead,
    )
    .await;
    common::assert_rejected(&refused_submit_after_chain, v1::IssueCode::PermissionDenied);

    let owner_receipt = daemon
        .submit(
            &Actor::owner(),
            v1::SpawnRequest {
                meta: common::meta(common::local(), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: "researcher".into(),
                action: Some(v1::SpawnAction::Research as i32),
                task_text: Some("owner research".into()),
                route_ref: Some(v1::Ref {
                    kind: "pool".into(),
                    id: ids::POOL_CLAUDE.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("owner submit");
    common::assert_accepted(&owner_receipt);
    daemon.shutdown();
}

#[test]
fn f227_nested_aliased_non_object_and_malformed_route_refs_are_rejected() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    for (raw, key) in [
        (
            json!({ "instances": [{ "route_ref": { "kind": "pool", "id": "pool-codex" } }] }),
            "route_ref",
        ),
        (
            json!({ "stages": [{ "checks": [{ "route_ref": { "kind": "pool", "id": "pool-codex" } }] }] }),
            "route_ref",
        ),
        (
            json!({ "route_ref": { "kind": "pool", "id": "pool-codex", "route_ref": { "kind": "pool", "id": "pool-codex" } } }),
            "route_ref",
        ),
        (
            json!({ "routeRef": { "kind": "pool", "id": "pool-codex" } }),
            "routeRef",
        ),
        (
            json!({ "route-ref": { "kind": "pool", "id": "pool-codex" } }),
            "route-ref",
        ),
        (
            json!({ "ROUTE_REF": { "kind": "pool", "id": "pool-codex" } }),
            "ROUTE_REF",
        ),
        (json!({ "route_ref_id": "pool-codex" }), "route_ref_id"),
        (
            json!({ "instances": [{ "child_route_ref": "pool-codex" }] }),
            "child_route_ref",
        ),
    ] {
        assert_eq!(
            governance::check_spawn_args(&args(raw.clone()), &advertised),
            Err(SpawnBypass::OverrideKey(key.into())),
            "{raw}"
        );
    }
    for raw in [
        json!("pool-codex"),
        json!(["pool", "pool-codex"]),
        json!(7),
        json!(true),
        json!(""),
        Value::Null,
    ] {
        assert_eq!(
            governance::check_spawn_args(&args(json!({ "route_ref": raw.clone() })), &advertised),
            Err(SpawnBypass::UnsupportedRouteRef),
            "{raw}"
        );
    }
    for (kind, id) in [
        ("pool", ""),
        ("pool", " "),
        ("pool", " pool-codex"),
        ("pool", "pool-codex "),
        ("pools", ""),
        ("pool ", "pool-codex"),
    ] {
        let bad = v1::Ref {
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        };
        assert_eq!(
            governance::authorize_route_ref(Some(&bad), &advertised),
            Err(SpawnBypass::UnsupportedRouteRef),
            "{kind:?}/{id:?}"
        );
    }
}

#[test]
fn f224_once_approvals_are_requester_scoped_and_consumed_once() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let input_a = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-1",
        "agent-1",
        "implementer",
    );
    let input_b = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-1",
        "agent-2",
        "implementer",
    );
    let (id_a, tuple_a) = needs(governance::evaluate(&conn, &input_a, &live, NOW).expect("eval a"));
    let (id_b, _) = needs(governance::evaluate(&conn, &input_b, &live, NOW).expect("eval b"));
    assert_ne!(
        id_a, id_b,
        "each requester holds an independent pending binding"
    );

    governance::decide_approval(&conn, "implementer", &id_a, &tuple_a, true, "owner", NOW)
        .expect("approve a");
    let grant_a = admitted(governance::evaluate(&conn, &input_a, &live, NOW).expect("eval a"));
    assert_eq!(grant_a.approval_id, id_a);
    assert!(matches!(
        governance::evaluate(&conn, &input_b, &live, NOW).expect("eval b"),
        GovernanceDecision::NeedsOwnerApproval { approval_id, .. } if approval_id == id_b
    ));
    governance::recheck_before_dispatch(&conn, &input_a, &live, Some(&grant_a), NOW)
        .expect("first dispatch consumes");
    let state: String = conn
        .query_row(
            "SELECT state FROM model_approval_bindings WHERE approval_id = ?1",
            params![id_a],
            |row| row.get(0),
        )
        .expect("state");
    assert_eq!(state, "used");
    assert!(matches!(
        governance::recheck_before_dispatch(&conn, &input_a, &live, Some(&grant_a), NOW),
        Err(GovernanceError::Stale)
    ));
    let (fresh, _) = needs(governance::evaluate(&conn, &input_a, &live, NOW).expect("eval a"));
    assert_ne!(fresh, id_a);
}

fn assert_mission_scope() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let input_a = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-1",
        "agent-1",
        "implementer",
    );
    let input_b = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-1",
        "agent-2",
        "implementer",
    );
    let other_mission = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-2",
        "agent-3",
        "implementer",
    );
    let (id, tuple) = needs(governance::evaluate(&conn, &input_a, &live, NOW).expect("eval"));
    let grant_id = governance::decide_approval_with_scope(
        &conn,
        "implementer",
        &id,
        &tuple,
        true,
        ApprovalScope::Mission,
        "owner",
        NOW,
    )
    .expect("approve mission")
    .expect("grant row");
    let grant = admitted(governance::evaluate(&conn, &input_a, &live, NOW).expect("eval"));
    assert_eq!(grant.approval_id, grant_id);
    assert_eq!(grant.scope, ApprovalScope::Mission);
    let grant_b = match governance::evaluate(&conn, &input_b, &live, NOW).expect("eval b") {
        GovernanceDecision::Admit {
            approval: Some(grant),
        } => grant,
        other => panic!("same mission should be admitted, got {other:?}"),
    };
    assert_eq!(grant_b.approval_id, grant_id);
    governance::recheck_before_dispatch(&conn, &input_a, &live, Some(&grant), NOW)
        .expect("first dispatch");
    governance::recheck_before_dispatch(&conn, &input_b, &live, Some(&grant_b), NOW)
        .expect("reusable for another agent in the same mission");
    governance::recheck_before_dispatch(&conn, &input_a, &live, Some(&grant), NOW)
        .expect("reusable across dispatches");
    assert!(matches!(
        governance::evaluate(&conn, &other_mission, &live, NOW).expect("other mission"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
}

fn assert_role_scope() {
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let input_a = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-1",
        "agent-1",
        "implementer",
    );
    let input_other_mission = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-2",
        "agent-9",
        "implementer",
    );
    let input_other_role = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-2",
        "agent-9",
        "reviewer",
    );
    let (id, tuple) = needs(governance::evaluate(&conn, &input_a, &live, NOW).expect("eval"));
    let grant_id = governance::decide_approval_with_scope(
        &conn,
        "implementer",
        &id,
        &tuple,
        true,
        ApprovalScope::Role,
        "owner",
        NOW,
    )
    .expect("approve role")
    .expect("grant row");
    let grant = admitted(governance::evaluate(&conn, &input_a, &live, NOW).expect("eval"));
    assert_eq!(grant.approval_id, grant_id);
    assert_eq!(grant.scope, ApprovalScope::Role);
    let cross_mission = match governance::evaluate(&conn, &input_other_mission, &live, NOW)
        .expect("eval other mission")
    {
        GovernanceDecision::Admit {
            approval: Some(grant),
        } => grant,
        other => panic!("role scope should admit across missions, got {other:?}"),
    };
    assert_eq!(cross_mission.approval_id, grant_id);
    governance::recheck_before_dispatch(&conn, &input_a, &live, Some(&grant), NOW)
        .expect("first dispatch");
    governance::recheck_before_dispatch(
        &conn,
        &input_other_mission,
        &live,
        Some(&cross_mission),
        NOW,
    )
    .expect("reusable across missions");
    governance::recheck_before_dispatch(&conn, &input_a, &live, Some(&grant), NOW)
        .expect("reusable across dispatches");
    assert!(matches!(
        governance::evaluate(&conn, &input_other_role, &live, NOW).expect("other role"),
        GovernanceDecision::NeedsOwnerApproval { .. }
    ));
}

#[test]
fn f224_mission_and_role_scopes_admit_reuse_grant_ids_and_stale_on_epochs() {
    assert_mission_scope();
    assert_role_scope();
    for scope in [ApprovalScope::Mission, ApprovalScope::Role] {
        let route = route(SCARCE, Some("high"));
        // revoke grant
        {
            let conn = db();
            let live = Live::healthy();
            let input = input_for(
                DispatchKind::FreshLaunch,
                &route,
                ACCOUNT,
                "mission-1",
                "agent-1",
                "implementer",
            );
            let (id, tuple) = needs(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            let grant_id = governance::decide_approval_with_scope(
                &conn,
                "implementer",
                &id,
                &tuple,
                true,
                scope,
                "owner",
                NOW,
            )
            .expect("approve")
            .expect("grant");
            let grant = admitted(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            governance::revoke_grant(&conn, &grant_id, "owner", NOW).expect("revoke");
            assert!(matches!(
                governance::recheck_before_dispatch(&conn, &input, &live, Some(&grant), NOW),
                Err(GovernanceError::Stale)
            ));
            assert!(matches!(
                governance::evaluate(&conn, &input, &live, NOW).expect("eval"),
                GovernanceDecision::NeedsOwnerApproval { .. }
            ));
        }
        // policy revision bump
        {
            let conn = db();
            let live = Live::healthy();
            let input = input_for(
                DispatchKind::FreshLaunch,
                &route,
                ACCOUNT,
                "mission-1",
                "agent-1",
                "implementer",
            );
            let (id, tuple) = needs(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            governance::decide_approval_with_scope(
                &conn,
                "implementer",
                &id,
                &tuple,
                true,
                scope,
                "owner",
                NOW,
            )
            .expect("approve");
            let grant = admitted(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            governance::put_policy(&conn, "implementer", SCARCE, true, None, NOW).expect("policy");
            assert!(matches!(
                governance::recheck_before_dispatch(&conn, &input, &live, Some(&grant), NOW),
                Err(GovernanceError::Stale)
            ));
            let (_, fresh) = needs(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            assert!(fresh.policy_revision() > 1);
        }
        // account generation bump
        {
            let conn = db();
            let live = Live::healthy();
            let input = input_for(
                DispatchKind::FreshLaunch,
                &route,
                ACCOUNT,
                "mission-1",
                "agent-1",
                "implementer",
            );
            let (id, tuple) = needs(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            governance::decide_approval_with_scope(
                &conn,
                "implementer",
                &id,
                &tuple,
                true,
                scope,
                "owner",
                NOW,
            )
            .expect("approve");
            let grant = admitted(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            bump_generation(&conn, ACCOUNT);
            assert!(matches!(
                governance::recheck_before_dispatch(&conn, &input, &live, Some(&grant), NOW),
                Err(GovernanceError::Stale)
            ));
            let (_, fresh) = needs(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
            assert_eq!(fresh.account_generation(), 2);
        }
    }
}

fn insert_legacy_binding(conn: &Connection, id: &str, approved: bool) {
    let route = route(SCARCE, Some("high"));
    let tuple = tuple(&route, ACCOUNT);
    conn.execute(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
         VALUES (?1, 'implementer', ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
        params![
            id,
            tuple.route_spec(),
            tuple.selected_model(),
            tuple.reasoning_effort(),
            tuple.account_id(),
            tuple.account_generation() as i64,
            tuple.policy_revision() as i64,
            NOW,
        ],
    )
    .expect("legacy pending binding");
    if approved {
        conn.execute(
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = ?2,
               decided_by = 'owner' WHERE approval_id = ?1",
            params![id, NOW + 1],
        )
        .expect("legacy approved binding");
    }
}

#[test]
fn f400_legacy_requesterless_bindings_are_ignored_refused_and_unconsumable() {
    let route = route(SCARCE, Some("high"));
    let tuple = tuple(&route, ACCOUNT);

    let pending_conn = db();
    insert_legacy_binding(&pending_conn, "legacy-pending", false);
    let live = Live::healthy();
    let input = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-1",
        "agent-1",
        "implementer",
    );
    let (fresh, _) =
        needs(governance::evaluate(&pending_conn, &input, &live, NOW).expect("evaluate"));
    assert_ne!(fresh, "legacy-pending");
    let pending_rows: i64 = pending_conn
        .query_row(
            "SELECT COUNT(*) FROM model_approval_bindings WHERE state = 'pending'",
            [],
            |row| row.get(0),
        )
        .expect("pending count");
    assert_eq!(
        pending_rows, 2,
        "a requester-scoped pending row was created"
    );
    assert!(matches!(
        governance::decide_approval(
            &pending_conn,
            "implementer",
            "legacy-pending",
            &tuple,
            true,
            "owner",
            NOW
        ),
        Err(GovernanceError::Stale)
    ));
    let legacy_state: String = pending_conn
        .query_row(
            "SELECT state FROM model_approval_bindings WHERE approval_id = 'legacy-pending'",
            [],
            |row| row.get(0),
        )
        .expect("state");
    assert_eq!(legacy_state, "pending");

    let approved_conn = db();
    insert_legacy_binding(&approved_conn, "legacy-approved", true);
    let (fresh_approved, _) =
        needs(governance::evaluate(&approved_conn, &input, &live, NOW).expect("evaluate"));
    assert_ne!(fresh_approved, "legacy-approved");
    let handed = ApprovedDispatch {
        approval_id: "legacy-approved".into(),
        scope: ApprovalScope::Once,
        tuple: tuple.clone(),
    };
    assert!(matches!(
        governance::recheck_before_dispatch(&approved_conn, &input, &live, Some(&handed), NOW),
        Err(GovernanceError::Stale)
    ));
    assert!(matches!(
        governance::decide_approval(
            &approved_conn,
            "implementer",
            "legacy-approved",
            &tuple,
            true,
            "owner",
            NOW
        ),
        Err(GovernanceError::Stale)
    ));
    let spawn = ResolvedSpawn {
        role: "implementer",
        route_spec: tuple.route_spec(),
        selected_model: tuple.selected_model(),
        reasoning_effort: tuple.reasoning_effort(),
        account_id: tuple.account_id(),
        account_generation: tuple.account_generation() as i64,
        policy_revision: tuple.policy_revision() as i64,
        requester_mission_id: "mission-1",
        requester_agent_id: "agent-1",
    };
    assert!(
        !consume_model_approval(&approved_conn, "legacy-approved", &spawn, NOW).expect("consume")
    );
    let empty = ResolvedSpawn {
        requester_mission_id: "",
        requester_agent_id: "",
        ..spawn
    };
    assert!(
        !consume_model_approval(&approved_conn, "legacy-approved", &empty, NOW).expect("consume")
    );
}

#[test]
fn f216_implicit_default_scarce_policy_consumes_at_revision_one_and_explicit_rows_start_at_two() {
    assert_eq!(
        governance::DEFAULT_POLICY_REVISION,
        IMPLICIT_MODEL_POLICY_REVISION as u64
    );
    let conn = db();
    let live = Live::healthy();
    let route = route(SCARCE, Some("high"));
    let input = input_for(
        DispatchKind::FreshLaunch,
        &route,
        ACCOUNT,
        "mission-1",
        "agent-1",
        "implementer",
    );
    let (id, tuple) = needs(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
    assert_eq!(tuple.policy_revision(), 1);
    assert_eq!(
        governance::load_policy(&conn, "implementer", SCARCE)
            .expect("policy")
            .policy_revision,
        1
    );
    governance::decide_approval(&conn, "implementer", &id, &tuple, true, "owner", NOW)
        .expect("approve");
    let grant = admitted(governance::evaluate(&conn, &input, &live, NOW).expect("eval"));
    let policy = governance::recheck_before_dispatch(&conn, &input, &live, Some(&grant), NOW)
        .expect("default revision-1 approval consumes");
    assert_eq!(policy.policy_revision, 1);
    assert!(policy.require_owner_approval);

    let explicit_conn = db();
    let (id, tuple) =
        needs(governance::evaluate(&explicit_conn, &input, &live, NOW).expect("eval"));
    governance::decide_approval(
        &explicit_conn,
        "implementer",
        &id,
        &tuple,
        true,
        "owner",
        NOW,
    )
    .expect("approve");
    let grant = admitted(governance::evaluate(&explicit_conn, &input, &live, NOW).expect("eval"));
    assert_eq!(
        governance::put_policy(&explicit_conn, "implementer", SCARCE, true, None, NOW)
            .expect("explicit policy"),
        2
    );
    assert!(matches!(
        governance::recheck_before_dispatch(&explicit_conn, &input, &live, Some(&grant), NOW),
        Err(GovernanceError::Stale)
    ));
    let (_, fresh) = needs(governance::evaluate(&explicit_conn, &input, &live, NOW).expect("eval"));
    assert_eq!(fresh.policy_revision(), 2);
}

#[tokio::test]
async fn f228_f218_executed_model_check_uses_dispatched_policy_and_persists_guardrails() {
    let dir = common::TestDir::new("gov-f218");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment("env-test", "env-test")
            .with_clock(common::clock()),
    )
    .expect("open");
    let ungated = EffectivePolicy {
        require_owner_approval: false,
        min_remaining_quota_pct: None,
        policy_revision: 1,
    };
    let outcome = daemon
        .host(move |tx| {
            let plain_route = route("gpt-6.2", Some("high"));
            let plain_input = input(DispatchKind::FreshLaunch, &plain_route, ACCOUNT);
            Ok(governance::record_executed_model_check(
                tx,
                "mission-1",
                Some("node-1"),
                &plain_input,
                &ungated,
                "gpt-5-mini",
            ))
        })
        .await
        .expect("host")
        .expect("commit");
    let ExecutedModelCheck::Surfaced(surfaced) = outcome.expect("non-strict surfaces") else {
        panic!("expected surfaced mismatch");
    };
    assert_eq!(surfaced.authorized_model, "gpt-6.2");
    assert_eq!(surfaced.executed_model, "gpt-5-mini");

    let reviewer_route = route("gpt-6.2", Some("high"));
    let outcome = daemon
        .host(move |tx| {
            let reviewer = input_for(
                DispatchKind::WarmReviewer,
                &reviewer_route,
                ACCOUNT,
                "mission-1",
                "agent-1",
                "reviewer",
            );
            Ok(governance::record_executed_model_check(
                tx,
                "mission-1",
                Some("node-2"),
                &reviewer,
                &ungated,
                "gpt-5-mini",
            ))
        })
        .await
        .expect("host")
        .expect("strict rejection still commits its guardrail");
    assert!(matches!(
        outcome,
        Err(GovernanceError::ExecutedModelMismatch(_))
    ));

    let scarce_route = route(SCARCE, Some("high"));
    let dispatched = EffectivePolicy::default_for(SCARCE);
    assert!(dispatched.require_owner_approval);
    daemon
        .host(move |tx| {
            governance::put_policy(
                tx.sql,
                "implementer",
                SCARCE,
                false,
                None,
                tx.now.timestamp_millis(),
            )
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("relax policy");
    let relaxed = daemon
        .query_ledger(move |conn| Ok(governance::load_policy(conn, "implementer", SCARCE)))
        .await
        .expect("read")
        .expect("policy");
    assert!(!relaxed.require_owner_approval);
    let scarce_route_for_host = scarce_route.clone();
    let outcome = daemon
        .host(move |tx| {
            let scarce_input = input(DispatchKind::FreshLaunch, &scarce_route_for_host, ACCOUNT);
            Ok(governance::record_executed_model_check(
                tx,
                "mission-1",
                Some("node-3"),
                &scarce_input,
                &dispatched,
                "gpt-5-mini",
            ))
        })
        .await
        .expect("host")
        .expect("gate commit");
    assert!(
        matches!(outcome, Err(GovernanceError::ExecutedModelMismatch(_))),
        "dispatched policy still fails closed after the policy row relaxed"
    );
    assert!(matches!(
        governance::verify_executed_model(
            &input(DispatchKind::FreshLaunch, &scarce_route, ACCOUNT),
            &dispatched,
            "gpt-5-mini"
        ),
        Err(GovernanceError::ExecutedModelMismatch(_))
    ));

    let guardrails = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT mission_id, plan_node_id, detail FROM guardrail_events
                 WHERE kind = 'executed_model_mismatch' ORDER BY plan_node_id",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("guardrails");
    assert_eq!(guardrails.len(), 3);
    assert_eq!(guardrails[0].1.as_deref(), Some("node-1"));
    assert_eq!(guardrails[1].1.as_deref(), Some("node-2"));
    assert_eq!(guardrails[2].1.as_deref(), Some("node-3"));
    for (index, (mission_id, _, detail)) in guardrails.iter().enumerate() {
        assert_eq!(mission_id, "mission-1");
        let detail: Value =
            serde_json::from_str(detail.as_deref().expect("detail json")).expect("detail");
        assert_eq!(
            detail["role"],
            if index == 1 {
                "reviewer"
            } else {
                "implementer"
            }
        );
        assert_eq!(detail["executed_model"], "gpt-5-mini");
        assert!(detail["authorized_model"].is_string());
        assert!(detail["route_spec"].is_string());
        assert_eq!(detail["account_id"], ACCOUNT);
    }
    daemon.shutdown();
}

#[tokio::test]
async fn governance_rpcs_set_get_approve_and_deny_models() {
    let dir = common::TestDir::new("gov-rpcs");
    let daemon = common::open_seeded(&dir, common::clock());
    let owner = common::owner();

    let default_policy = daemon
        .read_model_approval_policy(
            &owner,
            v1::GetModelApprovalPolicyRequest {
                role_key: "implementer".into(),
                model_key: SCARCE.into(),
                ..Default::default()
            },
        )
        .await
        .expect("default policy");
    assert!(default_policy.require_owner_approval);
    assert_eq!(default_policy.min_remaining_quota_pct, None);
    assert_eq!(default_policy.policy_revision, 1);

    let explicit = daemon
        .submit(
            &owner,
            v1::SetModelApprovalPolicyRequest {
                meta: common::meta(common::local(), 0),
                policy: Some(v1::ModelApprovalPolicy {
                    role_key: "implementer".into(),
                    model_key: SCARCE.into(),
                    require_owner_approval: false,
                    min_remaining_quota_pct: Some(20),
                    policy_revision: 1,
                }),
            },
        )
        .await
        .expect("set policy");
    common::assert_accepted(&explicit);
    assert_eq!(explicit.revision, 2);
    let read = daemon
        .read_model_approval_policy(
            &owner,
            v1::GetModelApprovalPolicyRequest {
                role_key: "implementer".into(),
                model_key: SCARCE.into(),
                ..Default::default()
            },
        )
        .await
        .expect("read explicit");
    assert!(!read.require_owner_approval);
    assert_eq!(read.min_remaining_quota_pct, Some(20));
    assert_eq!(read.policy_revision, 2);

    let conflict = daemon
        .submit(
            &owner,
            v1::SetModelApprovalPolicyRequest {
                meta: common::meta(common::local(), 1),
                policy: Some(v1::ModelApprovalPolicy {
                    role_key: "implementer".into(),
                    model_key: SCARCE.into(),
                    require_owner_approval: true,
                    min_remaining_quota_pct: None,
                    policy_revision: 2,
                }),
            },
        )
        .await
        .expect("conflict receipt");
    common::assert_rejected(&conflict, v1::IssueCode::RevisionConflict);
    let updated = daemon
        .submit(
            &owner,
            v1::SetModelApprovalPolicyRequest {
                meta: common::meta(common::local(), 2),
                policy: Some(v1::ModelApprovalPolicy {
                    role_key: "implementer".into(),
                    model_key: SCARCE.into(),
                    require_owner_approval: true,
                    min_remaining_quota_pct: None,
                    policy_revision: 2,
                }),
            },
        )
        .await
        .expect("update policy");
    common::assert_accepted(&updated);
    assert_eq!(updated.revision, 3);

    let account = ids::ACCOUNT_CLAUDE_TEAM;
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority,
                       refresh_owner, home_path, created_at_ms, updated_at_ms)
                     VALUES (?1, 'claude', 'user-approve', 'local', 0, 'local_harness', ?2, ?3, ?3)",
                    params![account, format!("/state/accounts/claude/{account}"), tx.now.timestamp_millis()],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed source");
    let high_route = route(SCARCE, Some("high"));
    let low_route = route(SCARCE, Some("low"));
    let (approval_id, tuple) = daemon
        .host(move |tx| {
            let account = ids::ACCOUNT_CLAUDE_TEAM;
            let input = input_for(
                DispatchKind::FreshLaunch,
                &high_route,
                account,
                "mission-1",
                "agent-1",
                "implementer",
            );
            let live = Live::healthy();
            let now = tx.now.timestamp_millis();
            let decision = governance::evaluate(tx.sql, &input, &live, now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            let (approval_id, tuple) = needs(decision);
            Ok((approval_id, tuple))
        })
        .await
        .expect("host")
        .expect("pending");
    let binding = v1::ModelApprovalBinding {
        route_spec: tuple.route_spec().to_owned(),
        selected_model: tuple.selected_model().to_owned(),
        reasoning_effort: tuple.reasoning_effort().to_owned(),
        account_id: tuple.account_id().to_owned(),
        account_generation: tuple.account_generation(),
        policy_revision: tuple.policy_revision(),
        role_key: "implementer".into(),
    };
    let mut stale_binding = binding.clone();
    stale_binding.reasoning_effort = "low".into();
    let stale = daemon
        .submit(
            &owner,
            v1::ApproveModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: approval_id.clone(),
                binding: Some(stale_binding),
            },
        )
        .await
        .expect("stale receipt");
    common::assert_rejected(&stale, v1::IssueCode::RevisionConflict);

    let approved = daemon
        .submit(
            &owner,
            v1::ApproveModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: approval_id.clone(),
                binding: Some(binding),
            },
        )
        .await
        .expect("approve");
    common::assert_accepted(&approved);
    let approved_twice = daemon
        .submit(
            &owner,
            v1::ApproveModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: approval_id.clone(),
                binding: Some(v1::ModelApprovalBinding {
                    route_spec: tuple.route_spec().to_owned(),
                    selected_model: tuple.selected_model().to_owned(),
                    reasoning_effort: tuple.reasoning_effort().to_owned(),
                    account_id: tuple.account_id().to_owned(),
                    account_generation: tuple.account_generation(),
                    policy_revision: tuple.policy_revision(),
                    role_key: "implementer".into(),
                }),
            },
        )
        .await
        .expect("second approve receipt");
    common::assert_rejected(&approved_twice, v1::IssueCode::RevisionConflict);
    let state: String = daemon
        .query_ledger(move |conn| {
            Ok(conn.query_row(
                "SELECT state FROM model_approval_bindings WHERE approval_id = ?1",
                [approval_id],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("state");

    let low_route_for_host = low_route.clone();
    let deny_id = daemon
        .host(move |tx| {
            let account = ids::ACCOUNT_CLAUDE_TEAM;
            let input = input_for(
                DispatchKind::FreshLaunch,
                &low_route_for_host,
                account,
                "mission-1",
                "agent-2",
                "implementer",
            );
            let live = Live::healthy();
            let now = tx.now.timestamp_millis();
            let decision = governance::evaluate(tx.sql, &input, &live, now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            let (id, _) = needs(decision);
            Ok(id)
        })
        .await
        .expect("host")
        .expect("pending low");
    let denied = daemon
        .submit(
            &owner,
            v1::DenyModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: deny_id.clone(),
            },
        )
        .await
        .expect("deny");
    common::assert_accepted(&denied);
    let denied_again = daemon
        .submit(
            &owner,
            v1::DenyModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: deny_id.clone(),
            },
        )
        .await
        .expect("deny again");
    common::assert_rejected(&denied_again, v1::IssueCode::RevisionConflict);
    let denied_unknown = daemon
        .submit(
            &owner,
            v1::DenyModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: "missing-approval".into(),
            },
        )
        .await
        .expect("deny unknown");
    common::assert_rejected(&denied_unknown, v1::IssueCode::NotFound);
    let (fresh_low, _) = daemon
        .host(move |tx| {
            let account = ids::ACCOUNT_CLAUDE_TEAM;
            let input = input_for(
                DispatchKind::FreshLaunch,
                &low_route,
                account,
                "mission-1",
                "agent-2",
                "implementer",
            );
            let live = Live::healthy();
            let now = tx.now.timestamp_millis();
            let decision = governance::evaluate(tx.sql, &input, &live, now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(needs(decision))
        })
        .await
        .expect("host")
        .expect("fresh low");
    assert_eq!(state, "approved");
    assert_ne!(fresh_low, deny_id);
    daemon.shutdown();
}

struct GovSpecs;

impl LaunchSpecSource for GovSpecs {
    fn launch_spec(
        &self,
        _state: &akort_daemon::state::DaemonState,
        _key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec::default())
    }
}

#[tokio::test]
async fn f219_f228_pool_runner_gate_blocks_until_approved_and_verifies_dispatched_model() {
    let dir = common::TestDir::new("gov-runner-gate");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
            .with_clock(common::clock()),
    )
    .expect("open daemon");
    let key = SessionKey {
        agent_id: "a1".into(),
        harness_key: "claude".into(),
        provider_key: "claude".into(),
        account_key: "acct".into(),
    };
    let seed_key = key.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "thread-a1".into(),
                role_key: "implementer".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            tx.internal().agents.insert(
                "a1".into(),
                AgentMeta {
                    mission_id: "mission-1".into(),
                    turn_generation: 0,
                    ..Default::default()
                },
            );
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", "acct", 1)),
                harness_key: "claude".into(),
                label: "acct".into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            let meta = AccountMeta {
                aimd_window: 8,
                aimd_capacity: 8,
                ..Default::default()
            };
            tx.internal().accounts.insert("acct".into(), meta);
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", "a1", 1)),
                agent_id: "a1".into(),
                account_key: "acct".into(),
                generation: 1,
                route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: "claude".into(),
                    model_key: SCARCE.into(),
                    pool_key: "claude-pool".into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                ..Default::default()
            });
            let _ = seed_key;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");

    let adapter = Arc::new(FakeAdapter::new(
        "claude",
        RuntimeClass::PerSessionSubprocess,
    ));
    let registry = RuntimeTable::empty().with(adapter.clone());
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            common::clock(),
            Arc::new(ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(GovSpecs)),
    );
    let runner = Arc::new(PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator.clone(),
        Arc::new(TurnLedger::new(daemon.clone())),
    ));

    let spec = LaunchSpec::default();
    let binding = SessionBinding::fresh(adapter.prepare(&key, &spec).await.expect("prepare"));
    let launch = adapter.spawn(&key, &spec, &binding).await.expect("spawn");
    let warm_key = key.clone();
    store::write(&daemon, move |tx| {
        store::create_warm(tx, &warm_key, &launch, 0)
    })
    .await
    .expect("warm");

    let dispatch_turn = |runner: Arc<PoolRunner>,
                         daemon: Arc<AkortDaemon>,
                         intent_key: String,
                         turn: u64| {
        let daemon = daemon.clone();
        let intent_key_for_tx = intent_key.clone();
        async move {
            daemon
                .host(move |tx| {
                    tx.sql
                        .execute(
                            "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                             VALUES (?1, 'send_agent', x'7B7D', 'claimed', 1, 0, 'agents', 'a1')
                             ON CONFLICT(intent_key) DO UPDATE SET state = 'claimed', claim_generation = claim_generation + 1",
                            [&intent_key_for_tx],
                        )
                        .expect("outbox claim");
                    if let Some(meta) = tx.internal().agents.get_mut("a1") {
                        meta.active_attempt = None;
                    }
                    Ok(())
                })
                .await
                .expect("host")
                .expect("claim");
            let authorization = store::write(&daemon, |tx| {
                Ok(match store::check_dispatch(tx, "a1") {
                    akort_daemon::harness::session_store::DispatchCheck::Authorized(auth) => auth,
                    other => panic!("not authorized: {other:?}"),
                })
            })
            .await
            .expect("authorize");
            runner
                .dispatch(AgentDispatch {
                    intent_key,
                    claim_generation: 1,
                    agent_id: "a1".into(),
                    thread_id: "thread-a1".into(),
                    turn_id: format!("turn-a1-{turn}"),
                    turn_generation: turn,
                    command_id: format!("cmd-{turn}"),
                    action: AgentDispatchAction::Send {
                        payload_text: "hello".into(),
                    },
                    origin: None,
                    authorization: Some(authorization),
                })
                .await
        }
    };

    let legacy_before: i64 = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM account_sources WHERE account_id = 'acct'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("legacy source absent");
    assert_eq!(
        legacy_before, 0,
        "F535 no account_sources row is pre-seeded"
    );

    let refused = dispatch_turn(runner.clone(), daemon.clone(), "intent-1".into(), 1)
        .await
        .expect_err("scarce model without approval is refused before delivery");
    assert!(
        matches!(refused, DispatchError::NotExecuted(ref reason) if reason.contains("model governance gate refused")),
        "{refused:?}"
    );
    assert!(
        adapter.delivered_turns().is_empty(),
        "refused dispatch never reaches deliver_turn"
    );
    assert!(
        runner.dispatched_policy("intent-1").is_none(),
        "refused dispatch retains no admitted governance"
    );

    let route = v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: "claude".into(),
        model_key: SCARCE.into(),
        pool_key: "claude-pool".into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let approval_id = daemon
        .host(move |tx| {
            let now = tx.now.timestamp_millis();
            tx.sql
                .execute(
                    "INSERT OR IGNORE INTO account_sources (account_id, provider, provider_account_id,
                       source_kind, priority, enabled, refresh_owner, home_path, generation,
                       created_at_ms, updated_at_ms)
                     VALUES ('acct', 'claude', 'legacy:acct', 'local', 100, 1, 'local_harness',
                             '/legacy/accounts/acct', 1, ?1, ?1)",
                    params![now],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            let tuple = ApprovalTuple::new(
                &route,
                "claude",
                "acct",
                None,
                1,
                governance::DEFAULT_POLICY_REVISION,
            )
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            let id = "approval-legacy-on-demand".to_owned();
            tx.sql
                .execute(
                    "INSERT INTO model_approval_bindings
                       (approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                        account_generation, policy_revision, state, requested_at_ms,
                        requester_mission_id, requester_agent_id, scope)
                     VALUES (?1, 'implementer', ?2, ?3, ?4, ?5, 1, ?6, 'pending', ?7, 'mission-1', 'a1', 'once')",
                    params![
                        id,
                        tuple.route_spec(),
                        tuple.selected_model(),
                        tuple.reasoning_effort(),
                        tuple.account_id(),
                        tuple.policy_revision() as i64,
                        now
                    ],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            governance::decide_approval(tx.sql, "implementer", &id, &tuple, true, "owner", now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(id)
        })
        .await
        .expect("host")
        .expect("approve");
    let _ = approval_id;
    dispatch_turn(runner.clone(), daemon.clone(), "intent-2".into(), 2)
        .await
        .expect("approved dispatch delivers");
    let account_sources: (i64, i64) = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT generation, enabled FROM account_sources WHERE account_id = 'acct'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .expect("legacy source");
    assert_eq!(
        account_sources,
        (1, 1),
        "F219 legacy account source is provisioned at generation 1 on demand"
    );
    assert_eq!(adapter.delivered_turns().len(), 1);
    let policy = runner
        .dispatched_policy("intent-2")
        .expect("dispatched policy retained");
    assert!(policy.require_owner_approval);

    let matched = runner
        .verify_executed_model("intent-2", SCARCE)
        .await
        .expect("matching model verifies");
    assert_eq!(matched, ExecutedModelCheck::Matches);

    daemon
        .host(|tx| {
            governance::put_policy(
                tx.sql,
                "implementer",
                SCARCE,
                false,
                None,
                tx.now.timestamp_millis(),
            )
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("relax policy");
    let mismatch = runner
        .verify_executed_model("intent-2", "gpt-5-mini")
        .await
        .expect_err("dispatched policy still fails closed after relaxation");
    let ExecutedModelMismatch {
        authorized_model,
        executed_model,
        account_id,
        ..
    } = match mismatch {
        GovernanceError::ExecutedModelMismatch(mismatch) => *mismatch,
        other => panic!("expected mismatch, got {other:?}"),
    };
    assert_eq!(authorized_model, SCARCE);
    assert_eq!(executed_model, "gpt-5-mini");
    assert_eq!(account_id, "acct");
    let guardrails: i64 = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM guardrail_events
                 WHERE kind = 'executed_model_mismatch' AND mission_id = 'mission-1'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("guardrails");
    assert_eq!(guardrails, 1);

    daemon
        .host(|tx| {
            let now = tx.now.timestamp_millis();
            governance::put_policy(tx.sql, "implementer", SCARCE, true, None, now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            tx.sql
                .execute(
                    "UPDATE account_sources SET generation = generation + 1 WHERE account_id = 'acct'",
                    [],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("bump generation");
    let stale = dispatch_turn(runner.clone(), daemon.clone(), "intent-3".into(), 3)
        .await
        .expect_err("bumped generation stales the prior approval before delivery");
    assert!(
        matches!(stale, DispatchError::NotExecuted(ref reason) if reason.contains("model governance gate refused")),
        "{stale:?}"
    );
    assert_eq!(adapter.delivered_turns().len(), 1);
    daemon.shutdown();
}

#[tokio::test]
async fn f244_reconcile_route_endpoints_bumps_source_generation_for_every_mutation() {
    let dir = common::TestDir::new("gov-f244");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
            .with_clock(common::clock()),
    )
    .expect("open daemon");
    daemon
        .host(|tx| {
            for account in ["acct-a", "acct-b"] {
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", account, 1)),
                    harness_key: ids::HARNESS_LOCAL_V1.into(),
                    label: account.into(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                });
                let meta = AccountMeta {
                    endpoint: Some(AccountEndpoint {
                        url: "https://old.example/v1".into(),
                        secret: Some(SecretRef::Env("OLD_KEY".into())),
                    }),
                    ..Default::default()
                };
                tx.internal().accounts.insert(account.into(), meta);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed accounts");
    let endpoint = |url: &str, secret: Option<SecretRef>| AccountEndpoint {
        url: url.into(),
        secret,
    };
    let first = BTreeMap::from([
        (
            "acct-a".to_owned(),
            endpoint("https://a.example/v1", Some(SecretRef::Env("KEY_A".into()))),
        ),
        (
            "acct-b".to_owned(),
            endpoint(
                "https://b.example/v1",
                Some(SecretRef::File("/secret/key".into())),
            ),
        ),
    ]);
    assert_eq!(
        reconcile_route_endpoints(&daemon, &first)
            .await
            .expect("reconcile"),
        2
    );
    let rows: Vec<(String, String, Option<String>, i64, i64)> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT account_id, provider, secret_ref, generation, enabled FROM account_sources ORDER BY account_id",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("rows");
    assert_eq!(
        rows,
        vec![
            (
                "acct-a".into(),
                "local_v1".into(),
                Some("vault:env/KEY_A".into()),
                1,
                1
            ),
            (
                "acct-b".into(),
                "local_v1".into(),
                Some("vault:file//secret/key".into()),
                1,
                1
            ),
        ],
        "F219 legacy endpoints get generation 1 and vault secret refs"
    );
    assert_eq!(
        reconcile_route_endpoints(&daemon, &first)
            .await
            .expect("noop"),
        0
    );
    let generations = |daemon: Arc<AkortDaemon>| async move {
        daemon
            .query_ledger(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT account_id, generation, enabled FROM account_sources ORDER BY account_id",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .expect("generations")
    };
    assert_eq!(
        generations(daemon.clone()).await,
        vec![("acct-a".into(), 1, 1), ("acct-b".into(), 1, 1)]
    );
    let changed = BTreeMap::from([(
        "acct-a".to_owned(),
        endpoint(
            "https://a2.example/v1",
            Some(SecretRef::Env("KEY_A".into())),
        ),
    )]);
    reconcile_route_endpoints(&daemon, &changed)
        .await
        .expect("update a");
    assert_eq!(
        generations(daemon.clone()).await,
        vec![("acct-a".into(), 2, 1), ("acct-b".into(), 2, 1)],
        "endpoint mutation and retirement both bump generation while enabled tracks owner disablement"
    );
    let long_secret = format!("vault-ish-{}", "x".repeat(600));
    let hashed = BTreeMap::from([(
        "acct-a".to_owned(),
        endpoint("https://a2.example/v1", Some(SecretRef::Env(long_secret))),
    )]);
    reconcile_route_endpoints(&daemon, &hashed)
        .await
        .expect("long secret");
    let secret_ref: String = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT secret_ref FROM account_sources WHERE account_id = 'acct-a'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("secret_ref");
    assert!(
        secret_ref.starts_with("vault:sha256/"),
        "F219 hashes an overlong secret ref: {secret_ref}"
    );
    assert_eq!(
        generations(daemon.clone()).await,
        vec![("acct-a".into(), 3, 1), ("acct-b".into(), 2, 1)]
    );
    daemon.shutdown();
}

#[test]
fn f528_null_route_ref_is_rejected_as_unsupported() {
    let advertised = BTreeSet::from(["pool-codex".to_owned()]);
    assert_eq!(
        governance::check_spawn_args(&args(json!({ "route_ref": null })), &advertised),
        Err(SpawnBypass::UnsupportedRouteRef)
    );
}

struct GovRig {
    dir: common::TestDir,
    daemon: Arc<AkortDaemon>,
    adapter: Arc<FakeAdapter>,
    ledger: Arc<TurnLedger>,
    runner: Arc<PoolRunner>,
    _key: SessionKey,
}

fn claude_route(model: &str, effort: Option<&str>) -> v1::RouteTarget {
    let mut r = route(model, effort);
    r.harness_key = "claude".into();
    r.pool_key = "claude-pool".into();
    r
}

impl GovRig {
    async fn new(label: &str) -> Self {
        let dir = common::TestDir::new(label);
        let daemon = AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
                .with_clock(common::clock()),
        )
        .expect("open daemon");
        let key = SessionKey {
            agent_id: "a1".into(),
            harness_key: "claude".into(),
            provider_key: "claude".into(),
            account_key: "acct".into(),
        };
        daemon
            .host(|tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "a1", 1)),
                    thread_id: "thread-a1".into(),
                    role_key: "implementer".into(),
                    state: Some(v1::AgentState::Waiting as i32),
                    ..Default::default()
                });
                tx.internal().agents.insert(
                    "a1".into(),
                    AgentMeta {
                        mission_id: "mission-1".into(),
                        turn_id: "turn-a1-1".into(),
                        turn_generation: 1,
                        turn_settled: true,
                        ..Default::default()
                    },
                );
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", "acct", 1)),
                    harness_key: "claude".into(),
                    label: "acct".into(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                });
                tx.internal().accounts.insert(
                    "acct".into(),
                    AccountMeta {
                        aimd_window: 8,
                        aimd_capacity: 8,
                        ..Default::default()
                    },
                );
                tx.put(v1::Pin {
                    r#ref: Some(tx.make_ref("pins", "a1", 1)),
                    agent_id: "a1".into(),
                    account_key: "acct".into(),
                    generation: 1,
                    route: Some(claude_route("claude-sonnet", None)),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let adapter = Arc::new(FakeAdapter::new(
            "claude",
            RuntimeClass::PerSessionSubprocess,
        ));
        let registry = RuntimeTable::empty().with(adapter.clone());
        let hibernator = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                common::clock(),
                Arc::new(ProcfsHost),
            )
            .with_registry(&registry)
            .with_launch_specs(Arc::new(GovSpecs)),
        );
        let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
        let runner = Arc::new(PoolRunner::new(
            daemon.clone(),
            &registry,
            hibernator,
            ledger.clone(),
        ));
        let spec = LaunchSpec::default();
        let binding = SessionBinding::fresh(adapter.prepare(&key, &spec).await.expect("prepare"));
        let launch = adapter.spawn(&key, &spec, &binding).await.expect("spawn");
        let warm_key = key.clone();
        store::write(&daemon, move |tx| {
            store::create_warm(tx, &warm_key, &launch, 0)
        })
        .await
        .expect("warm");
        Self {
            dir,
            daemon,
            adapter,
            ledger,
            runner,
            _key: key,
        }
    }

    async fn edit(&self, edit: impl FnOnce(&mut akort_daemon::storage::Tx) + Send + 'static) {
        self.daemon
            .host(move |tx| {
                edit(tx);
                Ok(())
            })
            .await
            .expect("host")
            .expect("edit");
    }

    async fn authorize(&self, intent_key: &str, turn: u64) -> store::DispatchAuthorization {
        let key = intent_key.to_owned();
        self.daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                         VALUES (?1, 'send_agent', x'7B7D', 'claimed', 1, 0, 'agents', 'a1')
                         ON CONFLICT(intent_key) DO UPDATE SET state = 'claimed', claim_generation = claim_generation + 1",
                        [&key],
                    )
                    .expect("outbox claim");
                if let Some(meta) = tx.internal().agents.get_mut("a1") {
                    meta.active_attempt = None;
                    meta.turn_id = format!("turn-a1-{turn}");
                    meta.turn_generation = turn;
                    meta.turn_settled = false;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("claim");
        store::write(&self.daemon, |tx| {
            Ok(match store::check_dispatch(tx, "a1") {
                store::DispatchCheck::Authorized(auth) => auth,
                other => panic!("not authorized: {other:?}"),
            })
        })
        .await
        .expect("authorize")
    }

    async fn dispatch_with(
        &self,
        intent_key: String,
        turn: u64,
        authorization: store::DispatchAuthorization,
        action: AgentDispatchAction,
    ) -> Result<akort_daemon::mission::DispatchAck, DispatchError> {
        self.runner
            .dispatch(AgentDispatch {
                intent_key,
                claim_generation: 1,
                agent_id: "a1".into(),
                thread_id: "thread-a1".into(),
                turn_id: format!("turn-a1-{turn}"),
                turn_generation: turn,
                command_id: format!("cmd-{turn}"),
                action,
                origin: None,
                authorization: Some(authorization),
            })
            .await
    }

    async fn dispatch_turn(
        &self,
        intent_key: &str,
        turn: u64,
    ) -> Result<akort_daemon::mission::DispatchAck, DispatchError> {
        let authorization = self.authorize(intent_key, turn).await;
        self.dispatch_with(
            intent_key.to_owned(),
            turn,
            authorization,
            AgentDispatchAction::Send {
                payload_text: "hello".into(),
            },
        )
        .await
    }

    async fn settle_attempt(&self, intent_key: &str, turn: u64, executed_model: &str) -> Settled {
        let attempt = TurnAttempt {
            intent_key: intent_key.to_owned(),
            turn_id: format!("turn-a1-{turn}"),
            turn_generation: turn,
        };
        self.ledger.started(intent_key).await;
        self.ledger.record_usage(
            "a1",
            &attempt,
            UsageSample {
                session: Some(SampleSession {
                    harness_key: "claude".into(),
                    provider_key: "claude".into(),
                    account_key: "acct".into(),
                    session_gen: 1,
                }),
                call: Some(CallUsage {
                    call_key: format!("call-{turn}"),
                    model_key: executed_model.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let mut ticket = self.ledger.ticket(intent_key).expect("tracked");
        self.ledger.settled("a1", &attempt, TurnOutcome::Completed);
        let report = self.ledger.tick().await;
        assert!(!report.failed, "tick committed: {report:?}");
        ticket.try_settled().expect("settled in this tick")
    }
}

impl Drop for GovRig {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = &self.dir;
    }
}

async fn insert_approved_once(
    daemon: &AkortDaemon,
    approval_id: &str,
    route: &v1::RouteTarget,
    adapter_key: &str,
    account: &str,
    role: &str,
) {
    let route = route.clone();
    let approval_id = approval_id.to_owned();
    let adapter_key = adapter_key.to_owned();
    let account = account.to_owned();
    let role = role.to_owned();
    daemon
        .host(move |tx| {
            let now = tx.now.timestamp_millis();
            tx.sql
                .execute(
                    "INSERT OR IGNORE INTO account_sources (account_id, provider, provider_account_id,
                       source_kind, priority, enabled, refresh_owner, home_path, generation,
                       created_at_ms, updated_at_ms)
                     VALUES (?1, 'claude', ?2, 'local', 100, 1, 'local_harness', ?3, 1, ?4, ?4)",
                    params![
                        account,
                        format!("legacy:{account}"),
                        format!("/legacy/accounts/{account}"),
                        now
                    ],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            let tuple =
                ApprovalTuple::new(&route, &adapter_key, &account, None, 1, 1).expect("tuple");
            tx.sql
                .execute(
                    "INSERT INTO model_approval_bindings
                       (approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                        account_generation, policy_revision, state, requested_at_ms,
                        requester_mission_id, requester_agent_id, scope)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 1, 'pending', ?7, 'mission-1', 'a1', 'once')",
                    params![
                        approval_id,
                        role,
                        tuple.route_spec(),
                        tuple.selected_model(),
                        tuple.reasoning_effort(),
                        tuple.account_id(),
                        now
                    ],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            governance::decide_approval(tx.sql, &role, &approval_id, &tuple, true, "owner", now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("approve once");
}

async fn binding_state(daemon: &AkortDaemon, approval_id: &str) -> String {
    let id = approval_id.to_owned();
    daemon
        .query_ledger(move |conn| {
            Ok(conn.query_row(
                "SELECT state FROM model_approval_bindings WHERE approval_id = ?1",
                [id],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("binding state")
}

async fn mismatch_guardrails(daemon: &AkortDaemon) -> i64 {
    daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM guardrail_events WHERE kind = 'executed_model_mismatch'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("guardrails")
}

#[tokio::test]
async fn f519_restart_on_unapproved_gated_route_is_refused_before_deliver_turn() {
    let rig = GovRig::new("gov-f519-restart").await;
    rig.edit(|tx| {
        let mut pin = tx.get::<v1::Pin>("a1").cloned().expect("pin");
        pin.route = Some(claude_route(SCARCE, None));
        tx.put(pin);
    })
    .await;
    let calls_before = rig.adapter.calls().len();
    let authorization = rig.authorize("restart-1", 1).await;
    let refused = rig
        .dispatch_with(
            "restart-1".into(),
            1,
            authorization,
            AgentDispatchAction::RestartAgent {
                context_policy: v1::ContextPolicy::Fresh,
            },
        )
        .await
        .expect_err("unapproved gated restart is refused");
    assert!(
        matches!(refused, DispatchError::NotExecuted(ref reason) if reason.contains("model governance gate refused")),
        "{refused:?}"
    );
    assert!(rig.adapter.delivered_turns().is_empty());
    assert_eq!(
        rig.adapter.calls().len(),
        calls_before,
        "no retire or launch"
    );
    assert!(rig.runner.dispatched_policy("restart-1").is_none());
}

#[tokio::test]
async fn f520_missing_route_identity_fields_fail_closed_before_deliver_turn() {
    type Edit = fn(&mut v1::Agent, &mut v1::RouteTarget, &mut AgentMeta);
    let cases: [(&str, Edit); 3] = [
        ("model", |_, route, _| route.model_key.clear()),
        ("role", |agent, _, _| agent.role_key.clear()),
        ("mission", |_, _, meta| meta.mission_id.clear()),
    ];
    for (label, edit) in cases {
        let rig = GovRig::new(&format!("gov-f520-{label}")).await;
        rig.edit(move |tx| {
            let mut agent = tx.get::<v1::Agent>("a1").cloned().expect("agent");
            let mut pin = tx.get::<v1::Pin>("a1").cloned().expect("pin");
            let mut meta = tx.internal_ref().agents.get("a1").cloned().expect("meta");
            edit(&mut agent, pin.route.as_mut().expect("route"), &mut meta);
            tx.put(agent);
            tx.put(pin);
            tx.internal().agents.insert("a1".into(), meta);
        })
        .await;
        let refused = rig
            .dispatch_turn("intent-1", 1)
            .await
            .expect_err("missing identity fails closed");
        assert!(
            matches!(refused, DispatchError::NotExecuted(ref reason) if reason.contains("route identity")),
            "{label}: {refused:?}"
        );
        assert!(rig.adapter.delivered_turns().is_empty(), "{label}");
    }
}

#[tokio::test]
async fn f526_unhonored_effort_is_refused_and_leaves_the_once_approval_approved() {
    let rig = GovRig::new("gov-f526-effort").await;
    let high = claude_route(SCARCE, Some("high"));
    rig.edit({
        let high = high.clone();
        move |tx| {
            let mut pin = tx.get::<v1::Pin>("a1").cloned().expect("pin");
            pin.route = Some(high);
            tx.put(pin);
        }
    })
    .await;
    insert_approved_once(
        &rig.daemon,
        "approval-high",
        &high,
        "claude",
        "acct",
        "implementer",
    )
    .await;
    let refused = rig
        .dispatch_turn("intent-1", 1)
        .await
        .expect_err("effort cannot be enforced");
    assert!(
        matches!(refused, DispatchError::NotExecuted(ref reason) if reason.contains("reasoning effort")),
        "{refused:?}"
    );
    assert!(rig.adapter.delivered_turns().is_empty());
    assert_eq!(
        binding_state(&rig.daemon, "approval-high").await,
        "approved",
        "the rejected dispatch never consumes the approval"
    );
}

#[tokio::test]
async fn f523_full_account_with_no_window_still_delivers_its_existing_pin() {
    let rig = GovRig::new("gov-f523-full").await;
    rig.edit(|tx| {
        let mut account = tx.get::<v1::Account>("acct").cloned().expect("account");
        account.slots_used = Some(1);
        account.slots_total = Some(1);
        tx.put(account);
        if let Some(meta) = tx.internal().accounts.get_mut("acct") {
            meta.aimd_window = 1;
            meta.aimd_capacity = 1;
        }
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "busy", 1)),
            thread_id: "thread-busy".into(),
            state: Some(v1::AgentState::Running as i32),
            ..Default::default()
        });
        tx.internal()
            .agents
            .insert("busy".into(), Default::default());
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", "busy", 1)),
            agent_id: "busy".into(),
            account_key: "acct".into(),
            generation: 1,
            ..Default::default()
        });
        let in_flight = InFlight::read(tx, "").expect("in flight");
        assert_eq!(in_flight.on("acct"), 1);
        let now = tx.now.timestamp_millis();
        assert!(!akort_daemon::scheduler::account_admits(
            tx.state(),
            &in_flight,
            "acct",
            now
        ));
    })
    .await;
    rig.dispatch_turn("intent-1", 1)
        .await
        .expect("existing pin delivers despite full slots and consumed launch window");
    assert_eq!(rig.adapter.delivered_turns().len(), 1);
}

#[tokio::test]
async fn f540_fence_movement_blocks_delivery_and_leaves_the_once_approval_approved() {
    for stopped in [false, true] {
        let rig = GovRig::new(if stopped {
            "gov-f540-stopped"
        } else {
            "gov-f540-stale"
        })
        .await;
        let scarce = claude_route(SCARCE, None);
        rig.edit({
            let scarce = scarce.clone();
            move |tx| {
                let mut pin = tx.get::<v1::Pin>("a1").cloned().expect("pin");
                pin.route = Some(scarce);
                tx.put(pin);
            }
        })
        .await;
        insert_approved_once(
            &rig.daemon,
            "approval-fence",
            &scarce,
            "claude",
            "acct",
            "implementer",
        )
        .await;
        let authorization = rig.authorize("intent-1", 1).await;
        if stopped {
            rig.edit(|tx| {
                let mut agent = tx.get::<v1::Agent>("a1").cloned().expect("agent");
                agent.state = Some(v1::AgentState::Stopped as i32);
                tx.put(agent);
            })
            .await;
        } else {
            rig.edit(|tx| {
                let mut pin = tx.get::<v1::Pin>("a1").cloned().expect("pin");
                pin.generation += 1;
                tx.put(pin);
            })
            .await;
        }
        let failed = rig
            .dispatch_with(
                "intent-1".into(),
                1,
                authorization,
                AgentDispatchAction::Send {
                    payload_text: "hello".into(),
                },
            )
            .await
            .expect_err("moved fence blocks delivery");
        assert!(
            matches!(
                failed,
                DispatchError::NotExecuted(_) | DispatchError::Transient(_)
            ),
            "{failed:?}"
        );
        assert!(rig.adapter.delivered_turns().is_empty());
        assert_eq!(
            binding_state(&rig.daemon, "approval-fence").await,
            "approved"
        );
    }
}

#[tokio::test]
async fn f521_settle_blocks_mismatches_on_dispatched_policy_and_surfaces_lenient_ones() {
    let rig = GovRig::new("gov-f521-relaxed").await;
    let scarce = claude_route(SCARCE, None);
    rig.edit({
        let scarce = scarce.clone();
        move |tx| {
            let mut pin = tx.get::<v1::Pin>("a1").cloned().expect("pin");
            pin.route = Some(scarce);
            tx.put(pin);
        }
    })
    .await;
    insert_approved_once(
        &rig.daemon,
        "approval-settle",
        &scarce,
        "claude",
        "acct",
        "implementer",
    )
    .await;
    rig.dispatch_turn("intent-1", 1)
        .await
        .expect("approved gated dispatch delivers");
    assert!(rig.runner.dispatched_policy("intent-1").is_some());
    rig.edit(|tx| {
        governance::put_policy(
            tx.sql,
            "implementer",
            SCARCE,
            false,
            None,
            tx.now.timestamp_millis(),
        )
        .expect("relax policy");
    })
    .await;
    let settled = rig.settle_attempt("intent-1", 1, "gpt-5-mini").await;
    assert_eq!(settled, Settled::MismatchBlocked);
    assert_eq!(mismatch_guardrails(&rig.daemon).await, 1);
    assert!(rig.runner.dispatched_policy("intent-1").is_none());
    let state = rig
        .daemon
        .read(|s| s.get::<v1::Agent>("a1").and_then(|a| a.state));
    assert_eq!(state, Some(v1::AgentState::Failed as i32));

    let strict = GovRig::new("gov-f521-strict").await;
    strict
        .edit(|tx| {
            let mut agent = tx.get::<v1::Agent>("a1").cloned().expect("agent");
            agent.role_key = "reviewer".into();
            tx.put(agent);
        })
        .await;
    strict
        .dispatch_turn("intent-1", 1)
        .await
        .expect("strict ungated dispatch delivers");
    let settled = strict.settle_attempt("intent-1", 1, "gpt-5-mini").await;
    assert_eq!(settled, Settled::MismatchBlocked);
    assert_eq!(mismatch_guardrails(&strict.daemon).await, 1);

    let lenient = GovRig::new("gov-f521-lenient").await;
    lenient
        .dispatch_turn("intent-1", 1)
        .await
        .expect("lenient dispatch delivers");
    let settled = lenient.settle_attempt("intent-1", 1, "gpt-5-mini").await;
    assert_eq!(settled, Settled::Settled);
    assert_eq!(mismatch_guardrails(&lenient.daemon).await, 1);
    let state = lenient
        .daemon
        .read(|s| s.get::<v1::Agent>("a1").and_then(|a| a.state));
    assert_ne!(state, Some(v1::AgentState::Failed as i32));
}

#[tokio::test]
async fn f556_real_quota_window_sub_percent_floor_needs_approval() {
    let set_quotas = |daemon: Arc<AkortDaemon>, used: f64| async move {
        daemon
            .host(move |tx| {
                for account in [ids::ACCOUNT_CLAUDE_TEAM, ids::ACCOUNT_CLAUDE_MAX] {
                    let key = format!("quota-{account}-5h");
                    tx.put(v1::QuotaWindow {
                        r#ref: Some(tx.make_ref("quotas", &key, 1)),
                        account_key: account.to_owned(),
                        window_key: "five_hour".to_owned(),
                        used_fraction: used,
                        resets_at: None,
                        measured_at: None,
                    });
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("set quota");
    };
    let dir = common::TestDir::new("gov-f556-quota");
    let daemon = common::open_seeded(&dir, common::clock());
    install_implementer_primary(&daemon, ids::MODEL_CLAUDE_OPUS).await;
    daemon
        .host(|tx| {
            let now = tx.now.timestamp_millis();
            governance::put_policy(
                tx.sql,
                "implementer",
                ids::MODEL_CLAUDE_OPUS,
                false,
                Some(1),
                now,
            )
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("floor policy");
    let spawn_once = |daemon: Arc<AkortDaemon>| async move {
        let mut request = parked_implementer_spawn("");
        request.task_text = None;
        daemon
            .submit(&Actor::owner(), request)
            .await
            .expect("spawn")
    };
    set_quotas(daemon.clone(), 0.995).await;
    let half_percent = spawn_once(daemon.clone()).await;
    common::assert_accepted(&half_percent);
    let parked = half_percent.result.expect("child").id;
    let state = daemon.read(|s| s.get::<v1::Agent>(&parked).and_then(|row| row.state));
    assert_eq!(state, Some(v1::AgentState::NeedsYou as i32));
    let (_, binding) = pending_model_request(&daemon, &parked).await;
    assert_eq!(binding.selected_model, ids::MODEL_CLAUDE_OPUS);

    set_quotas(daemon.clone(), 0.99).await;
    let one_percent = spawn_once(daemon.clone()).await;
    common::assert_accepted(&one_percent);
    let admitted = one_percent.result.expect("child").id;
    assert!(
        daemon.read(|s| s.get::<v1::Pin>(&admitted).is_some()),
        "1% remaining meets the floor and admits without approval"
    );

    set_quotas(daemon.clone(), 1.0).await;
    let hard_cap = spawn_once(daemon.clone()).await;
    common::assert_rejected(&hard_cap, v1::IssueCode::GateBlocked);
    daemon.shutdown();
}

#[tokio::test]
async fn f555_local_v1_route_retirement_preserves_enabled_and_restore_uses_new_generation() {
    let dir = common::TestDir::new("gov-f555-route");
    let daemon = common::open_seeded(&dir, common::clock());
    let account = ids::ACCOUNT_STUDIO_GPU;
    daemon
        .host(move |tx| {
            if let Some(mut row) = tx.get::<v1::Account>(account).cloned() {
                row.slots_used = Some(0);
                row.slots_total = Some(8);
                tx.put(row);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("clear slots");
    let a = AccountEndpoint {
        url: "https://route-a.example/v1".into(),
        secret: None,
    };
    let a_wanted = BTreeMap::from([(account.to_owned(), a.clone())]);
    reconcile_route_endpoints(&daemon, &a_wanted)
        .await
        .expect("add route");
    let local_route = v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_LOCAL_V1.into(),
        model_key: ids::MODEL_QWEN.into(),
        pool_key: ids::POOL_STUDIO_GPU.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    daemon
        .host(move |tx| {
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                primary: Some(local_route),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("local policy");
    let spawn_once = |daemon: Arc<AkortDaemon>| async move {
        let mut request = parked_implementer_spawn("");
        request.task_text = None;
        daemon
            .submit(&Actor::owner(), request)
            .await
            .expect("spawn")
    };
    let read_source = |daemon: Arc<AkortDaemon>| async move {
        daemon
            .query_ledger(move |conn| {
                Ok(conn.query_row(
                    "SELECT generation, enabled FROM account_sources WHERE account_id = ?1",
                    [account],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )?)
            })
            .await
            .expect("source row")
    };
    assert_eq!(read_source(daemon.clone()).await, (1, 1));
    let added = spawn_once(daemon.clone()).await;
    common::assert_accepted(&added);
    let added_child = added.result.expect("child").id;
    assert_eq!(
        daemon.read(|state| state
            .get::<v1::Pin>(&added_child)
            .and_then(|pin| pin.route.as_ref())
            .map(|route| route.model_key.clone())),
        Some(ids::MODEL_QWEN.into())
    );
    reconcile_route_endpoints(&daemon, &BTreeMap::new())
        .await
        .expect("retire route");
    assert_eq!(read_source(daemon.clone()).await, (2, 1));
    assert_eq!(
        daemon.read(|state| state.internal.accounts[account].endpoint.clone()),
        None,
        "retiring the route clears the stored endpoint"
    );
    let refused = spawn_once(daemon.clone()).await;
    common::assert_rejected(&refused, v1::IssueCode::InvalidArgument);
    reconcile_route_endpoints(&daemon, &a_wanted)
        .await
        .expect("restore route");
    assert_eq!(read_source(daemon.clone()).await, (3, 1));
    let restored = spawn_once(daemon.clone()).await;
    common::assert_accepted(&restored);
    let restored_child = restored.result.expect("child").id;
    assert_eq!(
        daemon.read(|state| state
            .get::<v1::Pin>(&restored_child)
            .and_then(|pin| pin.route.as_ref())
            .map(|route| route.model_key.clone())),
        Some(ids::MODEL_QWEN.into()),
        "the restored route endpoint is usable again"
    );
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE account_sources SET enabled = 0 WHERE account_id = ?1",
                    [account],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("owner disables");
    reconcile_route_endpoints(&daemon, &BTreeMap::new())
        .await
        .expect("retire after disable");
    assert_eq!(read_source(daemon.clone()).await, (4, 0));
    reconcile_route_endpoints(&daemon, &a_wanted)
        .await
        .expect("restore while disabled");
    assert_eq!(
        read_source(daemon.clone()).await,
        (5, 0),
        "owner disablement survives route restore"
    );
    let disabled = spawn_once(daemon.clone()).await;
    assert_eq!(
        common::phase(&disabled),
        v1::ReceiptPhase::Rejected,
        "an owner-disabled source stays disabled after route restore"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn f561_retired_local_v1_endpoint_refuses_delivery_for_existing_pin() {
    let dir = common::TestDir::new("gov-f561-local-pin");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
            .with_clock(common::clock()),
    )
    .expect("open daemon");
    let account = "acct-local";
    let key = SessionKey {
        agent_id: "a1".into(),
        harness_key: ids::HARNESS_LOCAL_V1.into(),
        provider_key: ids::HARNESS_LOCAL_V1.into(),
        account_key: account.into(),
    };
    let local_route = v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_LOCAL_V1.into(),
        model_key: "llama-3".into(),
        pool_key: "local-pool".into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let route_for_seed = local_route.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "thread-a1".into(),
                role_key: "implementer".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            tx.internal().agents.insert(
                "a1".into(),
                AgentMeta {
                    mission_id: "mission-1".into(),
                    turn_id: "turn-a1-1".into(),
                    turn_generation: 1,
                    turn_settled: true,
                    ..Default::default()
                },
            );
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", account, 1)),
                harness_key: ids::HARNESS_LOCAL_V1.into(),
                label: account.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal().accounts.insert(
                account.into(),
                AccountMeta {
                    aimd_window: 8,
                    aimd_capacity: 8,
                    ..Default::default()
                },
            );
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", "a1", 1)),
                agent_id: "a1".into(),
                account_key: account.into(),
                generation: 1,
                route: Some(route_for_seed),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    let endpoint = AccountEndpoint {
        url: "https://gpu.example/v1".into(),
        secret: None,
    };
    reconcile_route_endpoints(
        &daemon,
        &BTreeMap::from([(account.to_owned(), endpoint.clone())]),
    )
    .await
    .expect("add local route");
    assert_eq!(
        daemon.read(|state| state.internal.accounts[account].endpoint.clone()),
        Some(endpoint),
    );
    let adapter = Arc::new(FakeAdapter::new(
        ids::HARNESS_LOCAL_V1,
        RuntimeClass::PerSessionSubprocess,
    ));
    let registry = RuntimeTable::empty().with(adapter.clone());
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            common::clock(),
            Arc::new(ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(GovSpecs)),
    );
    let runner = Arc::new(PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator,
        Arc::new(TurnLedger::manual(daemon.clone())),
    ));
    let spec = LaunchSpec::default();
    let binding = SessionBinding::fresh(adapter.prepare(&key, &spec).await.expect("prepare"));
    let launch = adapter.spawn(&key, &spec, &binding).await.expect("spawn");
    let warm_key = key.clone();
    store::write(&daemon, move |tx| {
        store::create_warm(tx, &warm_key, &launch, 0)
    })
    .await
    .expect("warm");
    let dispatch_turn = |intent_key: String, turn: u64| {
        let runner = runner.clone();
        let daemon = daemon.clone();
        let intent_key_for_tx = intent_key.clone();
        async move {
            daemon
                .host(move |tx| {
                    tx.sql
                        .execute(
                            "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                             VALUES (?1, 'send_agent', x'7B7D', 'claimed', 1, 0, 'agents', 'a1')
                             ON CONFLICT(intent_key) DO UPDATE SET state = 'claimed', claim_generation = claim_generation + 1",
                            [&intent_key_for_tx],
                        )
                        .expect("outbox claim");
                    if let Some(meta) = tx.internal().agents.get_mut("a1") {
                        meta.active_attempt = None;
                        meta.turn_id = format!("turn-a1-{turn}");
                        meta.turn_generation = turn;
                        meta.turn_settled = false;
                    }
                    Ok(())
                })
                .await
                .expect("host")
                .expect("claim");
            let authorization = store::write(&daemon, |tx| {
                Ok(match store::check_dispatch(tx, "a1") {
                    akort_daemon::harness::session_store::DispatchCheck::Authorized(auth) => auth,
                    other => panic!("not authorized: {other:?}"),
                })
            })
            .await
            .expect("authorize");
            runner
                .dispatch(AgentDispatch {
                    intent_key,
                    claim_generation: 1,
                    agent_id: "a1".into(),
                    thread_id: "thread-a1".into(),
                    turn_id: format!("turn-a1-{turn}"),
                    turn_generation: turn,
                    command_id: format!("cmd-{turn}"),
                    action: AgentDispatchAction::Send {
                        payload_text: "hello".into(),
                    },
                    origin: None,
                    authorization: Some(authorization),
                })
                .await
        }
    };
    dispatch_turn("intent-1".into(), 1)
        .await
        .expect("active local route delivers the existing pin");
    assert_eq!(adapter.delivered_turns().len(), 1);
    reconcile_route_endpoints(&daemon, &BTreeMap::new())
        .await
        .expect("retire local route");
    assert_eq!(
        daemon.read(|state| state.internal.accounts[account].endpoint.clone()),
        None,
        "retiring every local-v1 flag clears the endpoint"
    );
    let delivered_before = adapter.delivered_turns().len();
    let refused = dispatch_turn("intent-2".into(), 2)
        .await
        .expect_err("retired local route refuses delivery for the existing pin");
    assert!(
        matches!(refused, DispatchError::NotExecuted(_)),
        "expected NotExecuted, got {refused:?}"
    );
    assert_eq!(
        adapter.delivered_turns().len(),
        delivered_before,
        "zero new turns reached the adapter after retirement"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn f552_stopping_unpinned_parked_spawn_stays_stopped_after_decision() {
    for approve in [true, false] {
        let dir = common::TestDir::new("gov-f552-stopped");
        let daemon = common::open_seeded(&dir, common::clock());
        install_implementer_scarce_policy(&daemon).await;
        let receipt = daemon
            .submit(&Actor::owner(), parked_implementer_spawn("parked task"))
            .await
            .expect("submit");
        common::assert_accepted(&receipt);
        let child = receipt.result.expect("child").id;
        assert!(daemon.read(|s| s.get::<v1::Pin>(&child).is_none()));
        let stopped = daemon
            .submit(
                &Actor::owner(),
                v1::StopAgentRequest {
                    meta: common::meta(common::entity(&child), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("stop");
        common::assert_accepted(&stopped);
        let (request_id, binding) = pending_model_request(&daemon, &child).await;
        let decided = decide_model(&daemon, &request_id, &binding, approve).await;
        common::assert_accepted(&decided);
        let (state, pin) = daemon.read(|s| {
            (
                s.get::<v1::Agent>(&child).and_then(|agent| agent.state),
                s.get::<v1::Pin>(&child).cloned(),
            )
        });
        assert_eq!(
            state,
            Some(v1::AgentState::Stopped as i32),
            "approve={approve}"
        );
        assert!(
            pin.is_none(),
            "approve={approve}: no pin for a stopped spawn"
        );
        daemon.shutdown();
    }
}

async fn spawn_claude_agent(daemon: &AkortDaemon, primary: &str, settle_first: bool) -> String {
    install_implementer_primary(daemon, primary).await;
    let mut request = parked_implementer_spawn("");
    request.task_text = None;
    let receipt = daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("spawn");
    common::assert_accepted(&receipt);
    let child = receipt.result.expect("child").id;
    if settle_first {
        common::end_turn(daemon, &child)
            .await
            .expect("settle first turn");
    }
    child
}

#[tokio::test]
async fn f553_f554_cross_account_route_approval_settles_original_and_leaves_idle() {
    for approve in [true, false] {
        let dir = common::TestDir::new("gov-f553-f554");
        let daemon = common::open_seeded(&dir, common::clock());
        let child = spawn_claude_agent(&daemon, ids::MODEL_CLAUDE_OPUS, true).await;
        let before = daemon.read(|s| s.get::<v1::Pin>(&child).cloned().expect("pin"));
        let other_account = if before.account_key == ids::ACCOUNT_CLAUDE_TEAM {
            ids::ACCOUNT_CLAUDE_MAX
        } else {
            ids::ACCOUNT_CLAUDE_TEAM
        };
        let command_id = uuid::Uuid::now_v7().to_string();
        let switched = daemon
            .submit(
                &Actor::owner(),
                v1::SetAgentRouteRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: command_id.clone(),
                        device_id: "desktop-local".into(),
                        target: Some(common::entity(&child)),
                        ..Default::default()
                    }),
                    agent_id: child.clone(),
                    target_route: Some(claude_route(SCARCE, None)),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                    apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                    expected_generation: before.generation,
                    target_account_key: Some(other_account.into()),
                },
            )
            .await
            .expect("set route");
        common::assert_accepted(&switched);
        assert_eq!(common::phase(&switched), v1::ReceiptPhase::Accepted);
        let (request_id, binding) = pending_model_request(&daemon, &child).await;
        let decided = decide_model(&daemon, &request_id, &binding, approve).await;
        common::assert_accepted(&decided);
        let (agent, meta, pin) = daemon.read(|s| {
            (
                s.get::<v1::Agent>(&child).cloned().expect("agent"),
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        let stored = stored_receipt(&daemon, &command_id).await;
        if approve {
            assert_eq!(common::phase(&stored), v1::ReceiptPhase::Completed);
            assert_eq!(
                pin.route.as_ref().map(|r| r.model_key.as_str()),
                Some(SCARCE)
            );
        } else {
            assert_eq!(common::phase(&stored), v1::ReceiptPhase::Rejected);
            assert_eq!(common::issue(&stored), Some(v1::IssueCode::GateBlocked));
            assert_eq!(pin, before);
        }
        assert_eq!(
            agent.state,
            Some(v1::AgentState::Waiting as i32),
            "approve={approve}"
        );
        assert!(meta.turn_settled, "idle agent is ready for next send");
        let sent = send_request(&daemon, &child, "next message").await;
        common::assert_accepted(&sent);
        daemon.shutdown();
    }
}

#[tokio::test]
async fn f558_deferred_next_turn_route_switch_parks_after_first_turn_settles() {
    let dir = common::TestDir::new("gov-f558-next-turn");
    let daemon = common::open_seeded(&dir, common::clock());
    let child = spawn_claude_agent(&daemon, ids::MODEL_CLAUDE_OPUS, false).await;
    let (turn, pin_generation) = daemon.active_turn(&child).expect("active turn");
    let turn_generation = daemon.active_turn_generation(&child).expect("turn gen");
    let (state, settled) = daemon.read(|s| {
        (
            s.get::<v1::Agent>(&child).and_then(|agent| agent.state),
            s.internal.agents[&child].turn_settled,
        )
    });
    assert_eq!(state, Some(v1::AgentState::Running as i32));
    assert!(
        !settled,
        "turn 1 is still active when NextTurn is submitted"
    );
    let before = daemon.read(|s| s.get::<v1::Pin>(&child).cloned().expect("pin"));
    let command_id = uuid::Uuid::now_v7().to_string();
    let queued = daemon
        .submit(
            &Actor::owner(),
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: command_id.clone(),
                    device_id: "desktop-local".into(),
                    target: Some(common::entity(&child)),
                    ..Default::default()
                }),
                agent_id: child.clone(),
                target_route: Some(claude_route("claude-sonnet", None)),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: before.generation,
                target_account_key: Some(ids::ACCOUNT_CLAUDE_TEAM.into()),
            },
        )
        .await
        .expect("defer next-turn switch");
    common::assert_accepted(&queued);
    assert_eq!(common::phase(&queued), v1::ReceiptPhase::Accepted);
    let pending = daemon
        .read(|s| s.internal.agents[&child].pending_route.clone())
        .expect("deferred route");
    assert_eq!(pending.command_id, command_id);
    daemon
        .host(|tx| {
            governance::put_policy(
                tx.sql,
                "implementer",
                "claude-sonnet",
                true,
                None,
                tx.now.timestamp_millis(),
            )
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("gate target");
    daemon
        .turn_boundary(&child, &turn, turn_generation, pin_generation)
        .await
        .expect("settle first turn");
    let parked = daemon
        .read(|s| s.internal.agents[&child].pending_route.clone())
        .expect("pending after settlement");
    assert_eq!(parked.command_id, command_id);
    let (request_id, binding) = pending_model_request(&daemon, &child).await;
    assert_eq!(binding.selected_model, "claude-sonnet");
    assert_eq!(
        stored_receipt(&daemon, &command_id).await.revision,
        before.generation,
        "original accepted receipt revision stays intact while parked"
    );
    assert_eq!(pending_model_request_count(&daemon, &child).await, 1);
    let prove_stale = |generation: bool| {
        let daemon = daemon.clone();
        let request_id = request_id.clone();
        let binding = binding.clone();
        async move {
            let account = binding.account_id.clone();
            daemon
                .host(move |tx| {
                    if generation {
                        tx.sql
                            .execute(
                                "UPDATE account_sources SET generation = generation + 1
                                 WHERE account_id = ?1",
                                [&account],
                            )
                            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
                    } else {
                        governance::put_policy(
                            tx.sql,
                            "implementer",
                            "claude-sonnet",
                            true,
                            None,
                            tx.now.timestamp_millis(),
                        )
                        .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
                    }
                    Ok(())
                })
                .await
                .expect("host")
                .expect("stale setup");
            let receipt = decide_model(&daemon, &request_id, &binding, true).await;
            assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Rejected);
            assert_eq!(
                common::issue(&receipt),
                Some(v1::IssueCode::RevisionConflict)
            );
        }
    };
    prove_stale(true).await;
    prove_stale(false).await;
    daemon.shutdown();
}

#[tokio::test]
async fn f529_approve_model_rejects_stale_generation_or_policy_revision_card() {
    for (label, bump_generation) in [("gov-f529-generation", true), ("gov-f529-policy", false)] {
        let dir = common::TestDir::new(label);
        let daemon = common::open_seeded(&dir, common::clock());
        install_implementer_scarce_policy(&daemon).await;
        let receipt = daemon
            .submit(&Actor::owner(), parked_implementer_spawn("parked task"))
            .await
            .expect("submit");
        common::assert_accepted(&receipt);
        let child = receipt.result.expect("child").id;
        let (request_id, binding) = pending_model_request(&daemon, &child).await;
        let account_id = binding.account_id.clone();
        if bump_generation {
            daemon
                .host(move |tx| {
                    tx.sql
                        .execute(
                            "UPDATE account_sources SET generation = generation + 1
                             WHERE account_id = ?1",
                            [account_id.as_str()],
                        )
                        .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
                    Ok(())
                })
                .await
                .expect("host")
                .expect("bump generation");
        } else {
            daemon
                .host(|tx| {
                    governance::put_policy(
                        tx.sql,
                        "implementer",
                        SCARCE,
                        true,
                        None,
                        tx.now.timestamp_millis(),
                    )
                    .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
                    Ok(())
                })
                .await
                .expect("host")
                .expect("bump policy");
        }
        let stale = decide_model(&daemon, &request_id, &binding, true).await;
        assert_eq!(common::phase(&stale), v1::ReceiptPhase::Rejected, "{label}");
        assert_eq!(
            common::issue(&stale),
            Some(v1::IssueCode::RevisionConflict),
            "{label}"
        );
        daemon.shutdown();
    }
}

#[test]
fn f538_subpercent_remaining_quota_triggers_floor_not_hard_cap() {
    let conn = db();
    governance::put_policy(&conn, "implementer", "gpt-6.2", false, Some(5), NOW).expect("floor");
    let r = route("gpt-6.2", None);
    let launch = input(DispatchKind::FreshLaunch, &r, ACCOUNT);
    let live = Live::healthy();
    live.quota.set(Some(1));
    assert!(
        matches!(
            governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"),
            GovernanceDecision::NeedsOwnerApproval { .. }
        ),
        "a positive sub-percent remainder is a quota floor, not a hard cap"
    );
    live.quota.set(Some(0));
    assert_eq!(
        governance::evaluate(&conn, &launch, &live, NOW).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::HardCap)
    );
}

#[tokio::test]
async fn f524_reconcile_preserves_disabled_and_unrelated_sources() {
    let dir = common::TestDir::new("gov-f524");
    let daemon = common::open_seeded(&dir, common::clock());
    daemon
        .host(|tx| {
            for (account, provider, home) in [
                (ids::ACCOUNT_CLAUDE_MAX, "claude", "/state/claude-max"),
                (ids::ACCOUNT_NORTH, "codex", "/state/codex-north"),
            ] {
                tx.sql
                    .execute(
                        "INSERT INTO account_sources (account_id, provider, provider_account_id,
                           source_kind, priority, enabled, refresh_owner, home_path, created_at_ms,
                           updated_at_ms)
                         VALUES (?1, ?2, ?3, 'local', 0, 1, 'local_harness', ?4, 0, 0)",
                        params![account, provider, format!("local-{provider}"), home],
                    )
                    .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            }
            tx.sql
                .execute(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id,
                       source_kind, priority, enabled, refresh_owner, home_path, base_url, secret_ref,
                       generation, created_at_ms, updated_at_ms)
                     VALUES ('acct-disabled-v1', 'local_v1', 'legacy:acct-disabled-v1', 'custom', 100,
                             0, 'none', NULL, 'https://same.example/v1', NULL, 1, 0, 0)",
                    [],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed sources");
    reconcile_route_endpoints(&daemon, &BTreeMap::new())
        .await
        .expect("empty reconcile");
    let rows: Vec<(String, i64, i64)> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT account_id, generation, enabled FROM account_sources ORDER BY account_id",
            )?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("rows");
    assert_eq!(
        rows,
        vec![
            ("acct-disabled-v1".into(), 1, 0),
            (ids::ACCOUNT_CLAUDE_MAX.into(), 1, 1),
            (ids::ACCOUNT_NORTH.into(), 1, 1),
        ]
    );
    let wanted = BTreeMap::from([(
        "acct-disabled-v1".to_owned(),
        AccountEndpoint {
            url: "https://same.example/v1".into(),
            secret: Some(SecretRef::Env("NEW_KEY".into())),
        },
    )]);
    reconcile_route_endpoints(&daemon, &wanted)
        .await
        .expect("disabled mutation");
    let (generation, enabled, secret): (i64, i64, Option<String>) = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT generation, enabled, secret_ref FROM account_sources
                 WHERE account_id = 'acct-disabled-v1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .await
        .expect("disabled row");
    assert_eq!(
        (generation, enabled, secret),
        (2, 0, Some("vault:env/NEW_KEY".into()))
    );

    daemon
        .host(|tx| {
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", "acct-disabled", 1)),
                harness_key: "codex".into(),
                label: "acct-disabled".into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal().accounts.insert(
                "acct-disabled".into(),
                AccountMeta {
                    pool_key: ids::POOL_CODEX_ATLAS.into(),
                    endpoint: Some(AccountEndpoint {
                        url: "https://new.example/v1".into(),
                        secret: None,
                    }),
                    ..Default::default()
                },
            );
            tx.sql
                .execute(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id,
                       source_kind, priority, enabled, refresh_owner, home_path, base_url, secret_ref,
                       generation, created_at_ms, updated_at_ms)
                     VALUES ('acct-disabled', 'codex', 'legacy:acct-disabled', 'local', 100, 0,
                             'local_harness', '/legacy/accounts/acct-disabled', NULL, NULL, 2, 0, 0)",
                    [],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed disabled");
    let receipt = daemon
        .submit(
            &Actor::owner(),
            v1::ConnectAccountRequest {
                meta: common::meta(common::entity(ids::POOL_CODEX_ATLAS), 0),
                host_profile_ref: Some(v1::Ref {
                    kind: "codex".into(),
                    id: "acct-disabled".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("connect");
    common::assert_accepted(&receipt);
    let (generation, enabled): (i64, i64) = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT generation, enabled FROM account_sources WHERE account_id = 'acct-disabled'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .expect("connect row");
    assert_eq!(
        (generation, enabled),
        (3, 0),
        "connect preserves enabled = 0"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn f536_reconcile_round_trip_stales_approval_and_failed_sync_rolls_back() {
    let dir = common::TestDir::new("gov-f536");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
            .with_clock(common::clock()),
    )
    .expect("open");
    let endpoint = |url: &str, key: &str| AccountEndpoint {
        url: url.into(),
        secret: Some(SecretRef::Env(key.into())),
    };
    let a = endpoint("https://a.example/v1", "KEY_A");
    let b = endpoint("https://b.example/v1", "KEY_B");
    daemon
        .host({
            let a = a.clone();
            move |tx| {
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", "acct", 1)),
                    harness_key: ids::HARNESS_LOCAL_V1.into(),
                    label: "acct".into(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                });
                tx.internal().accounts.insert(
                    "acct".into(),
                    AccountMeta {
                        pool_key: ids::POOL_STUDIO_GPU.into(),
                        endpoint: Some(a),
                        ..Default::default()
                    },
                );
                Ok(())
            }
        })
        .await
        .expect("host")
        .expect("seed");
    let map = |endpoint: AccountEndpoint| BTreeMap::from([("acct".to_owned(), endpoint)]);
    reconcile_route_endpoints(&daemon, &map(a.clone()))
        .await
        .expect("reconcile A");
    daemon
        .host(|tx| {
            governance::put_policy(
                tx.sql,
                "implementer",
                ids::MODEL_QWEN,
                true,
                None,
                tx.now.timestamp_millis(),
            )
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("policy");
    let approved = daemon
        .host({
            let a = a.clone();
            move |tx| {
                let mut local = route(ids::MODEL_QWEN, None);
                local.harness_key = ids::HARNESS_LOCAL_V1.into();
                local.pool_key = ids::POOL_STUDIO_GPU.into();
                let fingerprint = governance::endpoint_fingerprint(&a);
                let mut launch = input(DispatchKind::FreshLaunch, &local, "acct");
                launch.adapter_key = governance::LOCAL_V1_ADAPTER;
                launch.endpoint_fingerprint = Some(&fingerprint);
                let live = Live::healthy();
                *live.fingerprint.borrow_mut() = Some(fingerprint.clone());
                let (approval_id, tuple) = needs(
                    governance::evaluate(tx.sql, &launch, &live, tx.now.timestamp_millis())
                        .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?,
                );
                governance::decide_approval(
                    tx.sql,
                    "implementer",
                    &approval_id,
                    &tuple,
                    true,
                    "owner",
                    tx.now.timestamp_millis(),
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
                Ok(admitted(
                    governance::evaluate(tx.sql, &launch, &live, tx.now.timestamp_millis())
                        .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?,
                ))
            }
        })
        .await
        .expect("host")
        .expect("approved");
    reconcile_route_endpoints(&daemon, &map(b))
        .await
        .expect("reconcile B");
    reconcile_route_endpoints(&daemon, &map(a.clone()))
        .await
        .expect("reconcile A again");
    let (stale, fresh) = daemon
        .host({
            let a = a.clone();
            move |tx| {
                let mut local = route(ids::MODEL_QWEN, None);
                local.harness_key = ids::HARNESS_LOCAL_V1.into();
                local.pool_key = ids::POOL_STUDIO_GPU.into();
                let fingerprint = governance::endpoint_fingerprint(&a);
                let mut launch = input(DispatchKind::FreshLaunch, &local, "acct");
                launch.adapter_key = governance::LOCAL_V1_ADAPTER;
                launch.endpoint_fingerprint = Some(&fingerprint);
                let live = Live::healthy();
                *live.fingerprint.borrow_mut() = Some(fingerprint.clone());
                let now = tx.now.timestamp_millis();
                let recheck = governance::recheck_before_dispatch(
                    tx.sql,
                    &launch,
                    &live,
                    Some(&approved),
                    now,
                );
                let fresh = match governance::evaluate(tx.sql, &launch, &live, now)
                    .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?
                {
                    GovernanceDecision::NeedsOwnerApproval { tuple, .. } => {
                        tuple.account_generation()
                    }
                    other => panic!("expected owner approval, got {other:?}"),
                };
                Ok((matches!(recheck, Err(GovernanceError::Stale)), fresh))
            }
        })
        .await
        .expect("host")
        .expect("stale and fresh");
    assert!(stale, "A -> B -> A leaves the generation-1 approval stale");
    assert_eq!(fresh, 3);

    let rollback_dir = common::TestDir::new("gov-f536-rollback");
    let rollback = AkortDaemon::open(
        DaemonConfig::new(rollback_dir.path())
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
            .with_clock(common::clock()),
    )
    .expect("open");
    rollback
        .host(|tx| {
            for account in ["acct-a", "acct-b"] {
                tx.sql
                    .execute(
                        "INSERT INTO account_sources (account_id, provider, provider_account_id,
                           source_kind, priority, enabled, refresh_owner, home_path, base_url,
                           secret_ref, generation, created_at_ms, updated_at_ms)
                         VALUES (?1, 'local_v1', ?2, 'custom', 100, 1, 'none', NULL, ?3, NULL, 1, 0, 0)",
                        params![account, format!("legacy:{account}"), format!("https://{account}.example/v1")],
                    )
                    .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
                tx.internal().accounts.insert(
                    account.into(),
                    AccountMeta {
                        pool_key: ids::POOL_STUDIO_GPU.into(),
                        endpoint: Some(AccountEndpoint {
                            url: format!("https://{account}.example/v1"),
                            secret: Some(SecretRef::Env(format!("KEY_{account}"))),
                        }),
                        ..Default::default()
                    },
                );
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed rollback");
    let bad = BTreeMap::from([
        (
            "acct-a".to_owned(),
            AccountEndpoint {
                url: "https://a2.example/v1".into(),
                secret: Some(SecretRef::Env("KEY_A2".into())),
            },
        ),
        (
            "acct-b".to_owned(),
            AccountEndpoint {
                url: "not-a-url".into(),
                secret: None,
            },
        ),
    ]);
    assert!(reconcile_route_endpoints(&rollback, &bad).await.is_err());
    let rows: Vec<(String, i64, Option<String>)> = rollback
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT account_id, generation, base_url FROM account_sources ORDER BY account_id",
            )?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("rollback rows");
    assert_eq!(
        rows,
        vec![
            ("acct-a".into(), 1, Some("https://acct-a.example/v1".into())),
            ("acct-b".into(), 1, Some("https://acct-b.example/v1".into())),
        ],
        "SQL rejection rolls back the earlier sibling mutation too"
    );
    daemon.shutdown();
    rollback.shutdown();
}

async fn pending_model_request(
    daemon: &AkortDaemon,
    child: &str,
) -> (String, v1::ModelApprovalBinding) {
    let child = child.to_owned();
    daemon
        .host(move |tx| {
            let found = tx
                .rows::<v1::OwnerRequest>()
                .values()
                .filter(|request| request.source_id == child && request.resolution.is_none())
                .find_map(|request| match request.body.as_ref() {
                    Some(v1::owner_request::Body::ModelApproval(body)) => body
                        .binding
                        .clone()
                        .map(|binding| (package_ref_id(request.r#ref.as_ref()), binding)),
                    _ => None,
                })
                .expect("model approval card");
            Ok(found)
        })
        .await
        .expect("host")
        .expect("pending model request")
}

async fn pending_model_request_count(daemon: &AkortDaemon, child: &str) -> usize {
    let child = child.to_owned();
    daemon
        .host(move |tx| {
            let count = tx
                .rows::<v1::OwnerRequest>()
                .values()
                .filter(|request| request.source_id == child && request.resolution.is_none())
                .filter(|request| {
                    matches!(
                        request.body.as_ref(),
                        Some(v1::owner_request::Body::ModelApproval(_))
                    )
                })
                .count();
            Ok(count)
        })
        .await
        .expect("host")
        .expect("pending model request count")
}

async fn decide_model(
    daemon: &AkortDaemon,
    request_id: &str,
    binding: &v1::ModelApprovalBinding,
    approve: bool,
) -> v1::Receipt {
    if approve {
        daemon
            .submit(
                &Actor::owner(),
                v1::ApproveModelRequest {
                    meta: common::meta(common::local(), 0),
                    request_id: request_id.to_owned(),
                    binding: Some(binding.clone()),
                },
            )
            .await
            .expect("approve model")
    } else {
        daemon
            .submit(
                &Actor::owner(),
                v1::DenyModelRequest {
                    meta: common::meta(common::local(), 0),
                    request_id: request_id.to_owned(),
                },
            )
            .await
            .expect("deny model")
    }
}

async fn stored_receipt(daemon: &AkortDaemon, command_id: &str) -> v1::Receipt {
    let command_id = command_id.to_owned();
    let bytes: Vec<u8> = daemon
        .query_ledger(move |conn| {
            conn.query_row(
                "SELECT receipt FROM receipts WHERE client_request_id = ?1",
                [command_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
        })
        .await
        .expect("receipt row");
    v1::Receipt::decode(bytes.as_slice()).expect("receipt")
}

async fn send_request(daemon: &AkortDaemon, agent: &str, text: &str) -> v1::Receipt {
    let thread_id = daemon
        .read(|state| {
            state
                .get::<v1::Agent>(agent)
                .map(|row| row.thread_id.clone())
        })
        .expect("agent thread");
    let target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        thread_id: Some(thread_id),
        entity_id: Some(agent.to_owned()),
        ..Default::default()
    };
    let staged = daemon
        .submit(
            &Actor::owner(),
            v1::StageBatchRequest {
                meta: common::meta(target.clone(), 0),
                batch_id: format!("batch-{}", uuid::Uuid::now_v7()),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon::staging::digest(text.as_bytes()),
                chunk: text.as_bytes().to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage send");
    common::assert_accepted(&staged);
    let message_ref = staged.result.expect("staged ref");
    daemon
        .submit(
            &Actor::owner(),
            v1::SendRequest {
                meta: common::meta(target, 0),
                message_ref: Some(message_ref),
                ..Default::default()
            },
        )
        .await
        .expect("send")
}

fn package_ref_id(r: Option<&v1::Ref>) -> String {
    r.map(|r| r.id.clone()).unwrap_or_default()
}

fn parked_implementer_spawn(task: &str) -> v1::SpawnRequest {
    v1::SpawnRequest {
        meta: common::meta(common::mission(ids::MISSION_LIVE), 0),
        parent_id: ids::AGENT_COORDINATOR.into(),
        role_key: "implementer".into(),
        owned_files: vec!["src/f0.rs".into()],
        action: Some(v1::SpawnAction::Implement as i32),
        task_text: Some(task.into()),
        ..Default::default()
    }
}

async fn install_implementer_primary(daemon: &AkortDaemon, model: &str) {
    let model = model.to_owned();
    daemon
        .host(move |tx| {
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                primary: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CLAUDE.into(),
                    model_key: model,
                    pool_key: ids::POOL_CLAUDE.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("policy");
}

async fn install_implementer_scarce_policy(daemon: &AkortDaemon) {
    install_implementer_primary(daemon, SCARCE).await;
}

#[tokio::test]
async fn f522_approved_parked_spawn_installs_pin_runs_and_enqueues_task() {
    let dir = common::TestDir::new("gov-f522-approve");
    let daemon = common::open_seeded(&dir, common::clock());
    install_implementer_scarce_policy(&daemon).await;
    let receipt = daemon
        .submit(&Actor::owner(), parked_implementer_spawn("approved task"))
        .await
        .expect("submit");
    common::assert_accepted(&receipt);
    let child = receipt.result.expect("child").id;
    let (request_id, binding) = pending_model_request(&daemon, &child).await;
    daemon
        .submit(
            &Actor::owner(),
            v1::ApproveModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: request_id.clone(),
                binding: Some(binding.clone()),
            },
        )
        .await
        .expect("approve");
    let pin = daemon.read(|s| s.get::<v1::Pin>(&child).cloned());
    let pin = pin.expect("approved pin installed");
    assert_eq!(
        pin.route.as_ref().map(|r| r.model_key.as_str()),
        Some(SCARCE)
    );
    let agent = daemon.read(|s| s.get::<v1::Agent>(&child).cloned().expect("agent"));
    assert_eq!(agent.state, Some(v1::AgentState::Running as i32));
    let queued = daemon.read(|s| {
        s.tables
            .queue_items
            .values()
            .filter(|item| item.thread_id == agent.thread_id && item.claim_id.is_none())
            .count()
    });
    assert_eq!(queued, 0, "the parked task leaves the queue");
    let enqueued: i64 = daemon
        .query_ledger({
            let child = child.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND state != 'done' AND target_id = ?1",
                    [child],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .expect("outbox");
    assert_eq!(
        enqueued, 1,
        "the parked initial task is enqueued into the outbox"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn f522_denied_parked_spawn_falls_back_to_role_primary_and_enqueues_task() {
    let dir = common::TestDir::new("gov-f522-deny-spawn");
    let daemon = common::open_seeded(&dir, common::clock());
    daemon
        .host(|tx| {
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                primary: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CLAUDE.into(),
                    model_key: ids::MODEL_CLAUDE_OPUS.into(),
                    pool_key: ids::POOL_CLAUDE.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                chain: Some(v1::FallbackChain {
                    r#ref: Some(tx.make_ref("fallback_chains", "chain-implementer", 1)),
                    entry_count: 1,
                }),
                trigger: Some(v1::FallbackTrigger {
                    on_macro_quota: true,
                    on_provider_outage_after_secs: None,
                    on_model_error: false,
                    on_offline_use_local: false,
                }),
                failback: Some(v1::FailbackPolicy::FailbackNewAgentsImmediately as i32),
            });
            tx.put(v1::FallbackEntry {
                r#ref: Some(tx.make_ref("fallback_entries", "chain-implementer/000001", 1)),
                ordinal: 1,
                route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CODEX.into(),
                    model_key: SCARCE.into(),
                    pool_key: ids::POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                trigger_override: None,
            });
            for account in [ids::ACCOUNT_CLAUDE_MAX, ids::ACCOUNT_CLAUDE_TEAM] {
                if let Some(mut row) = tx.get::<v1::Account>(account).cloned() {
                    row.slots_used = Some(1);
                    row.slots_total = Some(1);
                    tx.put(row);
                }
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("scarce chain");
    let receipt = daemon
        .submit(&Actor::owner(), parked_implementer_spawn("denied task"))
        .await
        .expect("submit");
    common::assert_accepted(&receipt);
    let child = receipt.result.expect("child").id;
    let (request_id, binding) = pending_model_request(&daemon, &child).await;
    assert_eq!(binding.selected_model, SCARCE);
    daemon
        .host(|tx| {
            for account in [ids::ACCOUNT_CLAUDE_MAX, ids::ACCOUNT_CLAUDE_TEAM] {
                if let Some(mut row) = tx.get::<v1::Account>(account).cloned() {
                    row.slots_used = Some(0);
                    row.slots_total = Some(1);
                    tx.put(row);
                }
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("free standard accounts");
    daemon
        .submit(
            &Actor::owner(),
            v1::DenyModelRequest {
                meta: common::meta(common::local(), 0),
                request_id,
            },
        )
        .await
        .expect("deny");
    let pin = daemon
        .read(|s| s.get::<v1::Pin>(&child).cloned())
        .expect("fallback pin installed");
    assert_eq!(
        pin.route.as_ref().map(|r| r.model_key.as_str()),
        Some(ids::MODEL_CLAUDE_OPUS)
    );
    let agent = daemon.read(|s| s.get::<v1::Agent>(&child).cloned().expect("agent"));
    assert_eq!(agent.state, Some(v1::AgentState::Running as i32));
    let queued = daemon.read(|s| {
        s.tables
            .queue_items
            .values()
            .filter(|item| item.thread_id == agent.thread_id && item.claim_id.is_none())
            .count()
    });
    assert_eq!(queued, 0);
    let enqueued: i64 = daemon
        .query_ledger({
            let child = child.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND state != 'done' AND target_id = ?1",
                    [child],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            }
        })
        .await
        .expect("outbox");
    assert_eq!(
        enqueued, 1,
        "the parked task is enqueued after denial fallback"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn f522_set_agent_route_approval_installs_and_denial_never_installs_the_denied_model() {
    let dir = common::TestDir::new("gov-f522-route");
    let daemon = common::open_seeded(&dir, common::clock());
    common::install_probe_policy(&daemon).await;
    let receipt = daemon
        .submit(
            &Actor::owner(),
            v1::SpawnRequest {
                meta: common::meta(common::mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: ids::ROLE_PROBE.into(),
                route_ref: Some(v1::Ref {
                    kind: "pools".into(),
                    id: ids::POOL_CLAUDE.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("spawn");
    common::assert_accepted(&receipt);
    let child = receipt.result.expect("child").id;
    common::end_turn(&daemon, &child)
        .await
        .expect("settle first turn");
    let scarce_route = claude_route(SCARCE, None);
    let next_turn = v1::SetAgentRouteRequest {
        meta: common::meta(common::entity(&child), 0),
        agent_id: child.clone(),
        target_route: Some(scarce_route.clone()),
        context_policy: Some(v1::ContextPolicy::Keep as i32),
        apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
        expected_generation: 1,
        target_account_key: Some(ids::ACCOUNT_CLAUDE_MAX.into()),
    };
    let queued = daemon
        .submit(&Actor::owner(), next_turn.clone())
        .await
        .expect("set route");
    common::assert_accepted(&queued);
    assert_eq!(
        daemon
            .read(|s| s.get::<v1::Pin>(&child).cloned())
            .expect("pin")
            .route
            .as_ref()
            .map(|r| r.model_key.clone()),
        Some(ids::MODEL_CLAUDE_OPUS.into()),
        "parked route is not installed before approval"
    );
    let (request_id, binding) = pending_model_request(&daemon, &child).await;
    assert_eq!(binding.selected_model, SCARCE);
    daemon
        .submit(
            &Actor::owner(),
            v1::ApproveModelRequest {
                meta: common::meta(common::local(), 0),
                request_id,
                binding: Some(binding),
            },
        )
        .await
        .expect("approve route");
    let pin = daemon
        .read(|s| s.get::<v1::Pin>(&child).cloned())
        .expect("pin");
    assert_eq!(
        pin.route.as_ref().map(|r| r.model_key.as_str()),
        Some(SCARCE)
    );
    assert_eq!(pin.account_key, ids::ACCOUNT_CLAUDE_MAX);

    // A fresh agent's first parked SetAgentRoute to a policy-gated model; denial falls back
    // to the role's standard primary and never installs the denied target.
    let second = daemon
        .submit(
            &Actor::owner(),
            v1::SpawnRequest {
                meta: common::meta(common::mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: ids::ROLE_PROBE.into(),
                route_ref: Some(v1::Ref {
                    kind: "pools".into(),
                    id: ids::POOL_CLAUDE.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("spawn second");
    common::assert_accepted(&second);
    let other = second.result.expect("child").id;
    common::end_turn(&daemon, &other)
        .await
        .expect("settle second first turn");
    daemon
        .host(|tx| {
            governance::put_policy(
                tx.sql,
                ids::ROLE_PROBE,
                "claude-sonnet",
                true,
                None,
                tx.now.timestamp_millis(),
            )
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("gate sonnet");
    let other_pin = daemon
        .read(|s| s.get::<v1::Pin>(&other).cloned())
        .expect("second pin");
    let denied_route = claude_route("claude-sonnet", None);
    let denied = daemon
        .submit(
            &Actor::owner(),
            v1::SetAgentRouteRequest {
                meta: common::meta(common::entity(&other), 0),
                agent_id: other.clone(),
                target_route: Some(denied_route),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: other_pin.generation,
                target_account_key: Some(ids::ACCOUNT_CLAUDE_TEAM.into()),
            },
        )
        .await
        .expect("set denied route");
    common::assert_accepted(&denied);
    assert_eq!(
        daemon
            .read(|s| s.get::<v1::Pin>(&other).cloned())
            .expect("pin")
            .route
            .as_ref()
            .map(|r| r.model_key.clone()),
        Some(ids::MODEL_CLAUDE_OPUS.into()),
        "parked route is not installed before denial"
    );
    let (deny_request, deny_binding) = pending_model_request(&daemon, &other).await;
    assert_eq!(deny_binding.selected_model, "claude-sonnet");
    assert_eq!(deny_binding.account_id, ids::ACCOUNT_CLAUDE_TEAM);
    let denied_receipt = daemon
        .submit(
            &Actor::owner(),
            v1::DenyModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: deny_request,
            },
        )
        .await
        .expect("deny route");
    common::assert_accepted(&denied_receipt);
    let after = daemon
        .read(|s| s.get::<v1::Pin>(&other).cloned())
        .expect("pin");
    assert_ne!(
        (
            after.route.as_ref().map(|r| r.model_key.as_str()),
            after.account_key.as_str()
        ),
        (Some("claude-sonnet"), ids::ACCOUNT_CLAUDE_TEAM),
        "a denied route is never installed on the denied account"
    );
    assert_eq!(
        after.route.as_ref().map(|r| r.model_key.as_str()),
        Some(ids::MODEL_CLAUDE_OPUS),
        "denial falls back to the role standard primary"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn f539_deny_model_on_requester_less_legacy_binding_returns_not_found() {
    let dir = common::TestDir::new("gov-f539-legacy");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
            .with_clock(common::clock()),
    )
    .expect("open");
    let conn = db();
    let route = route(SCARCE, None);
    let tuple = tuple(&route, ACCOUNT);
    let daemon_for_seed = daemon.clone();
    let id = "legacy-row".to_owned();
    let route_spec = tuple.route_spec().to_owned();
    let selected = tuple.selected_model().to_owned();
    let effort = tuple.reasoning_effort().to_owned();
    let account = tuple.account_id().to_owned();
    daemon_for_seed
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                       reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
                     VALUES (?1, 'implementer', ?2, ?3, ?4, ?5, 1, 1, 'pending', ?6)",
                    params![id, route_spec, selected, effort, account, NOW],
                )
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("legacy binding");
    drop(conn);
    let receipt = daemon
        .submit(
            &Actor::owner(),
            v1::DenyModelRequest {
                meta: common::meta(common::local(), 0),
                request_id: "legacy-row".into(),
            },
        )
        .await
        .expect("deny");
    common::assert_rejected(&receipt, v1::IssueCode::NotFound);
    daemon.shutdown();
}
