//! Named crash/barrier points for mesh recovery gates (S7); compiled only under `test`/`mesh-test-hooks`.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::watch;

use crate::error::DaemonError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Point {
    PromotionAfterReserve,
    PromotionAfterCas,
    QuarantineAfterImport,
    QuarantineAfterPublish,
    PeerLaneAfterExecReserve,
    RemoteCommandAfterExecReserve,
    RefreshAfterProviderRotate,
    TransferAfterPurge,
    PairAfterStart,
    LaneProcessAfterSpawnBeforeGate,
    LaneProcessShimBeforeJoin,
    PeerMessageAfterInbox,
    StreamAfterLiveQueue,
    PreambleBetweenEventPages,
    RemoteCommandAfterExecClaim,
    CancelAfterTombstoneDecode,
    LaneProcessBeforeExitWait,
    LaneProcessAfterExitCommit,
}

impl Point {
    pub const fn name(self) -> &'static str {
        match self {
            Point::PromotionAfterReserve => "promotion.after_reserve",
            Point::PromotionAfterCas => "promotion.after_cas",
            Point::QuarantineAfterImport => "quarantine.after_import",
            Point::QuarantineAfterPublish => "quarantine.after_publish",
            Point::PeerLaneAfterExecReserve => "peer_lane.after_exec_reserve",
            Point::RemoteCommandAfterExecReserve => "remote_command.after_exec_reserve",
            Point::RefreshAfterProviderRotate => "refresh.after_provider_rotate",
            Point::TransferAfterPurge => "transfer.after_purge",
            Point::PairAfterStart => "pair.after_start",
            Point::LaneProcessAfterSpawnBeforeGate => "lane_process.after_spawn_before_gate",
            Point::LaneProcessShimBeforeJoin => "lane_process.shim_before_join",
            Point::PeerMessageAfterInbox => "peer_message.after_inbox",
            Point::StreamAfterLiveQueue => "stream.after_live_queue",
            Point::PreambleBetweenEventPages => "preamble.between_event_pages",
            Point::RemoteCommandAfterExecClaim => "remote_command.after_exec_claim",
            Point::CancelAfterTombstoneDecode => "dispatch.cancel_after_tombstone_decode",
            Point::LaneProcessBeforeExitWait => "lane_process.before_exit_wait",
            Point::LaneProcessAfterExitCommit => "lane_process.after_exit_commit",
        }
    }
}

/// Barrier states: `Armed` → `Reached` (the code is parked) → `Released`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarrierState {
    Armed,
    Reached,
    Released,
}

#[derive(Clone)]
enum Action {
    Crash,
    Barrier(Arc<watch::Sender<BarrierState>>),
}

/// The handle a test holds for an armed barrier.
#[derive(Clone)]
pub struct Barrier(Arc<watch::Sender<BarrierState>>);

impl Barrier {
    pub async fn reached(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|state| *state != BarrierState::Armed).await;
    }

    pub fn release(&self) {
        self.0.send_replace(BarrierState::Released);
    }
}

/// Per-daemon registry, so parallel tests never see each other's points.
#[derive(Clone, Default)]
pub struct Failpoints {
    armed: Arc<Mutex<HashMap<Point, Action>>>,
}

/// The error a `Crash` point returns; the gate then drops the daemon and reopens its state dir.
pub fn crashed(point: Point) -> DaemonError {
    DaemonError::Invalid(format!("failpoint crash at {}", point.name()))
}

impl Failpoints {
    /// A crash fires once: reopening the same daemon state must not crash again.
    pub fn crash(&self, point: Point) {
        self.armed.lock().insert(point, Action::Crash);
    }

    pub fn barrier(&self, point: Point) -> Barrier {
        let (tx, _) = watch::channel(BarrierState::Armed);
        let tx = Arc::new(tx);
        self.armed.lock().insert(point, Action::Barrier(tx.clone()));
        Barrier(tx)
    }

    pub fn clear(&self, point: Point) {
        self.armed.lock().remove(&point);
    }

    fn take(&self, point: Point) -> Option<Action> {
        let mut armed = self.armed.lock();
        match armed.get(&point)? {
            Action::Crash => armed.remove(&point),
            Action::Barrier(tx) => Some(Action::Barrier(tx.clone())),
        }
    }

    pub async fn hit(&self, point: Point) -> Result<(), DaemonError> {
        match self.take(point) {
            None => Ok(()),
            Some(Action::Crash) => Err(crashed(point)),
            Some(Action::Barrier(tx)) => {
                park(&tx).await;
                Ok(())
            }
        }
    }

    /// For synchronous call sites off the async runtime (the writer thread); a barrier blocks the thread.
    pub fn hit_blocking(&self, point: Point) -> Result<(), DaemonError> {
        match self.take(point) {
            None => Ok(()),
            Some(Action::Crash) => Err(crashed(point)),
            Some(Action::Barrier(tx)) => tokio::runtime::Builder::new_current_thread()
                .build()
                .map(|runtime| runtime.block_on(park(&tx)))
                .map_err(DaemonError::from),
        }
    }
}

async fn park(tx: &watch::Sender<BarrierState>) {
    let mut rx = tx.subscribe();
    tx.send_if_modified(|state| {
        let armed = *state == BarrierState::Armed;
        if armed {
            *state = BarrierState::Reached;
        }
        armed
    });
    let _ = rx.wait_for(|state| *state == BarrierState::Released).await;
}

/// `failpoint!(runtime, Point::X)?` inside a function returning `Result<_, DaemonError>`.
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn crash_fires_once_and_barrier_parks_until_released() {
        let points = Failpoints::default();
        points.crash(Point::PromotionAfterReserve);
        assert!(points.hit(Point::PromotionAfterReserve).await.is_err());
        assert!(points.hit(Point::PromotionAfterReserve).await.is_ok());

        let barrier = points.barrier(Point::PromotionAfterCas);
        let parked = {
            let points = points.clone();
            tokio::spawn(async move { points.hit(Point::PromotionAfterCas).await })
        };
        barrier.reached().await;
        assert!(!parked.is_finished());
        barrier.release();
        parked.await.expect("join").expect("released");
    }

    #[test]
    fn blocking_hit_crashes_and_ignores_unarmed() {
        let points = Failpoints::default();
        assert!(points.hit_blocking(Point::PairAfterStart).is_ok());
        points.crash(Point::PairAfterStart);
        assert!(points.hit_blocking(Point::PairAfterStart).is_err());
    }
}
