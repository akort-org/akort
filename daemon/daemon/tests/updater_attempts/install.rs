//! Manual downloads around a pending Install: they never touch its state or its files, and it still completes.

use std::sync::Arc;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::bound::update_status::dispatch_pending_activation;
use akort_daemon_updater::updater::control::{
    DaemonActivationOutcome, PersistedCandidate, UpdaterRuntimeOverrides, claim_desktop_handoff,
};
use akort_proto::v1::{ActivityKind, IssueCode, UpdateApplyTarget, UpdatePhase};
use parking_lot::Mutex;
use tokio::sync::watch;

use super::files::{hold_verified, others, release_others};
use super::updater_host::*;

const VERSION: &str = "2.0.0";
const TARGETS: [UpdateApplyTarget; 2] = [UpdateApplyTarget::DesktopOnly, UpdateApplyTarget::Daemon];

fn pending_phase(target: UpdateApplyTarget) -> UpdatePhase {
    match target {
        UpdateApplyTarget::Daemon => UpdatePhase::Draining,
        _ => UpdatePhase::Applying,
    }
}

/// A host without auto-stage that has `a` staged.
async fn staged(label: &str, a: &Release) -> Host {
    let host = Host::open(label).await;
    host.server.publish(a, Serve::Full);
    host.set_auto_stage(false).await;
    host.check(a.name).await;
    host.stage(a.version).await;
    host.assert_files_of(a).await;
    host
}

async fn install(host: &Host, a: &Release, target: UpdateApplyTarget) -> String {
    let request = host.apply_request(a.version, target);
    let receipt = accepted(host.daemon.submit(&Actor::owner(), request)).await;
    host.cleaned_up().await;
    receipt.result.expect("update ref").id
}

/// The candidate a check for `release` saves, without leaving it in the state of the host under test.
async fn candidate_of(host: &Host, release: &Release) -> PersistedCandidate {
    host.server.publish(release, Serve::Full);
    host.check(release.name).await;
    host.state().await.available.expect("available")
}

/// Asserts that `manual` was refused with a reason that every reader of the status sees too.
async fn assert_refused_for_install(host: &Host, manual: Submitted) {
    let issue = refused(manual).await;
    assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
    let reason = issue.provider.expect("a reason").reason_code;
    assert!(reason.contains("being installed"), "{reason}");
    assert_eq!(host.status().await.last_error, Some(reason));
}

/// Asserts that the Install `update_id` of `a` is still pending, then completes it with exactly the files of `a`.
async fn assert_completes(
    host: &mut Host,
    a: &Release,
    target: UpdateApplyTarget,
    update_id: &str,
) {
    let state = host.state().await;
    assert_eq!(phase_of(&state), pending_phase(target));
    assert_eq!(state.active_update_id.as_deref(), Some(update_id));
    assert_eq!(state.staged.expect("staged").sha256, a.sha256());
    host.assert_files_of(a).await;

    let artifact = if target == UpdateApplyTarget::Daemon {
        let plans = Arc::new(Mutex::new(Vec::new()));
        let handed = Arc::clone(&plans);
        host.set_overrides(UpdaterRuntimeOverrides {
            activation_hook: Some(Arc::new(move |plan| {
                handed.lock().push(plan);
                Ok(())
            })),
            ..Default::default()
        });
        let dispatched = within("a dispatch", dispatch_pending_activation(&host.daemon)).await;
        assert_eq!(dispatched.expect("dispatched").as_deref(), Some(update_id));
        let plan = plans.lock().pop().expect("a plan");
        assert_eq!(plan.staged_sha256, a.sha256());
        let outcome = DaemonActivationOutcome::Completed;
        let ended = host
            .daemon
            .record_daemon_activation_outcome(update_id, outcome, None);
        assert!(within("the outcome", ended).await.expect("recorded"));
        plan.artifact_path
    } else {
        let claim = within("a claim", claim_desktop_handoff(&host.dir.0)).await;
        let claim = claim.expect("verified").expect("a handoff");
        assert_eq!(claim.record().update_id, update_id);
        assert_eq!(claim.record().sha256, a.sha256());
        let record = within("the swap", claim.complete()).await;
        record.expect("completed").artifact_path
    };
    assert_eq!(std::fs::read(artifact).expect("artifact"), a.payload);
    assert_eq!(host.status().await.phase, Some(UpdatePhase::Idle as i32));
    let installed = (ActivityKind::UpdateInstalled, a.version.to_owned());
    assert_eq!(host.rows(), [installed]);
}

#[tokio::test]
async fn a_manual_download_during_a_pending_install_changes_nothing() {
    let a = Release::new("a", VERSION);
    let [other_digest, _] = others(&a);
    let other_version = Release::new("c", "2.1.0");
    for target in TARGETS {
        for wanted in [&a, &other_digest, &other_version] {
            let mut host = Host::open("install-pending").await;
            host.set_auto_stage(false).await;
            let candidate = candidate_of(&host, wanted).await;
            host.server.publish(&a, Serve::Full);
            host.check("a").await;
            host.stage(VERSION).await;
            let update_id = install(&host, &a, target).await;
            let mut state = host.state().await;
            state.available = Some(candidate);
            seed(&host.daemon, state).await;
            let before = host.state().await.revision;
            let downloads = host.server.downloads(wanted.name);

            assert_refused_for_install(&host, host.spawn_stage(wanted.version)).await;
            assert_eq!(host.server.downloads(wanted.name), downloads);
            assert_eq!(host.state().await.revision, before);
            assert!(!host.version_dir("2.1.0").exists());
            assert_completes(&mut host, &a, target, &update_id).await;
        }
    }
}

#[tokio::test]
async fn a_download_of_another_version_that_ends_after_the_install_leaves_it_pending() {
    let (a, c) = (Release::new("a", VERSION), Release::new("c", "2.1.0"));
    for target in TARGETS {
        let mut host = staged("install-overtakes", &a).await;
        let (open, held) = watch::channel(false);
        host.server.publish(&c, Serve::HalfUntil(held));
        host.check("c").await;
        let manual = host.spawn_stage(c.version);
        host.server.downloads_reach("c", 1).await;
        let update_id = install(&host, &a, target).await;
        open.send_replace(true);
        assert_refused_for_install(&host, manual).await;
        assert_completes(&mut host, &a, target, &update_id).await;
    }
}

#[tokio::test]
async fn a_download_of_the_same_candidate_that_ends_after_the_install_leaves_it_pending() {
    let a = Release::new("a", VERSION);
    for target in TARGETS {
        let mut host = staged("install-same", &a).await;
        let gate = hold_verified(&mut host);
        let manual = host.spawn_stage(VERSION);
        within("the end of the download", gate.arrived(1)).await;
        release_others(&mut host);
        let update_id = install(&host, &a, target).await;
        gate.open();
        assert_refused_for_install(&host, manual).await;
        assert_completes(&mut host, &a, target, &update_id).await;
    }
}

#[tokio::test]
async fn an_install_is_refused_while_a_download_replaces_its_files() {
    let a = Release::new("a", VERSION);
    let [b, _] = others(&a);
    let mut host = staged("install-replaced", &a).await;
    let staged_a = host.state().await.staged;
    let gate = hold_verified(&mut host);
    let install = host.spawn_apply(VERSION);
    within("the install's admission", gate.arrived(1)).await;
    release_others(&mut host);
    let (open, held) = watch::channel(false);
    host.server.publish(&b, Serve::HalfUntil(held));
    host.check("b").await;
    let manual = host.spawn_stage(VERSION);
    host.server.downloads_reach("b", 1).await;
    let mut state = host.state().await;
    state.staged = staged_a;
    seed(&host.daemon, state).await;

    gate.open();
    let issue = refused(install).await;
    assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
    assert!(host.state().await.pending_desktop_handoff.is_none());
    open.send_replace(true);
    joined(manual).await;
    host.assert_files_of(&b).await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
}
