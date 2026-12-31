//! App update status, staging and policy.

use std::time::Duration;

use akort_client::{ClientError, ConnectionState, Rpc};
use gpui::Context;
use tokio::task::JoinError;

use super::{DesktopSession, Failure};
use crate::v1;

#[cfg(test)]
mod tests;

const STAGING_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct UpdateRefreshState {
    in_flight: bool,
    /// The connection the running or last read was sent on, as `live_connections` counts them.
    read_connection: u64,
    /// A signal or a reconnect came during the running read, which may have missed the change.
    rerun_requested: bool,
    last_requested_invalidations: u64,
    /// The connection became live and no read has started since.
    reconnect_unread: bool,
    staging_poll_active: bool,
    /// Grows with each start and stop of the poll, so that an older timer ends.
    staging_poll_gen: u64,
    unavailable_for_device: bool,
    /// The inline error of the last failed read, which only the next read may clear.
    shown_error: Option<String>,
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
        let invalidations = self.snapshot.update_status_invalidations;
        let refresh = &mut self.center.update_refresh;
        refresh.last_requested_invalidations =
            refresh.last_requested_invalidations.max(invalidations);
        refresh.reconnect_unread = false;
        refresh.rerun_requested = refresh.in_flight;
        if refresh.in_flight {
            return;
        }
        refresh.in_flight = true;
        refresh.read_connection = self.snapshot.live_connections;
        let handle = self.rt.spawn(self.store.refresh_update_status());
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| session.finish_update_read(outcome, cx))
                .ok();
        })
        .detach();
    }

    fn finish_update_read(
        &mut self,
        outcome: Result<Result<v1::UpdateStatus, ClientError>, JoinError>,
        cx: &mut Context<Self>,
    ) {
        self.center.update_refresh.in_flight = false;
        let is_current =
            self.center.update_refresh.read_connection == self.snapshot.live_connections;
        let (is_unavailable, failure) = match outcome {
            Ok(Ok(_)) => (false, None),
            // A refusal says nothing about a newer connection, whose own read is already queued.
            Ok(Err(ClientError::OwnerOnly(_))) => (is_current, None),
            Ok(Err(error)) => (false, Some(error.to_string())),
            Err(join) => (false, Some(join.to_string())),
        };
        let refresh = &mut self.center.update_refresh;
        if refresh.unavailable_for_device != is_unavailable {
            refresh.unavailable_for_device = is_unavailable;
            cx.notify();
        }
        match failure {
            Some(error) => {
                tracing::warn!(%error, "update status read failed");
                self.report_failure(Failure::read(format!("refresh update status: {error}")), cx);
                self.center.update_refresh.shown_error = self.last_error.clone();
            }
            None => {
                let shown = self.center.update_refresh.shown_error.take();
                if shown.is_some() && self.last_error == shown {
                    self.clear_last_error();
                    cx.notify();
                }
            }
        }
        // This may start the next read itself, which then covers the requested one.
        self.receive_store_snapshot(self.store.snapshot(), cx);
        // Without a connection the reconnect reads instead.
        if std::mem::take(&mut self.center.update_refresh.rerun_requested)
            && self.may_read_update_status()
        {
            self.refresh_update_status(cx);
        }
        self.sync_update_staging_poll(cx);
    }

    /// Whether a read that nobody asked for by hand makes sense now.
    fn may_read_update_status(&self) -> bool {
        self.snapshot.connection == ConnectionState::Live
            && !self.center.update_refresh.unavailable_for_device
    }

    pub(super) fn sync_update_status_on_snapshot(
        &mut self,
        seen_connections: u64,
        cx: &mut Context<Self>,
    ) {
        let refresh = &mut self.center.update_refresh;
        if self.snapshot.live_connections > seen_connections {
            refresh.reconnect_unread = true;
            // The host may answer this device differently on a new connection.
            refresh.unavailable_for_device = false;
        }
        let is_due = refresh.reconnect_unread
            || self.snapshot.update_status_invalidations > refresh.last_requested_invalidations;
        if is_due && self.may_read_update_status() {
            self.refresh_update_status(cx);
        }
        self.sync_update_staging_poll(cx);
    }

    fn sync_update_staging_poll(&mut self, cx: &mut Context<Self>) {
        let should_poll =
            self.update_phase() == Some(v1::UpdatePhase::Staging) && self.may_read_update_status();
        let refresh = &mut self.center.update_refresh;
        if refresh.staging_poll_active == should_poll {
            return;
        }
        refresh.staging_poll_active = should_poll;
        refresh.staging_poll_gen += 1;
        if !should_poll {
            return;
        }
        let generation = refresh.staging_poll_gen;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STAGING_POLL_INTERVAL).await;
                let is_current = this.update(cx, |session, cx| {
                    let refresh = &session.center.update_refresh;
                    if refresh.staging_poll_gen != generation {
                        return false;
                    }
                    if !refresh.in_flight {
                        session.refresh_update_status(cx);
                    }
                    true
                });
                if !matches!(is_current, Ok(true)) {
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
