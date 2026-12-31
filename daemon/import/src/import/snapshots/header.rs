// SPDX-License-Identifier: AGPL-3.0-only
//! Reads the first records of session files within a shared budget, and collects a title and the managed signal from them.

#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::fs;
use std::io::{self, BufReader, Read, Take};

use serde_json::Value;

use super::dir::read_bounded_line;
use super::session::SessionFile;
use super::{MAX_HEADER_BYTES, MAX_JSONL_LINE_BYTES};
use crate::error::Rejection;
use crate::import::envelope::{Signal, managed_signal, thread_title};

/// Only records within these first bytes count as messages, whatever is read for the title.
const COUNTED_BYTES: u64 = MAX_HEADER_BYTES as u64;
pub(super) const MAX_HEAD_BYTES: u64 = 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;

/// The bytes one scan or load may read; logs once, when dropped, what it could not read.
pub(super) struct ReadBudget {
    left: Cell<u64>,
    uninspected: Cell<usize>,
    unread: Cell<usize>,
}

impl ReadBudget {
    pub(super) fn new(bytes: u64) -> Self {
        Self {
            left: Cell::new(bytes),
            uninspected: Cell::new(0),
            unread: Cell::new(0),
        }
    }

    /// The budget of all header reads of one scan.
    pub(super) fn for_scan() -> Self {
        Self::new(MAX_SCAN_BYTES)
    }

    pub(super) fn left(&self) -> u64 {
        self.left.get()
    }

    pub(super) fn charge(&self, bytes: u64) {
        self.left.set(self.left.get().saturating_sub(bytes));
    }

    /// The records in the first `max_bytes` of the file, usually `MAX_HEAD_BYTES`.
    pub(super) fn open<'a>(
        &'a self,
        file: &'a SessionFile,
        max_bytes: u64,
    ) -> Result<HeadRecords<'a>, Rejection> {
        let max_bytes = max_bytes.min(file.len());
        let metered = Metered {
            file: file.head(max_bytes)?,
            budget: self,
            stop: max_bytes,
            read: 0,
            ran_out: false,
        };
        Ok(HeadRecords {
            reader: BufReader::new(metered),
            line: Vec::new(),
            max_bytes,
            len: file.len(),
            failed: false,
        })
    }
}

impl Drop for ReadBudget {
    fn drop(&mut self) {
        let files = self.uninspected.get();
        if files > 0 {
            tracing::warn!(reason = "session_header_budget", files);
        }
        let records = self.unread.get();
        if records > 0 {
            tracing::warn!(reason = "session_header_unread", records);
        }
    }
}

/// Charges what is really read, with the read-ahead of the buffer.
struct Metered<'a> {
    file: Take<&'a fs::File>,
    budget: &'a ReadBudget,
    /// Reads end here; never past the limit of `file`.
    stop: u64,
    read: u64,
    ran_out: bool,
}

impl Read for Metered<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let wanted = self.stop.saturating_sub(self.read).min(buf.len() as u64);
        if wanted == 0 {
            return Ok(0);
        }
        let allowed = wanted.min(self.budget.left());
        if allowed == 0 {
            if !self.ran_out {
                self.ran_out = true;
                let files = &self.budget.uninspected;
                files.set(files.get() + 1);
            }
            return Ok(0);
        }
        let read = self.file.read(&mut buf[..allowed as usize])?;
        self.read += read as u64;
        self.budget.charge(read as u64);
        Ok(read)
    }
}

pub(super) enum HeadLine {
    Record {
        value: Value,
        /// It lies in the first 64 KiB, so its messages and times count.
        counted: bool,
    },
    /// Too long, cut by a limit, or no JSON object; nothing may be concluded from it.
    Unread,
}

/// The records at the start of one file, in order.
pub(super) struct HeadRecords<'a> {
    reader: BufReader<Metered<'a>>,
    line: Vec<u8>,
    max_bytes: u64,
    len: u64,
    failed: bool,
}

impl HeadRecords<'_> {
    /// The next record. Once `settled`, only the counted start of the file is still read.
    pub(super) fn read_next(&mut self, settled: bool) -> Option<HeadLine> {
        let stop = if settled {
            self.max_bytes.min(COUNTED_BYTES)
        } else {
            self.max_bytes
        };
        self.reader.get_mut().stop = stop;
        while !self.failed && self.position() < stop {
            let read = read_bounded_line(&mut self.reader, &mut self.line, MAX_JSONL_LINE_BYTES);
            let oversized = match read {
                Ok(Some(oversized)) => oversized,
                Ok(None) => return None,
                Err(_) => {
                    self.failed = true;
                    true
                }
            };
            let line = self.line.trim_ascii();
            if !oversized {
                if line.is_empty() {
                    continue;
                }
                if let Ok(value @ Value::Object(_)) = serde_json::from_slice(line) {
                    let counted = self.position() <= COUNTED_BYTES;
                    return Some(HeadLine::Record { value, counted });
                }
            }
            let cut = self.ran_out() || (self.position() >= stop && stop < self.len);
            if settled && cut {
                return None;
            }
            if oversized || cut {
                let budget = self.reader.get_ref().budget;
                budget.unread.set(budget.unread.get() + 1);
            }
            return Some(HeadLine::Unread);
        }
        None
    }

    /// The bytes charged for this file so far.
    pub(super) fn charged(&self) -> u64 {
        self.reader.get_ref().read
    }

    /// The scan budget ended inside this file, so what was read of it decides nothing.
    pub(super) fn ran_out(&self) -> bool {
        self.reader.get_ref().ran_out
    }

    fn position(&self) -> u64 {
        self.reader.get_ref().read - self.reader.buffer().len() as u64
    }
}

/// The title and the managed signal, collected from the messages at the start of a session.
#[derive(Default)]
pub(super) struct Opening {
    title: Option<String>,
    managed: bool,
    weak: bool,
    answered: bool,
}

impl Opening {
    /// A user message; `can_title` is false for sidechain, meta and summary records.
    pub(super) fn user(&mut self, text: &str, can_title: bool) {
        self.instructions(text);
        if can_title && self.title.is_none() {
            self.title = thread_title(text);
        }
    }

    /// A message that is no title but may carry injected blocks, such as a Codex developer message.
    pub(super) fn instructions(&mut self, text: &str) {
        if self.answered {
            return;
        }
        match managed_signal(text, false) {
            Signal::Strong => self.managed = true,
            Signal::Weak => self.weak = true,
            Signal::None => {}
        }
    }

    /// The blocks of a message with several: Umcode may add its note as the last one. Read with a blank
    /// line between them, a quote ends with its block, while a code fence still goes on over the next.
    pub(super) fn blocks(&mut self, content: Option<&Value>) {
        let Some(blocks) = content.and_then(Value::as_array).filter(|_| !self.answered) else {
            return;
        };
        let texts = blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str));
        let texts: Vec<&str> = texts.collect();
        if texts.len() > 1 {
            self.managed |= managed_signal(&texts.join("\n\n"), false) == Signal::Strong;
        }
    }

    /// An assistant message: later messages no longer tell who started the session.
    pub(super) fn assistant(&mut self) {
        self.answered = true;
    }

    /// True when no later record can change the result.
    pub(super) fn settled(&self) -> bool {
        self.managed || (self.answered && self.title.is_some())
    }

    pub(super) fn is_managed(&self) -> bool {
        self.managed
    }

    /// Hints at Umcode that are no proof: a weak block.
    pub(super) fn is_ownership_unknown(&self) -> bool {
        !self.managed && self.weak
    }

    pub(super) fn into_title(self) -> Option<String> {
        self.title
    }
}

/// True when either the named or canonical folder lies inside `.t3/worktrees/` or `.t3/scratch/`.
pub(super) fn is_managed_cwd(cwd: Option<&(String, String)>) -> bool {
    cwd.is_some_and(|(named, canonical)| is_umcode_folder(named) || is_umcode_folder(canonical))
}

fn is_umcode_folder(folder: &str) -> bool {
    let mut parts = folder
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".");
    let mut stack: Vec<&str> = Vec::new();
    let mut root_len = 0;
    if let Some(first) = parts.next() {
        let is_drive = first.len() == 2
            && first.as_bytes()[0].is_ascii_alphabetic()
            && first.as_bytes()[1] == b':';
        if is_drive {
            stack.push(first);
            root_len = 1;
        } else if first != ".." {
            stack.push(first);
        }
    }
    for part in parts {
        if part == ".." {
            if stack.len() > root_len {
                stack.pop();
            }
        } else {
            stack.push(part);
        }
    }
    stack
        .windows(3)
        .any(|w| w[0] == ".t3" && matches!(w[1], "worktrees" | "scratch"))
}
