// SPDX-License-Identifier: AGPL-3.0-only
//! A sign-in with a pasted code: who may send it, what each step answers, and what every end leaves behind.

mod held;
mod host;
mod renew;
mod replace;
#[cfg(target_os = "linux")]
mod shutdown;
pub(crate) mod silence;

use std::path::PathBuf;
use std::time::Duration;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_routing::routing::accounts::LocalLoginOutcome;
use akort_proto::v1::{self, AccountLoginState as S};
use tonic::Code;

use crate::account_identity::assert_blocked_by;
use crate::common::{assert_rejected, phase};
use host::{ALREADY_ENDED, CODE, CODE_USED, Host, LIMIT, NOT_YOURS, PROVIDER, SIGNS_IN, TOO_EARLY};

const ME: &str = "me@x.test";

fn early(text: &str) -> (Code, String) {
    (Code::FailedPrecondition, text.into())
}

fn refused(reason: &str) -> LocalLoginOutcome {
    LocalLoginOutcome::Refused {
        reason: reason.to_owned().into(),
    }
}

/// The sign-in failed, told its client so, and left neither an account nor a home.
async fn assert_undone(host: &Host, name: &str, receipt: &v1::Receipt) {
    assert_eq!(phase(receipt), v1::ReceiptPhase::Failed, "{receipt:?}");
    let issue = receipt.issue.as_ref().unwrap();
    assert_eq!(issue.code(), v1::IssueCode::ProviderFailure);
    assert!(!host.home(name).exists());
    assert!(host.account_ids().await.is_empty());
}

#[tokio::test]
async fn a_pasted_code_adds_the_account() {
    let host = Host::new("pasted-ok").await;
    host.cli_runs(SIGNS_IN, ME, LIMIT);
    let login = host.start("Work").await;
    host.paste(login.id(), CODE).await;
    let (outcome, receipt) = host.ended(&login).await;
    assert_eq!(outcome, LocalLoginOutcome::Succeeded);
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    assert_eq!(host.account_ids().await, ["antigravity-work"]);
    let saved = host
        .home("Work")
        .join("antigravity-acp/antigravity-oauth-token");
    assert!(saved.is_file());
    assert_eq!(
        host.refusal(login.id(), Some(CODE)).await,
        early(ALREADY_ENDED)
    );

    let relogin = v1::LaunchLocalAccountLoginRequest {
        source_id: "antigravity-work".into(),
        ..Default::default()
    };
    let relogin = host.launch(relogin).await;
    let known = host.ask(relogin.id(), None).await;
    known.expect("known at once, although only the source was named");
    host.paste(relogin.id(), "wrong").await;
    let (outcome, _) = host.ended(&relogin).await;
    assert_eq!(outcome, LocalLoginOutcome::Failed { exit_code: Some(1) });
    assert!(saved.is_file(), "a failed relogin keeps the account's home");
}

#[tokio::test]
async fn a_failed_sign_in_is_undone_and_its_name_is_free_again() {
    let host = Host::new("pasted-fails").await;
    let failed = |code| LocalLoginOutcome::Failed {
        exit_code: Some(code),
    };
    let nothing_saved = refused("The sign-in finished but saved no login for this account.");
    let no_link = refused("The sign-in printed too much text without a sign-in link.");
    let unusable = "show; read -r code; mkdir -p \"$HOME/antigravity-acp\"; echo '{}' > \"$HOME/antigravity-acp/antigravity-oauth-token\"";
    for (script, code, expected) in [
        (SIGNS_IN, Some("4/wrong"), failed(1)),
        ("show; read -r code", Some(CODE), nothing_saved.clone()),
        (unusable, Some(CODE), nothing_saved.clone()),
        ("exit 0", None, nothing_saved),
        ("echo half > \"$HOME/half\"; exit 3", None, failed(3)),
        (
            "head -c 70000 /dev/zero | tr '\\0' x; sleep 60",
            None,
            no_link,
        ),
    ] {
        host.cli_runs(script, ME, LIMIT);
        let login = host.start("Work").await;
        if let Some(code) = code {
            host.paste(login.id(), code).await;
        }
        let (outcome, receipt) = host.ended(&login).await;
        assert_eq!(outcome, expected, "{script}");
        assert_undone(&host, "Work", &receipt).await;
    }

    host.cli_runs("show; sleep 60", ME, Duration::from_millis(500));
    let login = host.start("Work").await;
    let (outcome, receipt) = host.ended(&login).await;
    assert_eq!(outcome, LocalLoginOutcome::TimedOut);
    assert_undone(&host, "Work", &receipt).await;
    assert_eq!(
        host.refusal(login.id(), Some(CODE)).await,
        early(ALREADY_ENDED)
    );

    host.cli_runs(SIGNS_IN, ME, LIMIT);
    let login = host.start("Work").await;
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);
}

#[tokio::test]
async fn a_cli_that_cannot_start_ends_the_sign_in() {
    let host = Host::new("pasted-spawn").await;
    host.cli_is(PathBuf::from("/nonexistent/cli"), LIMIT);
    let login = host.start("Work").await;
    let (outcome, receipt) = host.ended(&login).await;
    assert_eq!(outcome, LocalLoginOutcome::SpawnFailed);
    assert_undone(&host, "Work", &receipt).await;
}

#[tokio::test]
async fn only_the_owner_device_that_started_it_can_ask_or_send() {
    let host = Host::new("pasted-who").await;
    host.cli_runs(SIGNS_IN, ME, LIMIT);
    let login = host.start("Work").await;
    host.reaches(login.id(), S::AwaitingCode).await;
    let unknown = akort_proto::new_request_id();
    let not_yours = (Code::NotFound, NOT_YOURS.to_owned());
    for code in [None, Some(CODE)] {
        for other in [
            Actor::owner_with("owner", "another-desktop"),
            Actor::owner_with("another-owner", "desktop-local"),
        ] {
            let refused = host.refusal_as(&other, login.id(), code).await;
            assert_eq!(refused, not_yours);
        }
        assert_eq!(host.refusal(&unknown, code).await, not_yours);
        for other in [
            Actor::device("owner", "desktop-local"),
            Actor::agent("token", "agent", "implementer", "mission", 1, 1),
        ] {
            for id in [login.id(), "not an id"] {
                let refused = host.refusal_as(&other, id, code).await;
                assert_eq!(refused.0, Code::PermissionDenied);
            }
        }
    }
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);
}

#[tokio::test]
async fn a_code_too_early_and_a_second_code_are_refused() {
    let host = Host::new("pasted-order").await;
    let gate = host.state.join("gate");
    let wait = format!(
        "while ! [ -e '{0}' ]; do sleep 0.01; done; rm '{0}'",
        gate.display()
    );
    let script =
        format!("{wait}; show; IFS= read -r code; {wait}; [ \"$code\" = \"$CODE\" ] && save");
    host.cli_runs(&script, ME, LIMIT);
    let login = host.start("Work").await;
    host.reaches(login.id(), S::Starting).await;
    assert_eq!(
        host.refusal(login.id(), Some("early")).await,
        early(TOO_EARLY)
    );
    std::fs::write(&gate, "").unwrap();
    host.paste(login.id(), CODE).await;
    for second in ["other", CODE] {
        assert_eq!(
            host.refusal(login.id(), Some(second)).await,
            early(CODE_USED)
        );
    }
    host.reaches(login.id(), S::Finishing).await;
    std::fs::write(&gate, "").unwrap();
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);
}

#[tokio::test]
async fn only_the_whole_link_on_the_right_host_is_shown() {
    let host = Host::new("pasted-link").await;
    let foreign = r#"printf '%s\n' https://evil.test/a https://accounts.google.com.evil.test/a https://accounts.google.com@evil.test/a https://me:pw@accounts.google.com/a https://accounts.google.com:8443/a http://accounts.google.com/a
"#;
    // `reaches` checks every link it is given on the way.
    let split = r#"printf '%s' "${LINK%Token91*}"; sleep 0.2; printf '%s' "Token91${LINK#*Token91}"; sleep 0.2; echo
head -c 200000 /dev/zero | tr '\0' x
IFS= read -r code; save"#;
    host.cli_runs(&format!("{foreign}{split}"), ME, LIMIT);
    let login = host.start("Work").await;
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);

    let styled = r#"printf '\033[4m%s\033[0m\n' "$LINK"; IFS= read -r code; save"#;
    host.cli_runs(styled, "styled@x.test", LIMIT);
    let login = host.start("Styled").await;
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);

    host.cli_runs(&format!("{foreign}sleep 0.2; exit 1"), ME, LIMIT);
    let login = host.start("Private").await;
    host.reaches(login.id(), S::Starting).await;
    let (outcome, _) = host.ended(&login).await;
    assert_eq!(outcome, LocalLoginOutcome::Failed { exit_code: Some(1) });
}

#[tokio::test]
async fn an_account_that_is_already_connected_is_refused_and_its_new_home_is_gone() {
    let host = Host::new("pasted-again").await;
    for (name, email) in [("Work", ME), ("Private", "Me@x.test")] {
        host.cli_runs(SIGNS_IN, email, LIMIT);
        let login = host.start(name).await;
        host.paste(login.id(), CODE).await;
        let (outcome, receipt) = host.ended(&login).await;
        if name == "Work" {
            assert_eq!(outcome, LocalLoginOutcome::Succeeded);
            continue;
        }
        assert_eq!(outcome, refused("Already connected as Work"));
        assert_rejected(&receipt, v1::IssueCode::GateBlocked);
        assert_blocked_by(&receipt, "antigravity-work");
    }
    assert!(!host.home("Private").exists());
    assert_eq!(host.account_ids().await, ["antigravity-work"]);
}

#[tokio::test]
async fn a_sign_in_without_a_name_keeps_its_home_only_when_it_worked() {
    let host = Host::new("pasted-unnamed").await;
    host.cli_runs(SIGNS_IN, ME, LIMIT);
    for (code, worked) in [("wrong", false), (CODE, true)] {
        let unnamed = v1::LaunchLocalAccountLoginRequest {
            provider_key: PROVIDER.into(),
            ..Default::default()
        };
        let login = host.launch(unnamed).await;
        host.paste(login.id(), code).await;
        let (outcome, _) = host.ended(&login).await;
        assert_eq!(outcome == LocalLoginOutcome::Succeeded, worked);
        assert_eq!(host.home_of(&login.session).exists(), worked);
    }
}
