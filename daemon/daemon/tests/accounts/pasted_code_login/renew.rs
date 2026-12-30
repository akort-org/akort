// SPDX-License-Identifier: AGPL-3.0-only
//! Signing in again to an account that exists: its home stays, only a login written now counts, and the receipt says how it ended.

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Duration;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_routing::routing::accounts::LocalLoginOutcome;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_proto::v1::{self, AccountLifecycleStatus as Status, AccountLoginState as S};

use super::host::{CODE, Host, LIMIT, Launched, SIGNS_IN};
use super::{ME, refused};
use crate::account_identity::assert_blocked_by;
use crate::common::{assert_accepted, assert_rejected, local, meta, owner, phase};

const YOU: &str = "you@x.test";
const WORK: &str = "antigravity-work";
const PRIVATE: &str = "antigravity-private";
const NOTHING_SAVED: &str = "The sign-in finished but saved no login for this account.";

fn renewal(id: &str) -> v1::LaunchLocalAccountLoginRequest {
    v1::LaunchLocalAccountLoginRequest {
        source_id: id.into(),
        ..Default::default()
    }
}

async fn renew_as(host: &Host, actor: &Actor, id: &str) -> v1::Receipt {
    let mut meta = meta(local(), 0);
    meta.as_mut().unwrap().device_id = actor.device.clone();
    let request = v1::LaunchLocalAccountLoginRequest {
        meta,
        ..renewal(id)
    };
    host.daemon.submit(actor, request).await.unwrap()
}

/// An account signed in as `email`.
async fn connected(host: &Host, name: &str, email: &str) {
    host.cli_runs(SIGNS_IN, email, LIMIT);
    let login = host.start(name).await;
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);
}

fn token_file(host: &Host, name: &str) -> PathBuf {
    host.home(name)
        .join("antigravity-acp/antigravity-oauth-token")
}

/// Which file it is and what it holds.
fn token(host: &Host, name: &str) -> (u64, Vec<u8>) {
    let path = token_file(host, name);
    let file = std::fs::metadata(&path).unwrap().ino();
    (file, std::fs::read(path).unwrap())
}

async fn row(host: &Host, id: &str) -> v1::AccountSource {
    let request = v1::ListAccountSourcesRequest::default();
    let listed = host.daemon.read_account_sources(&owner(), request).await;
    let mut rows = listed.unwrap().rows.into_iter();
    rows.find(|row| row.r#ref.as_ref().is_some_and(|r| r.id == id))
        .expect("the account is listed")
}

fn status(daemon: &AkortDaemon, id: &str) -> Status {
    let account = daemon.read(|state| state.get::<v1::Account>(id).cloned());
    account.expect("a routable account").status()
}

fn assert_failed(receipt: &v1::Receipt) {
    assert_eq!(phase(receipt), v1::ReceiptPhase::Failed, "{receipt:?}");
    let issue = receipt.issue.as_ref().unwrap().code();
    assert_eq!(issue, v1::IssueCode::ProviderFailure);
    assert!(receipt.result.is_none());
}

#[tokio::test]
async fn a_renewal_that_wrote_a_login_completes_its_receipt() {
    let host = Host::new("renew-ok").await;
    connected(&host, "Work", ME).await;
    let (before, old) = (row(&host, WORK).await, token(&host, "Work"));
    // A person who is no account here yet is taken as it always was.
    for email in [ME, "stranger@x.test"] {
        host.cli_runs(SIGNS_IN, email, LIMIT);
        let login = host.launch(renewal(WORK)).await;
        host.paste(login.id(), CODE).await;
        let (outcome, receipt) = host.ended(&login).await;
        assert_eq!(outcome, LocalLoginOutcome::Succeeded);
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
        let result = receipt.result.as_ref().expect("the account");
        assert_eq!(
            (result.kind.as_str(), result.id.as_str()),
            ("account_sources", WORK)
        );
        assert_eq!(receipt.revision, before.generation);
        assert_ne!(token(&host, "Work").1, old.1);
        assert_eq!(row(&host, WORK).await, before, "{email}");
    }
}

#[tokio::test]
async fn a_renewal_that_fails_keeps_the_home_and_its_login() {
    let host = Host::new("renew-fails").await;
    connected(&host, "Work", ME).await;
    let (before, old) = (row(&host, WORK).await, token(&host, "Work"));
    let beside = host.home("Work").join("conversations");
    std::fs::write(&beside, "keep").unwrap();
    let no_link = "head -c 70000 /dev/zero | tr '\\0' x; sleep 60";
    let nothing_saved = refused(NOTHING_SAVED);
    let failed = |code| LocalLoginOutcome::Failed {
        exit_code: Some(code),
    };
    let file = "\"$HOME/antigravity-acp/antigravity-oauth-token\"";
    let touched = format!("show; read -r code; touch {file}");
    let rewritten =
        format!("show; read -r code; cat {file} > \"$HOME/copy\"; cat \"$HOME/copy\" > {file}");
    let only_beside = "show; read -r code; echo '{\"access_token\":\"b\"}' > \"$HOME/antigravity-acp/acp_token.json\"; chmod 600 \"$HOME/antigravity-acp/acp_token.json\"";
    for (script, code, limit, expected) in [
        (SIGNS_IN, Some("4/wrong"), LIMIT, failed(1)),
        ("exit 3", None, LIMIT, failed(3)),
        (
            "show; sleep 60",
            None,
            Duration::from_millis(400),
            LocalLoginOutcome::TimedOut,
        ),
        (
            no_link,
            None,
            LIMIT,
            refused("The sign-in printed too much text without a sign-in link."),
        ),
        (
            "show; read -r code",
            Some(CODE),
            LIMIT,
            nothing_saved.clone(),
        ),
        (&touched, Some(CODE), LIMIT, nothing_saved.clone()),
        (&rewritten, Some(CODE), LIMIT, nothing_saved.clone()),
        // Only a file that is no login by itself.
        (only_beside, Some(CODE), LIMIT, nothing_saved),
    ] {
        host.cli_runs(script, ME, limit);
        let login = host.launch(renewal(WORK)).await;
        if let Some(code) = code {
            host.paste(login.id(), code).await;
        }
        let (outcome, receipt) = host.ended(&login).await;
        assert_eq!(outcome, expected, "{script}");
        assert_failed(&receipt);
        assert_eq!(token(&host, "Work"), old, "{script}");
        assert_eq!(std::fs::read(&beside).unwrap(), b"keep");
        assert_eq!(row(&host, WORK).await, before, "{script}");
    }
    host.cli_is("/nonexistent/cli".into(), LIMIT);
    let login = host.launch(renewal(WORK)).await;
    let (outcome, receipt) = host.ended(&login).await;
    assert_eq!(outcome, LocalLoginOutcome::SpawnFailed);
    assert_failed(&receipt);
    assert_eq!(token(&host, "Work"), old);
}

#[tokio::test]
async fn the_same_login_in_another_file_counts_as_written() {
    let host = Host::new("renew-same").await;
    connected(&host, "Work", ME).await;
    let old = token(&host, "Work");
    let script = "show; read -r code; cd \"$HOME/antigravity-acp\"; cp -p antigravity-oauth-token new; mv new antigravity-oauth-token";
    host.cli_runs(script, ME, LIMIT);
    let login = host.launch(renewal(WORK)).await;
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);
    let new = token(&host, "Work");
    assert_ne!(new.0, old.0);
    assert_eq!(new.1, old.1);
}

#[tokio::test]
async fn a_renewal_into_the_login_of_another_account_disables_the_renewed_one() {
    let host = Host::new("renew-taken").await;
    connected(&host, "Work", ME).await;
    connected(&host, "Private", YOU).await;
    let (work, private) = (row(&host, WORK).await, row(&host, PRIVATE).await);
    let mut last = private.clone();
    for round in 0..2 {
        host.cli_runs(SIGNS_IN, ME, LIMIT);
        let login = host.launch(renewal(PRIVATE)).await;
        host.paste(login.id(), CODE).await;
        let (outcome, receipt) = host.ended(&login).await;
        assert_eq!(outcome, refused("Already connected as Work"));
        assert_blocked_by(&receipt, WORK);
        assert!(
            token_file(&host, "Private").is_file(),
            "the home is not touched"
        );
        assert_eq!(row(&host, WORK).await, work);

        let now = row(&host, PRIVATE).await;
        assert!(!now.enabled);
        assert_eq!(now.upstream_identity, private.upstream_identity);
        assert_eq!(status(&host.daemon, PRIVATE), Status::AccountStatusDisabled);
        if round > 0 {
            assert_eq!(now, last, "a disabled one stays as it is");
        }
        last = now;
    }

    // The owner's own way to disable moves the generation by as much.
    let request = v1::UpdateAccountSourceRequest {
        meta: meta(local(), 0),
        source: Some(v1::AccountSource {
            enabled: false,
            ..work.clone()
        }),
    };
    assert_accepted(&host.daemon.submit(&owner(), request).await.unwrap());
    let moved = row(&host, WORK).await.generation - work.generation;
    assert_eq!(last.generation - private.generation, moved);

    // Disabled, it can still be renewed as the right person.
    host.cli_runs(SIGNS_IN, YOU, LIMIT);
    let login = host.launch(renewal(PRIVATE)).await;
    host.paste(login.id(), CODE).await;
    let (_, receipt) = host.ended(&login).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    assert!(
        !row(&host, PRIVATE).await.enabled,
        "enabling is up to the owner"
    );
}

#[tokio::test]
async fn files_that_name_two_people_disable_only_when_they_were_written_now() {
    let host = Host::new("renew-mixed").await;
    connected(&host, "Work", ME).await;
    let other = host.home("Work").join("antigravity-acp/acp_token.json");
    std::fs::write(
        &other,
        r#"{"access_token":"b","id_token_email":"you@x.test"}"#,
    )
    .unwrap();
    host.cli_runs("show; read -r code", ME, LIMIT);
    let login = host.launch(renewal(WORK)).await;
    host.paste(login.id(), CODE).await;
    let (outcome, receipt) = host.ended(&login).await;
    assert_eq!(outcome, refused(NOTHING_SAVED));
    assert_failed(&receipt);
    assert!(row(&host, WORK).await.enabled);

    host.cli_runs(SIGNS_IN, ME, LIMIT);
    let login = host.launch(renewal(WORK)).await;
    host.paste(login.id(), CODE).await;
    let (_, receipt) = host.ended(&login).await;
    assert_rejected(&receipt, v1::IssueCode::InvalidArgument);
    assert!(!row(&host, WORK).await.enabled);
    assert!(other.is_file() && token_file(&host, "Work").is_file());
}

/// The first renewal gave way: failed for its client, and the account is as before.
async fn assert_gave_way(host: &Host, old: &Launched) {
    let now = host.ask(old.id(), None).await.unwrap();
    assert_eq!(now.state(), S::Ended);
    let (outcome, receipt) = host.ended(old).await;
    assert_eq!(
        outcome,
        refused("A newer sign-in for this account took its place.")
    );
    assert_failed(&receipt);
}

#[tokio::test]
async fn a_second_renewal_replaces_one_that_waits_and_no_other() {
    let host = Host::new("renew-again").await;
    connected(&host, "Work", ME).await;
    let (old_token, gate) = (token(&host, "Work"), host.state.join("gate"));
    let script = format!(
        "show; IFS= read -r code; while ! [ -e '{}' ]; do sleep 0.01; done; save",
        gate.display()
    );
    host.cli_runs(&script, ME, LIMIT);
    let first = host.launch(renewal(WORK)).await;
    host.reaches(first.id(), S::AwaitingCode).await;
    for other in [
        Actor::owner_with("owner", "another-desktop"),
        Actor::owner_with("another-owner", "desktop-local"),
    ] {
        assert_blocked_by(&renew_as(&host, &other, WORK).await, WORK);
        let now = host.ask(first.id(), None).await.unwrap();
        assert_eq!(now.state(), S::AwaitingCode);
    }

    let second = host.launch(renewal(WORK)).await;
    assert_gave_way(&host, &first).await;
    assert_eq!(token(&host, "Work"), old_token);
    host.paste(second.id(), CODE).await;
    assert_blocked_by(&renew_as(&host, &owner(), WORK).await, WORK);
    std::fs::write(&gate, "").unwrap();
    assert_eq!(host.ended(&second).await.0, LocalLoginOutcome::Succeeded);
    assert_ne!(token(&host, "Work").1, old_token.1);

    let third = host.launch(renewal(WORK)).await;
    host.reaches(third.id(), S::AwaitingCode).await;
}

#[tokio::test]
async fn a_shutdown_keeps_the_home_of_the_account_and_settles_the_renewal() {
    let mut host = Host::new("renew-stop").await;
    connected(&host, "Work", ME).await;
    let old = token(&host, "Work");
    let login = host.launch(renewal(WORK)).await;
    host.reaches(login.id(), S::AwaitingCode).await;
    host.daemon.signal_shutdown();
    host.daemon.drain_pasted_logins().await;
    host.daemon.shutdown();
    assert_eq!(token(&host, "Work"), old);
    host.restart();
    let replay = host.daemon.submit(&owner(), login.request.clone()).await;
    assert_failed(&replay.unwrap());
    assert!(row(&host, WORK).await.enabled);
}

#[tokio::test]
async fn a_renewal_by_source_alone_settles_even_when_memory_does_not_know_the_account() {
    let host = Host::new("renew-unlisted").await;
    connected(&host, "Work", ME).await;
    let forgotten = host.daemon.host(|tx| {
        assert!(tx.remove::<v1::Account>(WORK).is_some());
        Ok(())
    });
    forgotten.await.unwrap().unwrap();
    std::fs::remove_dir_all(host.home("Work")).unwrap();
    let login = host.launch(renewal(WORK)).await;
    let (outcome, receipt) = host.ended(&login).await;
    assert!(
        matches!(outcome, LocalLoginOutcome::Refused { .. }),
        "{outcome:?}"
    );
    assert_failed(&receipt);
}

/// After a conflict the account stays off until it holds a login of its own.
#[tokio::test]
async fn an_account_with_the_login_of_another_cannot_be_enabled() {
    let host = Host::new("renew-enable").await;
    connected(&host, "Work", ME).await;
    connected(&host, "Private", YOU).await;
    let enable = || async {
        let request = v1::UpdateAccountSourceRequest {
            meta: meta(local(), 0),
            source: Some(v1::AccountSource {
                enabled: true,
                ..row(&host, PRIVATE).await
            }),
        };
        host.daemon.submit(&owner(), request).await.unwrap()
    };
    for (email, right) in [(ME, false), (YOU, true)] {
        host.cli_runs(SIGNS_IN, email, LIMIT);
        let login = host.launch(renewal(PRIVATE)).await;
        host.paste(login.id(), CODE).await;
        host.ended(&login).await;
        assert!(!row(&host, PRIVATE).await.enabled);
        match right {
            false => assert_blocked_by(&enable().await, WORK),
            true => assert_accepted(&enable().await),
        }
    }
    assert!(row(&host, PRIVATE).await.enabled);
}

async fn set_status(host: &Host, status: Status) -> v1::Receipt {
    let request = v1::SetAccountStatusRequest {
        idempotency_key: crate::common::rid(),
        harness_id: super::host::PROVIDER.into(),
        account_id: WORK.into(),
        status: Some(status as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
    };
    host.daemon.submit(&owner(), request).await.unwrap()
}

/// Disconnect is the owner's decision: a sign-in makes a reconnect possible but does not do it.
#[tokio::test]
async fn a_disconnected_account_without_its_login_reconnects_only_after_a_renewal() {
    let host = Host::new("renew-reconnect").await;
    connected(&host, "Work", ME).await;
    let hurt = host.daemon.host(|tx| {
        let mut account = tx.get::<v1::Account>(WORK).cloned().expect("account");
        account.health = Some(v1::AccountHealth::Degraded as i32);
        tx.put(account);
        let meta = tx.internal().accounts.get_mut(WORK).expect("meta");
        meta.outage_since_ms = Some(1);
        Ok(())
    });
    hurt.await.unwrap().unwrap();
    assert_accepted(&set_status(&host, Status::AccountStatusDisconnected).await);
    std::fs::remove_file(token_file(&host, "Work")).unwrap();
    let stored = || {
        host.daemon.read(|state| {
            let account = state.get::<v1::Account>(WORK).cloned().expect("account");
            (account, state.internal.accounts[WORK].outage_since_ms)
        })
    };
    let before = stored();

    let refused = set_status(&host, Status::AccountStatusActive).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    let reason = refused.issue.unwrap().provider.expect("a reason");
    assert_eq!(reason.reason_code, "sign in to this account again");
    assert_eq!(stored(), before);

    host.cli_runs(SIGNS_IN, ME, LIMIT);
    let login = host.launch(renewal(WORK)).await;
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);
    assert_eq!(
        status(&host.daemon, WORK),
        Status::AccountStatusDisconnected
    );

    let back = set_status(&host, Status::AccountStatusActive).await;
    assert_eq!(phase(&back), v1::ReceiptPhase::Completed, "{back:?}");
    let (account, outage) = stored();
    assert_eq!(account.status(), Status::AccountStatusActive);
    assert_eq!(account.health(), v1::AccountHealth::Unknown);
    assert_eq!(outage, None);
}
