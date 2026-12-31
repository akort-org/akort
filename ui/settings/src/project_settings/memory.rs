//! The Memory section of a project page: limit inputs, live host state, and GB/MiB conversion.

use gpui::{Context, Div, InteractiveElement, IntoElement, ParentElement, Styled, px};

use super::inputs::{InputSlot, field};
use super::patch::plain_error;
use super::{ProjectSettingsDraft, setting};
use crate::v1;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::form::{col, notice, row, rows_card, section};
use akort_ui_kit::theme;
use akort_ui_session::command_center::ongoing::format_bytes_limit_gb;
use akort_ui_session::session::DesktopSession;

#[cfg(test)]
mod tests;

const NOTE_LOWERING: &str =
    "Lowering a limit while agents work can end a command that is growing at that moment.";
const NOTE_UNLIMITED: &str =
    "Projects without a limit share the remaining memory and are not protected from each other.";
const NOTE_STALE: &str = "Couldn't refresh memory status; showing the last reading.";
const NOTE_READ_FAILED: &str = "Couldn't read memory status from the host.";
const NOTE_READONLY: &str = "Only the owner on this machine can change memory limits.";

/// Parses GB with at most one decimal place into MiB; empty string means `0` (no limit).
pub fn parse_limit_gb(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let mut parts = trimmed.split('.');
    let whole_str = parts.next().unwrap_or_default();
    let frac_str = parts.next();
    if parts.next().is_some() {
        return Err("Enter a number of GB, like 26 or 26.5.".to_owned());
    }
    if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Enter a number of GB, like 26 or 26.5.".to_owned());
    }
    let tenths: u64 = match frac_str {
        None => 0,
        Some(f) if f.len() == 1 && f.as_bytes()[0].is_ascii_digit() => {
            u64::from(f.as_bytes()[0] - b'0')
        }
        Some(_) => return Err("Use at most one decimal place, like 26 or 26.5.".to_owned()),
    };
    let whole: u64 = whole_str
        .parse()
        .map_err(|_| "This memory value is too large.".to_owned())?;
    let total_tenths = whole
        .checked_mul(10)
        .and_then(|v| v.checked_add(tenths))
        .ok_or_else(|| "This memory value is too large.".to_owned())?;
    if total_tenths == 0 {
        return Err("Enter at least 1 GB, or leave it empty for no limit.".to_owned());
    }
    let mib = total_tenths
        .checked_mul(1024)
        .and_then(|v| v.checked_add(5))
        .map(|v| v / 10)
        .ok_or_else(|| "This memory value is too large.".to_owned())?;
    u32::try_from(mib).map_err(|_| "This memory value is too large.".to_owned())
}

/// Formats stored MiB as GB with at most one decimal place; `0` formats as empty.
pub fn format_mib_as_gb(mib: u32) -> String {
    if mib == 0 {
        return String::new();
    }
    let tenths = (u64::from(mib) * 10 + 512) / 1024;
    if tenths % 10 == 0 {
        format!("{}", tenths / 10)
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

/// Inline problem for the "Memory limit" field, if any.
pub fn memory_max_problem(raw: &str) -> Option<String> {
    match parse_limit_gb(raw) {
        Ok(0) => None,
        Ok(mib) => akort_proto::validate_memory_limits(mib, 0)
            .err()
            .map(|error| plain_error(&error)),
        Err(message) => Some(message),
    }
}

/// Inline problem for the "Slow down at" field, if any.
pub fn memory_high_problem(raw_max: &str, raw_high: &str) -> Option<String> {
    if raw_max.trim().is_empty() || raw_high.trim().is_empty() {
        return None;
    }
    let high_mib = match parse_limit_gb(raw_high) {
        Ok(mib) => mib,
        Err(message) => return Some(message),
    };
    let Ok(max_mib) = parse_limit_gb(raw_max) else {
        return None;
    };
    if max_mib == 0 {
        return None;
    }
    akort_proto::validate_memory_limits(max_mib, high_mib)
        .err()
        .map(|error| plain_error(&error))
}

/// Human-readable status line for a project's live limit state from `GetResourceUsage`.
pub fn memory_state_text(
    row: Option<&v1::ProjectMemory>,
    stored_max_mib: u32,
) -> Option<(Tone, String)> {
    let row = row?;
    let raw_state = row.state?;
    let state = match v1::LimitState::try_from(raw_state) {
        Ok(state) => state,
        Err(_) => {
            tracing::warn!(
                code = "unknown_limit_state",
                project_id = %row.project_id,
                raw_state,
                "resource usage row has unknown limit state"
            );
            return None;
        }
    };
    let limit_gb = row
        .max_bytes
        .filter(|&b| b > 0)
        .map(format_bytes_limit_gb)
        .or_else(|| (stored_max_mib > 0).then(|| format_mib_as_gb(stored_max_mib)));

    match state {
        v1::LimitState::None => None,
        v1::LimitState::Applied => {
            let gb = limit_gb?;
            Some((Tone::Positive, format!("Limited to {gb} GB.")))
        }
        v1::LimitState::Capped => {
            let gb = limit_gb?;
            Some((
                Tone::Warn,
                format!(
                    "Limited to {gb} GB. Protected from other projects once its running agents have stopped."
                ),
            ))
        }
        v1::LimitState::WaitingForAgents => {
            let text = if stored_max_mib == 0 {
                "Removing the limit once its running agents have stopped.".to_owned()
            } else {
                "Waiting for running agents to stop before applying the new limit.".to_owned()
            };
            Some((Tone::Warn, text))
        }
        v1::LimitState::WaitingForMemory => Some((
            Tone::Warn,
            "Waiting for memory use to drop before lowering the limit.".to_owned(),
        )),
        v1::LimitState::Failed => {
            let detail = row.detail.trim();
            let text = if detail.is_empty() {
                "Memory limit could not be applied.".to_owned()
            } else {
                format!("Memory limit could not be applied: {detail}")
            };
            Some((Tone::Danger, text))
        }
    }
}

pub(super) fn unavailable_reason(session: &DesktopSession) -> Option<&str> {
    session
        .resource_usage()
        .response
        .as_ref()?
        .unavailable_reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
}

pub(super) fn is_slot_disabled(
    session: &DesktopSession,
    draft: &ProjectSettingsDraft,
    slot: InputSlot,
) -> bool {
    if draft.saving || session.update_status_unavailable() || unavailable_reason(session).is_some()
    {
        return true;
    }
    slot == InputSlot::MemoryHigh && draft.memory_max.trim().is_empty()
}

pub(super) fn shown_memory_problem(draft: &ProjectSettingsDraft) -> Option<String> {
    if draft.memory_max_dirty
        && let Some(problem) = memory_max_problem(&draft.memory_max)
    {
        return Some(problem);
    }
    if (draft.memory_high_dirty || draft.memory_max_dirty)
        && let Some(problem) = memory_high_problem(&draft.memory_max, &draft.memory_high)
    {
        return Some(problem);
    }
    None
}

fn gb_field(
    slot: InputSlot,
    wrong: bool,
    disabled: bool,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let input = field(slot, wrong, disabled, cx);
    let input = if narrow {
        input.flex_1()
    } else {
        input.w(px(140.0))
    };
    row()
        .gap(px(8.0))
        .child(input)
        .child(components::metadata(theme::size::CHROME + bump, "GB").flex_none())
}

fn tone_color(tone: Tone) -> theme::Token {
    match tone {
        Tone::Danger => theme::DANGER,
        Tone::Warn => theme::NEEDS_YOU_DOT,
        Tone::Positive | Tone::Info | Tone::Accent | Tone::Neutral => theme::MUTED,
    }
}

pub(super) fn render_memory(
    session: &DesktopSession,
    draft: &ProjectSettingsDraft,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let usage = session.resource_usage();
    let unavailable = unavailable_reason(session).map(str::to_owned);
    let non_owner = session.update_status_unavailable();
    let max_disabled = is_slot_disabled(session, draft, InputSlot::MemoryMax);
    let high_disabled = is_slot_disabled(session, draft, InputSlot::MemoryHigh);
    let max_problem = draft
        .memory_max_dirty
        .then(|| memory_max_problem(&draft.memory_max))
        .flatten();
    let high_problem = (draft.memory_high_dirty || draft.memory_max_dirty)
        .then(|| memory_high_problem(&draft.memory_max, &draft.memory_high))
        .flatten();

    let project_row = usage
        .response
        .as_ref()
        .and_then(|resp| resp.rows.iter().find(|r| r.project_id == draft.project_id));
    let live_state = unavailable
        .is_none()
        .then(|| memory_state_text(project_row, draft.stored_memory_max_mib()))
        .flatten();

    let max_control = col()
        .gap(px(6.0))
        .child(gb_field(
            InputSlot::MemoryMax,
            max_problem.is_some(),
            max_disabled,
            narrow,
            bump,
            cx,
        ))
        .children(max_problem.map(|problem| {
            components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, problem)
                .debug_selector(|| "project-settings-memory-max-error".to_owned())
        }))
        .children(live_state.map(|(tone, text)| {
            components::text(theme::size::CHROME_SMALL + bump, tone_color(tone), text)
                .debug_selector(|| "project-settings-memory-state".to_owned())
        }))
        .children(usage.stale_error.as_ref().map(|_| {
            let text = if usage.response.is_some() {
                NOTE_STALE
            } else {
                NOTE_READ_FAILED
            };
            components::text(theme::size::CHROME_SMALL + bump, theme::NEEDS_YOU_DOT, text)
                .debug_selector(|| "project-settings-memory-stale".to_owned())
        }));

    let high_control = col()
        .gap(px(6.0))
        .child(gb_field(
            InputSlot::MemoryHigh,
            high_problem.is_some(),
            high_disabled,
            narrow,
            bump,
            cx,
        ))
        .children(high_problem.map(|problem| {
            components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, problem)
                .debug_selector(|| "project-settings-memory-high-error".to_owned())
        }));

    let max_row = setting(
        "Memory limit",
        Some("Leave empty for no limit.".into()),
        max_control,
        narrow,
        bump,
    )
    .into_any_element();
    let high_row = setting(
        "Slow down at",
        Some("Optional; only usable with a memory limit.".into()),
        high_control,
        narrow,
        bump,
    )
    .into_any_element();

    let notes = col()
        .gap(px(4.0))
        .px(px(4.0))
        .child(
            components::metadata(theme::size::CHROME_SMALL + bump, NOTE_LOWERING)
                .debug_selector(|| "project-settings-memory-note-lowering".to_owned()),
        )
        .child(
            components::metadata(theme::size::CHROME_SMALL + bump, NOTE_UNLIMITED)
                .debug_selector(|| "project-settings-memory-note-unlimited".to_owned()),
        );

    let body = col()
        .debug_selector(|| "project-settings-memory-section".to_owned())
        .gap(px(10.0))
        .children(unavailable.map(|reason| {
            notice(Tone::Warn, reason, bump)
                .debug_selector(|| "project-settings-memory-unavailable".to_owned())
        }))
        .children(
            (non_owner && unavailable_reason(session).is_none()).then(|| {
                notice(Tone::Neutral, NOTE_READONLY, bump)
                    .debug_selector(|| "project-settings-memory-readonly".to_owned())
            }),
        )
        .child(rows_card([max_row, high_row]))
        .child(notes);

    section("MEMORY", body)
}
