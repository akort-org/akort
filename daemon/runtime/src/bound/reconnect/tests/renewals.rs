//! What lifts the mark of a rejected login: a sign-in that saved a login, and no other change of the account.

use super::rejected::REJECTED;
use super::*;
use crate::bound::login_code::NOTHING_SAVED;
use crate::routing::accounts::reject_credential;

const ACTIVE: Status = Status::AccountStatusActive;

/// Saves `key=me` as a CLI does, in a new file, so that the same key counts as a new login.
fn saves() -> FakeAccountPort {
    FakeAccountPort::signing_in(
        "umask 077; mkdir -p \"$HOME/kept\"; echo key=me > \"$HOME/kept/new\"; \
         mv -f \"$HOME/kept/new\" \"$HOME/kept/first\"",
    )
}

/// A marked account that holds `key=me`.
async fn marked(port: FakeAccountPort) -> Rig {
    let rig = Rig::on(port);
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me\n");
    rig.mark(ACTIVE).await;
    rig
}

impl Rig {
    async fn submit(&self, launch: &v1::LaunchLocalAccountLoginRequest) -> v1::Receipt {
        let sent = self.daemon.submit(&Actor::owner(), launch.clone()).await;
        sent.expect("submit")
    }

    /// What a client that asks again finds once the sign-in's receipt is settled.
    async fn settled(&self, launch: &v1::LaunchLocalAccountLoginRequest) -> v1::ReceiptPhase {
        let settled = async {
            loop {
                let phase = self.submit(launch).await.phase();
                if phase != v1::ReceiptPhase::Accepted {
                    return phase;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let settled = tokio::time::timeout(LIMIT, settled).await;
        settled.expect("the receipt of a browser sign-in is settled")
    }

    /// Saves the account as Settings does, with this label and switch.
    async fn save(&self, label: &'static str, enabled: bool) {
        let row = self.host(|tx| Ok(get(tx.sql, ID).expect("read").expect("a source")));
        let row = row.await.expect("read the account");
        let Binding::Local { home_path } = &row.binding else {
            panic!("a Local account");
        };
        let request = v1::UpdateAccountSourceRequest {
            meta: self.launch(ID).meta,
            source: Some(v1::AccountSource {
                r#ref: Some(v1::Ref {
                    kind: "account_sources".into(),
                    id: ID.into(),
                    ..Default::default()
                }),
                kind: Some(v1::AccountSourceKind::Local as i32),
                harness_key: row.provider.clone(),
                label: label.into(),
                priority: row.priority,
                enabled,
                upstream_identity: row.provider_account_id.clone(),
                refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
                home_path: Some(home_path.to_str().expect("text").to_owned()),
                generation: row.generation,
                ..Default::default()
            }),
        };
        let saved = self.daemon.submit(&Actor::owner(), request).await;
        let saved = saved.expect("submit");
        assert_eq!(saved.phase(), v1::ReceiptPhase::Completed, "{saved:?}");
    }
}

/// T15 (sign-in half) and T49: also with the same key, and also in a daemon that started after the rejection.
#[tokio::test]
async fn t15_t49_a_browser_sign_in_clears_the_mark_and_wakes_each_held_agent_once() {
    for restarted in [false, true] {
        let case = format!("restarted: {restarted}");
        let mut rig = marked(saves()).await;
        if restarted {
            rig.restart(saves());
        }
        rig.assert_marked(&case).await;
        let launch = rig.launch(ID);
        let launched = rig.submit(&launch).await;
        let outcome = rig.outcome(launched).await;
        assert_eq!(outcome, LocalLoginOutcome::Succeeded, "{case}");
        rig.assert_restored(2, &case).await;
        assert_eq!(rig.settled(&launch).await, v1::ReceiptPhase::Completed);

        let late = rig.host(|tx| Ok(reject_credential(tx.sql, ID, Some(1)).expect("reject")));
        let marks = late.await.expect("a late 401");
        assert!(
            !marks,
            "a 401 of the login before the sign-in marks nothing"
        );

        let again = rig.submit(&rig.launch(ID)).await;
        let outcome = rig.outcome(again).await;
        assert_eq!(outcome, LocalLoginOutcome::Succeeded, "{case}");
        rig.assert_restored(3, &case).await;
    }
}

#[tokio::test]
async fn t64_a_sign_in_that_exits_0_but_saves_nothing_keeps_the_mark() {
    let rig = marked(FakeAccountPort::signing_in("exit 0")).await;
    let launch = rig.launch(ID);
    let launched = rig.submit(&launch).await;
    let refused = LocalLoginOutcome::Refused {
        reason: NOTHING_SAVED.into(),
    };
    assert_eq!(rig.outcome(launched).await, refused);
    assert_eq!(rig.settled(&launch).await, v1::ReceiptPhase::Failed);
    rig.assert_marked("nothing saved").await;
}

/// The half about storing the same client key again is a test of `StoreAccountSecret`.
#[tokio::test]
async fn t63_no_ordinary_change_of_the_account_clears_the_mark() {
    let mut rig = marked(saves()).await;
    for (label, enabled, case) in [
        ("", true, "saved unchanged"),
        ("Renamed", true, "renamed"),
        ("Renamed", false, "turned off"),
        ("Renamed", true, "turned on"),
    ] {
        rig.save(label, enabled).await;
        rig.assert_marked(case).await;
    }
    for case in ["reconnected", "reconnected after a restart"] {
        rig.assert_refused(IssueCode::GateBlocked, Some(REJECTED))
            .await;
        rig.assert_marked(case).await;
        rig.restart(saves());
        rig.assert_marked(case).await;
    }
}

/// F62 through the whole daemon: the owner repairs an account whose old login cannot be read by signing in.
#[tokio::test]
async fn f62_an_unreadable_old_login_is_repaired_by_a_sign_in_that_leaves_a_readable_one() {
    use std::os::unix::fs::PermissionsExt;

    for (port, repairs) in [
        (saves(), true),
        (FakeAccountPort::signing_in("exit 0"), false),
    ] {
        let rig = marked(port).await;
        let file = rig.login(ID);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_ok() {
            // Root reads every file.
            return;
        }
        let launched = rig.submit(&rig.launch(ID)).await;
        let outcome = rig.outcome(launched).await;
        if repairs {
            assert_eq!(outcome, LocalLoginOutcome::Succeeded);
            rig.assert_restored(2, "repaired").await;
        } else {
            let reason = NOTHING_SAVED.into();
            assert_eq!(outcome, LocalLoginOutcome::Refused { reason });
            rig.assert_marked("still unreadable").await;
        }
    }
}
