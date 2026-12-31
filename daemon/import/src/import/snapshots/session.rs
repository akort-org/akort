// SPDX-License-Identifier: AGPL-3.0-only
//! Shared JSONL session ring-buffer, tail-seeking, and candidate helpers.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;

use serde_json::Value;

use super::super::source::{MAX_TURN_BYTES, clip, scrub_session_text};
use super::MAX_JSONL_TAIL_BYTES;
use super::dir::read_bounded_line;
use super::plan::canonical_or_trimmed_cwd;
use super::types::MigrationTurn;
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

pub(super) fn push_raw_ring(
    ring: &mut VecDeque<RawTurn>,
    total: &mut usize,
    cap: usize,
    role: &'static str,
    text: String,
    created_at: Option<String>,
) {
    if text.trim().is_empty() {
        return;
    }
    *total += 1;
    if cap == 0 {
        return;
    }
    if ring.len() == cap {
        ring.pop_front();
    }
    ring.push_back(RawTurn {
        role,
        text,
        created_at,
    });
}

pub(super) fn tail_jsonl_reader(
    mut file: fs::File,
) -> Result<(BufReader<fs::File>, bool), Rejection> {
    let len = file.metadata().map_err(|_| invalid())?.len();
    let mut sought = false;
    if len > MAX_JSONL_TAIL_BYTES {
        file.seek(SeekFrom::Start(len - MAX_JSONL_TAIL_BYTES))
            .map_err(|_| invalid())?;
        sought = true;
    }
    let mut reader = BufReader::new(file);
    if sought {
        let mut discard = Vec::new();
        read_bounded_line(&mut reader, &mut discard, 0).map_err(|_| invalid())?;
    }
    Ok((reader, sought))
}

#[derive(Debug, Clone)]
pub(super) struct SessionCandidate {
    pub(super) rel_path: String,
    pub(super) mtime_ns: i64,
    pub(super) size: u64,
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
