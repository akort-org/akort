// SPDX-License-Identifier: AGPL-3.0-only
//! Reads one Codex rollout: what its start says it is, and its newest messages.

use serde_json::Value;

use super::super::dir::read_bounded_line;
use super::super::header::{
    HeadLine, HeadRecords, MAX_HEAD_BYTES, Opening, ReadBudget, is_managed_cwd,
};
use super::super::nest::{Child, ChildFormat, ChildHead, Identity, NodeKey, NodeKind, Recheck};
use super::super::session::{RawTurns, SessionFile, file_stem_of, named_folder, non_empty_str};
use super::super::time::{checked_mtime_ns_to_ms, latest_timestamp_rfc3339, parse_timestamp_ms};
use super::super::title::clip_clean;
use super::super::types::MigrationThread;
use super::super::{MAX_DETAIL_BYTES, MAX_HEADER_BYTES, MAX_JSONL_LINE_BYTES, MAX_TITLE_BYTES};
use super::{Found, Index};
use crate::error::{Rejection, invalid};
use crate::import::envelope::thread_title;
use crate::import::umcode::TreeOutline;

const PROVIDER: &str = "codex";
const UNTITLED: &str = "Untitled thread";

/// What the start of a rollout says it is.
pub(super) enum Rollout {
    Node {
        key: NodeKey,
        kind: NodeKind,
        /// Its earlier turns are in another file, which is not read.
        has_history_base: bool,
    },
    /// A readable file that holds no message.
    Empty,
    /// Its first record or its metadata cannot be read, so nothing is known about it.
    Unread,
}

impl Rollout {
    pub(super) fn read(
        file: &SessionFile,
        found: &Found,
        budget: &ReadBudget,
        index: &Index,
    ) -> Self {
        let records = budget.open(file, MAX_HEAD_BYTES);
        let Some(head) = records.ok().and_then(Head::read) else {
            return Self::Unread;
        };
        let meta = head.meta.as_ref();
        let has_history_base = meta.is_some_and(|meta| meta.has_history_base);
        // Files without metadata share stems such as `a`, so only the path tells them apart.
        let id = meta.and_then(|meta| meta.id.as_deref());
        let key = node_key(id.unwrap_or(&found.rel_path));
        match head.into_kind(file, found, index) {
            Some(kind) => Self::Node {
                key,
                kind,
                has_history_base,
            },
            None => Self::Empty,
        }
    }
}

fn node_key(id: &str) -> NodeKey {
    NodeKey::new("", id)
}

struct Meta {
    /// Missing only in files that are no subagent.
    id: Option<String>,
    subagent: Option<Subagent>,
    has_history_base: bool,
    is_umcode_originator: bool,
}

struct Subagent {
    parent_id: Option<String>,
    nickname: Option<String>,
    role: Option<String>,
}

impl Meta {
    /// `None` when there is nothing to read, or for a subagent without an id, which nothing could link.
    fn parse(payload: &Value) -> Option<Self> {
        if !payload.is_object() {
            return None;
        }
        let source = payload.get("source");
        let marker = source.and_then(|source| {
            let spellings = ["subagent", "subAgent"].into_iter();
            spellings
                .filter_map(|name| source.get(name))
                .find(|marker| !marker.is_null())
        });
        let names_parent = non_empty_str(payload.get("parent_thread_id")).is_some();
        let subagent = (marker.is_some() || names_parent).then(|| {
            let spawn = marker.and_then(|marker| marker.get("thread_spawn"));
            let spawn = spawn.unwrap_or(&Value::Null);
            let text = |name: &str| {
                let own = non_empty_str(spawn.get(name));
                own.or_else(|| non_empty_str(payload.get(name)))
                    .map(str::to_owned)
            };
            Subagent {
                parent_id: text("parent_thread_id"),
                nickname: text("agent_nickname"),
                role: text("agent_role"),
            }
        });
        let id = non_empty_str(payload.get("id")).map(str::to_owned);
        if id.is_none() && subagent.is_some() {
            return None;
        }
        let is_umcode_originator = non_empty_str(payload.get("originator"))
            .is_some_and(|originator| originator.eq_ignore_ascii_case("T3 Code"));
        Some(Self {
            id,
            subagent,
            has_history_base: payload
                .get("history_base")
                .is_some_and(|base| !base.is_null()),
            is_umcode_originator,
        })
    }
}

impl Subagent {
    fn identity(&self, id: &str) -> Identity {
        Identity {
            source_id: id.to_owned(),
            claim: self.parent_id.clone(),
        }
    }
}

fn is_meta(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("session_meta")
}

fn payload_of(record: &Value) -> &Value {
    record.get("payload").unwrap_or(&Value::Null)
}

/// Codex writes a message as a response item and again as an event; old files hold bare messages.
#[derive(Clone, Copy)]
enum Form {
    Response,
    Legacy,
    Event,
}

const FORMS: usize = 3;

#[derive(Clone, Copy)]
enum Speaker {
    User,
    Assistant,
    Developer,
}

struct Message {
    form: Form,
    speaker: Speaker,
    text: String,
}

impl Message {
    /// The message of a record that holds one with text.
    fn parse(record: &Value) -> Option<Self> {
        let payload = payload_of(record);
        let kind = payload.get("type").and_then(Value::as_str);
        let (form, speaker, text) = match record.get("type").and_then(Value::as_str) {
            Some("response_item") if kind == Some("message") => (
                Form::Response,
                speaker_of(payload)?,
                text_of(payload.get("content")),
            ),
            Some("event_msg") => {
                let speaker = match kind? {
                    "user_message" => Speaker::User,
                    "agent_message" => Speaker::Assistant,
                    _ => return None,
                };
                let text = payload.get("message").and_then(Value::as_str)?;
                (Form::Event, speaker, text.to_owned())
            }
            None | Some("message") => (
                Form::Legacy,
                speaker_of(record)?,
                text_of(record.get("content")),
            ),
            Some(_) => return None,
        };
        (!text.trim().is_empty()).then_some(Self {
            form,
            speaker,
            text,
        })
    }
}

fn speaker_of(message: &Value) -> Option<Speaker> {
    match message.get("role").and_then(Value::as_str)? {
        "user" => Some(Speaker::User),
        "assistant" => Some(Speaker::Assistant),
        "developer" => Some(Speaker::Developer),
        _ => None,
    }
}

fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("input_text" | "output_text" | "text")
                )
            })
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// What the first records of a readable rollout say.
#[derive(Default)]
struct Head {
    /// The first one only: a forked child repeats the metadata and history of its parent after its own.
    meta: Option<Meta>,
    /// What was read of the file up to `meta`.
    meta_bytes: u64,
    /// As named, and canonical.
    cwd: Option<(String, String)>,
    model: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    /// User and assistant messages in the counted start, by `Form`.
    counts: [u32; FORMS],
    has_later_message: bool,
    opening: Opening,
}

impl Head {
    fn read(mut records: HeadRecords<'_>) -> Option<Self> {
        let mut head = Self::default();
        let mut is_first = true;
        while let Some(line) = records.read_next(head.is_settled()) {
            match line {
                HeadLine::Record { value, counted } => {
                    let had_meta = head.meta.is_some();
                    head.take(&value, counted)?;
                    if !had_meta && head.meta.is_some() {
                        head.meta_bytes = records.charged();
                    }
                }
                HeadLine::Unread if is_first => return None,
                HeadLine::Unread => {}
            }
            is_first = false;
        }
        (!records.ran_out()).then_some(head)
    }

    fn is_managed(&self) -> bool {
        self.opening.is_managed()
            || self
                .meta
                .as_ref()
                .is_some_and(|meta| meta.is_umcode_originator)
    }

    /// A nameless file stays open, since a replay of another session may still follow.
    fn is_settled(&self) -> bool {
        let is_nameless = self.meta.as_ref().is_some_and(|meta| meta.id.is_none());
        let is_child = self
            .meta
            .as_ref()
            .is_some_and(|meta| meta.id.is_some() && meta.subagent.is_some());
        (self.opening.settled() || (!is_child && self.is_managed())) && !is_nameless
    }

    /// `None` when the record is the metadata of the file and cannot be read.
    fn take(&mut self, record: &Value, counted: bool) -> Option<()> {
        if let Some(at) = non_empty_str(record.get("timestamp")) {
            self.created_at.get_or_insert_with(|| at.to_owned());
            if counted {
                self.updated_at = Some(at.to_owned());
            }
        }
        let payload = payload_of(record);
        if is_meta(record) {
            if let Some(own) = &self.meta {
                // Metadata after a nameless one is the replay of another session: this file is a fork.
                return own.id.is_some().then_some(());
            }
            self.meta = Some(Meta::parse(payload)?);
            if self.created_at.is_none() {
                self.created_at = non_empty_str(payload.get("timestamp")).map(str::to_owned);
            }
        }
        if is_meta(record) || record.get("type").and_then(Value::as_str) == Some("turn_context") {
            if self.cwd.is_none() {
                self.cwd = named_folder(payload.get("cwd"));
            }
            if self.model.is_none() {
                self.model = non_empty_str(payload.get("model")).map(str::to_owned);
            }
            return Some(());
        }
        if let Some(message) = Message::parse(record) {
            if !matches!(message.speaker, Speaker::Assistant) {
                let content = payload.get("content").or_else(|| record.get("content"));
                self.opening.blocks(content);
            }
            self.hear(&message, counted);
        }
        Some(())
    }

    fn hear(&mut self, message: &Message, counted: bool) {
        match message.speaker {
            Speaker::User => self.opening.user(&message.text, true),
            Speaker::Assistant => self.opening.assistant(),
            Speaker::Developer => {
                self.opening.instructions(&message.text);
                return;
            }
        }
        if counted {
            let count = &mut self.counts[message.form as usize];
            *count = count.saturating_add(1);
        } else {
            self.has_later_message = true;
        }
    }

    /// `None` for a session without a message; a subagent stays, for it may have children.
    fn into_kind(mut self, file: &SessionFile, found: &Found, index: &Index) -> Option<NodeKind> {
        let subagent = self.meta.as_mut().and_then(|meta| meta.subagent.take());
        let id = self.meta.as_ref().and_then(|meta| meta.id.clone());
        if let (Some(id), Some(subagent)) = (id, subagent) {
            let identity = subagent.identity(&id);
            let named = index.get(&id).and_then(|entry| entry.title.clone());
            let prompt = self.opening.into_title();
            let nickname = subagent.nickname.as_deref().and_then(thread_title);
            return Some(NodeKind::Child(Box::new(ChildHead {
                parent: identity.claim.as_deref().map(node_key),
                identity,
                identity_bytes: self.meta_bytes,
                title: child_title(nickname, named.or(prompt)),
                role_name: subagent.role,
                provider: Some(PROVIDER.to_owned()),
                model: self.model,
                native_session_id: Some(id),
                created_at: self.created_at,
            })));
        }
        if self.is_managed() {
            return Some(NodeKind::Managed);
        }
        if is_managed_cwd(self.cwd.as_ref()) {
            self.message_count(file.len())?;
            return Some(NodeKind::Managed);
        }
        let ownership_unknown = self.opening.is_ownership_unknown();
        let thread = self.into_thread(file, found, index)?;
        Some(NodeKind::Root {
            thread: Box::new(thread),
            ownership_unknown,
        })
    }

    fn message_count(&self, file_len: u64) -> Option<u32> {
        let counted = self.counts.into_iter().find(|&count| count > 0);
        let is_known = self.meta.is_some() || self.cwd.is_some();
        let is_longer = is_known && file_len > MAX_HEADER_BYTES as u64;
        counted.or((self.has_later_message || is_longer).then_some(1))
    }

    fn into_thread(
        self,
        file: &SessionFile,
        found: &Found,
        index: &Index,
    ) -> Option<MigrationThread> {
        let message_count = self.message_count(file.len())?;
        let id = self.meta.and_then(|meta| meta.id);
        let stem = file_stem_of(&found.rel_path);
        let indexed = id.as_deref().and_then(|id| index.get(id));
        let indexed = indexed.or_else(|| index.get(&stem));

        let parsed = |at: Option<&String>| at.and_then(|at| parse_timestamp_ms(at));
        let header_ms =
            parsed(self.updated_at.as_ref()).or_else(|| parsed(self.created_at.as_ref()));
        let indexed_ms = parsed(indexed.and_then(|entry| entry.updated_at.as_ref()));
        let file_ms = file
            .mtime_ms()
            .or_else(|| checked_mtime_ns_to_ms(found.mtime_ns));

        let (folder, cwd) = self.cwd.unzip();
        let names = [Some(PROVIDER), self.model.as_deref(), cwd.as_deref()];
        let detail = names.into_iter().flatten().collect::<Vec<_>>().join(" · ");
        Some(MigrationThread {
            source_path: format!("thread:{}", found.rel_path),
            title: indexed
                .and_then(|entry| entry.title.clone())
                .or(self.opening.into_title())
                .or_else(|| thread_title(&stem))
                .unwrap_or_else(|| UNTITLED.to_owned()),
            detail: clip_clean(&detail, MAX_DETAIL_BYTES),
            thread_id: id.clone().unwrap_or(stem),
            project_key: None,
            workspace_root: cwd,
            provider: Some(PROVIDER.to_owned()),
            model: self.model,
            native_session_id: id,
            message_count,
            created_at: self.created_at,
            updated_at: latest_timestamp_rfc3339([header_ms, indexed_ms, file_ms]),
            outline: TreeOutline::default(),
            folder,
        })
    }
}

/// Both parts are clean already.
fn child_title(nickname: Option<String>, name: Option<String>) -> Option<String> {
    match (nickname, name) {
        (Some(nickname), Some(name)) => {
            Some(clip_clean(&format!("{nickname}: {name}"), MAX_TITLE_BYTES))
        }
        (nickname, name) => nickname.or(name),
    }
}

pub(super) struct RolloutFormat;

impl ChildFormat for RolloutFormat {
    fn recheck(&self, records: &mut HeadRecords<'_>, _: &Child) -> Recheck {
        let mut is_first = true;
        while let Some(line) = records.read_next(false) {
            match line {
                HeadLine::Record { value, .. } if is_meta(&value) => {
                    return match Meta::parse(payload_of(&value)) {
                        Some(Meta {
                            id: Some(id),
                            subagent: Some(subagent),
                            ..
                        }) => Recheck::Child(subagent.identity(&id)),
                        Some(_) => Recheck::Other,
                        None => Recheck::Unread,
                    };
                }
                HeadLine::Unread if is_first => return Recheck::Unread,
                HeadLine::Record { .. } | HeadLine::Unread => is_first = false,
            }
        }
        if is_first || records.ran_out() {
            Recheck::Unread
        } else {
            Recheck::Other
        }
    }

    fn turns(
        &self,
        file: &SessionFile,
        tail_bytes: u64,
        max_turns: usize,
    ) -> Result<RawTurns, Rejection> {
        newest_turns(file, tail_bytes, max_turns)
    }
}

/// The newest messages in the last `tail_bytes` of the file, all of the first form that has any.
pub(super) fn newest_turns(
    file: &SessionFile,
    tail_bytes: u64,
    max_turns: usize,
) -> Result<RawTurns, Rejection> {
    let (mut reader, cut) = file.tail(tail_bytes)?;
    let mut line = Vec::new();
    let mut read: [RawTurns; FORMS] = std::array::from_fn(|_| RawTurns::new(max_turns));

    while let Some(oversized) =
        read_bounded_line(&mut reader, &mut line, MAX_JSONL_LINE_BYTES).map_err(|_| invalid())?
    {
        if oversized {
            continue;
        }
        let Ok(record @ Value::Object(_)) = serde_json::from_slice(line.trim_ascii()) else {
            continue;
        };
        let Some(message) = Message::parse(&record) else {
            continue;
        };
        let role = match message.speaker {
            Speaker::User => "user",
            Speaker::Assistant => "assistant",
            Speaker::Developer => continue,
        };
        let created_at = non_empty_str(record.get("timestamp")).map(str::to_owned);
        read[message.form as usize].push(role, message.text, created_at);
    }

    let mut turns = read
        .into_iter()
        .find(|turns| turns.total > 0)
        .unwrap_or_else(|| RawTurns::new(max_turns));
    turns.cut = cut;
    Ok(turns)
}
