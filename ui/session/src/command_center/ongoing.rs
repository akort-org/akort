//! The Ongoing section: background jobs and working threads.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use akort_client::v1;
use gpui::SharedString;
use parking_lot::Mutex;

use crate::command_center::{Action, Headline, Jump, OngoingItem, OngoingKey, Progress};
use crate::session::DesktopSession;

#[cfg(test)]
mod tests;

/// Active background jobs followed by working and queued threads; with `project`, only its threads.
pub fn items(session: &DesktopSession, project: Option<&str>) -> Vec<OngoingItem> {
    let mut out = match project {
        None => jobs(session),
        Some(_) => Vec::new(),
    };
    push_thread_items(session, project, &mut out);
    out
}

/// Active background jobs alone: imports, then the update.
pub fn jobs(session: &DesktopSession) -> Vec<OngoingItem> {
    let mut out = Vec::new();
    push_import_items(session, &mut out);
    out.extend(update_item(session));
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
        label: SharedString::new_static(label),
        animating: true,
    })
}

pub(super) fn running_thread_count(session: &DesktopSession) -> usize {
    session
        .snapshot
        .missions
        .iter()
        .filter(|(id, mission)| !mission.archived && mission_is_running(id, mission))
        .count()
}

enum ThreadPause {
    Known(v1::PausePhase),
    Unknown,
}

fn mission_pause_phase(mission_id: &str, mission: &v1::Mission) -> ThreadPause {
    match mission.pause_phase {
        None => ThreadPause::Known(v1::PausePhase::Live),
        Some(raw) => match v1::PausePhase::try_from(raw) {
            Ok(phase) => ThreadPause::Known(phase),
            Err(_) => {
                warn_unknown_pause_phase_once(mission_id, raw);
                ThreadPause::Unknown
            }
        },
    }
}

fn warn_unknown_pause_phase_once(mission_id: &str, raw: i32) {
    static SEEN: OnceLock<Mutex<HashSet<(String, i32)>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(|| Mutex::new(HashSet::new())).lock();
    if seen.len() == 1024 {
        seen.clear();
    }
    if seen.insert((mission_id.to_owned(), raw)) {
        tracing::warn!(
            mission_id,
            raw_phase = raw,
            "mission has unknown pause_phase"
        );
    }
}

fn mission_is_running(mission_id: &str, mission: &v1::Mission) -> bool {
    let counts = mission.counts.unwrap_or_default();
    match mission_pause_phase(mission_id, mission) {
        ThreadPause::Known(v1::PausePhase::Live) | ThreadPause::Unknown => {
            counts.running > 0 || counts.queued > 0
        }
        ThreadPause::Known(v1::PausePhase::PausePending | v1::PausePhase::Resuming) => true,
        ThreadPause::Known(v1::PausePhase::Paused) => false,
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
    let waves = waiting_waves_by_mission(session);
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
        let Some((is_paused, item)) = thread_item(id, mission, waves.get(id.as_str()).copied())
        else {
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
    mission_id: &str,
    mission: &v1::Mission,
    wave_progress: Option<(u64, u64)>,
) -> Option<(bool, OngoingItem)> {
    let counts = mission.counts.unwrap_or_default();
    let phase = mission_pause_phase(mission_id, mission);
    let mut detail = match phase {
        ThreadPause::Known(v1::PausePhase::Live) if counts.running > 0 => {
            live_running_summary(&counts)
        }
        ThreadPause::Known(v1::PausePhase::Live) if counts.queued > 0 => {
            let mut text = format!("{} queued", counts.queued);
            append_attention_counts(&mut text, &counts);
            text
        }
        ThreadPause::Known(v1::PausePhase::Live) => return None,
        ThreadPause::Known(v1::PausePhase::PausePending) => {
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
        ThreadPause::Known(v1::PausePhase::Paused) if counts.queued > 0 => {
            let mut text = format!("Paused, {} queued", counts.queued);
            append_attention_counts(&mut text, &counts);
            text
        }
        ThreadPause::Known(v1::PausePhase::Paused) => return None,
        ThreadPause::Known(v1::PausePhase::Resuming) => {
            let mut text = "Resuming".to_owned();
            append_attention_counts(&mut text, &counts);
            text
        }
        ThreadPause::Unknown => {
            let mut text = if counts.running > 0 {
                live_running_summary(&counts)
            } else if counts.queued > 0 {
                let mut t = format!("{} queued", counts.queued);
                append_attention_counts(&mut t, &counts);
                t
            } else {
                let mut t = "Status unknown".to_owned();
                append_attention_counts(&mut t, &counts);
                t
            };
            if text.is_empty() {
                text = "Status unknown".to_owned();
            }
            text
        }
    };
    if let Some((done, total)) = wave_progress {
        detail.push_str(&format!(", wave {done} of {total} done"));
    }
    let id = mission_id.to_owned();
    let (is_paused, progress, actions) = match phase {
        ThreadPause::Known(v1::PausePhase::Live) => (
            false,
            Progress::Busy,
            vec![Action::Pause(id.clone()), Action::Stop(id.clone())],
        ),
        ThreadPause::Known(v1::PausePhase::PausePending) => (
            false,
            Progress::Busy,
            vec![Action::Resume(id.clone()), Action::Stop(id.clone())],
        ),
        ThreadPause::Known(v1::PausePhase::Paused) => (
            true,
            Progress::Idle,
            vec![Action::Resume(id.clone()), Action::Stop(id.clone())],
        ),
        ThreadPause::Known(v1::PausePhase::Resuming) => {
            (false, Progress::Busy, vec![Action::Stop(id.clone())])
        }
        ThreadPause::Unknown => (
            false,
            if counts.running > 0 || counts.queued > 0 {
                Progress::Busy
            } else {
                Progress::Idle
            },
            Vec::new(),
        ),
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

/// Resolves each waiting wave (unsealed or sealed before its barrier wakes) to its thread once.
fn waiting_waves_by_mission(session: &DesktopSession) -> HashMap<String, (u64, u64)> {
    let roots: HashMap<&str, &str> = session
        .snapshot
        .missions
        .iter()
        .filter(|(_, m)| !m.root_id.is_empty())
        .map(|(id, m)| (m.root_id.as_str(), id.as_str()))
        .collect();
    let mut best: HashMap<String, (u64, &str, u64, u64)> = HashMap::new();
    for (wave_id, wave) in session.snapshot.waves.iter() {
        if wave.wake_receipt.is_some() || wave.required_count == 0 {
            continue;
        }
        let mission_id = roots
            .get(wave.parent_id.as_str())
            .map(|id| (*id).to_owned())
            .or_else(|| session.snapshot.agent_mission(&wave.parent_id));
        let Some(mission_id) = mission_id else {
            continue;
        };
        let key = (wave.generation, wave_id.as_str());
        let replace = best
            .get(&mission_id)
            .is_none_or(|&(generation, id, _, _)| key > (generation, id));
        if replace {
            best.insert(
                mission_id,
                (
                    wave.generation,
                    wave_id.as_str(),
                    wave.finished_count,
                    wave.required_count,
                ),
            );
        }
    }
    best.into_iter()
        .map(|(mission_id, (_, _, done, total))| (mission_id, (done, total)))
        .collect()
}
