// SPDX-License-Identifier: AGPL-3.0-only
//! Starting a sign-in again under the same name ends the one that still waits for its code.

use std::path::Path;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_routing::routing::accounts::LocalLoginOutcome;
use akort_proto::v1::{self, AccountLoginState as S};

use super::host::{ALREADY_ENDED, CODE, Host, LIMIT, Launched, SIGNS_IN};
use super::{ME, early, refused};
use crate::account_identity::assert_blocked_by;
use crate::common::{assert_rejected, local, meta, owner, phase};

const REPLACED: &str = "A newer sign-in for this account took its place.";

/// Runs `script` with a helper process beside it; both pids and a half-made file show what was left behind.
pub(super) fn traced(host: &Host, script: &str) -> String {
    let pids = host.state.join("pids");
    format!(
        "sleep 60 & echo $$ $! >> '{}'\necho half > \"$HOME/half-$$\"\n{script}",
        pids.display()
    )
}

/// The process groups that `traced` scripts started, as `[script, helper]`.
pub(super) fn pids(host: &Host) -> Vec<Vec<String>> {
    let text = std::fs::read_to_string(host.state.join("pids")).unwrap_or_default();
    let pids = |line: &str| line.split_whitespace().map(str::to_owned).collect();
    text.lines().map(pids).collect()
}

pub(super) async fn cli_started(host: &Host) {
    let started = async {
        while pids(host).is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let started = tokio::time::timeout(LIMIT, started).await;
    started.expect("the CLI runs");
}

pub(super) fn runs(pid: &str) -> bool {
    let stat = std::fs::read_to_string(Path::new("/proc").join(pid).join("stat"));
    stat.is_ok_and(|stat| {
        !stat
            .rsplit(')')
            .next()
            .unwrap()
            .trim_start()
            .starts_with('Z')
    })
}

async fn assert_replaced(host: &Host, old: &Launched) {
    let now = host.ask(old.id(), None).await.unwrap();
    assert_eq!(now.state(), S::Ended, "settled before the next one starts");
    let (outcome, receipt) = host.ended(old).await;
    assert_eq!(outcome, refused(REPLACED));
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Failed);
    let late = host.refusal(old.id(), Some(CODE)).await;
    assert_eq!(late, early(ALREADY_ENDED));
}

/// The new sign-in works, in a home that holds nothing of an older one.
async fn assert_works(host: &Host, login: &Launched) {
    host.paste(login.id(), CODE).await;
    assert_eq!(host.ended(login).await.0, LocalLoginOutcome::Succeeded);
    assert_eq!(host.account_ids().await, ["antigravity-work"]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_new_sign_in_replaces_one_that_waits_for_its_code_or_has_no_link_yet() {
    for (script, reached) in [(SIGNS_IN, S::AwaitingCode), ("sleep 60", S::Starting)] {
        let host = Host::new("pasted-replace").await;
        host.cli_runs(&traced(&host, script), ME, LIMIT);
        let old = host.start("Work").await;
        host.reaches(old.id(), reached).await;
        cli_started(&host).await;

        host.cli_runs(SIGNS_IN, ME, LIMIT);
        let new = host.start(" WORK ").await;
        assert_replaced(&host, &old).await;
        let old_pids = pids(&host).remove(0);
        host.reaches(new.id(), S::AwaitingCode).await;
        for pid in &old_pids {
            assert!(!runs(pid), "{pid} of the old process group");
        }
        assert!(
            !host
                .home("Work")
                .join(format!("half-{}", old_pids[0]))
                .exists()
        );

        // A replay of the old request starts nothing and so ends nothing.
        let replay = host.daemon.submit(&owner(), old.request.clone()).await;
        assert_eq!(phase(&replay.unwrap()), v1::ReceiptPhase::Failed);
        let replay = host.daemon.submit(&owner(), new.request.clone()).await;
        assert_eq!(phase(&replay.unwrap()), v1::ReceiptPhase::Accepted);
        assert_works(&host, &new).await;
    }
}

#[tokio::test]
async fn a_sign_in_that_has_its_code_or_is_of_someone_else_keeps_its_name() {
    let host = Host::new("pasted-keep").await;
    let gate = host.state.join("gate");
    let script = format!(
        "show; IFS= read -r code; while ! [ -e '{}' ]; do sleep 0.01; done; save",
        gate.display()
    );
    host.cli_runs(&script, ME, LIMIT);
    let login = host.start("Work").await;
    host.reaches(login.id(), S::AwaitingCode).await;
    for other in [
        Actor::owner_with("owner", "another-desktop"),
        Actor::owner_with("another-owner", "desktop-local"),
    ] {
        let refused = host.start_as(&other, "Work").await;
        assert_blocked_by(&refused, "antigravity-work");
        let now = host.ask(login.id(), None).await.unwrap();
        assert_eq!(now.state(), S::AwaitingCode);
    }
    let invalid = v1::LaunchLocalAccountLoginRequest {
        meta: meta(local(), 0),
        callback_uri: Some("not a uri".into()),
        ..login.request.clone()
    };
    let refused = host.daemon.submit(&owner(), invalid).await.unwrap();
    assert_rejected(&refused, v1::IssueCode::InvalidArgument);
    let now = host.ask(login.id(), None).await.unwrap();
    assert_eq!(now.state(), S::AwaitingCode, "a bad launch ends nothing");
    host.paste(login.id(), CODE).await;
    let refused = host.start_as(&owner(), "Work").await;
    assert_blocked_by(&refused, "antigravity-work");
    std::fs::write(&gate, "").unwrap();
    assert_eq!(host.ended(&login).await.0, LocalLoginOutcome::Succeeded);
}

#[tokio::test]
async fn of_two_replacements_at_once_one_is_left() {
    let host = Host::new("pasted-two").await;
    host.cli_runs(SIGNS_IN, ME, LIMIT);
    let old = host.start("Work").await;
    host.reaches(old.id(), S::AwaitingCode).await;
    let (first, second) = tokio::join!(host.start("Work"), host.start("Work"));
    assert_replaced(&host, &old).await;
    let first_ended = host.ask(first.id(), None).await.unwrap().state() == S::Ended;
    let (gone, left) = match first_ended {
        true => (first, second),
        false => (second, first),
    };
    assert_replaced(&host, &gone).await;
    assert_works(&host, &left).await;
}

#[tokio::test]
async fn a_code_that_meets_a_replacement_goes_to_one_side_only() {
    let host = Host::new("pasted-race").await;
    let got = host.state.join("got");
    let script = SIGNS_IN.replacen(
        "|| exit 9",
        &format!("|| exit 9; echo x >> '{}'", got.display()),
        1,
    );
    for round in 0..24 {
        let name = format!("Race {round}");
        let _ = std::fs::remove_file(&got);
        host.cli_runs(&script, &format!("race{round}@x.test"), LIMIT);
        let old = host.start(&name).await;
        host.reaches(old.id(), S::AwaitingCode).await;
        let me = owner();
        // A few turns more or less decide which of the two is first.
        let launch = async {
            for _ in 0..round % 6 {
                tokio::task::yield_now().await;
            }
            host.start_as(&me, &name).await
        };
        let (sent, new) = tokio::join!(host.ask(old.id(), Some(CODE)), launch);
        match sent {
            Ok(_) => {
                assert_eq!(host.ended(&old).await.0, LocalLoginOutcome::Succeeded);
                assert_eq!(phase(&new), v1::ReceiptPhase::Rejected, "{new:?}");
            }
            Err(refusal) => {
                assert_eq!(refusal.message(), ALREADY_ENDED);
                assert_eq!(phase(&new), v1::ReceiptPhase::Accepted, "{new:?}");
                assert_replaced(&host, &old).await;
                assert!(!got.exists(), "the old CLI got no code");
                let id = new.client_request_id;
                host.paste(&id, CODE).await;
                host.reaches(&id, S::Ended).await;
            }
        }
        let codes = std::fs::read_to_string(&got).unwrap();
        assert_eq!(codes, "x\n", "one CLI got the code, once");
        let accounts = host.account_ids().await.len();
        assert_eq!(accounts, usize::try_from(round).unwrap() + 1);
    }
}
