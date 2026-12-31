//! Files that were verified and then removed or replaced before the transaction that relies on them.

use std::sync::Arc;

use akort_daemon_updater::updater::control::{UpdaterGate, UpdaterRuntimeOverrides};
use akort_proto::v1::{IssueCode, UpdatePhase};
use tokio::sync::watch;

use super::updater_host::*;

const VERSION: &str = "2.0.0";

/// Another candidate of the same version and size: another digest, or only another source commit.
pub fn others(a: &Release) -> [Release; 2] {
    let other_digest = Release::new("b", VERSION);
    assert_eq!(other_digest.payload.len(), a.payload.len());
    let other_source = Release {
        name: "b",
        source_sha: "d".repeat(40),
        ..a.clone()
    };
    [other_digest, other_source]
}

/// Holds the next admitted command after it verified its files; commands after `release_others` are not held.
pub fn hold_verified(host: &mut Host) -> Arc<UpdaterGate> {
    let gate = UpdaterGate::closed();
    host.set_overrides(UpdaterRuntimeOverrides {
        files_verified_gate: Some(Arc::clone(&gate)),
        ..Default::default()
    });
    gate
}

pub fn release_others(host: &mut Host) {
    host.set_overrides(UpdaterRuntimeOverrides::default());
}

/// A host with `a` staged, and a check for `a` that has verified those files and then waits; `a` is cancelled by now.
async fn verified_then_cancelled(label: &str, a: &Release) -> (Host, Submitted, Arc<UpdaterGate>) {
    let mut host = Host::open(label).await;
    host.server.publish(a, Serve::Full);
    host.check("a").await;
    host.settled().await;
    host.assert_files_of(a).await;
    let gate = hold_verified(&mut host);
    let check = host.spawn_check("a");
    within("the check's admission", gate.arrived(1)).await;
    release_others(&mut host);
    host.cancel(None).await;
    host.cleaned_up().await;
    assert!(!host.version_dir(VERSION).exists());
    (host, check, gate)
}

/// Lets the held check go on: it must arm a new download of `a`, which then puts the files of `a` in place.
async fn assert_downloads_again(host: &Host, check: Submitted, gate: &UpdaterGate, a: &Release) {
    let (open, held) = watch::channel(false);
    host.server.publish(a, Serve::HalfUntil(held));
    gate.open();
    joined(check).await;
    let state = host.state().await;
    assert_eq!(phase_of(&state), UpdatePhase::Staging);
    assert!(state.staged.is_none(), "nothing is staged now");
    open.send_replace(true);
    host.until_phase(UpdatePhase::Staged).await;
    host.settled().await;
    host.assert_files_of(a).await;
    assert_eq!(host.server.downloads("a"), 2);
    assert_eq!(host.rows(), []);
}

#[tokio::test]
async fn a_check_downloads_again_when_its_verified_files_were_removed() {
    let a = Release::new("a", VERSION);
    let (host, check, gate) = verified_then_cancelled("files-removed", &a).await;
    assert_downloads_again(&host, check, &gate, &a).await;
}

#[tokio::test]
async fn a_check_replaces_the_files_of_another_candidate_of_its_version() {
    let a = Release::new("a", VERSION);
    for b in others(&a) {
        let (host, check, gate) = verified_then_cancelled("files-replaced", &a).await;
        host.server.publish(&b, Serve::Full);
        host.check("b").await;
        host.settled().await;
        host.assert_files_of(&b).await;
        assert!(host.state().await.staged.is_some());
        assert_downloads_again(&host, check, &gate, &a).await;
    }
}

#[tokio::test]
async fn a_check_waits_for_a_manual_download_of_another_candidate_of_its_version() {
    let a = Release::new("a", VERSION);
    let (host, check, gate) = verified_then_cancelled("files-manual", &a).await;
    let [b, _] = others(&a);
    let (open_b, held_b) = watch::channel(false);
    host.server.publish(&b, Serve::HalfUntil(held_b));
    host.set_auto_stage(false).await;
    host.check("b").await;
    let manual = host.spawn_stage(VERSION);
    host.server.downloads_reach("b", 1).await;
    host.set_auto_stage(true).await;

    gate.open();
    joined(check).await;
    let state = host.state().await;
    assert_eq!(phase_of(&state), UpdatePhase::Staging);
    assert!(state.staged.is_none());
    assert_eq!(host.server.downloads("a"), 1, "it waits for the slot");
    open_b.send_replace(true);
    assert_eq!(refused(manual).await.code, Some(IssueCode::NotFound as i32));
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    host.assert_files_of(&a).await;
}

#[tokio::test]
async fn a_check_without_auto_stage_saves_available_when_its_files_were_replaced() {
    let a = Release::new("a", VERSION);
    let (host, check, gate) = verified_then_cancelled("files-available", &a).await;
    let [b, _] = others(&a);
    host.server.publish(&b, Serve::Full);
    host.check("b").await;
    host.settled().await;
    host.set_auto_stage(false).await;
    gate.open();
    joined(check).await;
    let state = host.state().await;
    assert_eq!(phase_of(&state), UpdatePhase::Available);
    assert!(state.staged.is_none());
    assert_eq!(host.server.downloads("a"), 1);
}

#[tokio::test]
async fn a_check_during_another_background_download_changes_only_its_time() {
    let a = Release::new("a", VERSION);
    let (host, check, gate) = verified_then_cancelled("files-busy", &a).await;
    let [b, _] = others(&a);
    let (open_b, held_b) = watch::channel(false);
    host.server.publish(&b, Serve::HalfUntil(held_b));
    host.check("b").await;
    host.server.downloads_reach("b", 1).await;
    let (before, attempt) = (host.state().await, host.attempt().await);
    gate.open();
    joined(check).await;
    let mut after = host.state().await;
    assert_eq!(after.revision, before.revision + 1);
    after.revision = before.revision;
    after.last_checked_at_ms = before.last_checked_at_ms;
    let json = |state| serde_json::to_value(state).expect("json");
    assert_eq!(json(&after), json(&before));
    assert_eq!(host.attempt().await, attempt);
    open_b.send_replace(true);
    host.settled().await;
    host.assert_files_of(&b).await;
}

#[tokio::test]
async fn an_install_is_refused_when_its_verified_files_are_not_in_place_any_more() {
    let a = Release::new("a", VERSION);
    let [b, _] = others(&a);
    for is_replaced in [true, false] {
        let mut host = Host::open("files-install").await;
        host.server.publish(&a, Serve::Full);
        host.server.publish(&b, Serve::Full);
        host.check("a").await;
        host.settled().await;
        let staged_a = host.state().await.staged;
        let gate = hold_verified(&mut host);
        let install = host.spawn_apply(VERSION);
        within("the install's admission", gate.arrived(1)).await;
        release_others(&mut host);
        if is_replaced {
            host.cancel(None).await;
            host.cleaned_up().await;
            host.check("b").await;
            host.settled().await;
            // The state still names `a`, so only the files themselves can tell.
            let mut state = host.state().await;
            state.staged = staged_a;
            seed(&host.daemon, state).await;
        } else {
            std::fs::remove_dir_all(host.version_dir(VERSION)).expect("remove the files");
        }
        let before = host.state().await;
        gate.open();
        let issue = refused(install).await;
        if is_replaced {
            host.assert_files_of(&b).await;
        }
        assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
        let reason = issue.provider.expect("a reason").reason_code;
        assert!(reason.contains("files"), "{reason}");
        assert_eq!(host.status().await.last_error, Some(reason));
        assert_eq!(host.state().await.revision, before.revision);
        assert!(host.state().await.pending_desktop_handoff.is_none());
    }
}

#[tokio::test]
async fn a_manual_download_is_refused_when_its_files_are_not_in_place_any_more() {
    let a = Release::new("a", VERSION);
    let [b, _] = others(&a);
    for is_replaced in [true, false] {
        let mut host = Host::open("files-manual-commit").await;
        host.server.publish(&a, Serve::Full);
        host.server.publish(&b, Serve::Full);
        host.set_auto_stage(false).await;
        host.check("a").await;
        let available_a = host.state().await.available;
        let gate = hold_verified(&mut host);
        let manual = host.spawn_stage(VERSION);
        within("the end of the download", gate.arrived(1)).await;
        release_others(&mut host);
        if is_replaced {
            host.check("b").await;
            host.stage(VERSION).await;
            let mut state = host.state().await;
            state.available = available_a;
            seed(&host.daemon, state).await;
        } else {
            std::fs::remove_dir_all(host.version_dir(VERSION)).expect("remove the files");
        }
        let before = host.state().await;
        gate.open();
        let issue = refused(manual).await;
        if is_replaced {
            host.assert_files_of(&b).await;
        }
        assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
        let reason = issue.provider.expect("a reason").reason_code;
        assert!(reason.contains("files"), "{reason}");
        assert_eq!(host.state().await.revision, before.revision);
    }
}

#[tokio::test]
async fn an_install_works_while_another_version_downloads() {
    let host = Host::open("files-other-version").await;
    let (old, new) = (Release::new("a", "1.9.0"), Release::new("b", VERSION));
    host.server.publish(&old, Serve::Full);
    host.check("a").await;
    host.settled().await;
    let (open, held) = watch::channel(false);
    host.server.publish(&new, Serve::HalfUntil(held));
    host.check("b").await;
    host.server.downloads_reach("b", 1).await;
    assert_eq!(host.phase().await, UpdatePhase::Staging);

    let update_id = host.apply("1.9.0").await;
    open.send_replace(true);
    host.settled().await;
    let state = host.state().await;
    assert_eq!(phase_of(&state), UpdatePhase::Applying);
    assert_eq!(state.active_update_id, Some(update_id));
    host.assert_files_of(&old).await;
    assert_eq!(host.rows(), []);
}

#[tokio::test]
async fn only_the_same_artifact_resumes_the_half_of_a_failed_download() {
    let a = Release::new("a", VERSION);
    let [b, _] = others(&a);
    for next in [&a, &b] {
        let mut host = Host::open("files-half").await;
        let (hang_up, held) = watch::channel(false);
        host.server.publish(&a, Serve::HalfThenHangUp(held));
        host.check("a").await;
        host.server.downloads_reach("a", 1).await;
        hang_up.send_replace(true);
        host.settled().await;
        assert_eq!(host.rows(), [failed(VERSION)]);
        let half = a.payload.len() / 2;
        let part = std::fs::metadata(host.version_dir(VERSION).join("artifact.part"));
        assert_eq!(part.expect("a half").len(), half as u64);

        let is_same = next.name == a.name;
        host.set_auto_stage(false).await;
        host.server.publish(next, Serve::Full);
        host.check(next.name).await;
        let mut state = host.state().await;
        state.phase = UpdatePhase::Staging as i32;
        seed(&host.daemon, state).await;
        host.restart();
        let resumable = host.state().await.progress.map(|p| p.downloaded_bytes);
        assert_eq!(resumable, is_same.then_some(half as u64));

        host.set_auto_stage(true).await;
        host.check(next.name).await;
        host.settled().await;
        assert_eq!(host.phase().await, UpdatePhase::Staged, "{}", next.name);
        let offset = if is_same { half } else { 0 };
        assert_eq!(host.server.last_offset(next.name), offset);
        host.assert_files_of(next).await;
        assert_eq!(host.rows(), [failed(VERSION)], "no second failure");
    }
}

#[tokio::test]
async fn complete_files_count_for_nobody_while_another_candidate_has_the_slot() {
    let a = Release::new("a", VERSION);
    let [b, _] = others(&a);
    let mut host = Host::open("files-slot").await;
    host.server.publish(&a, Serve::Full);
    host.server.publish(&b, Serve::Full);
    host.set_auto_stage(false).await;
    host.check("a").await;
    host.stage(VERSION).await;
    let staged_a = host.state().await.staged;
    host.check("b").await;
    let gate = UpdaterGate::closed();
    host.set_overrides(UpdaterRuntimeOverrides {
        download_begun_gate: Some(Arc::clone(&gate)),
        ..Default::default()
    });
    let manual = host.spawn_stage(VERSION);
    within("the begin of the download", gate.arrived(1)).await;
    release_others(&mut host);
    let mut state = host.state().await;
    state.staged = staged_a;
    seed(&host.daemon, state).await;
    host.assert_files_of(&a).await;

    let issue = refused(host.spawn_apply(VERSION)).await;
    let reason = issue.provider.expect("a reason").reason_code;
    assert!(reason.contains("files"), "{reason}");
    host.set_auto_stage(true).await;
    host.check("a").await;
    assert_eq!(host.phase().await, UpdatePhase::Staging);

    gate.open();
    assert_eq!(refused(manual).await.code, Some(IssueCode::NotFound as i32));
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.server.downloads("a"), 2);
    host.assert_files_of(&a).await;
}

#[tokio::test]
async fn a_repair_that_does_not_finish_leaves_no_staged_update_behind() {
    let a = Release::new("a", VERSION);
    for restarts in [true, false] {
        let mut host = Host::open("files-repair").await;
        host.server.publish(&a, Serve::Full);
        host.set_auto_stage(false).await;
        host.check("a").await;
        host.stage(VERSION).await;
        let artifact = host.version_dir(VERSION).join("artifact.bin");
        std::fs::write(&artifact, vec![0; a.payload.len()]).expect("damage the file");
        let (hang_up, held) = watch::channel(false);
        host.server.publish(&a, Serve::HalfThenHangUp(held));
        let repair = host.spawn_stage(VERSION);
        host.server.downloads_reach("a", 2).await;
        if restarts {
            host.restart();
        } else {
            hang_up.send_replace(true);
        }
        // After a stop of the daemon the server still holds the other half, so only that stop can end the command.
        let _ = within("the repair", repair).await.expect("no panic");
        let state = host.state().await;
        assert_eq!(phase_of(&state), UpdatePhase::Available, "{restarts}");
        assert!(state.staged.is_none() && state.available.is_some());
    }
}

#[tokio::test]
async fn a_start_forgets_a_staged_update_whose_files_are_gone() {
    let mut host = Host::open("files-boot").await;
    host.server
        .publish(&Release::new("a", VERSION), Serve::Full);
    host.check("a").await;
    host.settled().await;
    std::fs::remove_dir_all(host.version_dir(VERSION)).expect("remove the files");
    host.restart();
    let state = host.state().await;
    assert_eq!(phase_of(&state), UpdatePhase::Available);
    assert!(state.staged.is_none() && state.available.is_some());
    assert_eq!(host.rows(), []);
}

#[tokio::test]
async fn a_repair_of_a_staged_update_counts_also_when_a_newer_one_is_available() {
    let (a, c) = (Release::new("a", VERSION), Release::new("c", "2.1.0"));
    let host = Host::open("files-repair-older").await;
    host.server.publish(&a, Serve::Full);
    host.server.publish(&c, Serve::Full);
    host.set_auto_stage(false).await;
    host.check("a").await;
    host.stage(VERSION).await;
    host.check("c").await;
    let artifact = host.version_dir(VERSION).join("artifact.bin");
    std::fs::write(&artifact, vec![0; a.payload.len()]).expect("damage the file");
    host.stage(VERSION).await;
    let state = host.state().await;
    assert_eq!(phase_of(&state), UpdatePhase::Staged);
    assert_eq!(state.staged.expect("staged").version, VERSION);
    assert_eq!(state.available.expect("available").version, "2.1.0");
    host.assert_files_of(&a).await;
}
