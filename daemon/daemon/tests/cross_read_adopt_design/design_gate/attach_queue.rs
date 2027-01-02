// SPDX-License-Identifier: AGPL-3.0-only
//! Clients that give up on an attach, before and after the writer has queued it.
//!
//! The tests need tokio's single thread: a task that has announced something runs on to its next pause before a test sees it.

use std::sync::{Mutex, mpsc};
use std::time::Duration;

use akort_proto::v1::{self, IssueCode};
use tokio::sync::{mpsc as signals, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::super::adopt_gate::{host, ui_lane};
use super::support::{EDITED, FILES, PATH, Workspace, attach_request};
use crate::common::*;

const LANE: &str = "attach";
const PATIENCE: Duration = Duration::from_secs(60);
/// The writer's places; with fewer the attach would be queued, and leave a receipt.
const WRITER_PLACES: usize = 256;

type Submitted = JoinHandle<Result<v1::Receipt, tonic::Status>>;

/// An attach whose files are about to be read; dropping `go_on` lets it, and every later one, read them.
struct Held {
    submitted: Submitted,
    go_on: mpsc::Sender<()>,
    admitted: signals::UnboundedReceiver<()>,
}

async fn hold_at_capture(workspace: &Workspace, request: v1::AttachDesignRequest) -> Held {
    let (reached, mut captures) = signals::unbounded_channel();
    let (go_on, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    workspace.daemon.on_design_capture(move || {
        let _ = reached.send(());
        let _ = wait.lock().expect("one capture").recv_timeout(PATIENCE);
    });
    let (ended, admitted) = signals::unbounded_channel();
    workspace.daemon.on_design_admitted(move || {
        let _ = ended.send(());
    });
    let daemon = workspace.daemon.clone();
    let submitted = tokio::spawn(async move { daemon.submit(&owner(), request).await });
    next(&mut captures).await;
    Held {
        submitted,
        go_on,
        admitted,
    }
}

async fn next(signal: &mut signals::UnboundedReceiver<()>) {
    let signalled = timeout(PATIENCE, signal.recv()).await;
    signalled.expect("in time").expect("a signal");
}

async fn give_up(submitted: Submitted) {
    submitted.abort();
    let ended = timeout(PATIENCE, submitted).await.expect("in time");
    assert!(ended.expect_err("given up").is_cancelled());
}

/// Keeps the writer busy, and with it the lock on the state, until the sender is dropped.
async fn hold_writer(workspace: &Workspace) -> mpsc::Sender<()> {
    let (release, released) = mpsc::channel::<()>();
    let (started, has_started) = oneshot::channel();
    let daemon = workspace.daemon.clone();
    tokio::spawn(async move {
        host(&daemon, move |_| {
            let _ = started.send(());
            let _ = released.recv_timeout(PATIENCE);
            Ok(())
        })
        .await
    });
    let has_started = timeout(PATIENCE, has_started).await;
    has_started.expect("in time").expect("the writer is held");
    release
}

/// Everything queued before this call has run.
async fn writer_caught_up(workspace: &Workspace) {
    let done = timeout(PATIENCE, host(&workspace.daemon, |_| Ok(()))).await;
    done.expect("in time").expect("host");
}

async fn resend(workspace: &Workspace, request: v1::AttachDesignRequest) -> v1::Receipt {
    let actor = owner();
    let submitted = workspace.daemon.submit(&actor, request);
    let receipt = timeout(PATIENCE, submitted).await.expect("in time");
    receipt.expect("a receipt")
}

/// Another thread drops what a given-up capture left, so the files go a moment later.
async fn stored_becomes(workspace: &Workspace, expected: &[&str]) {
    let settled = async {
        while workspace.stored() != expected {
            tokio::task::yield_now().await;
        }
    };
    let settled = timeout(PATIENCE, settled).await;
    assert!(settled.is_ok(), "left {:?}", workspace.stored());
}

async fn workspace(name: &str) -> (Workspace, v1::AttachDesignRequest) {
    let workspace = Workspace::new(name, &FILES);
    ui_lane(&workspace.daemon, LANE).await;
    let digest = workspace.capture(PATH).bundle.digest();
    (workspace, attach_request(LANE, PATH, &digest))
}

/// The writer is held, the attach waits behind it, and its client has gone.
async fn queue_and_give_up(
    workspace: &Workspace,
    request: &v1::AttachDesignRequest,
) -> mpsc::Sender<()> {
    let mut held = hold_at_capture(workspace, request.clone()).await;
    let writer = hold_writer(workspace).await;
    drop(held.go_on);
    next(&mut held.admitted).await;
    assert_eq!(workspace.stored(), ["claim", "data"]);
    give_up(held.submitted).await;
    writer
}

fn assert_nothing_recorded(workspace: &Workspace) {
    assert_eq!((workspace.attached(), workspace.receipts()), (0, 0));
}

#[tokio::test]
async fn giving_up_while_the_file_is_read_records_nothing() {
    let (workspace, request) = workspace("attach-gone-reading").await;
    let held = hold_at_capture(&workspace, request.clone()).await;
    give_up(held.submitted).await;
    drop(held.go_on);
    writer_caught_up(&workspace).await;
    assert_nothing_recorded(&workspace);

    // It waits for the first capture to end, because both read the same file.
    assert_accepted(&resend(&workspace, request).await);
    assert_eq!((workspace.attached(), workspace.receipts()), (1, 1));
    stored_becomes(&workspace, &["blob"]).await;
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn giving_up_before_the_writer_has_a_place_records_nothing() {
    let (workspace, request) = workspace("attach-gone-waiting").await;
    let mut held = hold_at_capture(&workspace, request.clone()).await;
    let writer = hold_writer(&workspace).await;
    let (asked, mut asking) = signals::unbounded_channel();
    for _ in 0..WRITER_PLACES {
        let (daemon, asked) = (workspace.daemon.clone(), asked.clone());
        tokio::spawn(async move {
            let _ = asked.send(());
            host(&daemon, |_| Ok(())).await
        });
    }
    for _ in 0..WRITER_PLACES {
        next(&mut asking).await;
    }
    drop(held.go_on);
    next(&mut held.admitted).await;
    assert_eq!(workspace.stored(), ["claim", "data"]);
    give_up(held.submitted).await;
    assert!(workspace.stored().is_empty());

    drop(writer);
    writer_caught_up(&workspace).await;
    assert_nothing_recorded(&workspace);
    assert_accepted(&resend(&workspace, request).await);
    assert_eq!(workspace.stored(), ["blob"]);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_queued_attach_is_accepted_without_its_client() {
    let (workspace, request) = workspace("attach-gone-accepted").await;
    let writer = queue_and_give_up(&workspace, &request).await;
    drop(writer);
    writer_caught_up(&workspace).await;
    assert_eq!((workspace.attached(), workspace.receipts()), (1, 1));
    assert_eq!(workspace.stored(), ["blob"]);
    let events = count(
        &workspace.daemon,
        "SELECT COUNT(*) FROM event_log WHERE aggregate_kind = 'design_gates' AND aggregate_id = 'attach'",
    );
    assert_eq!(events, 1);

    assert_accepted(&resend(&workspace, request).await);
    assert_eq!((workspace.attached(), workspace.receipts()), (1, 1));
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_queued_attach_that_the_command_refuses_leaves_its_receipt() {
    let (workspace, request) = workspace("attach-gone-refused").await;
    let writer = queue_and_give_up(&workspace, &request).await;
    workspace.write(PATH, EDITED);
    drop(writer);
    writer_caught_up(&workspace).await;
    assert_eq!((workspace.attached(), workspace.receipts()), (0, 1));
    assert!(workspace.stored().is_empty());

    let receipt = resend(&workspace, request).await;
    assert_rejected(&receipt, IssueCode::RevisionConflict);
    assert_eq!(workspace.receipts(), 1);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_queued_attach_that_meets_an_update_leaves_nothing() {
    let (workspace, request) = workspace("attach-gone-update").await;
    let writer = queue_and_give_up(&workspace, &request).await;
    workspace.daemon.set_draining_for_update(true);
    drop(writer);
    writer_caught_up(&workspace).await;
    assert_nothing_recorded(&workspace);
    assert!(workspace.stored().is_empty());

    workspace.daemon.set_draining_for_update(false);
    assert_accepted(&resend(&workspace, request).await);
    assert_eq!(workspace.stored(), ["blob"]);
    workspace.daemon.shutdown();
}
