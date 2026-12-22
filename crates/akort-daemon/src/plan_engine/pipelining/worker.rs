//! The one code path that moves a lane's worktree: claim, plan, journal, fast-forward, settle.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use tonic::Status;

use crate::daemon::AkortDaemon;

/// Where `run_one` stops; the earlier variants simulate a crash at that durability boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAt {
    Settled,
    Journaled,
    RefMoved,
}

fn stub() -> Status {
    Status::unimplemented("the reconcile worker is not implemented")
}

pub async fn run_one(_daemon: &AkortDaemon, _stop: StopAt) -> Result<Option<String>, Status> {
    Err(stub())
}

pub async fn recover(_daemon: &AkortDaemon) -> Result<(), Status> {
    Err(stub())
}

pub fn spawn_reconcile_worker(_daemon: Arc<AkortDaemon>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async { tracing::error!(error = %stub(), "reconcile worker did not start") })
}

pub(crate) async fn wait_intent(
    _daemon: &AkortDaemon,
    _intent_key: &str,
    _limit: Duration,
) -> Result<bool, Status> {
    Err(stub())
}

pub(super) fn wake() {}
