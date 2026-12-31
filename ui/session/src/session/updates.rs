//! App update status, staging and policy.

use std::time::Duration;

use akort_client::{ClientError, ConnectionState, Rpc};
use gpui::Context;

use super::{DesktopSession, Failure};
use crate::v1;

#[cfg(test)]
mod tests;

const STAGING_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct UpdateRefreshState {
    pub in_flight: bool,
    pub rerun_requested: bool,
    pub last_requested_invalidations: u64,
    pub staging_poll_gen: u64,
    pub staging_poll_active: bool,
    pub unavailable_for_device: bool,
}

impl DesktopSession {
    pub fn update_status(&self) -> Option<&v1::UpdateStatus> {
        self.snapshot.update_status()
    }

    pub fn update_phase(&self) -> Option<v1::UpdatePhase> {
        self.snapshot.update_phase()
    }

    pub fn has_available_update(&self) -> bool {
        self.snapshot.has_available_update()
    }

    pub fn has_staged_update(&self) -> bool {
        self.snapshot.has_staged_update()
    }

    pub fn update_status_unavailable(&self) -> bool {
        self.center.update_refresh.unavailable_for_device
    }

    // ---- Wave 4 update service -------------------------------------------

    pub fn refresh_update_status(&mut self, cx: &mut Context<Self>) {
        self.center.update_refresh.last_requested_invalidations = self
            .center
            .update_refresh
            .last_requested_invalidations
            .max(self.snapshot.update_status_invalidations);
        if self.center.update_refresh.in_flight {
            self.center.update_refresh.rerun_requested = true;
            return;
        }
        self.center.update_refresh.in_flight = true;
        self.center.update_refresh.rerun_requested = false;
        let handle = self.rt.spawn(self.store.refresh_update_status());
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.center.update_refresh.in_flight = false;
                match outcome {
                    Ok(Ok(_)) => {
                        session.center.update_refresh.unavailable_for_device = false;
                        session.last_error = None;
                        session.receive_store_snapshot(session.store.snapshot(), cx);
                    }
                    Ok(Err(ClientError::Unauthorized(_))) => {
                        session.center.update_refresh.unavailable_for_device = true;
                        session.center.update_refresh.rerun_requested = false;
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, action = "refresh update status", "update status read failed");
                        session.report_failure(
                            Failure::read(format!("refresh update status: {error}")),
                            cx,
                        );
                    }
                    Err(join) => {
                        tracing::warn!(%join, action = "refresh update status", "update status task failed");
                        session.report_failure(
                            Failure::read(format!("refresh update status: {join}")),
                            cx,
                        );
                    }
                }
                session.sync_update_staging_poll(cx);
                let needs_rerun = !session.center.update_refresh.unavailable_for_device
                    && (session.center.update_refresh.rerun_requested
                        || session.snapshot.update_status_invalidations
                            > session.center.update_refresh.last_requested_invalidations);
                if needs_rerun {
                    session.center.update_refresh.rerun_requested = false;
                    session.refresh_update_status(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn sync_update_status_on_snapshot(
        &mut self,
        prev_connection: ConnectionState,
        cx: &mut Context<Self>,
    ) {
        let became_live = prev_connection != ConnectionState::Live
            && self.snapshot.connection == ConnectionState::Live;
        if became_live {
            self.center.update_refresh.unavailable_for_device = false;
        }
        let invalidated = self.snapshot.update_status_invalidations
            > self.center.update_refresh.last_requested_invalidations;
        if (became_live || invalidated) && !self.center.update_refresh.unavailable_for_device {
            self.refresh_update_status(cx);
        }
        self.sync_update_staging_poll(cx);
    }

    fn sync_update_staging_poll(&mut self, cx: &mut Context<Self>) {
        let should_poll = self.update_phase() == Some(v1::UpdatePhase::Staging)
            && !self.center.update_refresh.unavailable_for_device;
        if !should_poll {
            if self.center.update_refresh.staging_poll_active {
                self.center.update_refresh.staging_poll_active = false;
                self.center.update_refresh.staging_poll_gen =
                    self.center.update_refresh.staging_poll_gen.wrapping_add(1);
            }
            return;
        }
        if self.center.update_refresh.staging_poll_active {
            return;
        }
        self.center.update_refresh.staging_poll_active = true;
        self.center.update_refresh.staging_poll_gen =
            self.center.update_refresh.staging_poll_gen.wrapping_add(1);
        let generation = self.center.update_refresh.staging_poll_gen;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STAGING_POLL_INTERVAL).await;
                let keep_going = this.update(cx, |session, cx| {
                    if !session.center.update_refresh.staging_poll_active
                        || session.center.update_refresh.staging_poll_gen != generation
                        || session.update_phase() != Some(v1::UpdatePhase::Staging)
                        || session.center.update_refresh.unavailable_for_device
                    {
                        if session.center.update_refresh.staging_poll_gen == generation {
                            session.center.update_refresh.staging_poll_active = false;
                        }
                        return false;
                    }
                    session.refresh_update_status(cx);
                    true
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn run_update_receipt(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_receipt(label, rpc, cx, |s, _, cx| s.refresh_update_status(cx));
    }

    pub fn check_for_update(&mut self, manifest_url: Option<String>, cx: &mut Context<Self>) {
        let rpc = self.store.check_for_update(manifest_url);
        self.run_update_receipt("check for update", rpc, cx);
    }

    pub fn stage_update(&mut self, version: &str, cx: &mut Context<Self>) {
        let rpc = self.store.stage_update(version);
        self.run_update_receipt("stage update", rpc, cx);
    }

    pub fn apply_update(
        &mut self,
        version: &str,
        apply_target: Option<v1::UpdateApplyTarget>,
        drain_mode: Option<v1::UpdateDrainMode>,
        grace_secs: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .apply_update(version, apply_target, drain_mode, grace_secs);
        self.run_update_receipt("apply update", rpc, cx);
    }

    pub fn cancel_update(&mut self, version: Option<String>, cx: &mut Context<Self>) {
        let rpc = self.store.cancel_update(version);
        self.run_update_receipt("cancel update", rpc, cx);
    }

    pub fn set_update_policy(&mut self, policy: v1::UpdatePolicy, cx: &mut Context<Self>) {
        let rpc = self.store.set_update_policy(policy);
        self.run_update_receipt("update policy", rpc, cx);
    }
}
