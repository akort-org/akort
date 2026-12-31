//! An Install and a download that meet: the Install keeps its files and its phase, and nothing else is refused.

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage;
use akort_daemon_updater::updater::control::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, DaemonActivationOutcome, PersistedUpdateState,
    apply_update, check_expected_revision, refuse_install_during_download, stage_update,
};
use akort_proto::v1::{Issue, IssueCode, UpdateApplyTarget, UpdateDrainMode, UpdatePhase};
use tokio::sync::watch;

use super::updater_host::*;

const VERSION: &str = "2.0.0";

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

async fn install(host: &Host) -> String {
    let update_id = host.apply(VERSION, UpdateApplyTarget::Daemon).await;
    host.cleaned_up().await;
    update_id
}

async fn end_install(host: &Host, update_id: &str) {
    let outcome = DaemonActivationOutcome::RolledBack;
    let ended = host
        .daemon
        .record_daemon_activation_outcome(update_id, outcome, None);
    assert!(within("the outcome", ended).await.expect("recorded"));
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
    assert!(state.pending_daemon_activation.is_none());
}

/// An Install whose admission verified the files of `state` when `stage_mark` downloads had begun.
fn verified_install(
    host: &Host,
    state: &PersistedUpdateState,
    stage_mark: u64,
) -> AdmittedUpdateOp {
    AdmittedUpdateOp(AdmittedUpdateOpKind::ApplyDaemonReady {
        state_dir: host.dir.0.clone(),
        candidate: state.staged.clone().expect("staged"),
        drain_mode: UpdateDrainMode::WaitActiveTurns as i32,
        grace_secs: 60,
        stage_mark,
    })
}

#[tokio::test]
async fn a_manual_download_is_refused_from_the_commit_of_an_install_until_its_end() {
    let [a, rebuilt, newer] = releases();
    for wanted in [&a, &rebuilt, &newer] {
        let host = staged("install-first", &a).await;
        offer(&host, wanted, Serve::Full).await;
        let update_id = install(&host).await;
        let before = saved(&host).await;
        let downloads = host.server.downloads(wanted.name);

        let download = host.stage_request(wanted.version);
        let issue = refused(host.daemon.submit(&Actor::owner(), download)).await;
        assert_reason(issue, "being installed");
        assert_eq!(host.server.downloads(wanted.name), downloads);
        assert!(!host.version_dir(newer.version).exists());
        host.assert_files_of(&a).await;
        assert_eq!(saved(&host).await, before);

        end_install(&host, &update_id).await;
        host.stage(wanted.version).await;
        host.assert_files_of(wanted).await;
        assert_eq!(host.phase().await, UpdatePhase::Staged);
    }
}

#[tokio::test]
async fn an_install_is_refused_while_a_download_writes_the_same_version() {
    let [a, rebuilt, _] = releases();
    let host = staged("download-first", &a).await;
    let (open, held) = watch::channel(false);
    offer(&host, &rebuilt, Serve::HalfUntil(held)).await;
    let download = host.spawn_stage(VERSION);
    host.server.downloads_reach(rebuilt.name, 1).await;

    let request = host.apply_request(VERSION, UpdateApplyTarget::Daemon);
    let issue = refused(host.daemon.submit(&Actor::owner(), request)).await;
    assert_reason(issue, "download");
    assert_no_install(&host).await;

    open.send_replace(true);
    accepted(async { download.await.expect("no panic") }).await;
    host.assert_files_of(&rebuilt).await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    host.apply(VERSION, UpdateApplyTarget::Daemon).await;
}

#[tokio::test]
async fn an_install_runs_beside_a_download_of_another_version_and_keeps_its_phase() {
    let [a, _, newer] = releases();
    for is_background in [true, false] {
        let host = staged("download-beside", &a).await;
        let (open, held) = watch::channel(false);
        host.set_auto_stage(is_background).await;
        offer(&host, &newer, Serve::HalfUntil(held)).await;
        let manual = (!is_background).then(|| host.spawn_stage(newer.version));
        host.server.downloads_reach(newer.name, 1).await;

        let update_id = install(&host).await;
        let before = saved(&host).await;
        open.send_replace(true);
        if let Some(manual) = manual {
            let issue = refused(async { manual.await.expect("no panic") }).await;
            assert_reason(issue, "being installed");
        }
        host.settled().await;
        assert_eq!(saved(&host).await, before);
        host.assert_files_of(&a).await;
        end_install(&host, &update_id).await;
    }
}

#[tokio::test]
async fn a_daemon_install_stops_refusing_downloads_at_its_commit() {
    let [a, _, newer] = releases();
    let host = staged("committed", &a).await;
    offer(&host, &newer, Serve::Full).await;
    let update_id = install(&host).await;
    let download = async || {
        let request = host.stage_request(newer.version);
        host.daemon.submit(&Actor::owner(), request).await
    };
    assert_reason(refused(download()).await, "being installed");

    // The new version runs, but an agent cannot be resumed, so the outcome is never recorded.
    let committed = host.daemon.host(move |tx| {
        storage::ensure_update_activation_committed(tx.sql, &update_id, 1).expect("commit");
        Ok(())
    });
    let committed = within("the commit", committed).await;
    committed.expect("host").expect("accepted");
    assert!(host.state().await.pending_daemon_activation.is_some());
    accepted(download()).await;
    host.assert_files_of(&newer).await;
}

#[tokio::test]
async fn a_download_that_has_not_seen_an_install_hears_its_reason_and_no_revision_conflict() {
    let [a, _, newer] = releases();
    let host = staged("stale-revision", &a).await;
    offer(&host, &newer, Serve::Full).await;
    let mut request = host.stage_request(newer.version);
    request.meta.as_mut().expect("meta").expected_revision = host.state().await.revision;
    install(&host).await;
    let issue = refused(host.daemon.submit(&Actor::owner(), request)).await;
    assert_reason(issue, "being installed");
}

#[tokio::test]
async fn an_install_is_refused_if_a_download_ran_after_its_files_were_verified() {
    let [a, rebuilt, _] = releases();
    let host = staged("download-between", &a).await;
    let (open, held) = watch::channel(false);
    offer(&host, &rebuilt, Serve::HalfUntil(held)).await;
    let verified = host.state().await;
    let before = saved(&host).await;
    let mark = refuse_install_during_download(&host.dir.0, VERSION, None).expect("no download");
    let install = verified_install(&host, &verified, mark);

    // The download removes the verified files, then breaks off and leaves the saved state as it was.
    let download = host.spawn_stage(VERSION);
    host.server.downloads_reach(rebuilt.name, 1).await;
    drop(open);
    refused(async { download.await.expect("no panic") }).await;
    assert_eq!(saved(&host).await, before);
    assert!(!host.version_dir(VERSION).join("artifact.bin").exists());

    let request = host.apply_request(VERSION, UpdateApplyTarget::Daemon);
    let decided = host
        .daemon
        .host(move |tx| Ok(apply_update(tx, &request, install).err()));
    let refusal = within("the install", decided).await.expect("host");
    let refusal = refusal.expect("decided").expect("refused");
    assert_reason(refusal.into_issue(), "download");
    assert_no_install(&host).await;
}

#[tokio::test]
async fn a_download_that_ended_before_an_install_does_not_commit_after_it() {
    let [a, _, newer] = releases();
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
    install(&host).await;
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

#[tokio::test]
async fn two_spellings_of_a_version_count_as_one_folder() {
    let upper = Release::new("upper", "2.0.0-RC1");
    let lower = Release::new("lower", "2.0.0-rc1");
    let directions = [(&upper, &lower), (&lower, &upper)];
    for (a, other) in directions {
        let host = staged("spelling-download", a).await;
        let (open, held) = watch::channel(false);
        offer(&host, other, Serve::HalfUntil(held)).await;
        let verified = host.state().await;
        let mark = refuse_install_during_download(&host.dir.0, a.version, None);
        let install = verified_install(&host, &verified, mark.expect("no download"));
        let download = host.spawn_stage(other.version);
        host.server.downloads_reach(other.name, 1).await;
        let running = host.apply_request(a.version, UpdateApplyTarget::Daemon);
        let issue = refused(host.daemon.submit(&Actor::owner(), running)).await;
        assert_reason(issue, "download");

        // The download breaks off, so only its count can stop the Install that was verified before it.
        drop(open);
        refused(async { download.await.expect("no panic") }).await;
        let request = host.apply_request(a.version, UpdateApplyTarget::Daemon);
        let decided = host
            .daemon
            .host(move |tx| Ok(apply_update(tx, &request, install).err()));
        let refusal = within("the install", decided).await.expect("host");
        let refusal = refusal.expect("decided").expect("refused");
        assert_reason(refusal.into_issue(), "download");
        assert_no_install(&host).await;

        let host = staged("spelling-install", a).await;
        offer(&host, other, Serve::Full).await;
        host.apply(a.version, UpdateApplyTarget::Daemon).await;
        let download = host.stage_request(other.version);
        let issue = refused(host.daemon.submit(&Actor::owner(), download)).await;
        assert_reason(issue, "being installed");
        assert_eq!(host.server.downloads(other.name), 0);
        host.assert_files_of(a).await;
    }
}

#[tokio::test]
async fn an_outdated_download_names_the_revision_at_its_decision() {
    let [a, _, _] = releases();
    let host = staged("outdated", &a).await;
    let admitted_at = host.state().await.revision;
    let mut request = host.stage_request(VERSION);
    request.meta.as_mut().expect("meta").expected_revision = admitted_at - 1;
    let conflict = check_expected_revision(request.meta.as_ref(), admitted_at);
    let conflict = conflict.expect_err("outdated");
    assert_eq!(conflict.issue().current_revision, Some(admitted_at));

    // Another command commits between the admission and the decision.
    host.set_auto_stage(false).await;
    let now = host.state().await.revision;
    assert_eq!(now, admitted_at + 1);
    let admitted = AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(conflict));
    let decided = host
        .daemon
        .host(move |tx| Ok(stage_update(tx, &request, admitted).err()));
    let refusal = within("the download", decided).await.expect("host");
    let issue = refusal.expect("decided").expect("refused").into_issue();
    assert_eq!(issue.code, Some(IssueCode::RevisionConflict as i32));
    assert_eq!(issue.current_revision, Some(now));
}
