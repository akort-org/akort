//! Session-owned Command Center state: drawer, page view, project filter, device log, marks and exposure.

use std::collections::BTreeSet;

use super::exposure::ExposureState;
use crate::command_center::{Action, EventKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CommandCenterView {
    #[default]
    Overview,
    NeedsYou,
    Ongoing,
    Recent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLogEntry {
    pub id: u64,
    pub at_ms: i64,
    pub title: String,
    pub detail: Option<String>,
    pub times: u32,
    pub manifest_id: Option<String>,
    pub action: Option<Action>,
    pub unread: bool,
}

/// Journal row ids. An id is never used twice, so a mark can never apply to another event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityMarks {
    pub read: BTreeSet<String>,
    pub dismissed: BTreeSet<String>,
}

/// Rows painted on screen in the last frame, used to settle read state and banner suppression.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExposedRows {
    pub requests: BTreeSet<String>,
    pub events: BTreeSet<EventKey>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandCenter {
    pub drawer_open: bool,
    pub view: CommandCenterView,
    pub project: Option<String>,
    pub log: Vec<DeviceLogEntry>,
    pub next_log_id: u64,
    pub marks: ActivityMarks,
    pub seen_recoveries: BTreeSet<String>,
    pub exposed: ExposedRows,
    pub exposure: ExposureState,
}
