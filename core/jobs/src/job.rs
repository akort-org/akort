//! What is known about one job: its name and what its file says.

use std::ffi::OsStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A UUID that only this crate makes; the job's file and its scope are both named after it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(String);

impl JobId {
    #[cfg(target_os = "linux")]
    pub(crate) fn new() -> Self {
        Self(uuid::Uuid::now_v7().simple().to_string())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn from_file_name(name: &str) -> Option<Self> {
        let id = name.strip_suffix(".job")?;
        let uuid = uuid::Uuid::try_parse(id).ok()?;
        (uuid.simple().to_string() == id).then(|| Self(id.to_owned()))
    }

    #[cfg(test)]
    pub(crate) fn named(name: &str) -> Self {
        Self(name.to_owned())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn file_name(&self) -> String {
        format!("{}.job", self.0)
    }

    pub fn scope_name(&self) -> String {
        format!("akort-job-{}.scope", self.0)
    }
}

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gpu {
    None,
    Shared,
    Alone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Waiting,
    /// From the moment it has a place, before anything of it runs.
    Started,
    Ending,
    /// Given up with code 75; the same command may take it over until then (ms since boot).
    Kept {
        until: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub state: State,
    pub project: String,
    pub label: String,
    pub mem: u64,
    pub gpu: Gpu,
    /// From [`command_hash`]; the command line itself is never stored.
    pub command: String,
    /// Milliseconds since boot.
    pub queued_at: u64,
    /// It had to wait for memory before, so after 10 minutes nobody may pass it.
    pub short_of_memory: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: JobId,
    /// `None`: its file is torn, so what it reserved is unknown.
    pub record: Option<Record>,
}

impl Record {
    /// Takes a place and memory.
    pub fn is_active(&self) -> bool {
        matches!(self.state, State::Started | State::Ending)
    }
}

impl Job {
    /// An unknown one may have a scope, so it counts as active.
    pub fn is_active(&self) -> bool {
        self.record.as_ref().is_none_or(Record::is_active)
    }
}

/// Equal only for equal parts in the same order: folder, arguments and flags.
pub fn command_hash<'a>(parts: impl IntoIterator<Item = &'a OsStr>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        let bytes = part.as_encoded_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    hex::encode(hash.finalize())
}
