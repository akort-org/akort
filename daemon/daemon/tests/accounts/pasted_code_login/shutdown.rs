// SPDX-License-Identifier: AGPL-3.0-only
//! A daemon that stops takes its waiting sign-ins with it.

use std::time::Duration;

use akort_daemon::v1::{self, AccountLoginState as S};
use tonic::Code;

use super::ME;
use super::host::{Host, Launched, NOT_YOURS, SIGNS_IN};
use super::replace::{cli_started, pids, runs, traced};
use crate::common::{owner, phase};

/// Far longer than these tests, so that no time limit ends the sign-in.
const LONG: Duration = Duration::from_secs(600);

async fn waiting(host: &Host, script: &str, state: S) -> Launched {
    host.cli_runs(&traced(host, script), ME, LONG);
    let login = host.start("Work").await;
    cli_started(host).await;
    host.reaches(login.id(), state).await;
    assert!(host.home("Work").exists());
    login
}

fn is_gone(host: &Host) -> bool {
    let group = pids(host).remove(0);
    !group.iter().any(|pid| runs(pid)) && !host.home("Work").exists()
}

async fn assert_unknown(host: &Host, login: &Launched) {
    for code in [None, Some("4/late")] {
        let refused = host.refusal_as(&owner(), login.id(), code).await;
        assert_eq!(refused, (Code::NotFound, NOT_YOURS.to_owned()));
    }
}

#[tokio::test]
async fn an_orderly_stop_ends_the_sign_in_and_settles_its_receipt() {
    for (script, state) in [
        (SIGNS_IN, S::AwaitingCode),
        ("sleep 60", S::Starting),
        ("show; read -r code; sleep 60", S::AwaitingCode),
    ] {
        let mut host = Host::new("pasted-stop").await;
        let login = waiting(&host, script, state).await;
        if script.starts_with("show") {
            host.paste(login.id(), "4/code").await;
        }
        // The order of akortd.
        host.daemon.signal_shutdown();
        host.daemon.drain_pasted_logins().await;
        host.daemon.shutdown();
        assert!(is_gone(&host), "{script}");

        host.restart();
        assert_unknown(&host, &login).await;
        let replay = host.daemon.submit(&owner(), login.request.clone()).await;
        let receipt = replay.unwrap();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Failed, "{script}");
        assert_unknown(&host, &login).await;
    }
}

#[tokio::test]
async fn a_sudden_stop_still_kills_the_cli_and_forgets_the_link() {
    let host = Host::new("pasted-sudden").await;
    let login = waiting(&host, SIGNS_IN, S::AwaitingCode).await;
    host.daemon.shutdown();
    host.daemon.drain_pasted_logins().await;
    assert!(is_gone(&host));
    assert_unknown(&host, &login).await;
}
