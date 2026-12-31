//! A cancel whose cleanup runs after a newer download of the same version has begun.

use std::sync::Arc;

use akort_daemon_updater::updater::control::{UpdaterGate, UpdaterRuntimeOverrides};
use akort_proto::v1::{IssueCode, UpdatePhase};
use tokio::sync::watch;

use super::updater_host::*;

const VERSION: &str = "2.0.0";

/// A download that was cancelled but still runs, a check admitted before that cancel, and the cleanup held back.
struct Replaced {
    host: Host,
    release: Release,
    first: watch::Sender<bool>,
    first_command: Option<Submitted>,
    check: Submitted,
    verified: Arc<UpdaterGate>,
    cleanup: Arc<UpdaterGate>,
}

impl Replaced {
    async fn new(label: &str, is_manual: bool, first_fails: bool) -> Self {
        let mut host = Host::open(label).await;
        let release = Release::new("a", VERSION);
        let (first, held) = watch::channel(false);
        let serve = if first_fails {
            Serve::HalfThenHangUp(held)
        } else {
            Serve::HalfUntil(held)
        };
        host.server.publish(&release, serve);
        let mut first_command = None;
        if is_manual {
            host.set_auto_stage(false).await;
            host.check("a").await;
            first_command = Some(host.spawn_stage(VERSION));
            host.server.downloads_reach("a", 1).await;
            host.set_auto_stage(true).await;
        } else {
            host.check("a").await;
            host.server.downloads_reach("a", 1).await;
        }
        let (verified, cleanup) = (UpdaterGate::closed(), UpdaterGate::closed());
        host.set_overrides(UpdaterRuntimeOverrides {
            files_verified_gate: Some(Arc::clone(&verified)),
            cancel_cleanup_gate: Some(Arc::clone(&cleanup)),
            ..Default::default()
        });
        let check = host.spawn_check("a");
        within("the check's admission", verified.arrived(1)).await;
        host.cancel(None).await;
        within("the cancel's cleanup", cleanup.arrived(1)).await;
        assert_eq!(host.phase().await, UpdatePhase::Idle);
        Self {
            host,
            release,
            first,
            first_command,
            check,
            verified,
            cleanup,
        }
    }

    /// Lets the first download end on its own; a manual one finds that its command was cancelled.
    async fn end_first(first: watch::Sender<bool>, command: Option<Submitted>, fails: bool) {
        first.send_replace(true);
        if let Some(command) = command {
            let code = refused(command).await.code;
            let expected = if fails {
                IssueCode::GateBlocked
            } else {
                IssueCode::NotFound
            };
            assert_eq!(code, Some(expected as i32));
        }
    }
}

#[tokio::test]
async fn a_late_cleanup_spares_a_newer_download_that_is_already_staged() {
    for is_manual in [false, true] {
        let it = Replaced::new("cleanup-staged", is_manual, false).await;
        it.verified.open();
        joined(it.check).await;
        assert_eq!(it.host.phase().await, UpdatePhase::Staging);
        Replaced::end_first(it.first, it.first_command, false).await;
        it.host.until_phase(UpdatePhase::Staged).await;

        it.cleanup.open();
        it.host.settled().await;
        assert_eq!(it.host.phase().await, UpdatePhase::Staged);
        it.host.assert_files_of(&it.release).await;
        it.host.apply(VERSION).await;
        assert_eq!(it.host.rows(), [], "manual: {is_manual}");
    }
}

#[tokio::test]
async fn a_late_cleanup_does_not_stop_a_newer_download_that_still_runs() {
    for is_manual in [false, true] {
        let it = Replaced::new("cleanup-running", is_manual, true).await;
        let (second, held) = watch::channel(false);
        it.host.server.publish(&it.release, Serve::HalfUntil(held));
        it.verified.open();
        joined(it.check).await;
        let attempt = it.host.attempt().await.expect("a second attempt");
        Replaced::end_first(it.first, it.first_command, true).await;
        it.host.server.downloads_reach("a", 2).await;

        it.cleanup.open();
        it.host.cleaned_up().await;
        assert_eq!(it.host.attempt().await, Some(attempt), "{is_manual}");
        assert!(it.host.version_dir(VERSION).exists(), "its files stay");

        second.send_replace(true);
        it.host.settled().await;
        assert_eq!(it.host.phase().await, UpdatePhase::Staged);
        assert_eq!(it.host.server.downloads("a"), 2, "it was not restarted");
        it.host.assert_files_of(&it.release).await;
        assert_eq!(it.host.rows(), []);
    }
}

#[tokio::test]
async fn without_a_newer_download_the_cleanup_removes_the_files() {
    for is_manual in [false, true] {
        let it = Replaced::new("cleanup-alone", is_manual, false).await;
        it.check.abort();
        assert!(it.host.version_dir(VERSION).exists());
        Replaced::end_first(it.first, it.first_command, false).await;
        it.cleanup.open();
        it.host.settled().await;
        assert!(!it.host.version_dir(VERSION).exists(), "{is_manual}");
        assert_eq!(it.host.phase().await, UpdatePhase::Idle);
        assert_eq!(it.host.rows(), []);
    }
}
