//! No two enabled accounts hold one login, whichever way a row gets enabled.

use std::collections::VecDeque;
use std::sync::Mutex;

use akort_daemon_kernel::mesh::credential_row::CredentialError;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;
use akort_daemon_kernel::mesh::{PeerPin, TokenEndpoint, TokenEndpointError, TokenGrant, pin_peer};
use akort_mesh::canon;
use zeroize::Zeroizing;

use super::*;
use crate::Io;
use crate::mesh::{credentials, refresh};
use crate::routing::accounts::{MoveFence, fence_key};
use crate::test_support::StillClock;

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

    async fn fence_key(&self, id: &str) -> String {
        let row = self.row(id).await.unwrap();
        fence_key(&row.provider, &row.provider_account_id)
    }

    async fn sql(&self, sql: &'static str, key: String) {
        let done = self.daemon.host(move |tx| {
            assert_eq!(tx.sql.execute(sql, [key]).unwrap(), 1);
            Ok(())
        });
        done.await.unwrap().unwrap();
    }

    /// Marks a token refresh of `id` as running.
    async fn refreshing(&self, id: &str) {
        let marked = "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms,
                        refresh_in_progress) VALUES (?1, 'env-local', 1, 'active', 1, 1)";
        self.sql(marked, self.fence_key(id).await).await;
    }

    /// Gives the daemon a vault, and a token endpoint that gives `answers` in turn.
    fn brokering(&self, answers: Vec<Result<TokenGrant, TokenEndpointError>>) {
        let store = credentials::LeaseStore::new(Some(Arc::new(MemoryVault::new())))
            .with_token_endpoint(Arc::new(Answers(Mutex::new(answers.into()))));
        self.daemon.mesh().replace_credentials(Arc::new(store));
    }

    /// A new sign-in of the brokered account behind `id`, which ends its refresh.
    async fn authorize(&self, id: &str) {
        let key = self.fence_key(id).await;
        let kind = v1::CredentialGrantKind::OauthLease;
        refresh::authorize_account(self.daemon.core(), &key, kind, token_grant())
            .await
            .unwrap();
    }

    async fn refresh(&self, id: &str) -> Result<(), CredentialError> {
        refresh::refresh_account(self.daemon.core(), &self.fence_key(id).await).await
    }

    /// Lets a conflicting renewal of `a2` be refused once by what holds the account, then runs `end`; also says how long the renewal took.
    async fn renew_until(
        &self,
        end: impl Future<Output = ()>,
    ) -> (LocalLoginOutcome, LoginEnd, Duration) {
        let start = tokio::time::Instant::now();
        let home = self.home("a2");
        let renewed = self.renewed("a2", &home, WAIT);
        let settling = async {
            let (outcome, end) = renewed.settle(self.receipt()).await;
            (outcome, end, start.elapsed())
        };
        let ending = async {
            // The renewal gives this lock up right before its first attempt, and the writer runs that before this read.
            drop(lock_provider("claude").await);
            assert!(self.row("a2").await.unwrap().enabled, "still held");
            end.await;
        };
        let both = async { tokio::join!(biased; settling, ending) };
        let bounded = tokio::time::timeout(WAIT * 2, both).await;
        bounded.expect("bounded").0
    }
}

/// How long a renewal waits for a held account in paused time.
const WAIT: Duration = Duration::from_secs(30);

struct Answers(Mutex<VecDeque<Result<TokenGrant, TokenEndpointError>>>);

impl TokenEndpoint for Answers {
    fn refresh<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> Io<'a, Result<TokenGrant, TokenEndpointError>> {
        let answer = self.0.lock().unwrap().pop_front();
        Box::pin(async move { answer.expect("no more refreshes") })
    }
}

fn token_grant() -> TokenGrant {
    TokenGrant {
        access_token: Zeroizing::new(b"access".to_vec()),
        refresh_token: Some(Zeroizing::new(b"refresh".to_vec())),
        expires_at_ms: i64::MAX,
    }
}

/// The old owner `env-a` of `account`, and its signed notice that `env-c` owns it now.
fn moved_to_another_host(account: &str) -> (PeerPin, v1::CredentialOwnerChanged) {
    let signing = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let pin = PeerPin {
        env_id: "env-a".into(),
        ed25519_pub: signing.verifying_key().to_bytes(),
        noise_x25519_pub: [1; 32],
        sealing_x25519_pub: [2; 32],
        revoked: false,
    };
    let digest = [0; 32];
    let signed = canon::purge_proof(&canon::PurgeProofFields {
        version: 1,
        transfer_id: "t1",
        account,
        old_owner_env: "env-a",
        successor_env: "env-c",
        old_epoch: 1,
        new_epoch: 2,
        purged_at_ms: 0,
        tombstone_digest: &digest,
    });
    let proof = v1::PurgeProof {
        version: 1,
        transfer_id: "t1".into(),
        account: account.into(),
        old_owner_env: "env-a".into(),
        successor_env: "env-c".into(),
        old_epoch: 1,
        new_epoch: 2,
        purged_at_ms: 0,
        tombstone_digest: digest.to_vec(),
        signature: canon::sign(&signing, &signed.unwrap()).to_vec(),
    };
    let notice = v1::CredentialOwnerChanged {
        account: account.into(),
        new_epoch: 2,
        new_owner_env: "env-c".into(),
        proof: Some(proof),
    };
    (pin, notice)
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
    host.refreshing("a2").await;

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
        host.brokering(Vec::new());
        host.authorize("a2").await;
    };
    let ((_, end), ()) = tokio::join!(settled, over);
    assert!(matches!(end, LoginEnd::Settled));
    assert!(!host.row("a2").await.unwrap().enabled);
}

#[derive(Debug, Clone, Copy)]
enum HoldEnd {
    NewLogin,
    Refreshed,
    Disconnected,
    NewOwner,
}

/// The fifth end, a recovered move, is out of this crate's reach: `recovering_a_move_wakes_whoever_waits_for_its_account` in the supervisor's `domain_tests::routing_accounts` proves it.
#[tokio::test(start_paused = true)]
async fn each_of_the_five_hold_ends_disables_the_account_with_no_time_passing() {
    let clock = StillClock::hold();
    for how in [
        HoldEnd::NewLogin,
        HoldEnd::Refreshed,
        HoldEnd::Disconnected,
        HoldEnd::NewOwner,
    ] {
        let host = Host::new(port());
        host.holding("a1", &format!("key={ACCOUNT}")).await;
        host.holding("a2", &format!("key={ACCOUNT}")).await;
        // Akort refreshes only the tokens of providers like this one.
        let brokered = "UPDATE account_sources SET provider = 'opencode', generation = generation + 1 WHERE account_id = ?1";
        host.sql(brokered, "a2".into()).await;
        let key = host.fence_key("a2").await;
        // The first refresh gets no answer, so its mark stays.
        let mut answers = vec![Err(TokenEndpointError::Unavailable("down".into()))];
        match how {
            HoldEnd::Refreshed => answers.push(Ok(token_grant())),
            HoldEnd::Disconnected => answers.push(Err(TokenEndpointError::InvalidGrant)),
            HoldEnd::NewLogin | HoldEnd::NewOwner => {}
        }
        host.brokering(answers);
        let (pin, notice) = moved_to_another_host(&key);
        if let HoldEnd::NewOwner = how {
            let transferring = "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, transfer_id, updated_at_ms)
                                VALUES (?1, 'env-a', 1, 'awaiting_reauth', 't0', 1)";
            host.sql(transferring, key).await;
            let pinned = host.daemon.host(move |tx| pin_peer(tx, &pin, 0)).await;
            pinned.unwrap().unwrap();
        } else {
            host.authorize("a2").await;
            let unanswered = host.refresh("a2").await;
            assert!(matches!(unanswered, Err(CredentialError::Unavailable(_))));
        }

        let end = async {
            match how {
                HoldEnd::NewLogin => host.authorize("a2").await,
                HoldEnd::Refreshed => host.refresh("a2").await.unwrap(),
                HoldEnd::Disconnected => {
                    let refused = host.refresh("a2").await;
                    assert!(matches!(refused, Err(CredentialError::AuthRequired)));
                }
                HoldEnd::NewOwner => {
                    credentials::apply_owner_changed(host.daemon.core(), "env-a", notice)
                        .await
                        .unwrap();
                }
            }
        };
        let (outcome, end, _) = host.renew_until(end).await;
        assert!(matches!(end, LoginEnd::Settled), "{how:?}: {outcome:?}");
        assert!(!host.row("a2").await.unwrap().enabled, "{how:?}");
        assert_eq!(clock.passed(), Duration::ZERO, "{how:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn at_the_fence_limit_the_refusal_says_not_disabled() {
    let clock = StillClock::hold();
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    host.holding("a2", &format!("key={ACCOUNT}")).await;
    host.refreshing("a2").await;
    let reach_limit = async {
        let step = Duration::from_millis(1);
        tokio::time::advance(WAIT - step).await;
        assert!(host.row("a2").await.unwrap().enabled);
        tokio::time::advance(step).await;
    };
    let (outcome, end, took) = host.renew_until(reach_limit).await;
    assert_eq!((took, clock.passed()), (WAIT, WAIT));
    let LocalLoginOutcome::Refused { reason } = outcome else {
        panic!("not a refusal: {outcome:?}");
    };
    assert!(reason.ends_with("could not be turned off"), "{reason}");
    assert!(matches!(end, LoginEnd::Failed(_)));
    assert!(host.row("a2").await.unwrap().enabled);
}

#[tokio::test]
async fn a_shutdown_ends_the_wait_for_a_refresh() {
    let host = Host::new(port());
    host.holding("a1", &format!("key={ACCOUNT}")).await;
    host.holding("a2", &format!("key={ACCOUNT}")).await;
    host.refreshing("a2").await;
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
