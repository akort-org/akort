//! Sign-ins of the same provider that run beside a reconnect.

use super::*;

#[tokio::test]
async fn a_running_sign_in_blocks_the_reconnect_until_it_ends() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    rig.sign_in_starts("claude", ID);
    rig.assert_blocked_by(ID).await;
    end_login(&rig.state, "s1", LocalLoginOutcome::Succeeded);
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn a_sign_in_of_another_provider_blocks_no_reconnect() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    let (request, owner) = (rig.request(), Actor::owner());
    let admission = request.admit(&rig.daemon, &owner);
    let admission = admission.expect("a reconnect is admitted").await;
    rig.sign_in_starts("codex", "codex-work");
    let decided = decide(&rig, request, Some(admission)).await;
    decided.expect("reconnected beside a sign-in that starts");
    let left = rig.host(|tx| {
        disconnected(tx, ID);
        Ok(())
    });
    left.await.expect("disconnect");
    rig.assert_reconnects().await;
}

fn already_connected() -> LocalLoginOutcome {
    LocalLoginOutcome::Refused {
        reason: format!("Already connected as {ID}").into(),
    }
}

/// Another account's renewal takes neither lock of the reconnect before its CLI writes this account's login. One that
/// succeeds waits for the provider's lock, so only one that fails can be over before the decision.
#[tokio::test]
async fn a_renewal_of_another_account_after_the_duplicate_check_refuses_the_reconnect() {
    let script = "umask 077; mkdir -p \"$HOME/kept\"; echo key=me > \"$HOME/kept/first\"; \
                  while ! [ -e \"$HOME/gate\" ]; do sleep 0.01; done; ! [ -e \"$HOME/fail\" ]";
    for finished in [false, true] {
        let rig = Rig::on(FakeAccountPort::signing_in(script));
        rig.add("claude", ID, SourceBinding::OwnHome).await;
        rig.add("claude", "other", SourceBinding::OwnHome).await;
        rig.sign_in(ID, "key=me");
        rig.sign_in("other", "key=them");
        let gate = rig.state.join("accounts/claude/other/gate");
        let (request, owner) = (rig.request(), Actor::owner());
        let admission = request.admit(&rig.daemon, &owner);
        let admission = admission.expect("a reconnect is admitted").await;

        let launched = rig.daemon.submit(&owner, rig.launch("other"));
        let launched = tokio::time::timeout(LIMIT, launched).await;
        let launched = launched.expect("it waits for nothing").expect("launch");
        let written = async {
            while std::fs::read(rig.login("other")).unwrap() != b"key=me\n" {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let written = tokio::time::timeout(LIMIT, written).await;
        written.expect("the renewal writes its login");
        if finished {
            std::fs::write(gate.with_file_name("fail"), "").unwrap();
            std::fs::write(&gate, "").unwrap();
            let failed = LocalLoginOutcome::Failed { exit_code: Some(1) };
            assert_eq!(rig.outcome(launched.clone()).await, failed);
        }
        assert_eq!(login_pending(&rig.state, "other"), !finished);

        let before = rig.row();
        let refused = decide(&rig, request, Some(admission)).await.unwrap_err();
        assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
        assert_eq!(refused.issue().blockers.as_ref().unwrap().id, "other");
        assert_eq!(rig.row(), before, "finished: {finished}");

        if finished {
            // Nothing checked what the failed sign-in left, so the homes themselves tell.
            rig.assert_blocked_by("other").await;
            rig.sign_in("other", "key=them");
        } else {
            std::fs::write(&gate, "").unwrap();
            assert_eq!(rig.outcome(launched).await, already_connected());
        }
        rig.assert_reconnects().await;
    }
}

#[tokio::test]
async fn a_sign_in_seen_only_by_the_transaction_blocks_the_reconnect() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    let (request, owner) = (rig.request(), Actor::owner());
    let admission = request.admit(&rig.daemon, &owner);
    let admission = admission.expect("a reconnect is admitted").await;
    // No launch can get here while the admission lives; the transaction does not rely on that.
    rig.sign_in_starts("claude", ID);
    let before = rig.row();
    let refused = decide(&rig, request, Some(admission)).await.unwrap_err();
    assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
    assert_eq!(refused.issue().blockers.as_ref().unwrap().id, ID);
    assert_eq!(rig.row(), before);
}

/// The whole sign-in, up to a login of another account in the home, waits until the reconnect is decided.
#[tokio::test]
async fn a_launch_during_the_reconnect_starts_only_after_its_decision() {
    let script = "umask 077; mkdir -p \"$HOME/kept\"; echo key=them > \"$HOME/kept/first\"";
    let rig = Rig::on(FakeAccountPort::signing_in(script));
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.add("claude", "other", SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    rig.sign_in("other", "key=them");
    let owner = Actor::owner();
    let request = rig.request();
    let admission = request.admit(&rig.daemon, &owner);
    let admission = admission.expect("a reconnect is admitted").await;
    let mut launched = Box::pin(rig.daemon.submit(&owner, rig.launch(ID)));
    let short = std::time::Duration::from_millis(150);
    let early = tokio::time::timeout(short, launched.as_mut()).await;
    assert!(early.is_err(), "the launch waits for the account's lock");
    assert!(!login_pending(&rig.state, ID));
    assert_eq!(std::fs::read(rig.login(ID)).unwrap(), b"key=me");
    let decided = decide(&rig, request, Some(admission)).await;
    decided.expect("the login that was checked is still there");
    assert_eq!(rig.row().0.status(), Status::AccountStatusActive);

    let launched = tokio::time::timeout(LIMIT, launched).await;
    let launched = launched.expect("the lock is free").expect("launch");
    let refused = LocalLoginOutcome::Refused {
        reason: "Already connected as other".into(),
    };
    assert_eq!(rig.outcome(launched).await, refused);
    assert_eq!(rig.row().0.status(), Status::AccountStatusDisabled);
}
