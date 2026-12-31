//! Downloads whose end could not be saved, that nobody wants any more, or that a stop of the daemon interrupted.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use akort_daemon_updater::updater::control::{PersistedUpdateState, UpdaterRuntimeOverrides};
use akort_proto::v1::UpdatePhase;
use tokio::sync::watch;

use super::slot::ended_in_slot;
use super::updater_host::*;

const VERSION: &str = "2.0.0";

/// A host whose first download of release `a` ended, but no try to save that end succeeded.
async fn left_behind(label: &str, serve: Serve) -> Host {
    let mut host = Host::open(label).await;
    host.set_overrides(UpdaterRuntimeOverrides {
        failing_stage_ends: Some(Arc::new(AtomicUsize::new(3))),
        ..Default::default()
    });
    host.server.publish(&Release::new("a", VERSION), serve);
    host.check("a").await;
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    assert!(host.attempt().await.is_some());
    assert_eq!(host.rows(), []);
    let status = host.status().await;
    assert_eq!(status.phase, Some(UpdatePhase::Available as i32));
    assert_eq!(status.progress, None, "nothing is downloading any more");
    host
}

#[tokio::test]
async fn the_next_check_replaces_an_attempt_that_was_left_behind() {
    let host = left_behind("left-failed", Serve::Refuse).await;
    let first = host.attempt().await;
    let (open, held) = watch::channel(false);
    host.server
        .publish(&Release::new("a", VERSION), Serve::HalfUntil(held));
    host.check("a").await;
    let second = host.attempt().await;
    assert!(second.is_some() && second != first);
    open.send_replace(true);
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.server.downloads("a"), 2);
    assert_eq!(host.rows(), []);
}

#[tokio::test]
async fn files_of_an_attempt_that_was_left_behind_are_used_by_the_next_check_or_start() {
    for restarts in [false, true] {
        let mut host = left_behind("left-staged", Serve::Full).await;
        if restarts {
            host.restart();
        } else {
            host.check("a").await;
        }
        assert_eq!(host.phase().await, UpdatePhase::Staged, "{restarts}");
        assert_eq!(host.attempt().await, None);
        host.assert_files_of(&Release::new("a", VERSION)).await;
        assert_eq!(host.server.downloads("a"), 1);
        assert_eq!(host.rows(), []);
    }
}

#[tokio::test]
async fn an_attempt_that_waits_while_auto_stage_is_switched_off_becomes_available() {
    let (host, gate) = ended_in_slot("left-opt-out", Serve::Refuse, UpdatePhase::Failed).await;
    host.check("a").await;
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    host.set_auto_stage(false).await;
    gate.open();
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Available);
    assert_eq!(host.attempt().await, None);
    assert_eq!(host.server.downloads("a"), 1);
    assert_eq!(host.rows(), [failed(VERSION)], "only the first download");
}

#[tokio::test]
async fn a_manual_download_that_finishes_while_an_attempt_waits_is_staged_without_an_event() {
    let host = Host::open("left-manual").await;
    let release = Release::new("a", VERSION);
    let (open, held) = watch::channel(false);
    host.server.publish(&release, Serve::HalfUntil(held));
    host.set_auto_stage(false).await;
    host.check("a").await;
    let manual = host.spawn_stage(VERSION);
    host.server.downloads_reach("a", 1).await;
    host.set_auto_stage(true).await;
    host.check("a").await;
    assert!(host.attempt().await.is_some());
    open.send_replace(true);
    joined(manual).await;
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.attempt().await, None);
    assert_eq!(host.server.downloads("a"), 1);
    host.assert_files_of(&release).await;
    assert_eq!(host.rows(), []);
}

#[tokio::test]
async fn an_interrupted_download_is_available_after_a_restart_and_no_event() {
    let mut host = Host::open("left-interrupted").await;
    let (_open, held) = watch::channel(false);
    host.server
        .publish(&Release::new("a", VERSION), Serve::HalfUntil(held));
    host.check("a").await;
    host.server.downloads_reach("a", 1).await;
    host.restart();
    assert_eq!(host.phase().await, UpdatePhase::Available);
    assert_eq!(host.attempt().await, None);
    assert_eq!(host.rows(), []);
}

#[tokio::test]
async fn staging_without_an_attempt_is_busy_until_the_next_start() {
    let mut host = Host::open("left-unknown").await;
    host.server
        .publish(&Release::new("a", VERSION), Serve::Full);
    let state = PersistedUpdateState {
        phase: UpdatePhase::Staging as i32,
        ..Default::default()
    };
    seed(&host.daemon, state).await;
    host.check("a").await;
    assert_eq!(host.phase().await, UpdatePhase::Staging);
    assert!(host.state().await.available.is_none());
    host.restart();
    assert_eq!(host.phase().await, UpdatePhase::Idle);
    host.check("a").await;
    host.settled().await;
    assert_eq!(host.phase().await, UpdatePhase::Staged);
    assert_eq!(host.rows(), []);
}
