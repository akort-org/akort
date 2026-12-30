//! Reconnecting, refusing and failing back to accounts, and the seeded sources in full, alike on both hosts.

use super::*;

use v1::AccountLifecycleStatus as Status;

const BLOCKED: Option<v1::IssueCode> = Some(v1::IssueCode::GateBlocked);

async fn set_status(b: &Backend, harness: &str, account: &str, status: Status) -> v1::Receipt {
    let keep = v1::AccountDrainPolicy::AccountDrainKeepPins;
    let answer = b.store.set_account_status(harness, account, status, keep);
    within(answer).await.expect("answered")
}

async fn settled(b: &Backend, account: &'static str, status: Status) -> v1::Account {
    let seen = until(&b.store, move |s| {
        s.accounts[account].status == Some(status as i32)
    });
    seen.await.accounts[account].clone()
}

async fn disconnect_max(b: &Backend) {
    let gone = Status::AccountStatusDisconnected;
    let receipt = set_status(b, HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, gone).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    settled(b, ACCOUNT_CLAUDE_MAX, gone).await;
}

/// Puts a Claude login in Max's home, which the daemon wants to find before Max reconnects.
pub(super) fn write_max_login(live: &Live) {
    let home = live.dir.join("accounts/claude").join(ACCOUNT_CLAUDE_MAX);
    let login = r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r"}}"#;
    #[cfg(unix)]
    providers::write_private(&home, ".credentials.json", login);
    #[cfg(not(unix))]
    std::fs::write(home.join(".credentials.json"), login).expect("write the login");
}

/// Max is signed in; the demo host asks for no login files.
pub(super) fn sign_in_max(b: &Backend) {
    if let Driver::Live(live) = &b.driver {
        write_max_login(live);
    }
}

async fn turn_off(b: &Backend, account: &'static str) {
    let removed = b.store.remove_account_source(account);
    let removed = within(removed).await.expect("answered");
    assert_eq!(phase(&removed), v1::ReceiptPhase::Completed, "{removed:?}");
    settled(b, account, Status::AccountStatusDisabled).await;
}

async fn route_to(b: &Backend, route: v1::RouteTarget, account: &str) -> v1::Receipt {
    let routed = b.store.set_agent_route(
        AGENT_COORDINATOR,
        route,
        v1::ContextPolicy::Keep,
        v1::RouteApplyTiming::Immediate,
        Some(account.into()),
    );
    within(routed).await.expect("answered")
}

/// The issue code of a refusal and the reason it gives.
fn refusal(receipt: &v1::Receipt) -> (Option<v1::IssueCode>, String) {
    let provider = receipt.issue.as_ref().and_then(|i| i.provider.as_ref());
    let reason = provider.map(|p| p.reason_code.clone());
    (issue_code(receipt), reason.unwrap_or_default())
}

#[derive(Debug, PartialEq)]
struct Reconnected {
    receipt: (v1::ReceiptPhase, String),
    health: Option<i32>,
    pending: Option<i32>,
    measured: bool,
    routed: (v1::ReceiptPhase, String),
}

/// Max is rate limited for half an hour and out of quota before it is disconnected; both clocks stand still.
#[tokio::test]
async fn reconnecting_clears_what_held_the_account_back() {
    let seen = parity(|b| async move {
        let on = roll_events_onto_claude(&b).await.account_key;
        assert_eq!(on, ACCOUNT_CLAUDE_MAX);
        b.micro_rate_limit(AGENT_EVENTS, ACCOUNT_CLAUDE_MAX, 1_800_000)
            .await;
        b.macro_quota_exhausted(AGENT_EVENTS, ACCOUNT_CLAUDE_MAX)
            .await;
        until(&b.store, |s| s.pins_on(ACCOUNT_CLAUDE_MAX) == 0).await;
        sign_in_max(&b);
        disconnect_max(&b).await;

        let active = Status::AccountStatusActive;
        let receipt = set_status(&b, HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, active).await;
        let account = settled(&b, ACCOUNT_CLAUDE_MAX, active).await;
        let route = local_route(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE);
        let routed = route_to(&b, route, ACCOUNT_CLAUDE_MAX).await;
        let after = account_barrier(&b, "acct-reconnect-barrier").await;
        b.close();
        Reconnected {
            receipt: (phase(&receipt), rid(&receipt.result)),
            health: account.health,
            pending: account.pending_status,
            measured: account.measured_at.is_some(),
            routed: (
                phase(&routed),
                after.pins[AGENT_COORDINATOR].account_key.clone(),
            ),
        }
    })
    .await;
    let completed = (v1::ReceiptPhase::Completed, ACCOUNT_CLAUDE_MAX.to_owned());
    assert_eq!(
        seen,
        Reconnected {
            receipt: completed.clone(),
            health: Some(v1::AccountHealth::Unknown as i32),
            pending: None,
            measured: false,
            routed: completed,
        }
    );
}

#[tokio::test]
async fn a_disconnected_account_takes_no_other_status() {
    let seen = parity(|b| async move {
        disconnect_max(&b).await;
        let mut refused = Vec::new();
        for status in [
            Status::AccountStatusDraining,
            Status::AccountStatusCooldown,
            Status::AccountStatusDisabled,
            Status::AccountStatusDisconnected,
        ] {
            let receipt = set_status(&b, HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, status).await;
            refused.push(issue_code(&receipt));
        }
        let active = Status::AccountStatusActive;
        let foreign = set_status(&b, HARNESS_CODEX, ACCOUNT_CLAUDE_MAX, active).await;
        let after = account_barrier(&b, "acct-status-barrier").await;
        let status = after.accounts[ACCOUNT_CLAUDE_MAX].status;
        b.close();
        (refused, issue_code(&foreign), status)
    })
    .await;
    assert_eq!(seen.0, [BLOCKED; 4]);
    assert_eq!(seen.1, Some(v1::IssueCode::NotFound), "another harness");
    assert_eq!(seen.2, Some(Status::AccountStatusDisconnected as i32));
}

/// Changes Max's source as the settings page does: the listed row, edited.
async fn edit_max(b: &Backend, change: impl FnOnce(&mut v1::AccountSource)) {
    let request = v1::ListAccountSourcesRequest::default();
    let listed = within(b.client.list_account_sources(request)).await;
    let mut rows = listed.expect("listed").rows.into_iter();
    let row = rows.find(|row| rid(&row.r#ref) == ACCOUNT_CLAUDE_MAX);
    let mut row = row.expect("Max has a source");
    change(&mut row);
    let updated = update_source(b, row).await.expect("answered");
    assert_eq!(updated.phase, v1::ReceiptPhase::Completed, "{updated:?}");
}

#[tokio::test]
async fn a_disconnected_account_stays_so_until_it_reconnects() {
    let seen = parity(|b| async move {
        sign_in_max(&b);
        disconnect_max(&b).await;
        let max = |s: &StoreSnapshot| {
            let account = &s.accounts[ACCOUNT_CLAUDE_MAX];
            (account.label.clone(), account.status)
        };
        let mut seen = Vec::new();
        edit_max(&b, |row| row.label = "Renamed".into()).await;
        seen.push(max(&*account_barrier(&b, "acct-sticky-label").await));
        let order = [ACCOUNT_CLAUDE_TEAM, ACCOUNT_CLAUDE_MAX];
        let reordered = reorder_sources(&b, HARNESS_CLAUDE, &order).await;
        assert_eq!(reordered.expect("answered").issue, None);
        seen.push(max(&*account_barrier(&b, "acct-sticky-order").await));
        edit_max(&b, |row| row.enabled = false).await;
        seen.push(max(&*account_barrier(&b, "acct-sticky-off").await));
        edit_max(&b, |row| row.enabled = true).await;
        seen.push(max(&*account_barrier(&b, "acct-sticky-on").await));
        let active = Status::AccountStatusActive;
        let receipt = set_status(&b, HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, active).await;
        seen.push(max(&*account_barrier(&b, "acct-sticky-back").await));
        b.close();
        (seen, phase(&receipt), refusal(&receipt))
    })
    .await;
    let renamed = |status: Status| ("Renamed".to_owned(), Some(status as i32));
    let gone = renamed(Status::AccountStatusDisconnected);
    let back = renamed(Status::AccountStatusActive);
    assert_eq!(
        seen.0,
        [gone.clone(), gone.clone(), gone.clone(), gone, back]
    );
    assert_eq!(seen.1, v1::ReceiptPhase::Completed, "{:?}", seen.2);
}

/// Only the daemon holds login files, so the demo host never refuses for this.
#[tokio::test]
async fn the_daemon_reconnects_an_account_only_with_a_login_in_its_home() {
    let b = backend(Kind::Grpc).await;
    disconnect_max(&b).await;
    let active = Status::AccountStatusActive;
    let refused = set_status(&b, HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, active).await;
    let reason = "sign in to this account again".to_owned();
    assert_eq!(refusal(&refused), (BLOCKED, reason));
    let after = account_barrier(&b, "acct-login-barrier").await;
    let gone = Some(Status::AccountStatusDisconnected as i32);
    assert_eq!(after.accounts[ACCOUNT_CLAUDE_MAX].status, gone);

    sign_in_max(&b);
    let receipt = set_status(&b, HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, active).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    settled(&b, ACCOUNT_CLAUDE_MAX, active).await;
    b.close();
}

const PROXIED: &str = "codex-proxied";
const CUSTOM: &str = "codex-custom";
const BEHIND: &str = "codex-behind";

/// Stores the two Codex sources that need a running proxy or that no add accepts, first in the sign-in order.
async fn put_unusable_sources(b: &Backend) {
    match &b.driver {
        Driver::Shadow(controls) => {
            let proxied = v1::AccountSource {
                kind: Some(v1::AccountSourceKind::Cliproxy as i32),
                label: "Proxied".into(),
                secret_ref: Some("keychain:proxied".into()),
                refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
                ..custom_source(PROXIED, HARNESS_CODEX, "up-proxied", true)
            };
            let custom = v1::AccountSource {
                label: "Custom".into(),
                priority: 1,
                ..custom_source(CUSTOM, HARNESS_CODEX, "up-custom", true)
            };
            for source in [proxied, custom] {
                assert!(controls.put_account_source(source));
            }
        }
        Driver::Live(live) => {
            use akort_daemon_routing::routing::accounts;
            let stored = live.daemon.host(|tx| {
                let rows = format!(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority,
                       refresh_owner, base_url, secret_ref, label, created_at_ms, updated_at_ms)
                     VALUES ('{PROXIED}', 'codex', 'up-proxied', 'cliproxy', 0,
                       'cliproxy', 'http://127.0.0.1:9999', 'keychain:proxied', 'Proxied', 0, 0);
                     INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority,
                       refresh_owner, base_url, label, created_at_ms, updated_at_ms)
                     VALUES ('{CUSTOM}', 'codex', 'up-custom', 'custom', 1,
                       'none', 'http://127.0.0.1:9999', 'Custom', 0, 0);"
                );
                tx.sql.execute_batch(&rows).expect("insert the sources");
                for id in [PROXIED, CUSTOM] {
                    let row = accounts::get(tx.sql, id).expect("read").expect("stored");
                    accounts::sync_routable_account_in_tx(tx, &row);
                }
                Ok(())
            });
            stored.await.expect("host").expect("accepted");
        }
    }
    until(&b.store, |s| {
        [PROXIED, CUSTOM]
            .iter()
            .all(|id| s.accounts.contains_key(*id))
    })
    .await;
}

#[tokio::test]
async fn a_source_the_cli_cannot_use_is_skipped_and_refused_by_name() {
    let seen = parity(|b| async move {
        put_unusable_sources(&b).await;
        let home = b.state_dir().join("accounts/codex").join(BEHIND);
        let behind = v1::AccountSource {
            priority: 2,
            ..local_source(BEHIND, &home)
        };
        let added = add_source(&b, behind).await;
        assert_eq!(added.expect("answered").issue, None);
        let picked = pick_from_codex_pool(&b).await;
        let mut refused = Vec::new();
        for id in [PROXIED, CUSTOM] {
            let codex = local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS);
            refused.push(refusal(&route_to(&b, codex, id).await));
        }
        b.close();
        (picked, refused)
    })
    .await;
    let picked = (v1::ReceiptPhase::Completed, BEHIND.to_owned(), 3);
    assert_eq!(seen.0, picked);
    let said = |label: &str, kind: &str| {
        let text = format!(
            "account {label} is reached through {kind}, which Codex agents cannot use yet. Choose another account for this agent."
        );
        (BLOCKED, text)
    };
    let expected = [
        said("Proxied", "CLIProxy"),
        said("Custom", "a custom endpoint"),
    ];
    assert_eq!(seen.1, expected);
}

#[tokio::test]
async fn an_account_that_is_off_does_not_reconnect() {
    let seen = parity(|b| async move {
        turn_off(&b, ACCOUNT_CLAUDE_MAX).await;
        disconnect_max(&b).await;
        let active = Status::AccountStatusActive;
        let refused = set_status(&b, HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, active).await;
        let after = account_barrier(&b, "acct-off-barrier").await;
        let status = after.accounts[ACCOUNT_CLAUDE_MAX].status;
        b.close();
        (refusal(&refused), status)
    })
    .await;
    assert_eq!(seen.0, (BLOCKED, "turn this account on first".to_owned()));
    assert_eq!(seen.1, Some(Status::AccountStatusDisconnected as i32));
}

#[tokio::test]
async fn a_named_account_that_is_off_or_limited_is_refused_with_the_same_words() {
    let seen = parity(|b| async move {
        turn_off(&b, ACCOUNT_CLAUDE_MAX).await;
        let claude = local_route(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE);
        let off = route_to(&b, claude, ACCOUNT_CLAUDE_MAX).await;
        let codex = local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS);
        let limited = route_to(&b, codex, ACCOUNT_CODEX_STUDIO).await;
        b.close();
        (refusal(&off), refusal(&limited))
    })
    .await;
    let said = |label: &str, model: &str| {
        let text = format!(
            "account {label} is disabled, busy or rate limited. When it is available again, choose {model} on {label} for this agent to start it."
        );
        (BLOCKED, text)
    };
    assert_eq!(seen.0, said("Max", MODEL_CLAUDE_OPUS));
    assert_eq!(seen.1, said("Studio", MODEL_GPT5));
}

/// North, where the agent started, stays unavailable; Team is the pool's only account that comes back.
#[tokio::test]
async fn next_turn_failback_takes_another_account_of_the_primary_pool() {
    let seen = parity(|b| async move {
        let fallback = roll_events_onto_claude(&b).await;
        let draining = Status::AccountStatusDraining;
        let drained = set_status(&b, HARNESS_CODEX, ACCOUNT_NORTH, draining).await;
        assert_eq!(phase(&drained), v1::ReceiptPhase::Completed, "{drained:?}");
        b.recover_quota(ACCOUNT_CODEX_TEAM).await;
        let waiting = account_barrier(&b, "acct-failback-before").await;
        let waiting = waiting.pins[AGENT_EVENTS].clone();
        b.turn_boundary(AGENT_EVENTS).await;
        let back = account_barrier(&b, "acct-failback-after").await;
        let back = back.pins[AGENT_EVENTS].clone();
        b.close();
        [fallback, waiting, back].map(|pin| (pin.account_key, pin.generation))
    })
    .await;
    let on = |account: &str, generation| (account.to_owned(), generation);
    assert_eq!(
        seen,
        [
            on(ACCOUNT_CLAUDE_MAX, 3),
            on(ACCOUNT_CLAUDE_MAX, 3),
            on(ACCOUNT_CODEX_TEAM, 4),
        ]
    );
}

#[tokio::test]
async fn the_seeded_sources_are_the_same_in_every_field() {
    let seen = parity(|b| async move {
        let request = v1::ListAccountSourcesRequest::default();
        let listed = within(b.client.list_account_sources(request)).await;
        let listed = listed.expect("listed");
        let root = PathBuf::from(listed.accounts_root.expect("accounts folder"));
        let relative = |home: String| {
            let below = std::path::Path::new(&home).strip_prefix(&root);
            let below = below.unwrap_or_else(|_| panic!("{home} is below {root:?}"));
            below.to_str().expect("utf8").replace('\\', "/")
        };
        let rows = listed.rows.into_iter().map(|mut row| {
            row.home_path = row.home_path.map(relative);
            row
        });
        let rows: Vec<_> = rows.collect();
        b.close();
        rows
    })
    .await;
    assert_eq!(seen.len(), 7);
    let (studio, local): (Vec<_>, Vec<_>) = seen
        .into_iter()
        .partition(|row| rid(&row.r#ref) == ACCOUNT_STUDIO_GPU);
    for row in local {
        let home = format!("{}/{}", row.harness_key, rid(&row.r#ref));
        assert_eq!(row.home_path, Some(home));
        assert_eq!(row.kind, Some(v1::AccountSourceKind::Local as i32));
        let owner = Some(v1::AccountRefreshOwner::LocalHarness as i32);
        assert_eq!(row.refresh_owner, owner);
        assert_eq!((row.base_url, row.secret_ref), (None, None));
        assert_eq!(row.generation, 1);
    }
    let [studio] = studio.as_slice() else {
        panic!("one Studio source: {studio:?}");
    };
    assert_eq!(studio.kind, Some(v1::AccountSourceKind::Custom as i32));
    let address = Some("https://studio-gpu.example/v1");
    assert_eq!(studio.base_url.as_deref(), address);
    let key = Some("keychain:akort/account/local_v1/local-v1-studio/api-key");
    assert_eq!(studio.secret_ref.as_deref(), key, "it has a key");
    let owner = Some(v1::AccountRefreshOwner::None as i32);
    assert_eq!(studio.refresh_owner, owner);
    assert_eq!((studio.home_path.as_deref(), studio.generation), (None, 1));
}
