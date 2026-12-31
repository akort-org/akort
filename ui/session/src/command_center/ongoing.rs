//! The Ongoing section: background jobs and working threads.

use akort_client::v1;

use crate::command_center::{Action, Headline, Jump, OngoingItem, OngoingKey, Progress};
use crate::session::DesktopSession;

#[cfg(test)]
mod tests;

/// Active background jobs followed by working and queued threads.
pub fn items(session: &DesktopSession) -> Vec<OngoingItem> {
    let mut out = Vec::new();
    let project = session.center.project.as_deref();
    if project.is_none() {
        push_import_items(session, &mut out);
        if let Some(update) = update_item(session) {
            out.push(update);
        }
    }
    push_thread_items(session, project, &mut out);
    out
}

// Lane 8a replaces this stub with `ongoing/imports.rs`.
fn push_import_items(_session: &DesktopSession, _out: &mut Vec<OngoingItem>) {}

// Lane 8a replaces this stub with `ongoing/imports.rs`.
pub(super) fn running_import_count(_session: &DesktopSession) -> usize {
    0
}

// Lane 8a replaces this stub with `ongoing/imports.rs`.
pub(super) fn active_import_headline(_session: &DesktopSession) -> Option<Headline> {
    None
}

pub(super) fn running_update_count(session: &DesktopSession) -> usize {
    match session.update_phase() {
        Some(v1::UpdatePhase::Staging | v1::UpdatePhase::Draining | v1::UpdatePhase::Applying) => 1,
        Some(
            v1::UpdatePhase::Idle
            | v1::UpdatePhase::Checking
            | v1::UpdatePhase::Available
            | v1::UpdatePhase::Staged
            | v1::UpdatePhase::RolledBack
            | v1::UpdatePhase::Failed,
        )
        | None => 0,
    }
}

pub(super) fn active_update_headline(session: &DesktopSession) -> Option<Headline> {
    let label = match session.update_phase()? {
        v1::UpdatePhase::Staging => "Downloading update",
        v1::UpdatePhase::Draining => "Preparing update",
        v1::UpdatePhase::Applying => "Installing update",
        v1::UpdatePhase::Idle
        | v1::UpdatePhase::Checking
        | v1::UpdatePhase::Available
        | v1::UpdatePhase::Staged
        | v1::UpdatePhase::RolledBack
        | v1::UpdatePhase::Failed => return None,
    };
    Some(Headline {
        label: label.to_owned(),
        animating: true,
    })
}

pub(super) fn running_thread_count(session: &DesktopSession) -> usize {
    session
        .snapshot
        .missions
        .values()
        .filter(|mission| !mission.archived && mission_is_running(mission))
        .count()
}

fn mission_pause_phase(mission: &v1::Mission) -> v1::PausePhase {
    mission
        .pause_phase
        .and_then(|phase| v1::PausePhase::try_from(phase).ok())
        .unwrap_or(v1::PausePhase::Live)
}

fn mission_is_running(mission: &v1::Mission) -> bool {
    let counts = mission.counts.unwrap_or_default();
    match mission_pause_phase(mission) {
        v1::PausePhase::Live => counts.running > 0 || counts.queued > 0,
        v1::PausePhase::PausePending | v1::PausePhase::Resuming => true,
        v1::PausePhase::Paused => false,
    }
}

fn update_version<'a>(
    primary: Option<&'a v1::UpdateCandidate>,
    fallback: Option<&'a v1::UpdateCandidate>,
) -> Option<&'a str> {
    primary
        .or(fallback)
        .map(|c| c.version.trim())
        .filter(|v| !v.is_empty())
}

fn update_item(session: &DesktopSession) -> Option<OngoingItem> {
    let status = session.update_status()?;
    let phase = session.update_phase()?;
    let (title, detail, progress, actions) = match phase {
        v1::UpdatePhase::Idle
        | v1::UpdatePhase::Checking
        | v1::UpdatePhase::RolledBack
        | v1::UpdatePhase::Failed => return None,
        v1::UpdatePhase::Available => {
            let ver = update_version(status.available.as_ref(), None);
            let title = ver.map_or_else(
                || "Update available".to_owned(),
                |v| format!("Update {v} available"),
            );
            let action = ver.map_or(Action::OpenUpdates, |v| Action::StageUpdate(v.to_owned()));
            (title, None, Progress::Idle, vec![action])
        }
        v1::UpdatePhase::Staging => {
            let ver = update_version(status.available.as_ref(), status.staged.as_ref());
            let title = ver.map_or_else(
                || "Downloading update".to_owned(),
                |v| format!("Downloading update {v}"),
            );
            let progress = status
                .progress
                .as_ref()
                .filter(|p| p.total_bytes > 0)
                .map_or(Progress::Busy, |p| Progress::Counted {
                    done: p.downloaded_bytes.min(p.total_bytes),
                    total: p.total_bytes,
                });
            (title, None, progress, vec![Action::CancelUpdate])
        }
        v1::UpdatePhase::Staged => {
            let ver = update_version(status.staged.as_ref(), status.available.as_ref());
            let title = ver.map_or_else(
                || "Update ready to install".to_owned(),
                |v| format!("Update {v} ready to install"),
            );
            (title, None, Progress::Idle, vec![Action::OpenUpdates])
        }
        v1::UpdatePhase::Draining => {
            let ver = update_version(status.staged.as_ref(), status.available.as_ref());
            let title = ver.map_or_else(
                || "Preparing update".to_owned(),
                |v| format!("Preparing update {v}"),
            );
            (
                title,
                Some("Waiting for active turns to finish".to_owned()),
                Progress::Busy,
                vec![Action::CancelUpdate],
            )
        }
        v1::UpdatePhase::Applying => {
            let ver = update_version(status.staged.as_ref(), status.available.as_ref());
            let title = ver.map_or_else(
                || "Installing update".to_owned(),
                |v| format!("Installing update {v}"),
            );
            (title, None, Progress::Busy, Vec::new())
        }
    };
    Some(OngoingItem {
        key: OngoingKey::Update,
        title,
        detail,
        progress,
        needs_you: false,
        actions,
        jump: Jump::Updates,
    })
}

fn push_thread_items(
    session: &DesktopSession,
    project_filter: Option<&str>,
    out: &mut Vec<OngoingItem>,
) {
    let mut paused = Vec::new();
    for (id, mission) in session.snapshot.missions.iter() {
        if mission.archived {
            continue;
        }
        if let Some(project_id) = project_filter
            && mission.project_id != project_id
        {
            continue;
        }
        let Some((is_paused, item)) = thread_item(session, id, mission) else {
            continue;
        };
        if is_paused {
            paused.push(item);
        } else {
            out.push(item);
        }
    }
    out.extend(paused);
}

fn thread_item(
    session: &DesktopSession,
    mission_id: &str,
    mission: &v1::Mission,
) -> Option<(bool, OngoingItem)> {
    let counts = mission.counts.unwrap_or_default();
    let phase = mission_pause_phase(mission);
    let mut detail = match phase {
        v1::PausePhase::Live if counts.running > 0 => live_running_summary(&counts),
        v1::PausePhase::Live if counts.queued > 0 => {
            let mut text = format!("{} queued", counts.queued);
            append_attention_counts(&mut text, &counts);
            text
        }
        v1::PausePhase::Live => return None,
        v1::PausePhase::PausePending => {
            let mut text = if counts.running == 1 {
                "Pausing, 1 agent finishes its turn".to_owned()
            } else if counts.running > 1 {
                format!("Pausing, {} agents finish their turn", counts.running)
            } else if counts.queued > 0 {
                format!("Pausing, {} queued", counts.queued)
            } else {
                "Pausing".to_owned()
            };
            append_attention_counts(&mut text, &counts);
            text
        }
        v1::PausePhase::Paused if counts.queued > 0 => {
            let mut text = format!("Paused, {} queued", counts.queued);
            append_attention_counts(&mut text, &counts);
            text
        }
        v1::PausePhase::Paused => return None,
        v1::PausePhase::Resuming => {
            let mut text = "Resuming".to_owned();
            append_attention_counts(&mut text, &counts);
            text
        }
    };
    if let Some((done, total)) = open_wave_progress(session, mission_id, mission) {
        detail.push_str(&format!(", wave {done} of {total} done"));
    }
    let id = mission_id.to_owned();
    let (is_paused, progress, actions) = match phase {
        v1::PausePhase::Live => (
            false,
            Progress::Busy,
            vec![Action::Pause(id.clone()), Action::Stop(id.clone())],
        ),
        v1::PausePhase::PausePending => (
            false,
            Progress::Busy,
            vec![Action::Resume(id.clone()), Action::Stop(id.clone())],
        ),
        v1::PausePhase::Paused => (
            true,
            Progress::Idle,
            vec![Action::Resume(id.clone()), Action::Stop(id.clone())],
        ),
        v1::PausePhase::Resuming => (false, Progress::Busy, vec![Action::Stop(id.clone())]),
    };
    let title = if mission.title.trim().is_empty() {
        "Untitled thread".to_owned()
    } else {
        mission.title.clone()
    };
    Some((
        is_paused,
        OngoingItem {
            key: OngoingKey::Thread(id.clone()),
            title,
            detail: Some(detail),
            progress,
            needs_you: counts.needs_you > 0,
            actions,
            jump: Jump::Thread(id),
        },
    ))
}

fn live_running_summary(c: &v1::AgentCounts) -> String {
    let parts = [
        (c.running, "working"),
        (c.waiting, "waiting"),
        (c.queued, "queued"),
        (c.failed, "failed"),
        (c.needs_you, "waiting for you"),
    ];
    let mut out = String::new();
    for (n, verb) in parts {
        if n == 0 {
            continue;
        }
        if out.is_empty() {
            let noun = if n == 1 { "agent" } else { "agents" };
            out.push_str(&format!("{n} {noun} {verb}"));
        } else {
            out.push_str(&format!(", {n} {verb}"));
        }
    }
    out
}

fn append_attention_counts(out: &mut String, c: &v1::AgentCounts) {
    if c.needs_you > 0 {
        out.push_str(&format!(", {} waiting for you", c.needs_you));
    }
    if c.failed > 0 {
        out.push_str(&format!(", {} failed", c.failed));
    }
}

fn open_wave_progress(
    session: &DesktopSession,
    mission_id: &str,
    mission: &v1::Mission,
) -> Option<(u64, u64)> {
    session
        .snapshot
        .waves
        .values()
        .filter(|wave| !wave.sealed && wave.required_count > 0)
        .filter(|wave| {
            (!mission.root_id.is_empty() && wave.parent_id == mission.root_id)
                || session.snapshot.agent_mission(&wave.parent_id).as_deref() == Some(mission_id)
        })
        .max_by(|a, b| {
            let aid = a.r#ref.as_ref().map_or("", |r| r.id.as_str());
            let bid = b.r#ref.as_ref().map_or("", |r| r.id.as_str());
            a.generation.cmp(&b.generation).then_with(|| aid.cmp(bid))
        })
        .map(|wave| (wave.finished_count, wave.required_count))
}
