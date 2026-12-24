use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Notify, watch};
use tonic::Status;

use super::{AkortDaemon, DRAINING_FOR_UPDATE};

impl AkortDaemon {
    pub fn activation_notify(&self) -> Arc<Notify> {
        self.activation_notify.clone()
    }

    pub fn schedule_notify(&self) -> Arc<Notify> {
        self.schedule_notify.clone()
    }

    pub fn is_draining_for_update(&self) -> bool {
        self.draining_for_update.load(Ordering::Acquire)
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    #[doc(hidden)]
    pub fn draining_flag(&self) -> Arc<AtomicBool> {
        self.draining_for_update.clone()
    }

    #[doc(hidden)]
    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn set_draining_for_update(&self, draining: bool) {
        self.draining_for_update.store(draining, Ordering::Release);
        self.schedule_notify.notify_waiters();
    }

    /// `Unavailable` while this daemon drains for an update or any activation owns its state directory.
    pub fn refuse_while_updating(&self) -> Result<(), Status> {
        let locked = !self.state_dir.as_os_str().is_empty()
            && crate::updater::activate::is_activation_locked(&self.state_dir);
        if self.is_draining_for_update() || locked {
            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
        }
        Ok(())
    }

    /// Dispatches any committed activation once at boot, then again on each `ApplyUpdate(Daemon)` commit until `shutdown`.
    pub fn spawn_activation_dispatcher(
        self: &Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let daemon = self.clone();
        let notify = self.activation_notify();
        tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    return;
                }
                match crate::updater::control::dispatch_pending_activation(&daemon).await {
                    Ok(Some(update_id)) => {
                        tracing::info!(%update_id, "daemon activation dispatched")
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%error, "daemon activation dispatch failed"),
                }
                tokio::select! {
                    () = notify.notified() => {}
                    _ = shutdown.wait_for(|stop| *stop) => return,
                }
            }
        })
    }
}
