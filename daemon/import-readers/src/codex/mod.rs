// SPDX-License-Identifier: AGPL-3.0-only

//! Codex: one file for each session, below `~/.codex/sessions` or, from older versions, in `~/.codex` itself.

#[cfg(test)]
mod tests;

use std::io;
use std::path::{Path, PathBuf};

use akort_import_format::{
    Content, Detected, Folder, Found, Limits, ReadError, Reader, SourceId, Thread, ThreadKey,
};
use serde_json::Value;

use crate::dir::{Dir, Entry, Kind};
use crate::jsonl::{cwd_of, find_in_head};
use crate::{Folders, LINK, open_child, open_source, unreadable};

const SESSIONS: &str = "sessions";
const SESSION_INDEX: &str = "session_index.jsonl";
const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 32;

const UNREADABLE: &str = "a file or folder that cannot be read";
const COMPRESSED: &str = "a compressed chat file";
const EMPTY_FILE: &str = "an empty file";
const NO_CWD: &str = "a file that names no folder";
const TOO_DEEP: &str = "a folder nested too deeply";
const TOO_MANY: &str = "more files than can be looked at";

pub(crate) struct Codex {
    home: Option<PathBuf>,
}

impl Codex {
    pub(crate) fn new(home: Option<&Path>) -> Self {
        Self {
            home: home.map(Path::to_path_buf),
        }
    }

    fn root(&self) -> Result<Option<Dir>, ReadError> {
        open_source(self.home.as_deref(), ".codex")
    }

    fn state_within(&self, mut budget: usize) -> Result<Detected, ReadError> {
        let Some(root) = self.root()? else {
            return Ok(Detected::Absent);
        };
        if open_child(&root, SESSIONS)?.is_some() {
            return Ok(Detected::Found);
        }
        let listing = root
            .entries(&mut budget)
            .map_err(|error| unreadable(&error))?;
        if listing.entries.iter().any(is_chat) {
            return Ok(Detected::Found);
        }
        Ok(if listing.is_cut {
            Detected::Unreadable(TOO_MANY)
        } else {
            Detected::Absent
        })
    }

    fn folders_within(&self, budget: usize) -> Result<Found<Folder>, ReadError> {
        let mut walk = Walk {
            budget,
            found: Folders::default(),
        };
        if let Some(root) = self.root()? {
            walk.folder(&root, 0).map_err(|error| unreadable(&error))?;
        }
        Ok(walk.found.found())
    }
}

fn has_chat_name(entry: &Entry) -> bool {
    let name = entry.name.as_str();
    (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")) && name != SESSION_INDEX
}

/// Only a regular file is one; anything else of that name is left out.
fn is_chat(entry: &Entry) -> bool {
    entry.meta.kind == Kind::File && has_chat_name(entry)
}

struct Walk {
    budget: usize,
    found: Folders,
}

impl Walk {
    /// Without budget a folder is still opened, so that it is known whether something was left out.
    fn folder(&mut self, dir: &Dir, depth: usize) -> io::Result<()> {
        let listing = dir.entries(&mut self.budget)?;
        self.found.skip_unlisted(&listing, UNREADABLE, TOO_MANY);
        for entry in &listing.entries {
            // Beside the chats, the root holds settings and other folders.
            if depth == 0 && entry.name != SESSIONS && !has_chat_name(entry) {
                continue;
            }
            let result = match entry.meta.kind {
                Kind::Link => {
                    self.found.skip(LINK);
                    Ok(())
                }
                _ if is_chat(entry) => self.chat(dir, entry),
                Kind::Dir | Kind::Other if has_chat_name(entry) => {
                    self.found.skip(UNREADABLE);
                    Ok(())
                }
                Kind::Dir if depth >= MAX_DEPTH => {
                    self.found.skip(TOO_DEEP);
                    Ok(())
                }
                Kind::Dir => dir
                    .child(&entry.name)
                    .and_then(|child| self.folder(&child, depth + 1)),
                Kind::File | Kind::Other => Ok(()),
            };
            if let Err(error) = result {
                self.found.skip_failed(&error, UNREADABLE);
            }
        }
        Ok(())
    }

    fn chat(&mut self, dir: &Dir, entry: &Entry) -> io::Result<()> {
        if entry.name.ends_with(".zst") {
            self.found.skip(COMPRESSED);
        } else if entry.meta.size == 0 {
            self.found.skip(EMPTY_FILE);
        } else {
            match find_in_head(dir, &entry.name, session_cwd)?.flatten() {
                Some(path) => self.found.add(path, entry.meta.modified),
                None => self.found.skip(NO_CWD),
            }
        }
        Ok(())
    }
}

/// The first `session_meta` decides, also if it names no folder: a fork repeats that of its parent behind its own.
fn session_cwd(record: &Value) -> Option<Option<PathBuf>> {
    (record.get("type")?.as_str()? == "session_meta")
        .then(|| record.get("payload").and_then(cwd_of))
}

impl Reader for Codex {
    fn id(&self) -> SourceId {
        SourceId::Codex
    }

    fn detect(&self) -> Detected {
        self.state_within(MAX_ENTRIES)
            .unwrap_or_else(|error| Detected::Unreadable(error.reason()))
    }

    fn folders(&self) -> Result<Found<Folder>, ReadError> {
        self.folders_within(MAX_ENTRIES)
    }

    fn threads(&self, _: &[PathBuf]) -> Result<Found<Thread>, ReadError> {
        Err(ReadError::Unsupported)
    }

    fn title(&self, _: &ThreadKey) -> Result<Option<String>, ReadError> {
        Err(ReadError::Unsupported)
    }

    fn read(&self, _: &ThreadKey, _: &Limits) -> Result<(Thread, Content), ReadError> {
        Err(ReadError::Unsupported)
    }
}
