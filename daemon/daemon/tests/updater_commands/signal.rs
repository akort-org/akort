//! Every transaction that writes the updater's state signals it once, to the owner alone.

use std::sync::Arc;

use akort_daemon_kernel::error::issue;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::CommitBatch;
use akort_daemon_runtime::bound::update_status::{
    settle_desktop_handoff, settle_desktop_handoff_failed,
};
use akort_daemon_runtime::internal;
use akort_daemon_updater::updater::control::{DaemonActivationOutcome, store_update_state};
use akort_proto::v1::{ActivityAudience, IssueCode, UpdateApplyTarget, UpdatePhase};
use tokio::sync::{broadcast, watch};

use super::updater_host::*;

const VERSION: &str = "2.0.0";

/// Asserts that the commits since the last call hold `count` signals, all for the owner.
fn assert_signals(commits: &mut broadcast::Receiver<Arc<CommitBatch>>, count: usize, after: &str) {
    let scopes = signals(commits);
    assert_eq!(scopes.len(), count, "{after}");
    let owner = Some(ActivityAudience::Owner as i32);
    assert!(scopes.iter().all(|scope| scope.audience == owner));
}

#[tokio::test]
async fn each_write_of_the_state_signals_once() {
    let host = Host::open("signal").await;
    let current = Release::new("current", "1.0.0");
    let next = Release::new("next", VERSION);
    host.server.publish(&current, Serve::Full);
    host.server.publish(&next, Serve::Full);
    let mut commits = internal::commits(&host.daemon);

    host.set_auto_stage(false).await;
    assert_signals(&mut commits, 1, "a policy");
    host.check("current").await;
    assert_signals(&mut commits, 1, "a check that finds nothing");
    host.check("next").await;
    assert_signals(&mut commits, 1, "a check that finds a release");
    host.stage(VERSION).await;
    assert_signals(&mut commits, 1, "a manual download");

    let desktop = host.apply(VERSION, UpdateApplyTarget::DesktopOnly).await;
    host.cleaned_up().await;
    assert_signals(&mut commits, 1, "a desktop install");
    host.check("next").await;
    assert_signals(&mut commits, 1, "a check during an install");
    let failed = settle_desktop_handoff_failed(&host.daemon, &desktop, "no space left").await;
    assert!(failed.expect("settled"));
    assert_signals(&mut commits, 1, "a failed desktop install");

    let desktop = host.apply(VERSION, UpdateApplyTarget::DesktopOnly).await;
    host.cleaned_up().await;
    assert_signals(&mut commits, 1, "a second desktop install");
    let settled = settle_desktop_handoff(&host.daemon, &desktop).await;
    assert!(settled.expect("settled"));
    assert_signals(&mut commits, 1, "a finished desktop install");
    let again = settle_desktop_handoff(&host.daemon, &desktop).await;
    assert!(!again.expect("ignored"));
    assert_signals(&mut commits, 0, "an outcome that came twice");

    let activation = host.apply(VERSION, UpdateApplyTarget::Daemon).await;
    assert_signals(&mut commits, 1, "a daemon install");
    for (update_id, count) in [("upd-other", 0), (activation.as_str(), 1)] {
        let outcome = DaemonActivationOutcome::RolledBack;
        let recorded = host
            .daemon
            .record_daemon_activation_outcome(update_id, outcome, None);
        assert_eq!(recorded.await.expect("recorded"), count == 1);
        assert_signals(&mut commits, count, "a daemon outcome");
    }

    host.cancel(None).await;
    host.cleaned_up().await;
    assert_signals(&mut commits, 1, "a cancel");
    refused(
        host.daemon
            .submit(&Actor::owner(), host.stage_request(VERSION)),
    )
    .await;
    assert_signals(&mut commits, 0, "a refused command");

    let state = host.state().await;
    let rolled_back = host.daemon.host(move |tx| {
        store_update_state(tx, &state)?;
        Err::<(), _>(issue(IssueCode::GateBlocked))
    });
    let rolled_back = within("a rollback", rolled_back).await;
    rolled_back.expect("host").expect_err("rolled back");
    assert_signals(
        &mut commits,
        0,
        "a transaction that rolls back after the signal",
    );
}

#[tokio::test]
async fn a_background_download_signals_its_start_and_leaves_its_end_to_the_status() {
    let host = Host::open("signal-background").await;
    let next = Release::new("next", VERSION);
    let (open, held) = watch::channel(false);
    host.server.publish(&next, Serve::HalfUntil(held));
    host.set_auto_stage(true).await;
    let mut commits = internal::commits(&host.daemon);
    host.check("next").await;
    host.server.downloads_reach("next", 1).await;
    assert_signals(&mut commits, 1, "the check that started it");
    let running = host.status().await;
    assert_eq!(running.phase, Some(UpdatePhase::Staging as i32));

    open.send_replace(true);
    host.settled().await;
    assert_signals(&mut commits, 0, "the end of the download");
    let ended = host.status().await;
    assert_eq!(ended.phase, Some(UpdatePhase::Staged as i32));
    assert_eq!(ended.staged.expect("staged").version, VERSION);
    assert_eq!(host.server.downloads("next"), 1);
}
