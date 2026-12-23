mod approvals_support;

use akort_client::StoreSnapshot;
use akort_client::shadow::atlas::ENV_LOCAL;
use akort_gpui::v1;
use akort_gpui::v1 as gpui_v1;
use akort_gpui::views::routing::{
    build_mcp_server_rows, build_route_history_rows, hydrate_role_fallback_chain,
};
use akort_gpui::views::settings::{
    ModelPolicyDraft, build_model_approval_policy, model_policy_editor_feedback,
    reset_model_policy_editor_to_strict, set_model_policy_editor_draft_for_test,
    strict_default_model_policy,
};
use gpui::TestAppContext;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use approvals_support::{account_ref, open_harness};

#[test]
fn model_policy_builder_validates_and_builds_strict_defaults() {
    let draft = ModelPolicyDraft {
        role_key: " builder ".to_owned(),
        model_key: " gpt-6.3-astra ".to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(20),
        policy_revision: 1,
    };
    let policy = build_model_approval_policy(&draft).expect("valid draft");
    assert_eq!(policy.role_key, "builder");
    assert_eq!(policy.model_key, "gpt-6.3-astra");
    assert!(policy.require_owner_approval);
    assert_eq!(policy.min_remaining_quota_pct, Some(20));
    assert_eq!(policy.policy_revision, 1);

    for bad in [
        ModelPolicyDraft {
            role_key: "  ".to_owned(),
            ..draft.clone()
        },
        ModelPolicyDraft {
            model_key: String::new(),
            ..draft.clone()
        },
        ModelPolicyDraft {
            min_remaining_quota_pct: Some(101),
            ..draft.clone()
        },
    ] {
        assert!(build_model_approval_policy(&bad).is_err());
    }
    let hundred = build_model_approval_policy(&ModelPolicyDraft {
        min_remaining_quota_pct: Some(100),
        ..draft
    })
    .expect("100% floor is valid");
    assert_eq!(hundred.min_remaining_quota_pct, Some(100));

    let strict = strict_default_model_policy("builder", "gpt-6.3-astra", 3);
    assert!(strict.require_owner_approval);
    assert_eq!(strict.min_remaining_quota_pct, None);
    assert_eq!(strict.policy_revision, 3);
}

#[test]
fn routing_purges_fake_handoffs_mcp_servers_and_default_chains_on_empty_store() {
    let empty = StoreSnapshot::default();
    assert!(build_route_history_rows(&empty, None).is_empty());
    assert!(build_route_history_rows(&empty, Some("codex")).is_empty());
    assert!(build_mcp_server_rows(&[]).is_empty());
    assert!(hydrate_role_fallback_chain(&empty, "implementer").is_empty());
    assert!(hydrate_role_fallback_chain(&empty, "reviewer").is_empty());

    let mut accounts = BTreeMap::new();
    accounts.insert(
        "acct-alpha".to_owned(),
        v1::Account {
            r#ref: account_ref("acct-alpha"),
            harness_key: "codex".to_owned(),
            label: "Alpha".to_owned(),
            ..Default::default()
        },
    );
    accounts.insert(
        "acct-beta".to_owned(),
        v1::Account {
            r#ref: account_ref("acct-beta"),
            harness_key: "codex".to_owned(),
            label: "Beta".to_owned(),
            ..Default::default()
        },
    );
    let mut agents = BTreeMap::new();
    agents.insert(
        "agent-worker-1".to_owned(),
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agent".to_owned(),
                id: "agent-worker-1".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            title: "Worker One".to_owned(),
            ..Default::default()
        },
    );
    let mut route_events = BTreeMap::new();
    let mut ev = v1::RouteEvent {
        r#ref: Some(v1::Ref {
            kind: "route_event".to_owned(),
            id: "ev-live-1".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        agent_id: "agent-worker-1".to_owned(),
        kind: Some(v1::RouteEventKind::Rollover as i32),
        from_account_key: "acct-alpha".to_owned(),
        to_account_key: "acct-beta".to_owned(),
        reason_code: "quota_5h".to_owned(),
        ..Default::default()
    };
    ev.occurred_at.get_or_insert_default().seconds = 1_760_000_000;
    route_events.insert("ev-live-1".to_owned(), ev);

    let custom_primary = v1::RouteTarget {
        environment_id: ENV_LOCAL.to_owned(),
        harness_key: "opencode".to_owned(),
        model_key: "custom-model".to_owned(),
        pool_key: "pool-custom".to_owned(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let mut policies = BTreeMap::new();
    policies.insert(
        "policy-pool-default".to_owned(),
        v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "policy".to_owned(),
                id: "policy-pool-default".to_owned(),
                revision: 2,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            scope: Some(v1::fallback_policy::Scope::PoolKey(
                "pool-custom".to_owned(),
            )),
            primary: Some(custom_primary.clone()),
            ..Default::default()
        },
    );
    let live_snap = StoreSnapshot {
        accounts: Arc::new(accounts),
        agents: Arc::new(agents),
        route_events: Arc::new(route_events),
        policies: Arc::new(policies),
        ..Default::default()
    };

    let history = build_route_history_rows(&live_snap, Some("codex"));
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].event_id, "ev-live-1");
    assert_eq!(history[0].agent_id, "agent-worker-1");
    assert!(history[0].summary.contains("Worker One"));
    assert!(history[0].summary.contains("Alpha"));
    assert!(history[0].summary.contains("Beta"));
    assert!(!history[0].summary.contains("Studio hit"));
    assert!(!history[0].timestamp_label.contains("10:42"));
    assert!(build_route_history_rows(&live_snap, Some("claude")).is_empty());

    let hydrated = hydrate_role_fallback_chain(&live_snap, "implementer");
    assert_eq!(hydrated, vec![custom_primary]);

    let mcp_rows = build_mcp_server_rows(&[
        v1::McpServer {
            server_key: "github".to_owned(),
            label: "GitHub".to_owned(),
            transport_key: "stdio".to_owned(),
            state: Some(v1::McpServerState::Enabled as i32),
            tool_count: 12,
            ..Default::default()
        },
        v1::McpServer {
            server_key: "linear".to_owned(),
            label: "Linear".to_owned(),
            transport_key: "http".to_owned(),
            state: Some(v1::McpServerState::Disabled as i32),
            tool_count: 4,
            ..Default::default()
        },
    ]);
    assert_eq!(mcp_rows.len(), 2);
    assert_eq!(mcp_rows[0].server_key, "github");
    assert_eq!(mcp_rows[0].state_label, "Enabled");
    assert_eq!(mcp_rows[1].server_key, "linear");
    assert_eq!(mcp_rows[1].state_label, "Disabled");
}

#[gpui::test]
fn shadow_settings_reset_to_strict_dispatches_real_policy_and_rejects_empty_draft(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    h.vcx.update(|_, cx| {
        set_model_policy_editor_draft_for_test(session_id, "", "", cx);
    });
    let empty_res = h.session.update(&mut h.vcx, |s, cx| {
        reset_model_policy_editor_to_strict(s, cx)
    });
    assert!(empty_res.is_err());
    let (notice, err) = h
        .vcx
        .read(|cx| model_policy_editor_feedback(session_id, cx));
    assert_eq!(
        notice, None,
        "must never claim submission when nothing was sent"
    );
    assert!(err.is_some());

    h.session.update(&mut h.vcx, |s, cx| {
        s.set_model_approval_policy(
            gpui_v1::ModelApprovalPolicy {
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                require_owner_approval: false,
                min_remaining_quota_pct: Some(20),
                policy_revision: 1,
            },
            cx,
        );
    });
    h.settle_session(cx, "permissive policy stored", |s| {
        s.model_approval_policy("builder", "gpt-6.3-astra")
            .is_some_and(|p| !p.require_owner_approval && p.min_remaining_quota_pct == Some(20))
    });

    h.vcx.update(|_, cx| {
        set_model_policy_editor_draft_for_test(session_id, "builder", "gpt-6.3-astra", cx);
    });
    let dispatched = h
        .session
        .update(&mut h.vcx, |s, cx| {
            reset_model_policy_editor_to_strict(s, cx)
        })
        .expect("reset to strict dispatches policy");
    assert!(dispatched.require_owner_approval);
    assert_eq!(dispatched.min_remaining_quota_pct, None);

    h.settle_session(cx, "strict policy confirmed by daemon", |s| {
        s.model_approval_policy("builder", "gpt-6.3-astra")
            .is_some_and(|p| p.require_owner_approval && p.min_remaining_quota_pct.is_none())
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (notice, err) = h
            .vcx
            .read(|cx| model_policy_editor_feedback(session_id, cx));
        if err.is_none()
            && notice
                .as_deref()
                .is_some_and(|n| n.contains("always asks for approval now"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out resolving strict reset notice"
        );
        h.drive_rt(cx);
    }
}
