// SPDX-License-Identifier: AGPL-3.0-only
//! Tells from the first records of a Claude Code file whether it is a session, a subagent or neither.

use serde_json::Value;

use crate::import::envelope::thread_title;
use crate::import::snapshots::header::{
    HeadLine, HeadRecords, MAX_HEAD_BYTES, Opening, ReadBudget, is_managed_cwd,
};
use crate::import::snapshots::nest::{ChildHead, Identity};
use crate::import::snapshots::session::{SessionFile, file_stem_of, named_folder, non_empty_str};
use crate::import::snapshots::time::{
    checked_mtime_ns_to_ms, latest_timestamp_rfc3339, parse_timestamp_ms,
};
use crate::import::snapshots::title::clip_clean;
use crate::import::snapshots::types::MigrationThread;
use crate::import::snapshots::{MAX_DETAIL_BYTES, MAX_HEADER_BYTES};
use crate::import::source::content_text;
use crate::import::umcode::TreeOutline;

const PROVIDER: &str = "claude";
const UNTITLED: &str = "Untitled thread";
/// The `entrypoint` of the messages in a session that Umcode launched.
const UMCODE_ENTRYPOINT: &str = "t3-code";

pub(super) enum Class {
    Root {
        thread: Box<MigrationThread>,
        ownership_unknown: bool,
    },
    Managed,
    /// Its parent is still to be found.
    Child(Box<ChildHead>),
    Unread,
    /// Readable, but without a message.
    Empty,
}

pub(super) struct Classified {
    pub session_id: Option<String>,
    pub class: Class,
}

/// The part of a record that holds its role and content; older files have no `message`.
pub(super) fn message_of(record: &Value) -> &Value {
    let message = record.get("message").filter(|message| message.is_object());
    message.unwrap_or(record)
}

pub(super) fn role_of(record: &Value) -> Option<&'static str> {
    let role = message_of(record)
        .get("role")
        .or_else(|| record.get("type"));
    match role.and_then(Value::as_str) {
        Some("user") => Some("user"),
        Some("assistant") => Some("assistant"),
        _ => None,
    }
}

fn is_set(record: &Value, flag: &str) -> bool {
    record.get(flag).and_then(Value::as_bool) == Some(true)
}

/// `agent-<id>.jsonl`, whatever the file says about itself.
pub(super) fn is_agent_file(name: &str) -> bool {
    name.starts_with("agent-") && name.ends_with(".jsonl")
}

/// True for a path within the source that only subagents have.
pub(super) fn is_subagent_path(rel_path: &str) -> bool {
    let mut parts = rel_path.split('/').rev();
    parts.next().is_some_and(is_agent_file) || parts.any(|folder| folder == "subagents")
}

/// What the first conversation record says about its file. The scan and the load decide by this alone.
pub(super) struct First {
    pub is_child: bool,
    session_id: Option<String>,
    agent_id: Option<String>,
}

impl First {
    /// `None` for a record that is no message; `by_path` is true for a file that can only be a subagent.
    pub(super) fn of(record: &Value, by_path: bool) -> Option<Self> {
        role_of(record)?;
        Some(Self {
            is_child: by_path || is_set(record, "isSidechain"),
            session_id: non_empty_str(record.get("sessionId")).map(str::to_owned),
            agent_id: non_empty_str(record.get("agentId")).map(str::to_owned),
        })
    }

    pub(super) fn identity(self, rel_path: &str) -> Identity {
        let source_id = self.agent_id.unwrap_or_else(|| {
            let stem = file_stem_of(rel_path);
            let id = stem.strip_prefix("agent-").filter(|id| !id.is_empty());
            id.unwrap_or(&stem).to_owned()
        });
        Identity {
            source_id,
            claim: self.session_id,
        }
    }
}

/// Reads the start of an opened file; `None` when the scan budget ended in it.
pub(super) fn classify(
    file: &SessionFile,
    rel_path: &str,
    by_path: bool,
    mtime_ns: Option<i64>,
    budget: &ReadBudget,
) -> Option<Classified> {
    let Ok(mut records) = budget.open(file, MAX_HEAD_BYTES) else {
        return Some(Classified {
            session_id: None,
            class: Class::Unread,
        });
    };
    let mut head = Head::default();
    head.read(&mut records, by_path);
    if records.ran_out() {
        return None;
    }
    let session_id = head.session_id.clone();
    let class = head.class(file, rel_path, by_path, mtime_ns);
    Some(Classified { session_id, class })
}

#[derive(Default)]
struct Head {
    first: Option<First>,
    /// What was read of the file up to `first`.
    first_bytes: u64,
    session_id: Option<String>,
    /// As the file names it, with its canonical path.
    folder: Option<(String, String)>,
    model: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    message_count: u32,
    opening: Opening,
    is_umcode_entrypoint: bool,
    has_unread: bool,
}

impl Head {
    fn read(&mut self, records: &mut HeadRecords<'_>, by_path: bool) {
        while let Some(line) = records.read_next(self.opening.settled()) {
            match line {
                HeadLine::Record { value, counted } => {
                    let had_first = self.first.is_some();
                    self.add(&value, counted, by_path);
                    if !had_first && self.first.is_some() {
                        self.first_bytes = records.charged();
                    }
                    if self.is_managed_root() {
                        // Nothing later changes the class, and most files of an Umcode user end here.
                        return;
                    }
                }
                HeadLine::Unread => self.has_unread = true,
            }
        }
    }

    fn is_managed_root(&self) -> bool {
        let is_root = self.first.as_ref().is_some_and(|first| !first.is_child);
        is_root && (self.is_umcode_entrypoint || self.opening.is_managed())
    }

    fn add(&mut self, record: &Value, counted: bool, by_path: bool) {
        if self.session_id.is_none() {
            self.session_id = non_empty_str(record.get("sessionId")).map(str::to_owned);
        }
        if self.folder.is_none() {
            self.folder = named_folder(record.get("cwd"));
        }
        if let Some(at) = non_empty_str(record.get("timestamp")) {
            if self.created_at.is_none() {
                self.created_at = Some(at.to_owned());
            }
            if counted {
                self.updated_at = Some(at.to_owned());
            }
        }
        let message = message_of(record);
        if self.model.is_none() {
            self.model = non_empty_str(message.get("model")).map(str::to_owned);
        }
        let Some(role) = role_of(record) else {
            return;
        };
        if self.first.is_none() {
            self.first = First::of(record, by_path);
            // Only the start tells who made the session: a resume by another client appends its own.
            self.is_umcode_entrypoint =
                non_empty_str(record.get("entrypoint")) == Some(UMCODE_ENTRYPOINT);
        }
        if self.is_managed_root() {
            return;
        }
        let text = content_text(message.get("content"));
        let is_blank = text.trim().is_empty();
        if counted && !is_blank {
            self.message_count = self.message_count.saturating_add(1);
        }
        let in_child = self.first.as_ref().is_some_and(|first| first.is_child);
        if !in_child && is_set(record, "isSidechain") {
            return;
        }
        if role == "assistant" {
            self.opening.assistant();
        } else if !is_blank {
            let can_title = !is_set(record, "isMeta") && !is_set(record, "isCompactSummary");
            self.opening.blocks(message.get("content"));
            self.opening.user(&text, can_title);
        }
    }

    fn class(
        mut self,
        file: &SessionFile,
        rel_path: &str,
        by_path: bool,
        mtime_ns: Option<i64>,
    ) -> Class {
        let first = self.first.take();
        let has_first = first.is_some();
        if let Some(first) = first.filter(|first| first.is_child) {
            return Class::Child(Box::new(ChildHead {
                identity: first.identity(rel_path),
                identity_bytes: self.first_bytes,
                parent: None,
                title: self.opening.into_title(),
                role_name: None,
                provider: Some(PROVIDER.to_owned()),
                model: self.model,
                native_session_id: None,
                created_at: self.created_at,
            }));
        }
        if self.is_umcode_entrypoint || self.opening.is_managed() {
            return Class::Managed;
        }
        let is_named = self.session_id.is_some() || self.folder.is_some();
        let has_more = file.len() > MAX_HEADER_BYTES as u64 && (has_first || is_named);
        if by_path || (self.message_count == 0 && !has_more) {
            return if self.has_unread {
                Class::Unread
            } else {
                Class::Empty
            };
        }
        if is_managed_cwd(self.folder.as_ref()) {
            return Class::Managed;
        }
        let ownership_unknown = self.opening.is_ownership_unknown();
        Class::Root {
            thread: Box::new(self.into_thread(file, rel_path, mtime_ns)),
            ownership_unknown,
        }
    }

    fn into_thread(
        self,
        file: &SessionFile,
        rel_path: &str,
        mtime_ns: Option<i64>,
    ) -> MigrationThread {
        let (folder, cwd) = self.folder.unzip();
        let stem = file_stem_of(rel_path);
        let written = self.updated_at.as_deref().and_then(parse_timestamp_ms);
        let written = written.or_else(|| self.created_at.as_deref().and_then(parse_timestamp_ms));
        let modified = file
            .mtime_ms()
            .or_else(|| mtime_ns.and_then(checked_mtime_ns_to_ms));
        let parts = [Some(PROVIDER), self.model.as_deref(), cwd.as_deref()];
        let detail = parts.into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let title = self.opening.into_title().or_else(|| thread_title(&stem));
        MigrationThread {
            source_path: format!("thread:{rel_path}"),
            thread_id: self.session_id.clone().unwrap_or(stem),
            title: title.unwrap_or_else(|| UNTITLED.to_owned()),
            project_key: None,
            workspace_root: cwd,
            provider: Some(PROVIDER.to_owned()),
            model: self.model,
            native_session_id: self.session_id,
            message_count: self.message_count.max(1),
            created_at: self.created_at,
            updated_at: latest_timestamp_rfc3339([written, modified]),
            detail: clip_clean(&detail, MAX_DETAIL_BYTES),
            outline: TreeOutline::default(),
            folder,
        }
    }
}
