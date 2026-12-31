use super::*;

fn route(model: &str, effort: Option<&str>) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: "env".into(),
        harness_key: "codex".into(),
        model_key: model.into(),
        pool_key: "pool".into(),
        effort_key: effort.map(str::to_owned),
        execution_mode: None,
    }
}

fn input(route: &v1::RouteTarget) -> GovernanceInput<'_> {
    GovernanceInput {
        kind: DispatchKind::FreshLaunch,
        requester: ApprovalRequester {
            mission_id: "m",
            agent_id: "a",
        },
        role: "implementer",
        route,
        adapter_key: "codex",
        dispatch_account_key: "acct",
        endpoint_fingerprint: None,
        chain_entry: ChainEntry::Standard,
        standard_primary_model: None,
    }
}

const HEALTHY: LiveAccount = LiveAccount {
    eligible: true,
    remaining_quota_pct: Some(50),
    sub_percent_remaining: false,
    endpoint_fingerprint: None,
};

#[test]
fn sub_percent_headroom_never_rounds_past_a_one_percent_floor() {
    let r = route("gpt-6.2", None);
    let plain = EffectivePolicy::default_for("gpt-6.2");
    let floor_one = EffectivePolicy {
        min_remaining_quota_pct: Some(1),
        ..plain
    };
    let live = |used: f64| {
        let (remaining_quota_pct, sub_percent_remaining) = remaining_quota(Some(used));
        LiveAccount {
            remaining_quota_pct,
            sub_percent_remaining,
            ..HEALTHY
        }
    };
    for policy in [&plain, &floor_one] {
        assert_eq!(
            approval_requirement(&input(&r), policy, live(1.0)),
            Err(RejectReason::HardCap)
        );
    }
    assert_eq!(remaining_quota(Some(0.995)), (Some(0), true));
    assert_eq!(
        approval_requirement(&input(&r), &floor_one, live(0.995)),
        Ok(true)
    );
    assert_eq!(
        approval_requirement(&input(&r), &plain, live(0.995)),
        Ok(false)
    );
    assert_eq!(remaining_quota(Some(0.99)), (Some(1), false));
    assert_eq!(
        approval_requirement(&input(&r), &floor_one, live(0.99)),
        Ok(false)
    );
    assert_eq!(remaining_quota(Some(0.93)), (Some(7), false));
    assert_eq!(remaining_quota(None), (None, false));
}

#[test]
fn f563_only_float_noise_snaps_up_to_a_whole_percent() {
    assert_eq!(remaining_quota(Some(0.93)), (Some(7), false));
    assert_eq!(remaining_quota(Some(0.99)), (Some(1), false));
    assert_eq!(remaining_quota(Some(0.995)), (Some(0), true));
    assert_eq!(remaining_quota(Some(0.990_000_01)), (Some(0), true));
    assert_eq!(remaining_quota(Some(0.990_001)), (Some(0), true));
    assert_eq!(remaining_quota(Some(0.989_999_9)), (Some(1), false));
    assert_eq!(remaining_quota(Some(0.930_000_01)), (Some(6), false));
    let r = route("gpt-6.2", None);
    let floor_one = EffectivePolicy {
        min_remaining_quota_pct: Some(1),
        ..EffectivePolicy::default_for("gpt-6.2")
    };
    let (remaining_quota_pct, sub_percent_remaining) = remaining_quota(Some(0.990_000_01));
    let live = LiveAccount {
        remaining_quota_pct,
        sub_percent_remaining,
        ..HEALTHY
    };
    assert_eq!(approval_requirement(&input(&r), &floor_one, live), Ok(true));
}

fn db() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open");
    crate::storage::migrate_schema(&mut conn).expect("migrate");
    conn
}

#[test]
fn canonical_effort_refuses_padding_and_the_sentinel() {
    assert_eq!(
        canonical_effort(None).ok().as_deref(),
        Some(NO_REASONING_EFFORT)
    );
    assert_eq!(
        canonical_effort(Some("")).ok().as_deref(),
        Some(NO_REASONING_EFFORT)
    );
    assert!(canonical_effort(Some(" high")).is_err());
    assert!(canonical_effort(Some(" ")).is_err());
    assert!(canonical_effort(Some(NO_REASONING_EFFORT)).is_err());
    assert_eq!(canonical_effort(Some("none")).ok().as_deref(), Some("none"));
}

#[test]
fn tuples_refuse_empty_padded_or_zero_fields() {
    let ok = route("m", None);
    assert!(ApprovalTuple::new(&route(" m", None), "codex", "acct", None, 1, 1).is_err());
    assert!(ApprovalTuple::new(&ok, "codex", "acct ", None, 1, 1).is_err());
    assert!(ApprovalTuple::new(&ok, " codex", "acct", None, 1, 1).is_err());
    assert!(ApprovalTuple::new(&ok, "codex", "acct", None, 0, 1).is_err());
    assert!(ApprovalTuple::new(&ok, "codex", "acct", None, 1, 0).is_err());
    assert!(ApprovalTuple::new(&ok, "codex", "acct", Some("fp"), 1, 1).is_err());
    assert!(ApprovalTuple::new(&ok, LOCAL_V1_ADAPTER, "acct", None, 1, 1).is_err());
    let mut bad_mode = ok.clone();
    bad_mode.execution_mode = Some(999);
    assert!(ApprovalTuple::new(&bad_mode, "codex", "acct", None, 1, 1).is_err());
}

#[test]
fn route_spec_fields_cannot_collide_through_separators() {
    let mut a = route("m", None);
    a.harness_key = "h/x".into();
    a.pool_key = "p".into();
    let mut b = route("m", None);
    b.harness_key = "h".into();
    b.pool_key = "x/p".into();
    assert_ne!(
        route_spec(&a, "codex", "acct", None).ok(),
        route_spec(&b, "codex", "acct", None).ok()
    );
}

#[test]
fn endpoint_fingerprints_cover_url_and_secret_identity_only() {
    let base = AccountEndpoint {
        url: "https://gpu.internal/v1".into(),
        secret: Some(SecretRef::Env("VLLM_KEY".into())),
    };
    let same = base.clone();
    let mut file = base.clone();
    file.secret = Some(SecretRef::File("VLLM_KEY".into()));
    let mut moved = base.clone();
    moved.url = "https://gpu2.internal/v1".into();
    assert_eq!(endpoint_fingerprint(&base), endpoint_fingerprint(&same));
    assert_ne!(endpoint_fingerprint(&base), endpoint_fingerprint(&file));
    assert_ne!(endpoint_fingerprint(&base), endpoint_fingerprint(&moved));
}

#[test]
fn explicit_revision_one_policy_row_is_promoted_by_put_policy() {
    let conn = db();
    conn.execute(
        "INSERT INTO model_approval_policies
               (role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('implementer', 'gpt-6.3-astra', 1, NULL, 1, 1)",
        [],
    )
    .expect("seed explicit rev-1 row");
    let revision = put_policy(&conn, "implementer", "gpt-6.3-astra", true, None, 10)
        .expect("put unchanged explicit rev-1 row");
    assert_eq!(revision, DEFAULT_POLICY_REVISION + 1);
    let loaded = load_policy(&conn, "implementer", "gpt-6.3-astra").expect("load");
    assert_eq!(loaded.policy_revision, DEFAULT_POLICY_REVISION + 1);
}

#[test]
fn the_requirement_follows_live_state_policy_and_provenance() {
    let r = route("gpt-6.3-astra", None);
    let scarce = EffectivePolicy::default_for("gpt-6.3-astra");
    assert_eq!(approval_requirement(&input(&r), &scarce, HEALTHY), Ok(true));
    let plain = EffectivePolicy::default_for("gpt-6.2");
    assert_eq!(approval_requirement(&input(&r), &plain, HEALTHY), Ok(false));
    let floor = EffectivePolicy {
        min_remaining_quota_pct: Some(60),
        ..plain
    };
    assert_eq!(approval_requirement(&input(&r), &floor, HEALTHY), Ok(true));
    let capped = LiveAccount {
        remaining_quota_pct: Some(0),
        ..HEALTHY
    };
    assert_eq!(
        approval_requirement(&input(&r), &plain, capped),
        Err(RejectReason::HardCap)
    );
    let gone = LiveAccount {
        eligible: false,
        ..HEALTHY
    };
    assert_eq!(
        approval_requirement(&input(&r), &plain, gone),
        Err(RejectReason::AccountIneligible)
    );
    let mut fallback = input(&r);
    fallback.chain_entry = ChainEntry::FallbackOnly {
        failover_eligible: false,
    };
    assert_eq!(
        approval_requirement(&fallback, &plain, HEALTHY),
        Err(RejectReason::FallbackOnly)
    );
    fallback.kind = DispatchKind::Retry;
    fallback.chain_entry = ChainEntry::FallbackOnly {
        failover_eligible: true,
    };
    assert_eq!(approval_requirement(&fallback, &plain, HEALTHY), Ok(false));
}

#[test]
fn a_concurrent_pending_insert_yields_to_the_live_binding() {
    let conn = db();
    let tuple = ApprovalTuple::new(&route("gpt-6.3-astra", None), "codex", "acct", None, 1, 1)
        .expect("tuple");
    let first = insert_pending(&conn, "implementer", "m", "a", &tuple, 1).expect("insert");
    assert!(first.is_some());
    assert_eq!(
        insert_pending(&conn, "implementer", "m", "a", &tuple, 2).expect("conflict"),
        None
    );
    assert_eq!(
        find_binding(&conn, "implementer", "m", "a", &tuple)
            .expect("read")
            .map(|(id, _)| id),
        first
    );
}

#[test]
fn f529_an_approval_refuses_a_stale_generation_or_policy_revision() {
    let conn = db();
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, base_url, secret_ref, generation,
               created_at_ms, updated_at_ms)
             VALUES ('acct', 'codex', 'local:codex:acct', 'local', 100, 1, 'local_harness',
                     '/state/accounts/codex/acct', NULL, NULL, 1, 1, 1)",
        [],
    )
    .expect("seed account source");
    let r = route("gpt-6.3-astra", None);
    let pending = |agent: &str, generation, revision| {
        let tuple =
            ApprovalTuple::new(&r, "codex", "acct", None, generation, revision).expect("tuple");
        let id = insert_pending(&conn, "implementer", "m", agent, &tuple, 1)
            .expect("insert")
            .expect("id");
        (id, tuple)
    };
    let approve = |(id, tuple): &(String, ApprovalTuple)| {
        decide_approval(&conn, "implementer", id, tuple, true, "owner", 2)
    };
    let fresh = pending("a", 1, DEFAULT_POLICY_REVISION);
    conn.execute("UPDATE account_sources SET generation = 2", [])
        .expect("bump generation");
    assert!(matches!(approve(&fresh), Err(GovernanceError::Stale)));
    let regenerated = pending("a", 2, DEFAULT_POLICY_REVISION);
    put_policy(&conn, "implementer", "gpt-6.3-astra", true, None, 3).expect("policy");
    assert!(matches!(approve(&regenerated), Err(GovernanceError::Stale)));
    let current = pending("a", 2, DEFAULT_POLICY_REVISION + 1);
    assert!(approve(&current).is_ok());
    conn.execute("UPDATE account_sources SET enabled = 0", [])
        .expect("disable");
    let disabled = pending("b", 2, DEFAULT_POLICY_REVISION + 1);
    assert!(matches!(approve(&disabled), Err(GovernanceError::Stale)));
}

#[test]
fn override_keys_match_normalized_stems_but_not_role_key() {
    for key in [
        "Model",
        "modelId",
        "model-name",
        "llm_model",
        "reasoningLevel",
        "pool_key",
    ] {
        assert!(is_override_key(key), "{key}");
    }
    for key in [
        "role_key",
        "task",
        "owned_files",
        "stages",
        "expected_kind",
        "environment_id",
    ] {
        assert!(!is_override_key(key), "{key}");
    }
}

#[test]
fn a_live_endpoint_must_equal_the_resolved_one() {
    let r = route("gpt-6.2", None);
    let plain = EffectivePolicy::default_for("gpt-6.2");
    let mut local = input(&r);
    local.adapter_key = LOCAL_V1_ADAPTER;
    local.endpoint_fingerprint = Some("fp-a");
    let live = |fp: Option<&str>| LiveAccount {
        endpoint_fingerprint: fp.map(str::to_owned),
        ..HEALTHY
    };
    assert_eq!(
        approval_requirement(&local, &plain, live(Some("fp-a"))),
        Ok(false)
    );
    for moved in [Some("fp-b"), None] {
        assert_eq!(
            approval_requirement(&local, &plain, live(moved)),
            Err(RejectReason::EndpointChanged)
        );
    }
    local.endpoint_fingerprint = None;
    assert_eq!(
        approval_requirement(&local, &plain, live(None)),
        Err(RejectReason::EndpointChanged)
    );
}

#[test]
fn f561_a_retired_local_endpoint_refuses_the_existing_pin_recheck() {
    let conn = db();
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, created_at_ms, updated_at_ms)
             VALUES ('acct', 'local_v1', 'custom:acct', 'custom', 100, 1, 'none',
                     'https://gpu.example/v1', 1, 1)",
        [],
    )
    .expect("seed account source");
    let r = route("gpt-6.2", None);
    let mut local = input(&r);
    local.adapter_key = LOCAL_V1_ADAPTER;
    local.endpoint_fingerprint = None;
    let unbound = |_: &str| LiveAccount {
        endpoint_fingerprint: None,
        ..HEALTHY
    };
    assert!(
        recheck_before_dispatch(&conn, &local, &unbound, None, 1).is_err(),
        "an ungated local-v1 pin with no endpoint must not be delivered"
    );
}

#[test]
fn executed_models_compare_exactly_and_strictness_is_derived() {
    let r = route("gpt-6.2", Some("high"));
    let plain = EffectivePolicy::default_for("gpt-6.2");
    let implementer = input(&r);
    assert_eq!(
        executed_model_check(&implementer, &plain, "gpt-6.2").ok(),
        Some(ExecutedModelCheck::Matches)
    );
    assert!(matches!(
        executed_model_check(&implementer, &plain, "GPT-6.2"),
        Ok(ExecutedModelCheck::Surfaced(_))
    ));
    let mut reviewer = input(&r);
    reviewer.role = "spec_reviewer";
    assert!(matches!(
        executed_model_check(&reviewer, &plain, " gpt-6.2"),
        Err(GovernanceError::ExecutedModelMismatch(_))
    ));
    let gated = EffectivePolicy {
        require_owner_approval: true,
        ..plain
    };
    assert!(matches!(
        executed_model_check(&implementer, &gated, ""),
        Err(GovernanceError::ExecutedModelMismatch(_))
    ));
}
