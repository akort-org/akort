// SPDX-License-Identifier: AGPL-3.0-only
//! One login is one account, whether it is imported or signed in to, and every sign-in tells its client how it ended.
#![cfg(unix)]

#[path = "account_identity/host.rs"]
pub mod host;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use crate::common;
use akort_daemon_routing::routing::accounts::{self, LocalLoginOutcome};
use akort_proto::v1::{IssueCode, ReceiptPhase};
use common::{assert_accepted, assert_rejected, blocker_count, issue, phase};
use host::{Host, LIMIT, Login, Via, source_id};

const UUID_A: &str = "0f6c1a52-93d1-4c7b-8e55-1b2c3d4e5f60";
const UUID_B: &str = "7a6c1a52-93d1-4c7b-8e55-1b2c3d4e5f60";

fn logins_of_one_person() -> [(Login, Login); 3] {
    [
        (
            Login::claude("t1", Some(UUID_A)),
            Login::claude("t2", Some(&UUID_A.to_uppercase())),
        ),
        (
            Login::claude_inline("t1", UUID_A),
            Login::claude("t2", Some(UUID_A)),
        ),
        (
            Login::codex("t1", "me@x.test", "ws-1"),
            Login::codex("t2", "ME@x.test", "ws-2"),
        ),
    ]
}

pub fn assert_blocked_by(receipt: &akort_proto::v1::Receipt, account_id: &str) {
    assert_rejected(receipt, IssueCode::GateBlocked);
    assert_eq!(blocker_count(receipt), 1);
    let blocker = receipt.issue.as_ref().unwrap().blockers.as_ref().unwrap();
    assert_eq!(
        (blocker.kind.as_str(), blocker.id.as_str()),
        ("account_sources", account_id)
    );
    assert!(receipt.result.is_none(), "{receipt:?}");
}

#[tokio::test]
async fn one_login_under_a_second_name_is_refused_and_leaves_no_trace() {
    for via in Via::BOTH {
        for (first, again) in logins_of_one_person() {
            let mut host = Host::new("identity-dup").await;
            let provider = first.provider;
            let added = host.connect(via, "Work", &first).await;
            assert_eq!(phase(&added), ReceiptPhase::Completed, "{via:?} {added:?}");
            let work = source_id(provider, "Work");
            assert_eq!(added.result.as_ref().unwrap().id, work);

            let (rows, disk) = (host.rows().await, host.account_files());
            let refused = host.connect(via, "Private", &again).await;
            assert_blocked_by(&refused, &work);
            assert_eq!(
                host.rows().await,
                rows,
                "{via:?}: the existing row is untouched"
            );
            assert_eq!(
                host.account_files(),
                disk,
                "{via:?}: only the first home exists"
            );
            assert!(!host.home(provider, "Private").exists());

            let next = host
                .connect(via, "Private", &Login::other_person(provider))
                .await;
            assert_eq!(
                phase(&next),
                ReceiptPhase::Completed,
                "the name is free again"
            );
        }
    }
}

#[tokio::test]
async fn an_older_account_without_an_identity_is_recognised_by_its_own_home() {
    let copied = Login::claude("same", None);
    let cases = [
        (
            Login::claude("t1", Some(UUID_A)),
            Login::claude("t2", Some(UUID_A)),
        ),
        (copied, Login::claude("same", Some(UUID_A))),
        (
            Login::codex("t1", "me@x.test", "ws-1"),
            Login::codex("t2", "me@x.test", "ws-1"),
        ),
    ];
    for via in Via::BOTH {
        for (old, again) in &cases {
            let mut host = Host::new("identity-placeholder").await;
            let empty = host
                .connect(Via::SignIn, "Work", &Login::nothing(old.provider))
                .await;
            assert_eq!(phase(&empty), ReceiptPhase::Completed);
            let key = format!("local:{}:work", old.provider);
            assert_eq!(host.identity_of(old.provider, "Work").await, key);
            old.write_into(&host.home(old.provider, "Work"));

            let (rows, disk) = (host.rows().await, host.account_files());
            let refused = host.connect(via, "Private", again).await;
            assert_blocked_by(&refused, &source_id(old.provider, "Work"));
            assert_eq!(host.rows().await, rows);
            assert_eq!(host.account_files(), disk);

            let other = Login::other_person(old.provider);
            let added = host.connect(via, "Private", &other).await;
            assert_eq!(phase(&added), ReceiptPhase::Completed, "{via:?}");
        }
    }
}

#[tokio::test]
async fn keys_and_bare_tokens_still_connect_and_a_second_copy_does_not() {
    for via in Via::BOTH {
        for (login, prefix) in [
            (Login::claude("t1", None), "claude-token:"),
            (Login::claude_key("k1"), "claude-key:"),
            (Login::codex_key("k1"), "codex-key:"),
        ] {
            let mut host = Host::new("identity-weak").await;
            let added = host.connect(via, "Work", &login).await;
            assert_eq!(phase(&added), ReceiptPhase::Completed, "{via:?} {added:?}");
            let key = host.identity_of(login.provider, "Work").await;
            assert!(key.starts_with(prefix), "{via:?} {prefix}");
            let refused = host.connect(via, "Private", &login).await;
            assert_blocked_by(&refused, &source_id(login.provider, "Work"));
            let other = Login::other_person(login.provider);
            assert_accepted(&host.connect(via, "Private", &other).await);
        }
    }
}

#[tokio::test]
async fn an_import_trusts_the_login_and_not_the_identity_its_client_sent() {
    let host = Host::new("identity-client").await;
    let first = Login::claude("t1", Some(UUID_A));
    assert_accepted(&host.import("Work", &first, "whatever").await);
    let key = format!("claude-acct:{UUID_A}");
    assert_eq!(host.identity_of("claude", "Work").await, key);
    let copied = host.account_files();
    assert_eq!(copied.len(), 1, "the account file is read, never copied");

    let other = Login::claude("t2", Some(UUID_B));
    assert_accepted(&host.import("Private", &other, &key).await);
    let key = format!("claude-acct:{UUID_B}");
    assert_eq!(host.identity_of("claude", "Private").await, key);

    let token = Login::claude("t3", None);
    assert_accepted(&host.import("Token", &token, "org-from-client").await);
    assert_eq!(host.identity_of("claude", "Token").await, "org-from-client");
}

#[tokio::test]
async fn an_unsafe_account_file_only_weakens_the_identity() {
    let mut host = Host::new("identity-unsafe").await;
    let login = Login::claude("t1", Some(UUID_A));
    host.link_account_files();
    assert_accepted(&host.connect(Via::Import, "Work", &login).await);
    let key = host.identity_of("claude", "Work").await;
    assert!(key.starts_with("claude-token:"));
}

#[tokio::test]
async fn a_refused_import_keeps_a_folder_it_did_not_create() {
    let mut host = Host::new("identity-kept").await;
    let login = Login::claude("t1", Some(UUID_A));
    assert_accepted(&host.connect(Via::Import, "Work", &login).await);
    let home = host.home("claude", "Private");
    Login::nothing("claude").write_into(&home);
    std::fs::write(home.join("older"), "keep").unwrap();
    let refused = host.connect(Via::Import, "Private", &login).await;
    assert_blocked_by(&refused, &source_id("claude", "Work"));
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1);
}

#[tokio::test]
async fn one_login_is_found_by_any_key_it_shares() {
    let cases = [
        (
            Login::claude("same", Some(UUID_A)),
            "claude-acct:",
            Login::claude("same", None),
        ),
        (
            Login::claude_email("t1", "me@x.test", None),
            "claude-email:",
            Login::claude_email("t2", "Me@x.test", Some(UUID_A)),
        ),
    ];
    for via in Via::BOTH {
        for (first, stored_as, again) in &cases {
            let mut host = Host::new("identity-any-key").await;
            assert_accepted(&host.connect(via, "Work", first).await);
            let key = host.identity_of("claude", "Work").await;
            assert!(key.starts_with(stored_as), "{via:?} {stored_as}");
            let (rows, disk) = (host.rows().await, host.account_files());
            let refused = host.connect(via, "Private", again).await;
            assert_blocked_by(&refused, &source_id("claude", "Work"));
            assert_eq!(host.rows().await, rows);
            assert_eq!(host.account_files(), disk);
        }
    }
}

#[tokio::test]
async fn two_people_in_one_codex_workspace_are_two_accounts() {
    for via in Via::BOTH {
        let mut host = Host::new("identity-workspace").await;
        for (name, email) in [("Work", "me@x.test"), ("Private", "you@x.test")] {
            let added = host
                .connect(via, name, &Login::codex(name, email, "ws-1"))
                .await;
            assert_eq!(phase(&added), ReceiptPhase::Completed, "{via:?} {added:?}");
        }
    }
}

#[tokio::test]
async fn an_unreadable_home_is_compared_by_its_stored_identity_and_blocks_no_one() {
    for via in Via::BOTH {
        let mut host = Host::new("identity-unreadable").await;
        let work = Login::claude("t1", Some(UUID_A));
        assert_accepted(&host.connect(via, "Work", &work).await);
        let home = host.home("claude", "Work");
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o000)).unwrap();
        let again = Login::claude("t2", Some(UUID_A));
        let refused = host.connect(via, "Private", &again).await;
        let added = host
            .connect(via, "Private", &Login::other_person("claude"))
            .await;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_blocked_by(&refused, &source_id("claude", "Work"));
        assert_eq!(phase(&added), ReceiptPhase::Completed, "{via:?} {added:?}");
    }
}

#[tokio::test]
async fn two_imports_of_one_login_at_once_add_one_account() {
    let host = Host::new("identity-race").await;
    let (by_token, by_account) = (
        Login::claude("same", None),
        Login::claude("same", Some(UUID_A)),
    );
    let (one, two) = tokio::join!(
        host.import("One", &by_token, "local:claude:one"),
        host.import("Two", &by_account, "local:claude:two")
    );
    let phases = [phase(&one), phase(&two)];
    assert!(phases.contains(&ReceiptPhase::Completed), "{phases:?}");
    assert!(phases.contains(&ReceiptPhase::Rejected), "{phases:?}");
    assert_eq!(host.rows().await.len(), 1);
}

#[tokio::test]
async fn a_duplicate_sign_in_says_which_account_it_is() {
    let mut host = Host::new("identity-reason").await;
    let login = Login::codex("t1", "me@x.test", "ws-1");
    assert_accepted(&host.connect(Via::Import, "Work", &login).await);
    let (session, refused) = host.sign_in("Private", &login).await;
    assert_blocked_by(&refused, &source_id("codex", "Work"));
    assert_eq!(
        host.outcome(&session),
        LocalLoginOutcome::Refused {
            reason: "Already connected as Work".into()
        }
    );
}

#[tokio::test]
async fn a_sign_in_that_ends_without_an_account_fails_its_receipt() {
    let mut host = Host::new("identity-failed").await;
    let login = Login::claude("t1", Some(UUID_A));
    let failed = |receipt: &akort_proto::v1::Receipt| {
        assert_eq!(phase(receipt), ReceiptPhase::Failed, "{receipt:?}");
        assert_eq!(issue(receipt), Some(IssueCode::ProviderFailure));
        assert!(receipt.result.is_none());
    };
    host.cli_runs("exit 3", LIMIT);
    failed(&host.run_sign_in("claude", "Work").await.1);
    host.cli_runs("sleep 60", Duration::from_millis(200));
    let (session, timed_out) = host.run_sign_in("claude", "Work").await;
    failed(&timed_out);
    assert_eq!(host.outcome(&session), LocalLoginOutcome::TimedOut);
    assert!(host.account_files().is_empty());

    host.cli_is_missing();
    let (session, not_started) = host.run_sign_in("claude", "Work").await;
    failed(&not_started);
    assert_eq!(host.outcome(&session), LocalLoginOutcome::SpawnFailed);
    let trap = host.home("claude", "Trap");
    std::os::unix::fs::symlink(host.elsewhere(), &trap).unwrap();
    failed(&host.run_sign_in("claude", "Trap").await.1);

    let added = host.connect(Via::SignIn, "Work", &login).await;
    assert_eq!(phase(&added), ReceiptPhase::Completed);
}

#[tokio::test]
async fn a_settled_sign_in_replays_its_result_and_runs_no_second_login() {
    let mut host = Host::new("identity-replay").await;
    let login = Login::claude("t1", Some(UUID_A));
    for (name, expected) in [
        ("Work", ReceiptPhase::Completed),
        ("Private", ReceiptPhase::Rejected),
    ] {
        let (_, settled) = host.sign_in(name, &login).await;
        assert_eq!(phase(&settled), expected);
        let launches = host.launches();
        let replayed = host.replay_last_sign_in().await;
        assert_eq!(replayed, settled, "the stored receipt is the streamed one");
        host.daemon.host(|_| Ok(())).await.unwrap().unwrap();
        assert_eq!(host.launches(), launches);
    }
}

#[tokio::test]
async fn a_daemon_that_stops_during_a_sign_in_adds_nothing() {
    let mut host = Host::new("identity-shutdown").await;
    let gate = host.elsewhere().join("gate");
    let made = std::process::Command::new("mkfifo").arg(&gate).status();
    assert!(made.unwrap().success());
    host.cli_runs(&format!("read _ < '{}'", gate.display()), LIMIT);
    let session = host.start_sign_in("claude", "Work").await;
    host.daemon.shutdown();
    let release = tokio::task::spawn_blocking(move || std::fs::write(gate, "go\n"));
    tokio::time::timeout(LIMIT, release)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ended = accounts::wait_local_login(host.daemon.state_dir(), &session, LIMIT).await;
    assert_eq!(
        ended.unwrap().outcome,
        LocalLoginOutcome::Refused {
            reason: "account could not be added".into()
        }
    );
    assert!(host.account_files().is_empty());
}
