// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded, scrubbed texts of a child agent: turns, title and note.

use akort_host_fs::discovery::is_raw_project_key_title;

use crate::import::snapshots::{
    MAX_TITLE_BYTES, MigrationTurn, clip_clean, scrub_title, scrubbed_turn,
};
use crate::import::source::{clip, scrub_session_text};
use crate::import::t3::raw::{RawSub, RawThread, SourceStatus};
use crate::import::t3::roles::Role;
use crate::import::umcode::SYSTEM_ROLE;

/// Below the 512 characters a listed title may have, so a title cut there is seen as cut.
pub(super) const TITLE_WINDOW_BYTES: usize = 511;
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
    pub shortened: usize,
    pub unreadable: usize,
}

struct Excerpt {
    text: String,
    cut: bool,
    /// False when the cut may have split a secret, which would hide it from the scrubber.
    whole_words: bool,
}

fn excerpt(bytes: &[u8], limit: usize) -> Excerpt {
    let Some(next) = bytes.get(limit) else {
        return Excerpt {
            text: String::from_utf8_lossy(bytes).into_owned(),
            cut: false,
            whole_words: true,
        };
    };
    let mut head = &bytes[..limit];
    let mut whole_words = true;
    if !next.is_ascii_whitespace() {
        match head.iter().rposition(u8::is_ascii_whitespace) {
            Some(end) => head = &head[..end],
            None => whole_words = false,
        }
    }
    Excerpt {
        text: String::from_utf8_lossy(head).into_owned(),
        cut: true,
        whole_words,
    }
}

/// A scrubbed turn of at most `limit` bytes, and whether its text was shortened.
pub(super) fn bounded_turn(
    role: &str,
    bytes: &[u8],
    at: Option<String>,
    limit: usize,
) -> (Option<MigrationTurn>, bool) {
    let part = excerpt(bytes, limit);
    let turn = scrubbed_turn(role, &part.text, at).map(|turn| MigrationTurn {
        text: clip(turn.text, limit),
        fully_scrubbed: turn.fully_scrubbed && part.whole_words,
        ..turn
    });
    (turn, part.cut)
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
        let part = excerpt(raw, TITLE_WINDOW_BYTES);
        let raw = part.text.trim();
        let is_id = is_raw_project_key_title(raw, None) || ids.contains(&Some(raw));
        if is_id || !part.whole_words {
            return None;
        }
        let clean = clip_clean(&scrub_title(raw), MAX_TITLE_BYTES - suffix.len());
        Some(clean.trim_end().to_owned()).filter(|clean| !clean.is_empty())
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
        parts.push(format!("Role: {}.", scrubbed_part(slug, MAX_TITLE_BYTES)));
    }
    if role.unread {
        parts.push("Its role could not be read.".to_owned());
    }
    if let Some(path) = thread
        .and_then(|thread| thread.worktree.as_deref())
        .filter(|path| !path.trim().is_empty())
    {
        let path = scrubbed_part(path, MAX_WORKTREE_BYTES);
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
    for (count, noun, what) in [
        (messages.earlier, "earlier message", "not imported"),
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

/// Scrubbed on its own, so one bad value does not cost the whole note.
fn scrubbed_part(raw: &str, limit: usize) -> String {
    let scrubbed = scrub_session_text(raw);
    if scrubbed.fully_scrubbed {
        clip_clean(&scrubbed.text, limit)
    } else {
        "[redacted]".to_owned()
    }
}
