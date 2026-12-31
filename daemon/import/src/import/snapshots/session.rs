// SPDX-License-Identifier: AGPL-3.0-only
//! Session files, their newest messages, and candidate helpers shared by Claude Code and Codex.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufReader, Read, Seek, SeekFrom, Take};
use std::path::Path;

use serde_json::Value;

use super::super::source::{MAX_TURN_BYTES, clip, scrub_session_text};
use super::dir::{Dir, read_bounded_line};
use super::plan::canonical_or_trimmed_cwd;
use super::time::file_mtime_ms;
use super::types::{LoadedThreadTurns, MigrationTurn, SessionHeader};
use crate::error::{Rejection, invalid};

/// The folder as the source names it, with its canonical path.
pub(super) fn named_folder(raw: Option<&Value>) -> Option<(String, String)> {
    let raw = non_empty_str(raw)?;
    Some((raw.to_owned(), canonical_or_trimmed_cwd(raw)?))
}

pub(in crate::import) fn scrubbed_turn(
    role: &str,
    text: &str,
    created_at: Option<String>,
) -> Option<MigrationTurn> {
    if text.trim().is_empty() {
        return None;
    }
    let scrubbed = scrub_session_text(text);
    Some(MigrationTurn {
        role: role.to_owned(),
        text: clip(scrubbed.text, MAX_TURN_BYTES),
        fully_scrubbed: scrubbed.fully_scrubbed,
        created_at,
    })
}

pub(super) struct RawTurn {
    pub(super) role: &'static str,
    pub(super) text: String,
    pub(super) created_at: Option<String>,
}

/// The newest messages of one read, unscrubbed and oldest first.
pub(super) struct RawTurns {
    pub(super) turns: VecDeque<RawTurn>,
    /// Every message seen, also those no longer in `turns`.
    pub(super) total: usize,
    /// The read began after the start of the file, so there may be older messages than `total`.
    pub(super) cut: bool,
    cap: usize,
}

impl RawTurns {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            turns: VecDeque::with_capacity(cap.min(1024)),
            total: 0,
            cut: false,
            cap,
        }
    }

    /// Adds the next message and drops the oldest one over the cap; blank text is no message.
    pub(super) fn push(&mut self, role: &'static str, text: String, created_at: Option<String>) {
        if text.trim().is_empty() {
            return;
        }
        self.total += 1;
        if self.cap == 0 {
            return;
        }
        if self.turns.len() == self.cap {
            self.turns.pop_front();
        }
        self.turns.push_back(RawTurn {
            role,
            text,
            created_at,
        });
    }

    /// The scrubbed turns of a root thread.
    pub(super) fn into_loaded(self, session: Option<SessionHeader>) -> LoadedThreadTurns {
        let earlier = self.total.saturating_sub(self.turns.len());
        LoadedThreadTurns {
            truncated_earlier: earlier.saturating_add(usize::from(self.cut)),
            turns: self
                .turns
                .into_iter()
                .filter_map(|raw| scrubbed_turn(raw.role, &raw.text, raw.created_at))
                .collect(),
            session,
            ..LoadedThreadTurns::default()
        }
    }
}

/// An opened session file. Its reads share one position, so only one may be in use at a time.
pub(super) struct SessionFile {
    file: fs::File,
    /// Taken at open; no read goes past it while the owner still writes.
    len: u64,
}

impl SessionFile {
    pub(super) fn open(dir: &Dir, rel_path: &str) -> Result<Self, Rejection> {
        let file = dir.open_relative_file(rel_path)?;
        let len = file.metadata().map_err(|_| invalid())?.len();
        Ok(Self { file, len })
    }

    pub(super) fn len(&self) -> u64 {
        self.len
    }

    pub(super) fn mtime_ms(&self) -> Option<i64> {
        file_mtime_ms(&self.file)
    }

    /// Reads at most the first `max_bytes`.
    pub(super) fn head(&self, max_bytes: u64) -> Result<Take<&fs::File>, Rejection> {
        self.read_from(0, max_bytes)
    }

    /// Reads the whole lines in the last `max_bytes`, and tells whether earlier ones were left out.
    pub(super) fn tail(
        &self,
        max_bytes: u64,
    ) -> Result<(BufReader<Take<&fs::File>>, bool), Rejection> {
        let start = self.len.saturating_sub(max_bytes);
        let mut reader = BufReader::new(self.read_from(start, max_bytes)?);
        if start > 0 {
            let mut discard = Vec::new();
            read_bounded_line(&mut reader, &mut discard, 0).map_err(|_| invalid())?;
        }
        Ok((reader, start > 0))
    }

    fn read_from(&self, start: u64, max_bytes: u64) -> Result<Take<&fs::File>, Rejection> {
        let mut file = &self.file;
        file.seek(SeekFrom::Start(start)).map_err(|_| invalid())?;
        Ok(file.take(max_bytes.min(self.len.saturating_sub(start))))
    }
}

#[derive(Debug, Clone)]
pub(super) struct SessionCandidate {
    pub(super) rel_path: String,
    pub(super) mtime_ns: i64,
}

pub(super) fn sort_and_cap_candidates(candidates: &mut Vec<SessionCandidate>, cap: usize) {
    candidates.sort_by(|a, b| {
        b.mtime_ns
            .cmp(&a.mtime_ns)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    candidates.truncate(cap);
}

pub(super) fn file_stem_of(rel_path: &str) -> String {
    Path::new(rel_path)
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(rel_path)
        .to_owned()
}

pub(in crate::import) fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
