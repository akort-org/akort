// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;

use akort_proto::v1::TranscriptSpeakerRole;
use akort_redact::BearerPrefixes;

use crate::{Opaque, Plan, Refused, Todo};

/// Milliseconds since 1970 in UTC.
pub type Millis = i64;

/// Where folders and chats come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceId {
    /// The Git folders of this computer, which have no chats.
    Local,
    T3Code,
    ClaudeCode,
    Codex,
}

impl SourceId {
    pub const ALL: [Self; 4] = [Self::Local, Self::T3Code, Self::ClaudeCode, Self::Codex];

    /// The stored word. Copied threads are found again by it, so it never changes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::T3Code => "t3_code",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|id| id.as_str() == word)
    }
}

/// Reads one source and never writes to it. Every call may block on the disk.
pub trait Reader: Send + Sync {
    fn id(&self) -> SourceId;
    fn detect(&self) -> Detected;
    fn folders(&self) -> Result<Found<Folder>, ReadError>;
    /// The chats of `folders`, which are spelled as [`Reader::folders`] gave them; newest first, and a title may be missing.
    fn threads(&self, folders: &[PathBuf]) -> Result<Found<Thread>, ReadError>;
    /// Only for the chats on screen, because it may open a file for each.
    fn title(&self, key: &ThreadKey) -> Result<Option<String>, ReadError>;
    /// The chat and its content from one read; refused if the place now holds another chat.
    fn read(&self, key: &ThreadKey, limits: &Limits) -> Result<(Thread, Content), ReadError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detected {
    Absent,
    Found,
    /// It is there but cannot be read, and why.
    Unreadable(&'static str),
}

/// Why a read gave nothing, in fixed words and never in text of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    /// The source was written while it was read; nothing of the read is used, and it may be tried again.
    SourceChanged(&'static str),
    Unreadable(&'static str),
    /// This reader does not do that.
    Unsupported,
}

impl ReadError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::SourceChanged(reason) | Self::Unreadable(reason) => reason,
            Self::Unsupported => "this source cannot do that",
        }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for ReadError {}

impl From<Refused> for ReadError {
    fn from(_: Refused) -> Self {
        Self::Unreadable(Refused::REASON)
    }
}

/// What a reader found, and what it left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found<T> {
    pub items: Vec<T>,
    pub skipped: Vec<Skipped>,
}

impl<T> Default for Found<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            skipped: Vec::new(),
        }
    }
}

/// Things left out for one reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Skipped {
    /// Fixed words of our code, never text of a source.
    pub reason: &'static str,
    /// `None` if they were not counted.
    pub count: Option<u32>,
}

impl Skipped {
    /// Adds `count` to the entry of `reason`; once a reason is not counted, it stays so.
    pub fn add(list: &mut Vec<Self>, reason: &'static str, count: Option<u32>) {
        if count == Some(0) {
            return;
        }
        match list.iter_mut().find(|entry| entry.reason == reason) {
            Some(entry) => {
                entry.count = entry.count.zip(count).map(|(a, b)| a.saturating_add(b));
            }
            None => list.push(Self { reason, count }),
        }
    }
}

/// A folder the source names, in the source's own spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub path: PathBuf,
    /// `None` means not known, and not old: a list shows it as not known and sorts it last.
    pub last_used: Option<Millis>,
}

/// Names one chat: all that a client sends to import it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadKey {
    pub source: SourceId,
    /// The place inside the source, such as a path relative to its folder.
    pub location: Opaque,
    pub id: Opaque,
}

impl ThreadKey {
    /// For a key from a listing and for one that somebody sent, so both are checked alike.
    pub fn new(
        source: SourceId,
        location: &str,
        id: &str,
        prefixes: BearerPrefixes<'_>,
    ) -> Result<Self, Refused> {
        Ok(Self {
            source,
            location: Opaque::new(location, prefixes)?,
            id: Opaque::new(id, prefixes)?,
        })
    }
}

/// A chat without its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub key: ThreadKey,
    /// In the source's own spelling; the folder may be gone.
    pub folder: PathBuf,
    pub title: Option<String>,
    pub created: Option<Millis>,
    pub updated: Millis,
    pub provider: Option<Opaque>,
    pub model: Option<String>,
    /// Every session the chat ran in, as (provider, session id): the one in use first, if it has an id yet; then the earlier ones, newest first, each once.
    pub native_sessions: Vec<(Opaque, Opaque)>,
    /// The program that started it, as the source names it; it only chooses the group of the list.
    pub launcher: Option<String>,
}

/// How much one [`Reader::read`] may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The newest messages that are kept.
    pub messages: usize,
    /// Bytes read from the end of a session file.
    pub file_tail_bytes: u64,
    /// Bytes taken from the rows of a database.
    pub query_bytes: u64,
    /// Steps of SQLite's virtual machine for one statement.
    pub query_steps: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            messages: 500,
            file_tail_bytes: 16 * 1024 * 1024,
            query_bytes: 64 * 1024 * 1024,
            query_steps: 20_000_000,
        }
    }
}

/// What a chat holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Content {
    /// Oldest first.
    pub messages: Vec<Message>,
    /// Earlier messages that were left out.
    pub cut_earlier: u32,
    /// Messages that could not be read.
    pub unreadable: u32,
    pub plan: Option<Plan>,
    pub proposed_plan: Option<String>,
    pub todos: Vec<Todo>,
    /// Other things left out, such as a plan that could not be read.
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: TranscriptSpeakerRole,
    pub text: String,
    pub at: Option<Millis>,
}
