//! The Recent section: journal rows and this device's failed actions.

use akort_client::v1;

use crate::command_center::{
    Action, EventClass, EventKey, Jump, ProjectLabel, RecentItem, Severity,
};
use crate::session::{DesktopSession, DeviceLogEntry};

#[cfg(test)]
mod tests;

const FOLD_WINDOW_MS: i64 = 10 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RecentFilter {
    #[default]
    All,
    Failures,
    Finished,
    Routes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RecentQuery {
    pub filter: RecentFilter,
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

/// Filtered, folded, newest-first recent items, truncated to `query.limit`.
pub fn items(session: &DesktopSession, query: &RecentQuery) -> Vec<RecentItem> {
    view(session, query).items
}

/// Full Recent projection including eviction footer, load failure state, and hidden unread count.
pub fn view(session: &DesktopSession, query: &RecentQuery) -> RecentView {
    let entries = collect_entries(session, query.filter);
    let mut folded = fold_entries(entries);
    let total_items = folded.len();
    let hidden_unread_failures = match query.limit {
        Some(limit) if limit < folded.len() => {
            let hidden = folded.drain(limit..).map(|g| g.unread_count).sum();
            hidden
        }
        _ => 0,
    };
    let items = folded.into_iter().map(|g| g.item).collect();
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

/// Unread failure count across the host journal and this device's log, without allocating.
pub(super) fn unread_failure_count(session: &DesktopSession) -> usize {
    let marks = &session.center.marks;
    let host = session
        .snapshot
        .activity
        .rows
        .iter()
        .filter(|(id, row)| {
            row.severity == Some(v1::ActivitySeverity::Error as i32)
                && !marks.read.contains(id.as_str())
                && !marks.dismissed.contains(id.as_str())
        })
        .count();
    let device = session.center.log.iter().filter(|e| e.unread).count();
    host.saturating_add(device)
}

enum RawEntry {
    Host {
        id: String,
        kind: v1::ActivityKind,
        mission_id: Option<String>,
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
    fn at_ms(&self) -> i64 {
        match self {
            Self::Host { item, .. } | Self::Device { item, .. } => item.at_ms,
        }
    }

    fn sort_cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .at_ms()
            .cmp(&self.at_ms())
            .then_with(|| match (self, other) {
                (Self::Device { id: a, .. }, Self::Device { id: b, .. }) => b.cmp(a),
                (Self::Host { id: a, .. }, Self::Host { id: b, .. }) => b.cmp(a),
                (Self::Device { .. }, Self::Host { .. }) => std::cmp::Ordering::Less,
                (Self::Host { .. }, Self::Device { .. }) => std::cmp::Ordering::Greater,
            })
    }
}

struct FoldedEntry {
    fold_key: Option<(String, v1::ActivityKind)>,
    mission_title: String,
    subject_title: String,
    unread_count: usize,
    item: RecentItem,
}

fn collect_entries(session: &DesktopSession, filter: RecentFilter) -> Vec<RawEntry> {
    let project_filter = session.center.project.as_deref();
    let marks = &session.center.marks;
    let mut entries = Vec::new();

    for (id, row) in session.snapshot.activity.rows.iter() {
        if marks.dismissed.contains(id.as_str()) {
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
        let unread = severity == Severity::Error && !marks.read.contains(id.as_str());
        let times = row.count.max(1);
        let at_ms = row.occurred_at.as_ref().map_or(0, |ts| {
            ts.seconds
                .saturating_mul(1_000)
                .saturating_add(i64::from(ts.nanos / 1_000_000))
        });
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
        entries.push(RawEntry::Host {
            id: id.clone(),
            kind,
            mission_id,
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
        for entry in &session.center.log {
            if !include_device_entry(session, entry) {
                continue;
            }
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
                    action: entry.action.clone(),
                    unread: entry.unread,
                },
            });
        }
    }

    entries.sort_by(RawEntry::sort_cmp);
    entries
}

// Lane 8a matches import failures against committed host rows here.
fn include_device_entry(_session: &DesktopSession, _entry: &DeviceLogEntry) -> bool {
    true
}

fn fold_entries(entries: Vec<RawEntry>) -> Vec<FoldedEntry> {
    let mut out: Vec<FoldedEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            RawEntry::Device { unread, item, .. } => {
                out.push(FoldedEntry {
                    fold_key: None,
                    mission_title: String::new(),
                    subject_title: String::new(),
                    unread_count: usize::from(unread),
                    item,
                });
            }
            RawEntry::Host {
                kind,
                mission_id,
                mission_title,
                subject_title,
                unread,
                item,
                ..
            } => {
                let fold_key = mission_id.map(|m| (m, kind));
                let can_fold = fold_key.is_some()
                    && out.last().is_some_and(|prev| {
                        prev.fold_key == fold_key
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
                    if let Some((ref mid, k)) = prev.fold_key {
                        prev.item.title = folded_title(
                            k,
                            prev.item.times,
                            &prev.mission_title,
                            &prev.subject_title,
                        );
                        if matches!(prev.item.jump, Some(Jump::Agent { .. } | Jump::Pr { .. })) {
                            prev.item.jump = Some(Jump::Thread(mid.clone()));
                        }
                    }
                } else {
                    out.push(FoldedEntry {
                        fold_key,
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

fn kind_class(kind: v1::ActivityKind) -> EventClass {
    match kind {
        v1::ActivityKind::AgentFailed
        | v1::ActivityKind::PrMergeFailed
        | v1::ActivityKind::AccountDisconnected
        | v1::ActivityKind::ScheduledRunFailed
        | v1::ActivityKind::UpdateRolledBack
        | v1::ActivityKind::UpdateFailed
        | v1::ActivityKind::EventsNotRecorded => EventClass::Failure,
        v1::ActivityKind::RouteRollover
        | v1::ActivityKind::RouteStopped
        | v1::ActivityKind::RouteFailback => EventClass::Route,
        v1::ActivityKind::PrMerged
        | v1::ActivityKind::LeadsResumed
        | v1::ActivityKind::ThreadFinished
        | v1::ActivityKind::WaveFinished
        | v1::ActivityKind::ScheduledRunStarted
        | v1::ActivityKind::ImportCommitted
        | v1::ActivityKind::UpdateInstalled => EventClass::Finished,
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

fn default_severity(kind: v1::ActivityKind) -> Severity {
    match kind {
        v1::ActivityKind::AgentFailed
        | v1::ActivityKind::PrMergeFailed
        | v1::ActivityKind::AccountDisconnected
        | v1::ActivityKind::ScheduledRunFailed
        | v1::ActivityKind::UpdateFailed => Severity::Error,
        v1::ActivityKind::RouteRollover
        | v1::ActivityKind::RouteStopped
        | v1::ActivityKind::UpdateRolledBack
        | v1::ActivityKind::EventsNotRecorded => Severity::Warning,
        v1::ActivityKind::RouteFailback | v1::ActivityKind::ScheduledRunStarted => Severity::Info,
        v1::ActivityKind::PrMerged
        | v1::ActivityKind::LeadsResumed
        | v1::ActivityKind::ThreadFinished
        | v1::ActivityKind::WaveFinished
        | v1::ActivityKind::ImportCommitted
        | v1::ActivityKind::UpdateInstalled => Severity::Success,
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

fn non_empty(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn single_title(kind: v1::ActivityKind, row: &v1::ActivityEvent) -> String {
    use v1::ActivityKind as K;
    let agent = non_empty(&row.agent_title);
    let mission = non_empty(&row.mission_title);
    let subject = non_empty(&row.subject_title);
    let with_subject = |fallback: &str, suffix: &str| {
        subject.map_or_else(|| fallback.to_owned(), |s| format!("{s} {suffix}"))
    };
    let with_update = |verb: &str| {
        subject.map_or_else(
            || format!("Update {verb}"),
            |s| format!("Update {s} {verb}"),
        )
    };
    match kind {
        K::AgentFailed => match (agent, mission) {
            (Some(a), Some(m)) => format!("{a} failed in {m}"),
            (Some(a), None) => format!("{a} failed"),
            (None, Some(m)) => format!("Agent failed in {m}"),
            (None, None) => "Agent failed".to_owned(),
        },
        K::RouteRollover => match (agent, mission) {
            (Some(a), _) => format!("{a} rolled over"),
            (None, Some(m)) => format!("Route rolled over in {m}"),
            (None, None) => "Route rolled over".to_owned(),
        },
        K::RouteStopped => match (agent, mission) {
            (Some(a), _) => format!("{a} route stopped"),
            (None, Some(m)) => format!("Route stopped in {m}"),
            (None, None) => "Route stopped".to_owned(),
        },
        K::RouteFailback => match (agent, mission) {
            (Some(a), _) => format!("{a} returned to primary route"),
            (None, Some(m)) => format!("Returned to primary route in {m}"),
            (None, None) => "Returned to primary route".to_owned(),
        },
        K::PrMerged => with_subject("Pull request merged", "merged"),
        K::PrMergeFailed => with_subject("Pull request merge failed", "merge failed"),
        K::LeadsResumed => "Paused leads resumed".to_owned(),
        K::AccountDisconnected => with_subject("Account disconnected", "disconnected"),
        K::ThreadFinished => {
            mission.map_or_else(|| "Thread finished".to_owned(), |m| format!("{m} finished"))
        }
        K::WaveFinished => mission.map_or_else(
            || "Wave finished".to_owned(),
            |m| format!("Wave finished in {m}"),
        ),
        K::ScheduledRunStarted => with_subject("Scheduled run started", "started"),
        K::ScheduledRunFailed => with_subject("Scheduled run could not start", "could not start"),
        K::ImportCommitted => with_subject("Import finished", "imported"),
        K::UpdateInstalled => with_update("installed"),
        K::UpdateRolledBack => with_update("rolled back"),
        K::UpdateFailed => with_update("failed"),
        K::EventsNotRecorded => "Some events could not be recorded".to_owned(),
    }
}

fn folded_title(
    kind: v1::ActivityKind,
    times: u32,
    mission_title: &str,
    subject_title: &str,
) -> String {
    use v1::ActivityKind as K;
    let mission = non_empty(mission_title);
    let subject = non_empty(subject_title);
    let in_mission = |phrase: &str| {
        mission.map_or_else(
            || format!("{times} {phrase}"),
            |m| format!("{times} {phrase} in {m}"),
        )
    };
    match kind {
        K::AgentFailed => in_mission("agents failed"),
        K::RouteRollover => in_mission("route rollovers"),
        K::RouteStopped => in_mission("routes stopped"),
        K::RouteFailback => in_mission("routes returned to primary"),
        K::PrMerged => in_mission("pull requests merged"),
        K::PrMergeFailed => in_mission("pull request merges failed"),
        K::LeadsResumed => format!("{times} recovery batches resumed"),
        K::AccountDisconnected => format!("{times} accounts disconnected"),
        K::ThreadFinished => mission.map_or_else(
            || format!("{times} threads finished"),
            |m| format!("{m} finished {times} turns"),
        ),
        K::WaveFinished => in_mission("waves finished"),
        K::ScheduledRunStarted => subject.map_or_else(
            || format!("{times} scheduled runs started"),
            |s| format!("{s} started {times} times"),
        ),
        K::ScheduledRunFailed => subject.map_or_else(
            || format!("{times} scheduled runs failed"),
            |s| format!("{s} failed {times} times"),
        ),
        K::ImportCommitted => format!("{times} imports finished"),
        K::UpdateInstalled => format!("{times} updates installed"),
        K::UpdateRolledBack => format!("{times} updates rolled back"),
        K::UpdateFailed => format!("{times} updates failed"),
        K::EventsNotRecorded => "Some events could not be recorded".to_owned(),
    }
}

fn schedule_task_id(row: &v1::ActivityEvent) -> Option<&str> {
    let raw = row.subject.as_ref().map(|r| r.id.as_str())?;
    let id = raw.split_once('#').map_or(raw, |(task_id, _)| task_id);
    non_empty(id)
}

fn host_jump(kind: v1::ActivityKind, row: &v1::ActivityEvent, folded: bool) -> Option<Jump> {
    let mission_id = row.mission_id.as_deref().and_then(non_empty);
    let agent_id = row.agent_id.as_deref().and_then(non_empty);
    let subject_id = row.subject.as_ref().and_then(|r| non_empty(&r.id));
    match kind {
        v1::ActivityKind::AgentFailed
        | v1::ActivityKind::RouteRollover
        | v1::ActivityKind::RouteStopped
        | v1::ActivityKind::RouteFailback => match (mission_id, agent_id, folded) {
            (Some(m), Some(a), false) => Some(Jump::Agent {
                mission_id: m.to_owned(),
                agent_id: a.to_owned(),
            }),
            (Some(m), _, _) => Some(Jump::Thread(m.to_owned())),
            _ => None,
        },
        v1::ActivityKind::PrMerged | v1::ActivityKind::PrMergeFailed => {
            match (mission_id, subject_id, folded) {
                (Some(m), Some(pr), false) => Some(Jump::Pr {
                    mission_id: m.to_owned(),
                    pr_id: pr.to_owned(),
                }),
                (Some(m), _, _) => Some(Jump::Thread(m.to_owned())),
                _ => None,
            }
        }
        v1::ActivityKind::LeadsResumed => subject_id.map(|id| Jump::Recovery(id.to_owned())),
        v1::ActivityKind::AccountDisconnected => Some(Jump::Accounts),
        v1::ActivityKind::ThreadFinished | v1::ActivityKind::WaveFinished => {
            mission_id.map(|m| Jump::Thread(m.to_owned()))
        }
        v1::ActivityKind::ScheduledRunStarted | v1::ActivityKind::ScheduledRunFailed => {
            schedule_task_id(row)
                .map(|id| Jump::Schedule(id.to_owned()))
                .or_else(|| mission_id.map(|m| Jump::Thread(m.to_owned())))
        }
        v1::ActivityKind::ImportCommitted => Some(Jump::Imports),
        v1::ActivityKind::UpdateInstalled
        | v1::ActivityKind::UpdateRolledBack
        | v1::ActivityKind::UpdateFailed => Some(Jump::Updates),
        v1::ActivityKind::EventsNotRecorded => None,
    }
}

fn host_action(kind: v1::ActivityKind, row: &v1::ActivityEvent) -> Option<Action> {
    match kind {
        v1::ActivityKind::ScheduledRunFailed => {
            schedule_task_id(row).map(|id| Action::RunSchedule(id.to_owned()))
        }
        v1::ActivityKind::UpdateFailed => Some(Action::OpenUpdates),
        _ => None,
    }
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
