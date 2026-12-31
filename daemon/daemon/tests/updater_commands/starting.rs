//! The status between the commit that starts a background download and the moment the download has its slot.

use akort_daemon_updater::updater::control::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, PendingDispatchGuard, PersistedCandidate,
    PostCommitArm, PostCommitJob, cancel_update, check_for_update, effective_overrides,
};
use akort_proto::v1;
use akort_proto::v1::UpdatePhase;
use tokio::sync::{oneshot, watch};

use super::updater_host::*;

async fn assert_status(host: &Host, phase: UpdatePhase) {
    assert_eq!(host.status().await.phase, Some(phase as i32));
}

fn arm_for_test(host: &Host) -> (PostCommitArm, HeldJob) {
    let (tx, job) = oneshot::channel();
    let state_dir = host.dir.0.clone();
    (PostCommitArm { state_dir, tx }, job)
}

type HeldJob = oneshot::Receiver<(PostCommitJob, PendingDispatchGuard)>;

/// Commits a check that starts a download of `candidate`; the test holds the job in place of the dispatcher.
async fn check_and_hold(host: &Host, candidate: PersistedCandidate) -> HeldJob {
    let (post_commit, job) = arm_for_test(host);
    let state_dir = host.dir.0.clone();
    let check = AdmittedUpdateOp(AdmittedUpdateOpKind::CheckAvailable {
        verified: Box::new(candidate.to_verified()),
        candidate,
        overrides: effective_overrides(&state_dir),
        already_staged: false,
        post_commit,
        state_dir,
    });
    let request = host.check_request("next");
    let checked = host
        .daemon
        .host(move |tx| check_for_update(tx, &request, check).map(|_| ()));
    let checked = within("the check", checked).await;
    checked.expect("host").expect("accepted");
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    job
}

/// A host that downloads by itself, and a candidate it knows.
async fn host_with_candidate(label: &str) -> (Host, PersistedCandidate) {
    let host = Host::open(label).await;
    host.server
        .publish(&Release::new("next", "2.0.0"), Serve::Full);
    host.check("next").await;
    host.set_auto_stage(true).await;
    let candidate = host.state().await.available.expect("available");
    (host, candidate)
}

#[tokio::test]
async fn a_download_about_to_start_is_staging_until_its_dispatcher_gives_up() {
    let (host, candidate) = host_with_candidate("starting").await;
    let held = check_and_hold(&host, candidate).await;
    assert_status(&host, UpdatePhase::Staging).await;
    drop(held);
    assert_status(&host, UpdatePhase::Available).await;
}

#[tokio::test]
async fn a_cleanup_that_waits_does_not_keep_a_given_up_download_on_staging() {
    let (host, candidate) = host_with_candidate("cleanup-waits").await;
    let (post_commit, cleanup) = arm_for_test(&host);
    let cancel = AdmittedUpdateOp(AdmittedUpdateOpKind::CancelReady {
        state_dir: host.dir.0.clone(),
        cancelled_version: None,
        post_commit,
    });
    let request = v1::CancelUpdateRequest {
        meta: host.meta(),
        version: None,
    };
    let cancelled = host
        .daemon
        .host(move |tx| cancel_update(tx, &request, cancel).map(|_| ()));
    let cancelled = within("the cancel", cancelled).await;
    cancelled.expect("host").expect("accepted");

    drop(check_and_hold(&host, candidate).await);
    assert_status(&host, UpdatePhase::Available).await;
    drop(cleanup);
}

#[tokio::test]
async fn a_download_that_finds_the_slot_taken_is_not_shown_as_staging() {
    let host = Host::open("slot-taken").await;
    let (manual, next) = (
        Release::new("manual", "2.0.0"),
        Release::new("next", "2.1.0"),
    );
    let (open, held) = watch::channel(false);
    host.server.publish(&manual, Serve::HalfUntil(held));
    host.server.publish(&next, Serve::Full);
    host.check("manual").await;
    host.set_auto_stage(true).await;
    let download = host.spawn_stage(manual.version);
    host.server.downloads_reach("manual", 1).await;

    host.check("next").await;
    host.cleaned_up().await;
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    assert_eq!(host.server.downloads("next"), 0);
    assert_status(&host, UpdatePhase::Available).await;

    open.send_replace(true);
    within("the manual download", download)
        .await
        .expect("no panic")
        .expect("receipt");
    assert_status(&host, UpdatePhase::Available).await;
}
