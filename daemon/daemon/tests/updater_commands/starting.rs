//! The status between the commit that starts a background download and the moment the download has its slot.

use akort_daemon_updater::updater::control::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, PostCommitArm, PostCommitJob, check_for_update,
    effective_overrides,
};
use akort_proto::v1::UpdatePhase;
use tokio::sync::{oneshot, watch};

use super::updater_host::*;

async fn assert_status(host: &Host, phase: UpdatePhase) {
    assert_eq!(host.status().await.phase, Some(phase as i32));
}

#[tokio::test]
async fn a_download_about_to_start_is_staging_until_its_dispatcher_gives_up() {
    let host = Host::open("starting").await;
    let next = Release::new("next", "2.0.0");
    host.server.publish(&next, Serve::Full);
    host.check("next").await;
    host.set_auto_stage(true).await;
    let candidate = host.state().await.available.expect("available");

    // The test receives the job in place of the dispatcher, and so holds it between the commit and the slot.
    let (tx, job) = oneshot::channel();
    let state_dir = host.dir.0.clone();
    let check = AdmittedUpdateOp(AdmittedUpdateOpKind::CheckAvailable {
        verified: Box::new(candidate.to_verified()),
        candidate,
        overrides: effective_overrides(&state_dir),
        already_staged: false,
        post_commit: PostCommitArm {
            state_dir: state_dir.clone(),
            tx,
        },
        state_dir,
    });
    let request = host.check_request("next");
    let checked = host
        .daemon
        .host(move |tx| check_for_update(tx, &request, check).map(|_| ()));
    let checked = within("the check", checked).await;
    checked.expect("host").expect("accepted");
    let held = within("the job", job).await.expect("a job");
    assert!(matches!(held.0, PostCommitJob::StartBackgroundStage { .. }));
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    assert_status(&host, UpdatePhase::Staging).await;

    drop(held);
    assert_status(&host, UpdatePhase::Available).await;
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
