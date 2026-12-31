use super::*;

#[test]
fn spawn_triggers_design_gate_covers_implement_and_ui_scoped_fanout() {
    let request = |action, owned: &[&str]| v1::SpawnRequest {
        action: Some(action as i32),
        owned_files: owned.iter().map(|p| (*p).to_owned()).collect(),
        ..Default::default()
    };
    assert!(spawn_triggers_design_gate(&request(
        v1::SpawnAction::Implement,
        &["src/lib.rs"]
    )));
    for path in ["src/App.tsx", "src/components/Button.rs", "ui/App.rs"] {
        assert!(
            spawn_triggers_design_gate(&request(v1::SpawnAction::Fanout, &[path])),
            "{path}"
        );
    }
    assert!(spawn_triggers_design_gate(&request(
        v1::SpawnAction::Fanout,
        &[]
    )));
    assert!(!spawn_triggers_design_gate(&request(
        v1::SpawnAction::Fanout,
        &["src/lib.rs", "crates/daemon/src/main.rs"]
    )));
    for action in [v1::SpawnAction::Research, v1::SpawnAction::RequestReview] {
        assert!(!spawn_triggers_design_gate(&request(
            action,
            &["src/App.tsx"]
        )));
    }
}

#[test]
fn stale_approvals_map_to_a_revision_conflict_in_scheduler_tests() {
    assert_eq!(
        crate::spawn_admission::governance_rejection(
            crate::routing::governance::GovernanceError::Stale
        )
        .code(),
        Some(IssueCode::RevisionConflict)
    );
}

#[test]
fn a_pending_route_command_without_a_device_is_refused() {
    let pending = |command_id: &str, actor: &str, device_id: &str| PendingRouteSwitch {
        route_bytes: Vec::new(),
        account_key: None,
        context_policy: 0,
        requested_generation: 1,
        command_id: command_id.to_owned(),
        actor: actor.to_owned(),
        device_id: device_id.to_owned(),
        target_bytes: Vec::new(),
    };
    let device =
        |command_id, actor, device_id| pending_route_device(&pending(command_id, actor, device_id));
    assert_eq!(
        device("command-1", "owner", "").unwrap_err().code(),
        Some(IssueCode::InvalidArgument)
    );
    assert_eq!(
        device("command-1", "owner", "device-1").unwrap().as_deref(),
        Some("device-1")
    );
    assert_eq!(device("", "", "").unwrap(), None);
}

const POOL: &str = "pool";

fn codex_route() -> v1::RouteTarget {
    v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: "gpt".into(),
        pool_key: POOL.into(),
        execution_mode: Some(RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    }
}

/// Adds a healthy account of [`POOL`]; `source` is the priority of its row and whether that is enabled.
fn add_account(tx: &mut Tx, id: &str, source: Option<(u32, bool)>) {
    let account = v1::Account {
        r#ref: Some(tx.make_ref("accounts", id, 1)),
        harness_key: "codex".into(),
        label: format!("Label {id}"),
        status: Some(Status::AccountStatusActive as i32),
        health: Some(AccountHealth::Healthy as i32),
        ..Default::default()
    };
    tx.put(account);
    let meta = AccountMeta {
        pool_key: POOL.into(),
        aimd_window: DEFAULT_ACCOUNT_CAPACITY,
        aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
        ..Default::default()
    };
    tx.internal().accounts.insert(id.to_owned(), meta);
    if let Some((priority, enabled)) = source {
        tx.sql
            .execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, enabled, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
                 VALUES (?1, 'codex', ?1, 'local', ?2, ?3, 'local_harness', '/home/' || ?1, 1, 0, 0)",
                params![id, priority, enabled],
            )
            .expect("insert the source");
    }
}

/// Runs `check` on a pool with one account per kind of source: missing, off, last and first in sign-in order.
fn with_pool(check: impl FnOnce(&mut Tx)) {
    let mut state = DaemonState::default();
    crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        add_account(tx, "a-bare", None);
        add_account(tx, "b-off", Some((0, false)));
        add_account(tx, "c-last", Some((2, true)));
        add_account(tx, "d-first", Some((1, true)));
        check(tx);
        Ok(())
    })
    .expect("no storage error")
    .expect("accepted");
}

#[test]
fn only_accounts_with_an_enabled_source_are_picked() {
    with_pool(|tx| {
        let in_flight = InFlight::read(tx, "").unwrap();
        let ranked = ranked_accounts(tx.state(), &in_flight, POOL, now_ms(tx));
        assert_eq!(ranked, ["a-bare", "b-off", "c-last", "d-first"]);
        let picked = admitting_accounts(tx, &in_flight, &codex_route(), None, None).unwrap();
        assert_eq!(picked, ["d-first", "c-last"], "the sign-in order decides");
        let remote = sourced_ranked_accounts(tx, &in_flight, POOL).unwrap();
        assert_eq!(remote, ["c-last", "d-first"], "the ranked order stays");
    });
}

#[test]
fn a_pool_without_any_source_admits_nothing() {
    let mut state = DaemonState::default();
    crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        add_account(tx, "a-bare", None);
        let refused = resolve_route_account(tx, "agent", &codex_route(), None).unwrap_err();
        assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
        Ok(())
    })
    .expect("no storage error")
    .expect("accepted");
}

#[test]
fn a_named_account_without_a_source_is_not_found_and_one_that_is_off_is_blocked() {
    with_pool(|tx| {
        for (id, code, state) in [
            ("a-bare", IssueCode::NotFound, "is not available"),
            (
                "b-off",
                IssueCode::GateBlocked,
                "is disabled, busy or rate limited",
            ),
        ] {
            let refused = resolve_route_account(tx, "agent", &codex_route(), Some(id)).unwrap_err();
            assert_eq!(refused.code(), Some(code), "{id}");
            let provider = refused.issue().provider.as_ref().expect("a reason");
            assert_eq!(
                provider.reason_code,
                format!(
                    "account Label {id} {state}. When it is available again, choose gpt on Label {id} for this agent to start it."
                )
            );
        }
        let named = resolve_route_account(tx, "agent", &codex_route(), Some("c-last"));
        assert_eq!(named.unwrap(), "c-last");
    });
}

#[test]
fn a_reviewers_wait_outlives_a_green_report_while_only_an_account_without_a_source_admits() {
    let mut state = DaemonState::default();
    crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        add_account(tx, "a-bare", None);
        add_account(tx, "b-cooling", Some((0, true)));
        let mut cooling = tx.get::<v1::Account>("b-cooling").cloned().unwrap();
        cooling.status = Some(Status::AccountStatusCooldown as i32);
        cooling.resets_at = Some(ts(tx.now + chrono::Duration::hours(1)));
        tx.put(cooling);
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "reviewer", 1)),
            state: Some(AgentState::Queued as i32),
            ..Default::default()
        });
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", "reviewer", 1)),
            agent_id: "reviewer".into(),
            route: Some(codex_route()),
            account_key: "b-cooling".into(),
            generation: 1,
            ..Default::default()
        });
        let wait = v1::ProviderError {
            class: Some(ErrorClass::MacroQuotaExhausted as i32),
            reason_code: families::WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
            ..Default::default()
        };
        set_overlay(tx, "reviewer", &wait);
        report_green(tx, "b-cooling").unwrap();
        assert!(waits_on_cross_family_quota(tx.state(), "reviewer"));
        add_account(tx, "c-on", Some((1, true)));
        report_green(tx, "b-cooling").unwrap();
        assert!(!waits_on_cross_family_quota(tx.state(), "reviewer"));
        Ok(())
    })
    .expect("no storage error")
    .expect("accepted");
}

/// Adds the healthy account `e-proxied` of `provider`, first in the sign-in order, behind a CLIProxy.
fn add_proxied(tx: &mut Tx, provider: &str) {
    add_account(tx, "e-proxied", None);
    let mut account = tx.get::<v1::Account>("e-proxied").cloned().unwrap();
    account.harness_key = provider.into();
    tx.put(account);
    tx.sql
        .execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms,
               updated_at_ms)
             VALUES ('e-proxied', ?1, 'up', 'cliproxy', 0, 1, 'cliproxy',
               'https://proxy.example', 'vault:' || ?1 || '/e-proxied', 1, 0, 0)",
            params![provider],
        )
        .expect("insert the source");
}

#[test]
fn a_claude_account_behind_a_proxy_is_picked_and_taken_by_name() {
    with_pool(|tx| {
        add_proxied(tx, "claude");
        let route = v1::RouteTarget {
            harness_key: "claude".into(),
            ..codex_route()
        };
        let in_flight = InFlight::read(tx, "").unwrap();
        let picked = admitting_accounts(tx, &in_flight, &route, None, None).unwrap();
        assert_eq!(picked, ["e-proxied"]);
        let remote = sourced_ranked_accounts(tx, &in_flight, POOL).unwrap();
        assert!(remote.iter().any(|key| key == "e-proxied"), "{remote:?}");
        for named in [None, Some("e-proxied")] {
            let taken = resolve_route_account(tx, "agent", &route, named);
            assert_eq!(taken.unwrap(), "e-proxied");
        }
    });
}

#[test]
fn an_account_behind_a_proxy_is_skipped_and_refused_by_name_for_good() {
    with_pool(|tx| {
        add_proxied(tx, "codex");
        let in_flight = InFlight::read(tx, "").unwrap();
        let picked = admitting_accounts(tx, &in_flight, &codex_route(), None, None).unwrap();
        assert_eq!(picked, ["d-first", "c-last"]);
        let remote = sourced_ranked_accounts(tx, &in_flight, POOL).unwrap();
        assert_eq!(remote, ["c-last", "d-first"]);
        fn refusal(tx: &Tx) -> String {
            let named = resolve_route_account(tx, "agent", &codex_route(), Some("e-proxied"));
            let refused = named.unwrap_err();
            assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
            refused
                .issue()
                .provider
                .clone()
                .expect("a reason")
                .reason_code
        }
        let text = |harness: &str| {
            format!(
                "account Label e-proxied is reached through CLIProxy, which {harness} agents cannot use yet. Choose another account for this agent."
            )
        };
        assert_eq!(refusal(tx), text("codex"), "a harness without a label");
        tx.put(v1::Harness {
            r#ref: Some(tx.make_ref("harnesses", "codex", 1)),
            harness_key: "codex".into(),
            label: "Codex".into(),
            ..Default::default()
        });
        let mut off = tx.get::<v1::Account>("e-proxied").cloned().unwrap();
        off.status = Some(Status::AccountStatusDisabled as i32);
        tx.put(off);
        assert_eq!(refusal(tx), text("Codex"), "being off is not the reason");
    });
}
