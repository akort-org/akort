// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded, scrubbed texts of a child agent: turns, title and note.

use akort_host_fs::discovery::is_raw_project_key_title;

use crate::import::envelope::thread_title_bounded;
use crate::import::snapshots::{MAX_TITLE_BYTES, MigrationTurn};
use crate::import::source::scrub_session_text;
use crate::import::t3::raw::{RawSub, RawThread, SourceStatus};
use crate::import::t3::roles::Role;
use crate::import::t3::threads::bounds::{TITLE_BYTES, excerpt, shown};
use crate::import::umcode::SYSTEM_ROLE;

const MAX_WORKTREE_BYTES: usize = 1024;
const UNTITLED: &str = "Subagent";

/// Prompt, result and names of a subagent row; `unread` when the row could not be read.
#[derive(Default)]
pub(super) struct SubText {
    pub prompt: Option<Vec<u8>>,
    pub result: Option<Vec<u8>>,
    pub title: Option<Vec<u8>>,
    pub model: Option<String>,
    pub remote: bool,
    pub unread: bool,
}

#[derive(Default)]
pub(super) struct Messages {
    /// Oldest first, each with whether its text was shortened.
    pub turns: Vec<(MigrationTurn, bool)>,
    pub total: usize,
    pub earlier: usize,
    /// The table holds more than `total`, so `earlier` is only a lower bound.
    pub more: bool,
    pub shortened: usize,
    pub unreadable: usize,
}

pub(super) fn non_blank(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

pub(super) fn title(
    text: &SubText,
    thread: Option<&RawThread>,
    sub: Option<&RawSub>,
    suffix: &str,
) -> String {
    let ids = [
        thread.map(|thread| thread.id.as_str()),
        sub.map(|sub| sub.id.as_str()),
        sub.and_then(|sub| sub.child_thread.as_deref()),
    ];
    let usable = |raw: &[u8]| {
        let part = excerpt(raw, TITLE_BYTES);
        let raw = part.text.trim();
        let is_id = is_raw_project_key_title(raw, None) || ids.contains(&Some(raw));
        if is_id || !part.whole_words {
            return None;
        }
        let clean = thread_title_bounded(raw, MAX_TITLE_BYTES - suffix.len())?;
        let trimmed = clean.trim_end();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let base = text
        .title
        .as_deref()
        .and_then(usable)
        .or_else(|| thread.and_then(|thread| usable(thread.title.as_bytes())))
        .unwrap_or_else(|| UNTITLED.to_owned());
    format!("{base}{suffix}")
}

pub(super) fn status_suffix(status: SourceStatus) -> &'static str {
    match status {
        SourceStatus::Pending => " · was pending",
        SourceStatus::Running => " · was running",
        SourceStatus::Waiting => " · was waiting",
        SourceStatus::Cancelled => " · cancelled",
        SourceStatus::Interrupted => " · interrupted",
        SourceStatus::Idle
        | SourceStatus::Completed
        | SourceStatus::Failed
        | SourceStatus::Unknown => "",
    }
}

fn status_word(status: SourceStatus) -> &'static str {
    match status {
        SourceStatus::Idle => "idle",
        SourceStatus::Pending => "pending",
        SourceStatus::Running => "running",
        SourceStatus::Waiting => "waiting",
        SourceStatus::Completed => "completed",
        SourceStatus::Failed => "failed",
        SourceStatus::Cancelled => "cancelled",
        SourceStatus::Interrupted => "interrupted",
        SourceStatus::Unknown => "unknown",
    }
}

pub(super) fn note(
    thread: Option<&RawThread>,
    sub: Option<&RawSub>,
    text: &SubText,
    role: &Role,
    messages: &Messages,
) -> MigrationTurn {
    let mut parts = vec!["Imported from Umcode; not resumed.".to_owned()];
    parts.push(match sub {
        Some(sub) => format!("Status there: {}.", status_word(sub.status)),
        None => "Status there: unknown, no subagent record was found.".to_owned(),
    });
    if let Some(slug) = &role.slug {
        parts.push(format!("Role: {}.", shown(slug, MAX_TITLE_BYTES)));
    }
    if role.unread {
        parts.push("Its role could not be read.".to_owned());
    }
    if let Some(path) = thread
        .and_then(|thread| thread.worktree.as_deref())
        .filter(|path| !path.trim().is_empty())
    {
        let path = shown(path, MAX_WORKTREE_BYTES);
        parts.push(format!("Worktree: {path}."));
    }
    if let (None, Some(sub)) = (thread, sub) {
        parts.push(if text.remote {
            "It ran in a linked environment.".to_owned()
        } else if sub.child_thread.is_some() {
            "Its own thread was not found.".to_owned()
        } else {
            "It ran inside its parent.".to_owned()
        });
    }
    if text.unread {
        parts.push("Its prompt and result could not be read.".to_owned());
    }
    let mut earlier = messages.earlier;
    if messages.more {
        parts.push(format!(
            "More than {earlier} earlier messages not imported."
        ));
        earlier = 0;
    }
    for (count, noun, what) in [
        (earlier, "earlier message", "not imported"),
        (messages.unreadable, "message", "could not be read"),
        (messages.shortened, "long text", "shortened"),
    ] {
        if count > 0 {
            let plural = if count == 1 { "" } else { "s" };
            parts.push(format!("{count} {noun}{plural} {what}."));
        }
    }
    let scrubbed = scrub_session_text(&parts.join(" "));
    MigrationTurn {
        role: SYSTEM_ROLE.to_owned(),
        text: scrubbed.text,
        fully_scrubbed: scrubbed.fully_scrubbed,
        created_at: None,
    }
}
