//! Live host memory-limit usage: fetched on open, after a save, and every 5 s while visible.

use std::sync::Arc;
use std::time::Duration;

use akort_client::{ClientError, ConnectionState};
use gpui::Context;

use super::{CommandCenterView, DesktopSession, ManagementView, SettingsPage};
use crate::v1;

#[cfg(test)]
mod tests;

pub const RESOURCE_USAGE_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Last known resource-usage reading; a failed refresh keeps `response` and sets `stale_error`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResourceUsageView {
    pub response: Option<Arc<v1::GetResourceUsageResponse>>,
    pub stale_error: Option<String>,
    pub loading: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VisibilityAction {
    None,
    Start { generation: u64, fetch_now: bool },
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickAction {
    Fetch,
    Skip,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchError {
    OwnerOnly,
    Other(String),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ResourceUsageState {
    view: ResourceUsageView,
    revision: u64,
    visible: bool,
    in_flight: bool,
    rerun_requested: bool,
    poll_gen: u64,
    fetch_seq: u64,
    read_connection: u64,
    unavailable_for_device: bool,
}

impl ResourceUsageState {
    pub(crate) fn view(&self) -> &ResourceUsageView {
        &self.view
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn set_visible(&mut self, visible: bool) -> VisibilityAction {
        if self.visible == visible {
            return VisibilityAction::None;
        }
        self.visible = visible;
        self.poll_gen = self.poll_gen.wrapping_add(1);
        if !visible {
            self.rerun_requested = false;
            return VisibilityAction::Stop;
        }
        let fetch_now = !self.in_flight && !self.unavailable_for_device;
        if self.in_flight {
            self.rerun_requested = true;
        }
        VisibilityAction::Start {
            generation: self.poll_gen,
            fetch_now,
        }
    }

    pub(crate) fn request_refresh(&mut self) -> bool {
        if self.unavailable_for_device {
            return false;
        }
        if self.in_flight {
            self.rerun_requested = true;
            return false;
        }
        true
    }

    pub(crate) fn begin_fetch(&mut self, live_connections: u64) -> Option<u64> {
        if self.in_flight || self.unavailable_for_device {
            return None;
        }
        self.in_flight = true;
        self.rerun_requested = false;
        self.fetch_seq = self.fetch_seq.wrapping_add(1);
        self.read_connection = live_connections;
        if self.view.response.is_none() && !self.view.loading {
            self.view.loading = true;
            self.revision = self.revision.wrapping_add(1);
        }
        Some(self.fetch_seq)
    }

    pub(crate) fn finish_fetch(
        &mut self,
        seq: u64,
        outcome: Result<v1::GetResourceUsageResponse, FetchError>,
        live_connections: u64,
    ) -> bool {
        if seq != self.fetch_seq {
            return false;
        }
        self.in_flight = false;
        self.view.loading = false;
        let is_current = self.read_connection == live_connections;
        match outcome {
            Ok(response) => {
                self.unavailable_for_device = false;
                self.view.response = Some(Arc::new(response));
                self.view.stale_error = None;
            }
            Err(FetchError::OwnerOnly) => {
                if is_current {
                    self.unavailable_for_device = true;
                }
            }
            Err(FetchError::Other(message)) => {
                // Keep the last response so the UI never drops to zeros on a transient read error.
                self.view.stale_error = Some(message);
            }
        }
        self.revision = self.revision.wrapping_add(1);
        std::mem::take(&mut self.rerun_requested) && self.visible && !self.unavailable_for_device
    }

    pub(crate) fn on_reconnect(&mut self) -> bool {
        self.unavailable_for_device = false;
        self.visible && !self.in_flight
    }

    pub(crate) fn tick(&self, generation: u64) -> TickAction {
        if !self.visible || self.poll_gen != generation || self.unavailable_for_device {
            return TickAction::Stop;
        }
        if self.in_flight {
            return TickAction::Skip;
        }
        TickAction::Fetch
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_for_test(
        &mut self,
        response: Option<v1::GetResourceUsageResponse>,
        stale_error: Option<String>,
    ) {
        self.fetch_seq = self.fetch_seq.wrapping_add(1);
        self.in_flight = false;
        self.view.response = response.map(Arc::new);
        self.view.stale_error = stale_error;
        self.view.loading = false;
        self.revision = self.revision.wrapping_add(1);
    }
}

impl DesktopSession {
    pub fn resource_usage(&self) -> &ResourceUsageView {
        self.resource_usage.view()
    }

    pub fn resource_usage_revision(&self) -> u64 {
        self.resource_usage.revision()
    }

    /// True while Project settings or a Command Center surface that displays memory usage is shown.
    pub fn resource_usage_visible(&self) -> bool {
        let project_settings =
            self.settings_open && matches!(self.settings_page, SettingsPage::Project(_));
        let command_center = self.center.drawer_open
            || (self.visible_management() == Some(ManagementView::Home)
                && matches!(
                    self.center.view,
                    CommandCenterView::Overview | CommandCenterView::Ongoing
                ));
        project_settings || command_center
    }

    fn may_read_resource_usage(&self) -> bool {
        self.snapshot.connection == ConnectionState::Live
            && !self.resource_usage.unavailable_for_device
    }

    pub(super) fn sync_resource_usage_visibility(&mut self, cx: &mut Context<Self>) {
        let visible = self.resource_usage_visible();
        match self.resource_usage.set_visible(visible) {
            VisibilityAction::None | VisibilityAction::Stop => {}
            VisibilityAction::Start {
                generation,
                fetch_now,
            } => {
                if fetch_now && self.may_read_resource_usage() {
                    self.fetch_resource_usage(cx);
                }
                cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(RESOURCE_USAGE_POLL_INTERVAL)
                            .await;
                        let keep_going = this.update(cx, |session, cx| {
                            match session.resource_usage.tick(generation) {
                                TickAction::Stop => false,
                                TickAction::Skip => true,
                                TickAction::Fetch => {
                                    if session.may_read_resource_usage() {
                                        session.fetch_resource_usage(cx);
                                    }
                                    true
                                }
                            }
                        });
                        if !matches!(keep_going, Ok(true)) {
                            break;
                        }
                    }
                })
                .detach();
            }
        }
    }

    pub(super) fn sync_resource_usage_on_snapshot(
        &mut self,
        seen_connections: u64,
        cx: &mut Context<Self>,
    ) {
        if self.snapshot.live_connections > seen_connections
            && self.resource_usage.on_reconnect()
            && self.may_read_resource_usage()
        {
            self.fetch_resource_usage(cx);
        }
    }

    pub fn refresh_resource_usage_now(&mut self, cx: &mut Context<Self>) {
        if self.may_read_resource_usage() && self.resource_usage.request_refresh() {
            self.fetch_resource_usage(cx);
        }
    }

    fn fetch_resource_usage(&mut self, cx: &mut Context<Self>) {
        let Some(seq) = self
            .resource_usage
            .begin_fetch(self.snapshot.live_connections)
        else {
            return;
        };
        let client = self.store.client();
        let handle = self
            .rt
            .spawn(async move { client.get_resource_usage(v1::GetResourceUsageRequest {}).await });
        cx.spawn(async move |this, cx| {
            let outcome = match handle.await {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(ClientError::OwnerOnly(reason))) => {
                    tracing::warn!(
                        code = "resource_usage_owner_only",
                        %reason,
                        "resource usage read denied for device"
                    );
                    Err(FetchError::OwnerOnly)
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        code = "resource_usage_read_failed",
                        %error,
                        "resource usage read failed"
                    );
                    Err(FetchError::Other(error.to_string()))
                }
                Err(join) => {
                    tracing::warn!(
                        code = "resource_usage_read_failed",
                        %join,
                        "resource usage task failed"
                    );
                    Err(FetchError::Other(join.to_string()))
                }
            };
            this.update(cx, |session, cx| {
                let rerun = session.resource_usage.finish_fetch(
                    seq,
                    outcome,
                    session.snapshot.live_connections,
                );
                cx.notify();
                if rerun && session.may_read_resource_usage() {
                    session.fetch_resource_usage(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_resource_usage_for_test(
        &mut self,
        response: Option<v1::GetResourceUsageResponse>,
        stale_error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.resource_usage.set_for_test(response, stale_error);
        cx.notify();
    }
}
