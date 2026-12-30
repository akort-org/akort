//! A Send that only an account no CLI can use might take is refused as "no account", never as "busy".

use akort_daemon::error::{NO_ROUTE_REASON, ROUTES_BUSY_REASON};
use akort_daemon::fixture::ids;
use akort_daemon::routing::accounts;
use akort_daemon::v1::{self, AccountLifecycleStatus as Status};

use super::send_auto_pin::{connect_only, create_unpinned, host, reason, route_of, send};
use crate::common::{self, TestDir, assert_rejected, clock};

const PROXIED: &str = "claude-proxied";

#[tokio::test]
async fn a_proxied_account_is_neither_busy_nor_a_route() {
    let dir = TestDir::new("auto-pin-proxied");
    let d = common::open_seeded(&dir, clock());
    let thread = create_unpinned(&d).await;
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    let set = async |key: &'static str, status: Status| {
        host(&d, move |tx| {
            let mut account = tx.get::<v1::Account>(key).cloned().unwrap();
            account.status = Some(status as i32);
            tx.put(account);
        })
        .await;
    };
    set(ids::ACCOUNT_CLAUDE_MAX, Status::AccountStatusDisabled).await;
    set(ids::ACCOUNT_CLAUDE_TEAM, Status::AccountStatusCooldown).await;
    let busy = send(&d, &thread, None, false).await;
    assert_eq!(
        reason(&busy),
        ROUTES_BUSY_REASON,
        "a Local account cools down"
    );
    set(ids::ACCOUNT_CLAUDE_TEAM, Status::AccountStatusDisabled).await;

    host(&d, |tx| {
        let inserted = tx.sql().execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES (?1, 'claude', 'org-proxied', 'cliproxy', 0, 1, 'cliproxy', 'https://proxy.example',
               'keychain:akort/account/claude/claude-proxied/api-key', 1, 1)",
            [PROXIED],
        );
        assert_eq!(inserted.unwrap(), 1);
        let row = accounts::get(tx.sql(), PROXIED).unwrap().unwrap();
        accounts::sync_routable_account_in_tx(tx, &row);
    })
    .await;
    for status in [Status::AccountStatusActive, Status::AccountStatusCooldown] {
        set(PROXIED, status).await;
        let refused = send(&d, &thread, None, false).await;
        assert_rejected(&refused, v1::IssueCode::GateBlocked);
        assert_eq!(reason(&refused), NO_ROUTE_REASON, "{status:?}");
        assert_eq!(route_of(&d, &thread.agent), None);
    }
}
