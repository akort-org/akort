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
