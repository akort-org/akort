//! Commands whose transaction is still open or rolls back, and manual downloads that meet them.

use std::sync::{Arc, mpsc};

use akort_daemon_kernel::identity::Actor;
use akort_daemon_updater::updater::control::{
    UpdaterGate, UpdaterRuntimeOverrides, record_runtime_error,
};
use akort_proto::v1;
use akort_proto::v1::{IssueCode, UpdatePhase};
use parking_lot::Mutex;
use tokio::sync::watch;

use super::owners::{REFUSE_RECEIPTS, start_half};
use super::updater_host::*;

const VERSION: &str = "2.0.0";

/// Holds the transaction of the next cancel after it marked its downloads: `marked` resolves then, `go_on` ends the hold.
struct OpenCancel {
    marked: watch::Receiver<bool>,
    go_on: mpsc::Sender<()>,
    overrides: UpdaterRuntimeOverrides,
}

fn open_cancel() -> OpenCancel {
    let (mark, marked) = watch::channel(false);
    let (go_on, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let probe = move || {
        mark.send_replace(true);
        let _ = wait.lock().recv_timeout(LIMIT);
    };
    OpenCancel {
        marked,
        go_on,
        overrides: UpdaterRuntimeOverrides {
            cancel_marked_probe: Some(Arc::new(probe)),
            ..Default::default()
        },
    }
}

fn spawn_cancel(host: &Host) -> Submitted {
    let request = v1::CancelUpdateRequest {
        meta: host.meta(),
        version: None,
    };
    let daemon = Arc::clone(&host.daemon);
    tokio::spawn(async move { daemon.submit(&Actor::owner(), request).await })
}

#[tokio::test]
async fn a_manual_download_acts_on_a_cancel_only_once_that_is_committed() {
    for joins in [false, true] {
        for commits in [true, false] {
            let mut host = Host::open("owners-open-cancel").await;
            let b = Release::new("b", VERSION);
            host.server.publish(&b, Serve::Full);
            host.set_auto_stage(false).await;
            let holder = if joins {
                let (open, manual) = start_half(&host, &b, true).await;
                Some((open, manual.expect("a command")))
            } else {
                host.check("b").await;
                None
            };
            let admitted = UpdaterGate::closed();
            host.set_overrides(UpdaterRuntimeOverrides {
                manual_admitted_gate: Some(Arc::clone(&admitted)),
                ..Default::default()
            });
            let manual = host.spawn_stage(VERSION);
            within("the admission", admitted.arrived(1)).await;
            if !commits {
                host.sql(REFUSE_RECEIPTS).await;
            }
            let mut cancel = open_cancel();
            host.set_overrides(cancel.overrides);
            let cancelled = spawn_cancel(&host);
            within("the mark", cancel.marked.wait_for(|marked| *marked))
                .await
                .expect("a cancel");
            admitted.open();
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            assert!(!manual.is_finished(), "it waits for the outcome");
            cancel.go_on.send(()).expect("the cancel waits");
            let cancelled = within("the cancel", cancelled).await.expect("no panic");
            assert_eq!(cancelled.is_ok(), commits);
            if !commits {
                host.sql("DROP TRIGGER refuse;").await;
            }
            if let Some((open, holder)) = holder {
                open.send_replace(true);
                let ended = within("the holder", holder).await.expect("no panic");
                let phase = ended.expect("receipt").phase;
                let is_rejected = phase == Some(v1::ReceiptPhase::Rejected as i32);
                assert_eq!(is_rejected, commits);
            }
            if commits {
                let code = refused(manual).await.code;
                assert_eq!(code, Some(IssueCode::NotFound as i32), "joins: {joins}");
                assert_eq!(host.phase().await, UpdatePhase::Idle);
            } else {
                joined(manual).await;
                assert_eq!(host.phase().await, UpdatePhase::Staged);
                host.assert_files_of(&b).await;
            }
        }
    }
}

#[tokio::test]
async fn a_new_manual_download_waits_for_a_cancelled_one_that_still_has_the_slot() {
    let mut host = Host::open("owners-stopping").await;
    let b = Release::new("b", VERSION);
    let (_open, first) = start_half(&host, &b, true).await;
    let cleanup = UpdaterGate::closed();
    host.set_overrides(UpdaterRuntimeOverrides {
        cancel_cleanup_gate: Some(Arc::clone(&cleanup)),
        ..Default::default()
    });
    host.cancel(None).await;
    within("the cleanup", cleanup.arrived(1)).await;
    host.server.publish(&b, Serve::Full);
    host.check("b").await;
    let admitted = UpdaterGate::closed();
    admitted.open();
    host.set_overrides(UpdaterRuntimeOverrides {
        manual_admitted_gate: Some(Arc::clone(&admitted)),
        ..Default::default()
    });
    let second = host.spawn_stage(VERSION);
    within("the admission", admitted.arrived(1)).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(!second.is_finished(), "it waits for the slot");
    cleanup.open();
    refused(first.expect("a command")).await;
    joined(second).await;
    host.cleaned_up().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    host.assert_files_of(&b).await;
}

#[tokio::test]
async fn a_command_that_cannot_be_saved_brings_the_error_message_back() {
    let host = Host::open("owners-message").await;
    host.set_auto_stage(false).await;
    let revision = host.state().await.revision;
    record_runtime_error(&host.dir.0, revision, "the release server is away");
    host.sql(REFUSE_RECEIPTS).await;
    let request = v1::SetUpdatePolicyRequest {
        meta: host.meta(),
        policy: Some(v1::UpdatePolicy::default()),
    };
    let owner = Actor::owner();
    let refused = within("the command", host.daemon.submit(&owner, request)).await;
    refused.expect_err("not saved");
    let message = host.status().await.last_error;
    assert_eq!(message.as_deref(), Some("the release server is away"));
    host.sql("DROP TRIGGER refuse;").await;
    host.set_auto_stage(false).await;
    assert_eq!(host.status().await.last_error, None);
}
