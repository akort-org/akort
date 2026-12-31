//! Commands and cleanups that meet a download of somebody else: they never stop it, delete it or take over its state.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::set_meta;
use akort_daemon_updater::updater::control::{
    DaemonActivationOutcome, UpdaterGate, UpdaterRuntimeOverrides, acquire_desktop_handoff_lock,
};
use akort_proto::v1;
use akort_proto::v1::{IssueCode, UpdateApplyTarget, UpdatePhase};
use parking_lot::Mutex;
use tokio::sync::{Notify, watch};

use super::files::{hold_verified, others, release_others};
use super::updater_host::*;

const OLD: &str = "1.9.0";
const VERSION: &str = "2.0.0";
/// Makes a cancel or a change of the policy fail when it is saved, after it has decided.
pub const REFUSE_RECEIPTS: &str = "CREATE TRIGGER refuse BEFORE INSERT ON receipts WHEN NEW.method IN ('CancelUpdateRequest', 'SetUpdatePolicyRequest') BEGIN SELECT RAISE(ABORT, 'refused'); END;";

/// A host without auto-stage that has release `a` of [`OLD`] staged.
async fn with_old_staged(label: &str) -> (Host, Release) {
    let host = Host::open(label).await;
    let a = Release::new("a", OLD);
    host.server.publish(&a, Serve::Full);
    host.set_auto_stage(false).await;
    host.check("a").await;
    host.stage(OLD).await;
    (host, a)
}

/// Starts a download of `release` that stops at one half until the switch is on; a manual one also gives its command.
pub async fn start_half(
    host: &Host,
    release: &Release,
    is_manual: bool,
) -> (watch::Sender<bool>, Option<Submitted>) {
    let (open, held) = watch::channel(false);
    host.server.publish(release, Serve::HalfUntil(held));
    host.set_auto_stage(!is_manual).await;
    host.check(release.name).await;
    let manual = is_manual.then(|| host.spawn_stage(release.version));
    host.server.downloads_reach(release.name, 1).await;
    (open, manual)
}

/// Lets a download of [`start_half`] end, and asserts that it is staged.
async fn assert_ends_staged(
    host: &Host,
    release: &Release,
    open: watch::Sender<bool>,
    manual: Option<Submitted>,
) {
    open.send_replace(true);
    if let Some(manual) = manual {
        joined(manual).await;
    }
    host.settled().await;
    let state = host.state().await;
    assert_eq!(phase_of(&state), UpdatePhase::Staged);
    assert_eq!(state.staged.expect("staged").version, release.version);
    assert_eq!(host.server.downloads(release.name), 1);
    host.assert_files_of(release).await;
}

#[tokio::test]
async fn a_manual_download_never_takes_over_a_revision_that_a_background_download_wrote() {
    let mut host = Host::open("owners-joined").await;
    let b = Release::new("b", VERSION);
    let (open, _) = start_half(&host, &b, false).await;
    let probe = Arc::new(Notify::new());
    host.set_overrides(UpdaterRuntimeOverrides {
        stage_join_probe: Some(Arc::clone(&probe)),
        ..Default::default()
    });
    let manual = host.spawn_stage_at(VERSION, host.state().await.revision);
    within("the join", probe.notified()).await;
    assert_ends_staged(&host, &b, open, None).await;
    let code = refused(manual).await.code;
    assert_eq!(code, Some(IssueCode::RevisionConflict as i32));
}

#[tokio::test]
async fn a_manual_download_allows_only_the_revision_it_wrote_itself() {
    let a = Release::new("a", VERSION);
    let [b, _] = others(&a);
    for is_overtaken in [true, false] {
        let mut host = Host::open("owners-revision").await;
        host.server.publish(&a, Serve::Full);
        host.server.publish(&b, Serve::Full);
        host.set_auto_stage(false).await;
        host.check("a").await;
        host.stage(VERSION).await;
        let staged_a = host.state().await.staged;
        host.check("b").await;
        let mut state = host.state().await;
        state.staged = staged_a;
        seed(&host.daemon, state).await;
        let gate = UpdaterGate::closed();
        host.set_overrides(UpdaterRuntimeOverrides {
            slot_taken_gate: Some(Arc::clone(&gate)),
            ..Default::default()
        });
        let manual = host.spawn_stage_at(VERSION, host.state().await.revision);
        within("the slot", gate.arrived(1)).await;
        if is_overtaken {
            host.set_auto_stage(false).await;
        }
        gate.open();
        if is_overtaken {
            let code = refused(manual).await.code;
            assert_eq!(code, Some(IssueCode::RevisionConflict as i32));
            assert_eq!(host.server.downloads("b"), 0);
            host.assert_files_of(&a).await;
        } else {
            joined(manual).await;
            host.assert_files_of(&b).await;
        }
    }
}

#[tokio::test]
async fn cancelling_a_staged_version_leaves_the_download_of_another_alone() {
    for is_manual in [false, true] {
        let (host, _) = with_old_staged("owners-cancel").await;
        let b = Release::new("b", VERSION);
        let (open, manual) = start_half(&host, &b, is_manual).await;
        let (before, attempt) = (host.state().await, host.attempt().await);
        assert_eq!(attempt.is_none(), is_manual);
        host.cancel(Some(OLD)).await;
        host.cleaned_up().await;
        let after = host.state().await;
        assert!(after.staged.is_none());
        assert_eq!(after.phase, before.phase, "manual: {is_manual}");
        assert_eq!(after.cancel_epoch, before.cancel_epoch);
        assert_eq!(host.attempt().await, attempt);
        let status = host.status().await;
        assert_eq!(status.phase, Some(UpdatePhase::Staging as i32));
        assert!(!host.version_dir(OLD).exists());
        assert_ends_staged(&host, &b, open, manual).await;
    }
}

#[tokio::test]
async fn a_manual_download_leaves_the_phase_of_another_download_alone() {
    let (mut host, a) = with_old_staged("owners-phase").await;
    let gate = hold_verified(&mut host);
    let manual = host.spawn_stage(OLD);
    within("the end of the download", gate.arrived(1)).await;
    release_others(&mut host);
    let b = Release::new("b", VERSION);
    let (open, _) = start_half(&host, &b, false).await;
    let attempt = host.attempt().await;
    gate.open();
    joined(manual).await;
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    assert_eq!(host.attempt().await, attempt);
    host.assert_files_of(&a).await;
    assert_ends_staged(&host, &b, open, None).await;
}

#[tokio::test]
async fn a_late_cleanup_spares_the_folder_of_a_manual_download_that_nothing_saved_names() {
    let a = Release::new("a", VERSION);
    let [b, _] = others(&a);
    let mut host = Host::open("owners-folder").await;
    host.server.publish(&a, Serve::Full);
    host.server
        .publish(&Release::new("c", "2.1.0"), Serve::Full);
    host.check("a").await;
    host.settled().await;
    let cleanup = UpdaterGate::closed();
    host.set_overrides(UpdaterRuntimeOverrides {
        cancel_cleanup_gate: Some(Arc::clone(&cleanup)),
        ..Default::default()
    });
    host.cancel(None).await;
    within("the cleanup", cleanup.arrived(1)).await;
    let (open, manual) = start_half(&host, &b, true).await;
    host.check("c").await;
    cleanup.open();
    host.cleaned_up().await;
    let part = host.version_dir(VERSION).join("artifact.part");
    assert!(part.exists(), "the download still writes there");
    open.send_replace(true);
    let code = refused(manual.expect("a command")).await.code;
    assert_eq!(code, Some(IssueCode::NotFound as i32));
}

#[tokio::test]
async fn a_cancel_that_rolled_back_stops_nothing_also_after_later_writes() {
    for is_manual in [false, true] {
        let mut host = Host::open("owners-rollback").await;
        let b = Release::new("b", VERSION);
        let (open, manual) = start_half(&host, &b, is_manual).await;
        let cleanup = UpdaterGate::closed();
        host.set_overrides(UpdaterRuntimeOverrides {
            cancel_cleanup_gate: Some(Arc::clone(&cleanup)),
            ..Default::default()
        });
        host.sql(REFUSE_RECEIPTS).await;
        let request = v1::CancelUpdateRequest {
            meta: host.meta(),
            version: None,
        };
        let owner = Actor::owner();
        let cancel = host.daemon.submit(&owner, request);
        within("the cancel", cancel).await.expect_err("refused");
        host.sql("DROP TRIGGER refuse;").await;
        within("the cleanup", cleanup.arrived(1)).await;
        for _ in 0..2 {
            host.set_auto_stage(!is_manual).await;
        }
        cleanup.open();
        host.cleaned_up().await;
        assert_ends_staged(&host, &b, open, manual).await;
    }
}

#[tokio::test]
async fn a_cleanup_that_waits_holds_up_no_command_and_gives_up_on_a_held_lock() {
    let (mut host, _) = with_old_staged("owners-guard").await;
    let cleanup = UpdaterGate::closed();
    host.set_overrides(UpdaterRuntimeOverrides {
        cancel_cleanup_gate: Some(Arc::clone(&cleanup)),
        ..Default::default()
    });
    let lock = acquire_desktop_handoff_lock(&host.dir.0).expect("the handoff lock");
    host.cancel(None).await;
    within("the cleanup", cleanup.arrived(1)).await;
    let quick = Duration::from_secs(3);
    let commands = async {
        host.check("a").await;
        host.stage(OLD).await;
    };
    let done = tokio::time::timeout(quick, commands).await;
    done.expect("no command waits for the gate");
    cleanup.open();
    let check = tokio::time::timeout(quick, host.check("a")).await;
    check.expect("no command waits for the lock");
    host.cleaned_up().await;
    drop(lock);
    assert_eq!(host.phase().await, UpdatePhase::Staged);
}

#[tokio::test]
async fn a_pending_install_shows_its_own_phase_while_another_version_downloads() {
    for (target, phase) in [
        (UpdateApplyTarget::DesktopOnly, UpdatePhase::Applying),
        (UpdateApplyTarget::Daemon, UpdatePhase::Draining),
    ] {
        let (host, _) = with_old_staged("owners-status").await;
        let b = Release::new("b", VERSION);
        let (open, manual) = start_half(&host, &b, true).await;
        let status = host.status().await;
        assert_eq!(status.phase, Some(UpdatePhase::Staging as i32));
        let request = host.apply_request(OLD, target);
        accepted(host.daemon.submit(&Actor::owner(), request)).await;
        assert_eq!(host.status().await.phase, Some(phase as i32));
        open.send_replace(true);
        refused(manual.expect("a command")).await;
    }
}

#[tokio::test]
async fn a_status_never_pairs_a_saved_download_with_a_slot_it_has_left() {
    let ended = UpdaterGate::closed();
    let mut host = Host::open_with(
        "owners-snapshot",
        UpdaterRuntimeOverrides {
            stage_ended_gate: Some(Arc::clone(&ended)),
            ..Default::default()
        },
    )
    .await;
    let b = Release::new("b", VERSION);
    let (open, _) = start_half(&host, &b, false).await;
    let (tell, is_saved) = mpsc::channel();
    let gate = Arc::clone(&ended);
    let watcher = tokio::spawn(async move {
        gate.arrived(1).await;
        let _ = tell.send(());
        gate.open();
    });
    let is_saved = Mutex::new(Some(is_saved));
    host.set_overrides(UpdaterRuntimeOverrides {
        status_probe: Some(Arc::new(move || {
            if let Some(is_saved) = is_saved.lock().take() {
                open.send_replace(true);
                // Ends at once if this read lets the end be saved; it must not, so here the wait runs out.
                let saved = is_saved.recv_timeout(Duration::from_secs(1));
                assert!(saved.is_err(), "saved during a read of the state");
            }
        })),
        ..Default::default()
    });
    let status = host.status().await;
    assert_eq!(status.phase, Some(UpdatePhase::Staging as i32));
    assert!(status.progress.is_some());
    host.settled().await;
    within("the end", watcher).await.expect("no panic");
    assert_eq!(host.phase().await, UpdatePhase::Staged);
}

#[tokio::test]
async fn cancelling_an_install_that_failed_shows_the_other_version_without_its_error() {
    let (host, _) = with_old_staged("owners-failed").await;
    let b = Release::new("b", VERSION);
    host.server.publish(&b, Serve::Full);
    host.check("b").await;
    let request = host.apply_request(OLD, UpdateApplyTarget::Daemon);
    let receipt = accepted(host.daemon.submit(&Actor::owner(), request)).await;
    let id = receipt.result.expect("update ref").id;
    let failed = DaemonActivationOutcome::Failed;
    let error = Some("no space left".to_owned());
    let ended = host
        .daemon
        .record_daemon_activation_outcome(&id, failed, error);
    assert!(within("the outcome", ended).await.expect("recorded"));
    let status = host.status().await;
    assert_eq!(status.phase, Some(UpdatePhase::Failed as i32));
    assert_eq!(status.last_error.as_deref(), Some("no space left"));
    host.cancel(Some(OLD)).await;
    let status = host.status().await;
    assert_eq!(status.phase, Some(UpdatePhase::Available as i32));
    assert_eq!((status.last_error, status.progress), (None, None));
    assert_eq!(status.available.expect("available").version, VERSION);
}

#[tokio::test]
async fn a_start_replaces_a_state_of_the_old_format_and_keeps_only_the_settings() {
    const KEY: &str = "updater.state.v1";
    let mut host = with_old_staged("owners-old-format").await.0;
    let old = host.state().await;
    let mut json = serde_json::to_value(&old).expect("json");
    json.as_object_mut().expect("object").remove("claim");
    json["phase"] = (UpdatePhase::RolledBack as i32).into();
    json["last_error"] = "of nobody knows which version".into();
    let write = host.daemon.host(move |tx| {
        set_meta(tx.sql, KEY, &json.to_string()).expect("old state");
        Ok(())
    });
    within("the old state", write)
        .await
        .expect("host")
        .expect("saved");
    for _ in 0..2 {
        host.restart();
        let state = host.state().await;
        assert_eq!(phase_of(&state), UpdatePhase::Idle);
        assert!(state.available.is_none() && state.staged.is_none());
        assert_eq!(state.last_error, None);
        assert_eq!(state.revision, old.revision + 1, "replaced once");
        assert!(!state.policy.auto_stage, "the settings stay");
    }
    host.check("a").await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
}
