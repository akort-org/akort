//! No two enabled accounts hold one login, whichever way a row gets enabled.

use super::*;
use crate::routing::accounts::{MoveFence, fence_key};

fn update_request(source: &AccountSource, enabled: bool) -> v1::UpdateAccountSourceRequest {
    let mut request = add_request(&source.provider, &source.account_id, None);
    let wanted = request.source.as_mut().unwrap();
    wanted.enabled = enabled;
    wanted.generation = source.generation;
    let Binding::Local { home_path: home } = &source.binding else {
        panic!("a Local account");
    };
    wanted.home_path = Some(home.to_str().unwrap().to_owned());
    wanted.upstream_identity = source.provider_account_id.clone();
    v1::UpdateAccountSourceRequest {
        meta: request.meta,
        source: request.source,
    }
}

impl Host {
    async fn set_enabled(&self, id: &str, enabled: bool) -> v1::Receipt {
        let request = update_request(&self.row(id).await.unwrap(), enabled);
        let updated = self.daemon.submit(&Actor::owner(), request).await;
        updated.expect("submit update")
    }

    /// An enabled account whose home holds `text`.
    async fn holding(&self, id: &str, text: &str) {
        let added = self.add(add_request("claude", id, None)).await;
        assert_eq!(added.phase, Some(v1::ReceiptPhase::Completed as i32));
        leave(self, id, "first", text);
    }

    fn renewed<'a>(&self, id: &'a str, home: &'a Path, fence_limit: Duration) -> Renewed<'a> {
        Renewed {
            account_id: id,
            provider: "claude",
            home,
            owner_uid: daemon_pool(&self.daemon, daemon_reader(&self.daemon), false)
                .unwrap()
                .owner_uid(),
            fence_limit,
        }
    }

    /// Marks a token refresh of `id` as running, or as over.
    async fn refresh(&self, id: &str, on: bool) {
        let key = fence_key("claude", &self.row(id).await.unwrap().provider_account_id);
        let marked = self.daemon.host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms,
                       refresh_in_progress) VALUES (?1, 'env', 1, 'active', 1, ?2)
                     ON CONFLICT (account_key) DO UPDATE SET refresh_in_progress = excluded.refresh_in_progress",
                    rusqlite::params![key, on],
                )
                .unwrap();
            Ok(())
        });
        marked.await.unwrap().unwrap();
    }
}

fn blocked_by(receipt: &v1::Receipt) -> Option<&str> {
    let issue = receipt.issue.as_ref()?;
    assert_eq!(issue.code(), v1::IssueCode::GateBlocked);
    issue.blockers.as_ref().map(|account| account.id.as_str())
}

#[tokio::test]
async fn enabling_compares_the_login_in_the_home_with_the_enabled_accounts() {
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    host.holding("a2", &format!("key={OTHER}")).await;
    assert!(!is_rejected(&host.set_enabled("a2", false).await));

    leave(&host, "a2", "first", &format!("key={ACCOUNT}"));
    let refused = host.set_enabled("a2", true).await;
    assert_eq!(blocked_by(&refused), Some("a1"));
    assert!(!host.row("a2").await.unwrap().enabled);

    leave(&host, "a2", "second", &format!("key={OTHER}"));
    let refused = host.set_enabled("a2", true).await;
    let issue = refused.issue.expect("two people").code();
    assert_eq!(issue, v1::IssueCode::InvalidArgument);
    assert!(!host.row("a2").await.unwrap().enabled);

    leave(&host, "a2", "first", &format!("key={OTHER}"));
    assert!(!is_rejected(&host.set_enabled("a2", true).await));

    // Nothing to compare: as before.
    for file in ["first", "second"] {
        std::fs::remove_file(host.home("a2").join("kept").join(file)).unwrap();
    }
    assert!(!is_rejected(&host.set_enabled("a2", false).await));
    assert!(!is_rejected(&host.set_enabled("a2", true).await));
    std::os::unix::fs::symlink("/etc/hostname", host.home("a2").join("kept/first")).unwrap();
    assert!(!is_rejected(&host.set_enabled("a2", false).await));
    assert!(!is_rejected(&host.set_enabled("a2", true).await));
}

#[tokio::test]
async fn an_account_added_over_a_folder_with_a_known_login_is_refused() {
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    leave(&host, "a2", "first", &format!("key={ACCOUNT}"));
    let refused = host.add(add_request("claude", "a2", None)).await;
    assert_eq!(blocked_by(&refused), Some("a1"));
    assert!(host.row("a2").await.is_none());
    assert!(host.home("a2").join("kept/first").is_file());

    let mut disabled = add_request("claude", "a2", None);
    disabled.source.as_mut().unwrap().enabled = false;
    assert!(!is_rejected(&host.add(disabled).await));
}

#[tokio::test]
async fn enabling_and_adding_wait_for_a_sign_in_that_is_being_settled() {
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    host.holding("a2", &format!("key={OTHER}")).await;
    assert!(!is_rejected(&host.set_enabled("a2", false).await));

    // The renewal of `a1` as the person of `a2` compares while `a2` is still disabled.
    let settling = lock_provider("claude").await;
    let mut enabling = Box::pin(host.set_enabled("a2", true));
    let mut adding = Box::pin(host.add(add_request("claude", "a3", None)));
    let short = Duration::from_millis(150);
    assert!(
        tokio::time::timeout(short, enabling.as_mut())
            .await
            .is_err()
    );
    assert!(tokio::time::timeout(short, adding.as_mut()).await.is_err());
    assert!(!host.row("a2").await.unwrap().enabled);
    assert!(host.row("a3").await.is_none());
    leave(&host, "a1", "first", &format!("key={OTHER}"));
    drop(settling);
    let both = async { tokio::join!(enabling, adding) };
    let (enabled, added) = tokio::time::timeout(LIMIT, both).await.expect("both end");
    assert_eq!(blocked_by(&enabled), Some("a1"));
    assert!(!is_rejected(&added));
}

#[tokio::test]
async fn a_change_admitted_for_an_enabled_account_never_enables_it_again() {
    let host = Host::new(port());
    host.holding("a1", "token").await;
    let request = update_request(&host.row("a1").await.unwrap(), true);
    let admitted = admit_update_account_source(&host.daemon, &Actor::owner(), &request).await;
    // A renewal that found a conflict turns the account off in between.
    let disabled = host.daemon.host(|tx| {
        let now_ms = tx.now.timestamp_millis();
        disable(tx.sql, "a1", now_ms).map(drop).map_err(rejection)
    });
    disabled.await.unwrap().unwrap();
    let updated = host
        .daemon
        .host(move |tx| update_account_source(tx, &request, admitted).map(drop))
        .await
        .unwrap();
    let code = updated.unwrap_err().code();
    assert_eq!(code, Some(v1::IssueCode::RevisionConflict));
    assert!(!host.row("a1").await.unwrap().enabled);
}

#[tokio::test]
async fn a_conflicting_renewal_waits_for_a_refresh_and_never_claims_what_it_did_not_do() {
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    host.holding("a2", &format!("key={ACCOUNT}")).await;
    let home = host.home("a2");
    host.refresh("a2", true).await;

    let short = Duration::from_millis(250);
    let (_, end) = host
        .renewed("a2", &home, short)
        .settle(host.receipt())
        .await;
    let LoginEnd::Failed(issue) = end else {
        panic!("the account is still enabled, so the receipt must not say it is off");
    };
    assert_eq!(issue.code(), Some(v1::IssueCode::ProviderFailure));
    assert!(host.row("a2").await.unwrap().enabled);

    let settled = host.renewed("a2", &home, LIMIT).settle(host.receipt());
    let over = async {
        tokio::time::sleep(short).await;
        assert!(host.row("a2").await.unwrap().enabled);
        let other_accounts = tokio::time::timeout(short, lock_provider("claude")).await;
        assert!(other_accounts.is_ok(), "they do not wait for the refresh");
        drop(other_accounts);
        host.refresh("a2", false).await;
    };
    let ((_, end), ()) = tokio::join!(settled, over);
    assert!(matches!(end, LoginEnd::Settled));
    assert!(!host.row("a2").await.unwrap().enabled);
}

#[tokio::test]
async fn a_shutdown_ends_the_wait_for_a_refresh() {
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    host.holding("a2", &format!("key={ACCOUNT}")).await;
    host.refresh("a2", true).await;
    host.daemon.signal_shutdown();
    let home = host.home("a2");
    let settled = host.renewed("a2", &home, Duration::from_secs(3600));
    let settled = tokio::time::timeout(LIMIT, settled.settle(host.receipt())).await;
    let (_, end) = settled.expect("ends with the daemon");
    assert!(matches!(end, LoginEnd::Failed(_)));
}

#[tokio::test]
async fn a_refusal_that_was_not_stored_is_not_called_settled() {
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    host.holding("a2", &format!("key={ACCOUNT}")).await;
    let break_receipts = host.daemon.host(|tx| {
        let renamed = "ALTER TABLE receipts RENAME TO receipts_away";
        tx.sql.execute_batch(renamed).unwrap();
        Ok(())
    });
    break_receipts.await.unwrap().unwrap();
    let home = host.home("a2");
    let renewed = host.renewed("a2", &home, Duration::ZERO);
    let (outcome, end) = renewed.settle(host.receipt()).await;
    assert!(matches!(end, LoginEnd::Failed(_)), "{outcome:?}");
    assert!(
        host.row("a2").await.unwrap().enabled,
        "rolled back together"
    );
}

#[tokio::test]
async fn an_account_does_not_move_while_it_signs_in() {
    let host = Host::new(port());
    host.holding("a1", "token").await;
    let row = host.row("a1").await.unwrap();
    let target = NewAccount {
        account_id: "proxy".into(),
        binding: Binding::Cliproxy {
            base_url: "https://proxy.test".into(),
            secret_ref: "keychain:akort/claude/proxy".into(),
        },
        ..as_new(&row)
    };
    let status = |outcome| LocalLoginStatus {
        session_id: "s1".into(),
        source_id: "a1".into(),
        provider: "claude".into(),
        isolated_home: PathBuf::new(),
        outcome,
    };
    assert!(claim_login(
        host.state.clone(),
        status(LocalLoginOutcome::Running)
    ));
    let begin = || async {
        let locks = crate::mesh::refresh::AccountLocks::new();
        let fence = MoveFence::acquire(&locks, "claude", &row.provider_account_id).await;
        let pool = daemon_pool(&host.daemon, daemon_reader(&host.daemon), true).unwrap();
        let target = target.clone();
        let moved = host.daemon.host(move |tx| {
            let moved = pool.begin_move(tx.sql, fence, "a1", &target, 1);
            Ok(moved.map(drop).map_err(|error| error.to_string()))
        });
        moved.await.unwrap().unwrap()
    };
    let refused = begin().await.unwrap_err();
    assert!(
        refused.contains("a sign-in of the account is running"),
        "{refused}"
    );
    assert!(host.row("a1").await.unwrap().enabled);
    end_login(&host.state, "s1", LocalLoginOutcome::Succeeded);
    if let Err(other) = begin().await {
        assert!(!other.contains("sign-in"), "{other}");
    }
}
