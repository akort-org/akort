//! Fixed titles, folded titles, jumps, actions, and classifications per `ActivityKind`.

use akort_client::v1;

use crate::command_center::{Action, EventClass, Jump, Severity};

pub(super) fn kind_class(kind: v1::ActivityKind) -> EventClass {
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

pub(super) fn default_severity(kind: v1::ActivityKind) -> Severity {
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

pub(super) fn non_empty(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub(super) fn single_title(kind: v1::ActivityKind, row: &v1::ActivityEvent) -> String {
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
        // The subject names the provider an agent moved to; without one, only its account or model changed.
        K::RouteRollover => match (agent, subject, mission) {
            (Some(a), Some(to), _) => format!("{a} moved to {to}"),
            (Some(a), None, _) => format!("{a} rolled over"),
            (None, Some(to), Some(m)) => format!("Route moved to {to} in {m}"),
            (None, Some(to), None) => format!("Route moved to {to}"),
            (None, None, Some(m)) => format!("Route rolled over in {m}"),
            (None, None, None) => "Route rolled over".to_owned(),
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

pub(super) fn folded_title(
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

pub(super) fn schedule_task_id(row: &v1::ActivityEvent) -> Option<&str> {
    let raw = row.subject.as_ref().map(|r| r.id.as_str())?;
    let id = raw.split_once('#').map_or(raw, |(task_id, _)| task_id);
    non_empty(id)
}

pub(super) fn host_jump(
    kind: v1::ActivityKind,
    row: &v1::ActivityEvent,
    folded: bool,
) -> Option<Jump> {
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
                (m, Some(pr), false) => Some(Jump::Pr {
                    mission_id: m.unwrap_or_default().to_owned(),
                    pr_id: pr.to_owned(),
                }),
                (Some(m), _, _) => Some(Jump::Thread(m.to_owned())),
                _ => None,
            }
        }
        v1::ActivityKind::LeadsResumed => mission_id.map(|m| Jump::Thread(m.to_owned())),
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

pub(super) fn host_action(kind: v1::ActivityKind, row: &v1::ActivityEvent) -> Option<Action> {
    match kind {
        v1::ActivityKind::ScheduledRunFailed => {
            schedule_task_id(row).map(|id| Action::RunSchedule(id.to_owned()))
        }
        v1::ActivityKind::UpdateFailed => Some(Action::OpenUpdates),
        _ => None,
    }
}
