//! Pure Command Center projection types shared by trigger, drawer, page, and session.

use gpui::SharedString;

mod needs;
pub mod ongoing;
pub mod pulse;
pub mod recent;
mod scope;

pub use needs::{
    NeedsView, OVERVIEW_NEEDS, RequestPrimaryAction, items as needs_items, primary_resolve_action,
    recommended_decision_option, safe_primary_action,
};
pub use pulse::{PulseCache, pulse, pulse_cached};
pub use recent::{RecentFilter, RecentQuery, RecentView};
pub use scope::{
    InboxFilter, NeedsScope, RequestPlace, Reveal, TAB_SCOPE, TabScope, needs_count,
    page_needs_count, request_matches_approvals_filter, sidebar_needs_count, tab_needs_count,
    trigger_needs_count,
};

pub const SECTION_ORDER: [Section; 3] = [Section::NeedsYou, Section::Ongoing, Section::Recent];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Section {
    NeedsYou,
    Ongoing,
    Recent,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NeedsKey {
    Request(String),
    Recovery(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OngoingKey {
    Import(String),
    Update,
    Thread(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OngoingItem {
    pub key: OngoingKey,
    pub title: String,
    pub detail: Option<String>,
    pub progress: Progress,
    /// Someone in this thread waits for the owner: its dot is amber.
    pub needs_you: bool,
    pub actions: Vec<Action>,
    pub jump: Jump,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Progress {
    Idle,
    Busy,
    Counted { done: u64, total: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventKey {
    Host(String),
    Device(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventClass {
    Finished,
    Failure,
    Route,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectLabel {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Jump {
    Thread(String),
    Agent {
        mission_id: String,
        agent_id: String,
    },
    Pr {
        mission_id: String,
        pr_id: String,
    },
    Schedule(String),
    Request(String),
    Recovery(String),
    Imports,
    Updates,
    Accounts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentItem {
    pub keys: Vec<EventKey>,
    pub at_ms: i64,
    pub severity: Severity,
    pub class: EventClass,
    pub title: String,
    pub detail: Option<String>,
    pub times: u32,
    pub project: Option<ProjectLabel>,
    pub jump: Option<Jump>,
    pub action: Option<Action>,
    pub unread: bool,
}

/// One import of a manifest; a later one with another selection has another `instance`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImportKey {
    pub manifest_id: String,
    pub instance: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Action {
    CancelImport(String),
    RetryImport(ImportKey),
    StageUpdate(String),
    CancelUpdate,
    OpenUpdates,
    Pause(String),
    Resume(String),
    Stop(String),
    ResumeRecovery(String),
    RunSchedule(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headline {
    pub label: SharedString,
    pub animating: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pulse {
    pub needs: usize,
    pub unread_failures: usize,
    pub running: usize,
    pub job: Option<Headline>,
}
