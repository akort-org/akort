//! The Recent section: journal rows and this device's failed actions.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, OnceLock};

use akort_client::{ActivityFeed, ActivityMarks, v1};
use parking_lot::Mutex;

use crate::command_center::ongoing::imports;
use crate::command_center::{EventClass, EventKey, Jump, ProjectLabel, RecentItem, Severity};
use crate::session::{DesktopSession, DeviceLogEntry, HistoryImportState};

#[cfg(test)]
mod tests;
mod text;

use text::{
    default_severity, folded_title, host_action, host_jump, kind_class, non_empty,
    schedule_task_id, single_title,
};

const FOLD_WINDOW_MS: i64 = 10 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RecentFilter {
    #[default]
    All,
    Failures,
    Finished,
    Routes,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct RecentQuery {
    pub filter: RecentFilter,
    /// Only journal rows of this project; the failures of this device belong to none.
    pub project: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecentView {
    pub items: Vec<RecentItem>,
    pub total_items: usize,
    pub hidden_unread_failures: usize,
    pub showing_since: Option<String>,
    pub load_failed: bool,
    pub load_failed_label: Option<&'static str>,
    pub refused_note: Option<String>,
}

/// Everything in the session that Recent is built from. Copying and comparing it allocates nothing.
#[derive(Debug, Clone)]
pub struct RecentInputs {
    activity: Arc<ActivityFeed>,
    marks: Arc<ActivityMarks>,
    log: Arc<Vec<DeviceLogEntry>>,
    projects: Arc<BTreeMap<String, v1::Project>>,
    gone_targets: Arc<HashSet<Jump>>,
    imports: HistoryImportState,
}

impl PartialEq for RecentInputs {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.activity, &other.activity)
            && Arc::ptr_eq(&self.marks, &other.marks)
            && Arc::ptr_eq(&self.log, &other.log)
            && Arc::ptr_eq(&self.projects, &other.projects)
            && Arc::ptr_eq(&self.gone_targets, &other.gone_targets)
            && self.imports.is_same(&other.imports)
    }
}

pub fn inputs(session: &DesktopSession) -> RecentInputs {
    RecentInputs {
        activity: Arc::clone(&session.snapshot.activity),
        marks: Arc::clone(&session.center.marks),
        log: Arc::clone(&session.center.log),
        projects: Arc::clone(&session.snapshot.projects),
        gone_targets: Arc::clone(&session.center.gone_targets),
        imports: session.history_import.clone(),
    }
}

/// Filtered, folded, newest-first recent items, truncated to `query.limit`.
pub fn items(session: &DesktopSession, query: &RecentQuery) -> Vec<RecentItem> {
    view(session, query).items
}

/// Full Recent projection including eviction footer, load failure state, and hidden unread count.
pub fn view(session: &DesktopSession, query: &RecentQuery) -> RecentView {
    let entries = collect_entries(session, query);
    let mut folded = fold_entries(entries);
    let total_items = folded.len();
    let hidden_unread_failures = match query.limit {
        Some(limit) if limit < folded.len() => folded.drain(limit..).map(|g| g.unread_count).sum(),
        _ => 0,
    };
    let mut items: Vec<_> = folded.into_iter().map(|g| g.item).collect();
    for item in &mut items {
        item.jump.take_if(|target| session.is_known_gone(target));
    }
    let feed = &session.snapshot.activity;
    RecentView {
        items,
        total_items,
        hidden_unread_failures,
        showing_since: showing_since(session),
        load_failed: feed.load_failed,
        load_failed_label: feed.load_failed.then_some("Events could not be loaded"),
        refused_note: refused_note(feed.refused),
    }
}

/// Every target a journal row can link to, alone or folded with its neighbours.
pub(crate) fn row_targets(session: &DesktopSession) -> HashSet<Jump> {
    let rows = session.snapshot.activity.rows.values();
    let kinds = rows.filter_map(|row| Some((v1::ActivityKind::try_from(row.kind?).ok()?, row)));
    kinds
        .flat_map(|(kind, row)| [host_jump(kind, row, false), host_jump(kind, row, true)])
        .flatten()
        .collect()
}

/// Unread failure count across the host journal and this device's log, without allocating.
pub(super) fn unread_failure_count(session: &DesktopSession) -> usize {
    unread_host_failures(session).count() + unread_device_failures(session).count()
}

/// The rows `unread_failure_count` counts.
pub(crate) fn unread_failure_keys(session: &DesktopSession) -> BTreeSet<EventKey> {
    let host = unread_host_failures(session).map(|id| EventKey::Host(id.clone()));
    let device = unread_device_failures(session).map(EventKey::Device);
    host.chain(device).collect()
}

fn unread_host_failures(session: &DesktopSession) -> impl Iterator<Item = &String> {
    let marks = &session.center.marks;
    let rows = session.snapshot.activity.rows.iter();
    rows.filter(|(id, row)| {
        row.severity == Some(v1::ActivitySeverity::Error as i32)
            && !marks.is_read(id)
            && !marks.is_dismissed(id)
    })
    .map(|(id, _)| id)
}

fn unread_device_failures(session: &DesktopSession) -> impl Iterator<Item = u64> {
    let unread = session.center.log.iter().filter(|entry| entry.unread);
    unread.map(|entry| entry.id)
}

#[derive(PartialEq, Eq)]
enum FoldKey {
    Mission(String, v1::ActivityKind),
    Schedule(Option<String>, String, v1::ActivityKind),
}

impl FoldKey {
    fn kind(&self) -> v1::ActivityKind {
        match *self {
            Self::Mission(_, kind) | Self::Schedule(_, _, kind) => kind,
        }
    }

    fn mission_id(&self) -> Option<&str> {
        match self {
            Self::Mission(id, _) => Some(id.as_str()),
            Self::Schedule(id, _, _) => id.as_deref(),
        }
    }
}

enum RawEntry {
    Host {
        id: String,
        sort_ms: i64,
        has_timestamp: bool,
        fold_key: Option<FoldKey>,
        mission_title: String,
        subject_title: String,
        unread: bool,
        item: RecentItem,
    },
    Device {
        id: u64,
        unread: bool,
        item: RecentItem,
    },
}

impl RawEntry {
    fn sort_ms(&self) -> i64 {
        match self {
            Self::Host { sort_ms, .. } => *sort_ms,
            Self::Device { item, .. } => item.at_ms,
        }
    }

    fn sort_cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .sort_ms()
            .cmp(&self.sort_ms())
            .then_with(|| match (self, other) {
                (Self::Device { id: a, .. }, Self::Device { id: b, .. }) => b.cmp(a),
                (Self::Host { id: a, .. }, Self::Host { id: b, .. }) => b.cmp(a),
                (Self::Device { .. }, Self::Host { .. }) => std::cmp::Ordering::Less,
                (Self::Host { .. }, Self::Device { .. }) => std::cmp::Ordering::Greater,
            })
    }
}

struct FoldedEntry {
    fold_key: Option<FoldKey>,
    has_timestamp: bool,
    mission_title: String,
    subject_title: String,
    unread_count: usize,
    item: RecentItem,
}

fn row_timestamp_ms(row: &v1::ActivityEvent) -> Option<i64> {
    row.occurred_at.as_ref().map(|ts| {
        ts.seconds
            .saturating_mul(1_000)
            .saturating_add(i64::from(ts.nanos / 1_000_000))
    })
}

fn warn_missing_timestamp_once(id: &str) {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(|| Mutex::new(HashSet::new())).lock();
    if seen.len() == 1024 {
        seen.clear();
    }
    if seen.insert(id.to_owned()) {
        tracing::warn!(row_id = id, "activity row is missing occurred_at");
    }
}

fn collect_entries(session: &DesktopSession, query: &RecentQuery) -> Vec<RawEntry> {
    let filter = query.filter;
    let project_filter = query.project.as_deref();
    let marks = &session.center.marks;
    let mut entries = Vec::new();
    // An undated row takes the latest time before it, so undated rows keep their cursor order
    // even if the host's clock went back.
    let first_ts = session
        .snapshot
        .activity
        .rows
        .values()
        .find_map(row_timestamp_ms)
        .unwrap_or(0);
    let mut last_ts = first_ts;

    for (id, row) in session.snapshot.activity.rows.iter() {
        let parsed_ts = row_timestamp_ms(row);
        if let Some(ms) = parsed_ts {
            last_ts = last_ts.max(ms);
        }
        if marks.is_dismissed(id) {
            continue;
        }
        if let Some(project_id) = project_filter
            && row.project_id.as_deref() != Some(project_id)
        {
            continue;
        }
        let Some(kind) = row.kind.and_then(|k| v1::ActivityKind::try_from(k).ok()) else {
            continue;
        };
        let class = kind_class(kind);
        if !filter_matches(filter, class) {
            continue;
        }
        let severity = row
            .severity
            .and_then(|s| v1::ActivitySeverity::try_from(s).ok())
            .map_or_else(|| default_severity(kind), map_severity);
        let unread = severity == Severity::Error && !marks.is_read(id);
        let times = row.count.max(1);
        let (at_ms, sort_ms, has_timestamp) = match parsed_ts {
            Some(ms) => (ms, ms, true),
            None => {
                warn_missing_timestamp_once(id);
                (0, last_ts, false)
            }
        };
        let title = if times > 1 {
            folded_title(kind, times, &row.mission_title, &row.subject_title)
        } else {
            single_title(kind, row)
        };
        let detail = (!row.detail.trim().is_empty()).then(|| row.detail.clone());
        let project = project_label(session, row);
        let jump = host_jump(kind, row, times > 1);
        let action = host_action(kind, row);
        let mission_id = row
            .mission_id
            .as_deref()
            .filter(|m| !m.is_empty())
            .map(str::to_owned);
        let fold_key = match kind {
            v1::ActivityKind::ScheduledRunStarted | v1::ActivityKind::ScheduledRunFailed => {
                schedule_task_id(row)
                    .map(|task_id| FoldKey::Schedule(mission_id, task_id.to_owned(), kind))
            }
            _ => mission_id.map(|m| FoldKey::Mission(m, kind)),
        };
        entries.push(RawEntry::Host {
            id: id.clone(),
            sort_ms,
            has_timestamp,
            fold_key,
            mission_title: row.mission_title.clone(),
            subject_title: row.subject_title.clone(),
            unread,
            item: RecentItem {
                keys: vec![EventKey::Host(id.clone())],
                at_ms,
                severity,
                class,
                title,
                detail,
                times,
                project,
                jump,
                action,
                unread,
            },
        });
    }

    if project_filter.is_none() && filter_matches(filter, EventClass::Failure) {
        for entry in session.center.log.iter() {
            entries.push(RawEntry::Device {
                id: entry.id,
                unread: entry.unread,
                item: RecentItem {
                    keys: vec![EventKey::Device(entry.id)],
                    at_ms: entry.at_ms,
                    severity: Severity::Error,
                    class: EventClass::Failure,
                    title: entry.title.clone(),
                    detail: entry.detail.clone(),
                    times: entry.times.max(1),
                    project: None,
                    jump: None,
                    action: imports::log_action(session, entry),
                    unread: entry.unread,
                },
            });
        }
    }

    entries.sort_by(RawEntry::sort_cmp);
    entries
}

fn fold_entries(entries: Vec<RawEntry>) -> Vec<FoldedEntry> {
    let mut out: Vec<FoldedEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            RawEntry::Device { unread, item, .. } => {
                out.push(FoldedEntry {
                    fold_key: None,
                    has_timestamp: true,
                    mission_title: String::new(),
                    subject_title: String::new(),
                    unread_count: usize::from(unread),
                    item,
                });
            }
            RawEntry::Host {
                has_timestamp,
                fold_key,
                mission_title,
                subject_title,
                unread,
                item,
                ..
            } => {
                let can_fold = has_timestamp
                    && fold_key.is_some()
                    && out.last().is_some_and(|prev| {
                        prev.has_timestamp
                            && prev.fold_key == fold_key
                            && prev.item.at_ms.saturating_sub(item.at_ms) <= FOLD_WINDOW_MS
                    });
                if can_fold && let Some(prev) = out.last_mut() {
                    prev.item.keys.extend(item.keys);
                    prev.item.times = prev.item.times.saturating_add(item.times);
                    prev.item.severity = max_severity(prev.item.severity, item.severity);
                    prev.item.unread |= unread;
                    prev.unread_count = prev.unread_count.saturating_add(usize::from(unread));
                    if prev.item.detail != item.detail {
                        prev.item.detail = None;
                    }
                    if let Some(ref fk) = prev.fold_key {
                        prev.item.title = folded_title(
                            fk.kind(),
                            prev.item.times,
                            &prev.mission_title,
                            &prev.subject_title,
                        );
                        if matches!(prev.item.jump, Some(Jump::Agent { .. } | Jump::Pr { .. }))
                            && let Some(mid) = fk.mission_id()
                        {
                            prev.item.jump = Some(Jump::Thread(mid.to_owned()));
                        }
                    }
                } else {
                    out.push(FoldedEntry {
                        fold_key,
                        has_timestamp,
                        mission_title,
                        subject_title,
                        unread_count: usize::from(unread),
                        item,
                    });
                }
            }
        }
    }
    out
}

fn filter_matches(filter: RecentFilter, class: EventClass) -> bool {
    match filter {
        RecentFilter::All => true,
        RecentFilter::Failures => class == EventClass::Failure,
        RecentFilter::Finished => class == EventClass::Finished,
        RecentFilter::Routes => class == EventClass::Route,
    }
}

fn map_severity(severity: v1::ActivitySeverity) -> Severity {
    match severity {
        v1::ActivitySeverity::Info => Severity::Info,
        v1::ActivitySeverity::Success => Severity::Success,
        v1::ActivitySeverity::Warning => Severity::Warning,
        v1::ActivitySeverity::Error => Severity::Error,
    }
}

fn max_severity(a: Severity, b: Severity) -> Severity {
    let rank = |s| match s {
        Severity::Info => 0u8,
        Severity::Success => 1,
        Severity::Warning => 2,
        Severity::Error => 3,
    };
    if rank(b) > rank(a) { b } else { a }
}

fn project_label(session: &DesktopSession, row: &v1::ActivityEvent) -> Option<ProjectLabel> {
    let id = row.project_id.as_deref().and_then(non_empty)?;
    let name = non_empty(&row.project_name)
        .or_else(|| {
            session
                .snapshot
                .projects
                .get(id)
                .and_then(|p| non_empty(&p.name))
        })
        .unwrap_or(id);
    Some(ProjectLabel {
        id: id.to_owned(),
        name: name.to_owned(),
    })
}

fn showing_since(session: &DesktopSession) -> Option<String> {
    let feed = &session.snapshot.activity;
    if feed.evicted_through == 0 {
        return None;
    }
    let oldest = feed
        .rows
        .values()
        .next()
        .and_then(|row| row.occurred_at.as_ref())
        .and_then(|ts| chrono::DateTime::from_timestamp(ts.seconds, ts.nanos.max(0) as u32));
    Some(match oldest {
        Some(dt) => format!(
            "Showing events since {} {}",
            dt.format("%-d"),
            dt.format("%b")
        ),
        None => "Showing recent events".to_owned(),
    })
}

fn refused_note(refused: u64) -> Option<String> {
    match refused {
        0 => None,
        1 => Some("1 event could not be read".to_owned()),
        n => Some(format!("{n} events could not be read")),
    }
}
