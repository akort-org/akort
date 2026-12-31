//! This device's log of failed actions.

use std::sync::Arc;

use gpui::Context;

use super::{CommandCenter, DesktopSession, DeviceLogEntry, Failure};

pub(super) const MAX_LOG_ENTRIES: usize = 200;

/// Where a failure went in the log.
pub(super) struct Logged {
    pub(super) id: u64,
    /// The id the same failure had until now; a repeat gets a new one, so that views report it as a new row.
    pub(super) replaced: Option<u64>,
}

impl CommandCenter {
    /// Puts `failure` on top; the same title, detail and manifest count up instead of adding a row.
    pub(super) fn log_failure(&mut self, failure: &Failure, at_ms: i64) -> Logged {
        self.next_log_id += 1;
        let id = self.next_log_id;
        let log = Arc::make_mut(&mut self.log);
        let earlier = log.iter().position(|entry| {
            entry.title == failure.title
                && entry.detail == failure.detail
                && entry.manifest_id == failure.manifest_id
        });
        let earlier = earlier.map(|at| log.remove(at));
        log.insert(
            0,
            DeviceLogEntry {
                id,
                at_ms,
                title: failure.title.clone(),
                detail: failure.detail.clone(),
                times: earlier.as_ref().map_or(1, |e| e.times.saturating_add(1)),
                manifest_id: failure.manifest_id.clone(),
                action: failure.action.clone(),
                unread: true,
            },
        );
        if log.len() > MAX_LOG_ENTRIES {
            tracing::info!(
                cap = MAX_LOG_ENTRIES,
                "the device log is full; its oldest entries are dropped"
            );
            log.truncate(MAX_LOG_ENTRIES);
        }
        Logged {
            id,
            replaced: earlier.map(|entry| entry.id),
        }
    }
}

impl DesktopSession {
    /// Removes what this device logged about `manifest_id`, with its toasts; returns whether there was any.
    pub fn remove_manifest_failures(&mut self, manifest_id: &str, cx: &mut Context<Self>) -> bool {
        self.remove_log_entries(
            |entry| entry.manifest_id.as_deref() == Some(manifest_id),
            cx,
        )
    }

    /// Returns whether an entry was removed.
    pub(super) fn remove_log_entries(
        &mut self,
        is_removed: impl Fn(&DeviceLogEntry) -> bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.center.log.iter().any(&is_removed) {
            return false;
        }
        let gone: Vec<u64> = Arc::make_mut(&mut self.center.log)
            .extract_if(.., |entry| is_removed(entry))
            .map(|entry| entry.id)
            .collect();
        for id in gone {
            self.drop_failure_toasts(id, cx);
        }
        cx.notify();
        true
    }
}
