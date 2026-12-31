//! An Install and a manual download that meet: whichever comes second is refused, and the Install keeps its files.

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::bound::update_status::settle_desktop_handoff_failed;
use akort_daemon_updater::updater::control::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, DaemonActivationOutcome, PersistedUpdateState,
    PostCommitArm, apply_update, refuse_install_during_download, stage_update,
};
use akort_proto::v1::{Issue, IssueCode, UpdateApplyTarget, UpdateDrainMode, UpdatePhase};
use tokio::sync::{oneshot, watch};

use super::updater_host::*;

const VERSION: &str = "2.0.0";
const TARGETS: [UpdateApplyTarget; 2] = [UpdateApplyTarget::DesktopOnly, UpdateApplyTarget::Daemon];

/// The release the Install is about, another build of its version, and another version.
fn releases() -> [Release; 3] {
    [
        Release::new("a", VERSION),
        Release::new("rebuilt", VERSION),
        Release::new("newer", "2.1.0"),
    ]
}

/// A host that has `a` staged.
async fn staged(label: &str, a: &Release) -> Host {
    let host = Host::open(label).await;
    host.server.publish(a, Serve::Full);
    host.check(a.name).await;
    host.stage(a.version).await;
    host.assert_files_of(a).await;
    host
}

/// Offers `release` for a download, and leaves what is staged as it is.
async fn offer(host: &Host, release: &Release, serve: Serve) {
    host.server.publish(release, serve);
    host.check(release.name).await;
}

async fn install(host: &Host, target: UpdateApplyTarget) -> String {
    let update_id = host.apply(VERSION, target).await;
    host.cleaned_up().await;
    update_id
}

async fn end_install(host: &Host, target: UpdateApplyTarget, update_id: &str) {
    let ended = if target == UpdateApplyTarget::Daemon {
        let outcome = DaemonActivationOutcome::RolledBack;
        let ended = host
            .daemon
            .record_daemon_activation_outcome(update_id, outcome, None);
        within("the outcome", ended).await
    } else {
        let ended = settle_desktop_handoff_failed(&host.daemon, update_id, "no space left");
        within("the outcome", ended).await
    };
    assert!(ended.expect("recorded"));
}

fn assert_reason(issue: Issue, part: &str) {
    assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
    let reason = issue.provider.expect("a reason").reason_code;
    assert!(reason.contains(part), "{reason}");
}

/// Everything the updater has saved, in a form that compares.
async fn saved(host: &Host) -> serde_json::Value {
    serde_json::to_value(host.state().await).expect("json")
}

async fn assert_no_install(host: &Host) {
    let state = host.state().await;
    assert!(state.active_update_id.is_none());
    assert!(state.pending_desktop_handoff.is_none());
    assert!(state.pending_daemon_activation.is_none());
}

/// An Install whose admission verified the files of `state` when `stage_mark` downloads had begun.
fn verified_install(
    host: &Host,
    state: &PersistedUpdateState,
    target: UpdateApplyTarget,
    stage_mark: u64,
) -> AdmittedUpdateOp {
    let candidate = state.staged.clone().expect("staged");
    let state_dir = host.dir.0.clone();
    AdmittedUpdateOp(if target == UpdateApplyTarget::Daemon {
        AdmittedUpdateOpKind::ApplyDaemonReady {
            state_dir,
            candidate,
            drain_mode: UpdateDrainMode::WaitActiveTurns as i32,
            grace_secs: 60,
            stage_mark,
        }
    } else {
        AdmittedUpdateOpKind::ApplyDesktopReady {
            artifact_path: host.version_dir(VERSION).join("artifact.bin"),
            post_commit: PostCommitArm {
                state_dir: state_dir.clone(),
                tx: oneshot::channel().0,
            },
            state_dir,
            candidate,
            stage_mark,
        }
    })
}

#[tokio::test]
async fn a_manual_download_is_refused_from_the_commit_of_an_install_until_its_end() {
    let [a, rebuilt, newer] = releases();
    for target in TARGETS {
        for wanted in [&a, &rebuilt, &newer] {
            let host = staged("install-first", &a).await;
            offer(&host, wanted, Serve::Full).await;
            let update_id = install(&host, target).await;
            let before = saved(&host).await;
            let downloads = host.server.downloads(wanted.name);

            let download = host.stage_request(wanted.version);
            let issue = refused(host.daemon.submit(&Actor::owner(), download)).await;
            assert_reason(issue, "being installed");
            assert_eq!(host.server.downloads(wanted.name), downloads);
            assert!(!host.version_dir(newer.version).exists());
            host.assert_files_of(&a).await;
            assert_eq!(saved(&host).await, before);

            end_install(&host, target, &update_id).await;
            host.stage(wanted.version).await;
            host.assert_files_of(wanted).await;
            assert_eq!(host.phase().await, UpdatePhase::Staged);
        }
    }
}

#[tokio::test]
async fn an_install_is_refused_while_a_manual_download_writes() {
    let [a, rebuilt, newer] = releases();
    for target in TARGETS {
        for wanted in [&rebuilt, &newer] {
            let host = staged("download-first", &a).await;
            let (open, held) = watch::channel(false);
            offer(&host, wanted, Serve::HalfUntil(held)).await;
            let download = host.spawn_stage(wanted.version);
            host.server.downloads_reach(wanted.name, 1).await;

            let request = host.apply_request(VERSION, target);
            let issue = refused(host.daemon.submit(&Actor::owner(), request)).await;
            assert_reason(issue, "download");
            assert_no_install(&host).await;

            open.send_replace(true);
            accepted(async { download.await.expect("no panic") }).await;
            host.assert_files_of(wanted).await;
            assert_eq!(host.phase().await, UpdatePhase::Staged);
            host.apply(wanted.version, target).await;
        }
    }
}

#[tokio::test]
async fn an_install_is_refused_if_a_download_ran_after_its_files_were_verified() {
    let [a, rebuilt, _] = releases();
    for target in TARGETS {
        let host = staged("download-between", &a).await;
        let (open, held) = watch::channel(false);
        offer(&host, &rebuilt, Serve::HalfUntil(held)).await;
        let verified = host.state().await;
        let before = saved(&host).await;
        let mark = refuse_install_during_download(&host.dir.0, None).expect("no download");
        let install = verified_install(&host, &verified, target, mark);

        // The download removes the verified files, then breaks off and leaves the saved state as it was.
        let download = host.spawn_stage(VERSION);
        host.server.downloads_reach(rebuilt.name, 1).await;
        drop(open);
        refused(async { download.await.expect("no panic") }).await;
        assert_eq!(saved(&host).await, before);
        assert!(!host.version_dir(VERSION).join("artifact.bin").exists());

        let request = host.apply_request(VERSION, target);
        let decided = host
            .daemon
            .host(move |tx| Ok(apply_update(tx, &request, install).err()));
        let refusal = within("the install", decided).await.expect("host");
        let refusal = refusal.expect("decided").expect("refused");
        assert_reason(refusal.into_issue(), "download");
        assert_no_install(&host).await;
    }
}

#[tokio::test]
async fn a_download_that_ended_before_an_install_does_not_commit_after_it() {
    let [a, _, newer] = releases();
    for target in TARGETS {
        let host = staged("download-commit", &a).await;
        offer(&host, &newer, Serve::Full).await;
        let state = host.state().await;
        let candidate = state.available.clone().expect("available");
        let download = AdmittedUpdateOp(AdmittedUpdateOpKind::StageCompleted {
            state_dir: host.dir.0.clone(),
            size_bytes: candidate.size_bytes,
            candidate,
            cancel_epoch: state.cancel_epoch,
        });
        install(&host, target).await;
        let before = saved(&host).await;

        let mut request = host.stage_request(newer.version);
        request.meta.as_mut().expect("meta").expected_revision = state.revision;
        let decided = host
            .daemon
            .host(move |tx| Ok(stage_update(tx, &request, download).err()));
        let refusal = within("the download", decided).await.expect("host");
        let refusal = refusal.expect("decided").expect("refused");
        assert_reason(refusal.into_issue(), "being installed");
        assert_eq!(saved(&host).await, before);
    }
}
