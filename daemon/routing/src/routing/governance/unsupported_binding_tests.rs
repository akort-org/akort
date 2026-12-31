//! The live gate refuses an account no CLI agent can use, also for a session that already runs on it.

use rusqlite::Connection;

use super::no_source_tests::{db, healthy, input, route};
use super::*;

/// Gives `acct` a remote row of `provider`.
fn bind(conn: &Connection, provider: &str, source_kind: &str, refresh_owner: &str) {
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('acct', ?1, 'org', ?2, 0, 1, ?3, 'https://remote.example/v1', 'keychain:k', 1, 1)",
        params![provider, source_kind, refresh_owner],
    )
    .expect("insert the source");
}

#[test]
fn every_gate_refuses_a_binding_the_cli_cannot_use_gated_or_not() {
    for provider in ["claude", "codex", "opencode", "antigravity"] {
        for (source_kind, refresh_owner, kind) in [
            ("cliproxy", "cliproxy", "CLIProxy"),
            ("custom", "none", "a custom endpoint"),
        ] {
            if (provider, source_kind) == ("claude", "cliproxy") {
                continue;
            }
            let conn = db();
            bind(&conn, provider, source_kind, refresh_owner);
            let harness = accounts::harness_for_provider(provider);
            let expected = RejectReason::UnsupportedBinding { kind, harness };
            assert_eq!(
                expected.to_string(),
                format!(
                    "the account is reached through {kind}, which {harness} agents cannot use yet. Choose another account for this agent."
                )
            );
            for model in ["gpt-6.2", "gpt-6.3-astra"] {
                let route = route(model);
                for dispatch in [DispatchKind::FreshLaunch, DispatchKind::WarmReuse] {
                    let mut input = input(&route, harness);
                    input.kind = dispatch;
                    assert!(!would_admit(&conn, &input, &healthy).expect("would admit"));
                    assert_eq!(
                        evaluate(&conn, &input, &healthy, 1).expect("evaluate"),
                        GovernanceDecision::Reject(expected)
                    );
                    let recheck = recheck_before_dispatch(&conn, &input, &healthy, None, 1);
                    assert!(
                        matches!(recheck, Err(GovernanceError::Rejected(reason)) if reason == expected),
                        "{provider} {model}: {recheck:?}"
                    );
                }
            }
            let asked: i64 = conn
                .query_row("SELECT COUNT(*) FROM model_approval_bindings", [], |row| {
                    row.get(0)
                })
                .expect("count approvals");
            assert_eq!(asked, 0, "no owner card for an account that cannot run");
        }
    }
}

#[test]
fn a_local_v1_endpoint_and_a_proxied_claude_account_pass_the_binding_check() {
    for (provider, source_kind, refresh_owner) in [
        ("local_v1", "custom", "none"),
        ("claude", "cliproxy", "cliproxy"),
    ] {
        let conn = db();
        bind(&conn, provider, source_kind, refresh_owner);
        let live = live_account(&conn, &healthy, "acct").expect("live account");
        assert_eq!(live, Ok(healthy("acct")), "{provider}");
    }
}
