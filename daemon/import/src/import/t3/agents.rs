// SPDX-License-Identifier: AGPL-3.0-only
//! Loads the transcripts and identities of the kept child agents.
#![allow(dead_code)]

#[cfg(test)]
mod tests;
mod text;

use self::text::{
    Messages, SubText, TITLE_WINDOW_BYTES, bounded_turn, non_blank, note, status_suffix, title,
};
use super::provider::{ResolvedProvider, resolve_provider_info};
use super::raw::{AgentSource, KeptAgent, RawGroup, RawSub, RawThread, SourceStatus, TurnShare};
use super::reader::{Query, Reader, messages_unreadable};
use super::roles::{Role, Roles};
use super::schema::Schema;
use crate::error::{Rejection, invalid};
use crate::import::snapshots::{MAX_RECORD_BYTES, MigrationTurn};
use crate::import::umcode::LoadedAgent;

const SUBAGENTS: &str = "orchestration_v2_projection_subagents";
const MAX_CHILD_TURN_BYTES: usize = 16 * 1024;

pub(super) fn load_agents(
    main: &Reader<'_>,
    schema: &Schema,
    roles: &Roles<'_>,
    group: &RawGroup,
    kept: &[KeptAgent],
    share: &TurnShare,
) -> Result<Vec<LoadedAgent>, Rejection> {
    let loader = Loader {
        main,
        schema,
        share: *share,
        turn_cap: MAX_CHILD_TURN_BYTES.min(share.bytes / 2),
    };
    let mut totals = Totals::default();
    let mut agents = Vec::with_capacity(kept.len());
    for agent in kept {
        let (thread, sub) = resolve(group, agent.source)?;
        let role = roles.of(thread
            .map(|thread| thread.id.as_str())
            .or_else(|| sub.and_then(|sub| sub.child_thread.as_deref())));
        totals.count_role(&role);
        agents.push(loader.load(agent, thread, sub, &role, &mut totals)?);
    }
    totals.warn();
    Ok(agents)
}

fn resolve(
    group: &RawGroup,
    source: AgentSource,
) -> Result<(Option<&RawThread>, Option<&RawSub>), Rejection> {
    let (thread, sub) = match source {
        AgentSource::Thread { thread, sub } => (Some(thread), sub),
        AgentSource::SubOnly { sub } => (None, Some(sub)),
    };
    let found = (
        thread.and_then(|index| group.threads.get(index)),
        sub.and_then(|index| group.subs.get(index)),
    );
    if found.0.is_some() != thread.is_some() || found.1.is_some() != sub.is_some() {
        tracing::error!(reason = "umcode_tree_invalid", rule = "agent_source");
        return Err(invalid());
    }
    Ok(found)
}

/// Sums over one call, so each reason is logged once.
#[derive(Default)]
struct Totals {
    messages_found: usize,
    messages_kept: usize,
    shortened: usize,
    unreadable: usize,
    texts_unread: usize,
    roles_unknown: usize,
    roles_missing: usize,
}

impl Totals {
    fn count_role(&mut self, role: &Role) {
        match (role.mapped, &role.slug) {
            (true, _) => {}
            (false, Some(_)) => self.roles_unknown += 1,
            (false, None) => self.roles_missing += 1,
        }
    }

    fn warn(&self) {
        if self.messages_kept < self.messages_found || self.shortened > 0 {
            tracing::warn!(
                reason = "umcode_child_turns_capped",
                found = self.messages_found,
                kept = self.messages_kept,
                shortened = self.shortened,
                unreadable = self.unreadable
            );
        }
        if self.texts_unread > 0 {
            tracing::warn!(
                reason = "umcode_subagent_text_unread",
                count = self.texts_unread
            );
        }
        if self.roles_unknown > 0 || self.roles_missing > 0 {
            tracing::warn!(
                reason = "umcode_role_unknown",
                count = self.roles_unknown,
                without_role = self.roles_missing
            );
        }
    }
}

struct Loader<'a> {
    main: &'a Reader<'a>,
    schema: &'a Schema,
    share: TurnShare,
    /// At most half of the share, so a prompt and the newest message always fit together.
    turn_cap: usize,
}

impl Loader<'_> {
    fn load(
        &self,
        agent: &KeptAgent,
        thread: Option<&RawThread>,
        sub: Option<&RawSub>,
        role: &Role,
        totals: &mut Totals,
    ) -> Result<LoadedAgent, Rejection> {
        let source_id = match (thread, sub) {
            (Some(thread), _) => thread.id.clone(),
            (None, Some(sub)) => format!("subagent:{}", sub.id),
            (None, None) => return Err(invalid()),
        };
        let text = sub.map(|sub| self.sub_text(sub)).unwrap_or_default();
        let mut messages = match thread {
            Some(thread) => self.messages(&thread.id)?,
            None => Messages::default(),
        };
        let info = match thread {
            Some(thread) => resolve_provider_info(
                self.main,
                self.schema,
                &thread.id,
                thread.provider_thread.as_deref(),
            )?,
            None => ResolvedProvider::default(),
        };
        let status = sub.map_or(SourceStatus::Unknown, |sub| sub.status);
        let title = title(&text, thread, sub, status_suffix(status));

        let mut prompt = None;
        if messages.earlier > 0 || messages.turns.is_empty() {
            let started = sub.and_then(|sub| sub.started_at.clone());
            prompt = self.text_turn("user", text.prompt.as_deref(), started);
        }
        if let Some((prompt, _)) = &prompt {
            self.make_room(prompt.text.len(), &mut messages);
        }
        let mut result = None;
        if messages.turns.is_empty() {
            let ended = sub.map(|sub| sub.updated_at.clone());
            result = self.text_turn("assistant", text.result.as_deref(), ended);
        }
        let texts: Vec<(MigrationTurn, bool)> = prompt
            .into_iter()
            .chain(std::mem::take(&mut messages.turns))
            .chain(result)
            .collect();
        messages.shortened = texts.iter().filter(|(_, cut)| *cut).count();
        totals.messages_found += messages.total;
        totals.messages_kept += messages.total - messages.earlier - messages.unreadable;
        totals.shortened += messages.shortened;
        totals.unreadable += messages.unreadable;
        totals.texts_unread += usize::from(text.unread);

        let note = note(thread, sub, &text, role, &messages);
        let mut turns: Vec<MigrationTurn> = texts.into_iter().map(|(turn, _)| turn).collect();
        turns.push(note);
        Ok(LoadedAgent {
            source_id,
            parent: agent.parent,
            title,
            role_key: role.key,
            failed: status == SourceStatus::Failed,
            provider: info
                .provider
                .or_else(|| non_blank(thread.and_then(|thread| thread.instance.clone()))),
            model: info
                .model
                .or_else(|| non_blank(thread.and_then(|thread| thread.model.clone())))
                .or_else(|| non_blank(text.model)),
            native_session_id: info.native_session_id,
            turns,
        })
    }

    fn sub_text(&self, sub: &RawSub) -> SubText {
        let unread = SubText {
            unread: true,
            ..Default::default()
        };
        if !(self.schema.has(SUBAGENTS, "subagent_id")
            && self.schema.has(SUBAGENTS, "payload_json"))
        {
            return unread;
        }
        let sql = format!(
            "SELECT {prompt}, {result}, {title},
                    CASE WHEN json_valid(payload_json)
                         THEN substr(CAST(json_extract(payload_json, '$.model') AS TEXT), 1, 256) END,
                    CASE WHEN json_valid(payload_json)
                         THEN COALESCE(json_type(payload_json, '$.remoteChild'), 'null') <> 'null'
                         ELSE 0 END,
                    NOT COALESCE(json_valid(payload_json), 0)
             FROM {SUBAGENTS} WHERE subagent_id = ?1",
            prompt = json_text_sql("prompt", "?2"),
            result = json_text_sql("result", "?2"),
            title = json_text_sql("title", "?3"),
        );
        let query = Query {
            name: "subagent_text",
            sql: &sql,
        };
        let args: [&dyn rusqlite::ToSql; 3] =
            [&sub.id, &window(self.turn_cap), &window(TITLE_WINDOW_BYTES)];
        let read = self.main.content_one(query, &args, |row| {
            Ok(SubText {
                prompt: row.get(0)?,
                result: row.get(1)?,
                title: row.get(2)?,
                model: row.get(3)?,
                remote: row.get(4)?,
                unread: row.get(5)?,
            })
        });
        // The reader has already warned about a refused or failed statement.
        read.ok().flatten().unwrap_or(unread)
    }

    /// The newest messages within the share, from the first table that has any.
    fn messages(&self, thread_id: &str) -> Result<Messages, Rejection> {
        for source in message_sources(self.schema) {
            let count = Query {
                name: source.name,
                sql: &source.count,
            };
            let total: i64 = self
                .main
                .content_one(count, &[&thread_id], |row| row.get(0))
                .map_err(messages_unreadable)?
                .unwrap_or(0);
            if total > 0 {
                let total = usize::try_from(total).unwrap_or(usize::MAX);
                return self.newest(&source, thread_id, total);
            }
        }
        Ok(Messages::default())
    }

    /// Copies a row out of SQLite only while the share has room.
    fn newest(
        &self,
        source: &MessageSource,
        thread_id: &str,
        total: usize,
    ) -> Result<Messages, Rejection> {
        let mut out = Messages {
            total,
            ..Default::default()
        };
        let query = Query {
            name: source.name,
            sql: &source.newest,
        };
        let mut left = self.share.bytes;
        let mut visited = 0;
        let mut full = false;
        let limit = i64::try_from(self.share.turns).unwrap_or(i64::MAX);
        self.main
            .content_rows(
                query,
                &[&thread_id, &limit, &window(self.turn_cap)],
                |row| {
                    if full {
                        return Ok(());
                    }
                    let Some(bytes) = row.get::<_, Option<Vec<u8>>>(2)? else {
                        visited += 1;
                        out.unreadable += 1;
                        return Ok(());
                    };
                    let (turn, cut) = bounded_turn(
                        &row.get::<_, String>(0)?,
                        &bytes,
                        row.get(1)?,
                        self.turn_cap,
                    );
                    let size = turn.as_ref().map_or(0, |turn| turn.text.len());
                    if size > left {
                        full = true;
                        return Ok(());
                    }
                    left -= size;
                    visited += 1;
                    out.turns.extend(turn.map(|turn| (turn, cut)));
                    Ok(())
                },
            )
            .map_err(messages_unreadable)?;
        out.turns.reverse();
        out.earlier = total.saturating_sub(visited);
        Ok(out)
    }

    fn text_turn(
        &self,
        role: &str,
        bytes: Option<&[u8]>,
        at: Option<String>,
    ) -> Option<(MigrationTurn, bool)> {
        let (turn, cut) = bounded_turn(role, bytes?, at, self.turn_cap);
        turn.map(|turn| (turn, cut))
    }

    /// Drops the oldest messages until `reserved` more bytes fit in the share.
    fn make_room(&self, reserved: usize, messages: &mut Messages) {
        let mut size: usize = messages.turns.iter().map(|(turn, _)| turn.text.len()).sum();
        let mut dropped = 0;
        for (turn, _) in &messages.turns {
            if size + reserved <= self.share.bytes {
                break;
            }
            size -= turn.text.len();
            dropped += 1;
        }
        messages.turns.drain(..dropped);
        messages.earlier += dropped;
    }
}

/// Count and newest-first statements of one message table, with the filter and order of `load_one_thread`.
struct MessageSource {
    name: &'static str,
    count: String,
    newest: String,
}

fn message_sources(schema: &Schema) -> Vec<MessageSource> {
    let v2_text = format!(
        "CASE WHEN length(CAST(payload_json AS BLOB)) <= {MAX_RECORD_BYTES} THEN
           CASE WHEN json_valid(payload_json) THEN COALESCE({}, x'') END END",
        json_text_sql("text", "?3")
    );
    [
        (
            "child_messages_v2",
            "orchestration_v2_projection_messages",
            "payload_json",
            "streaming",
            v2_text.as_str(),
        ),
        (
            "child_messages_v1",
            "projection_thread_messages",
            "text",
            "is_streaming",
            "substr(CAST(text AS BLOB), 1, ?3)",
        ),
    ]
    .into_iter()
    .filter(|(_, table, body, ..)| {
        ["thread_id", "role", body]
            .iter()
            .all(|column| schema.has(table, column))
    })
    .map(|(name, table, _, streaming, text)| {
        let settled = if schema.has(table, streaming) {
            format!(" AND COALESCE({streaming}, 0) = 0")
        } else {
            String::new()
        };
        let from = format!(
            "FROM {table} WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){settled}"
        );
        let tie_break = if schema.has(table, "message_id") {
            "message_id DESC"
        } else {
            "rowid DESC"
        };
        let by_time = if schema.has(table, "created_at") {
            "created_at DESC, "
        } else {
            ""
        };
        MessageSource {
            name,
            count: format!("SELECT COUNT(*) {from}"),
            newest: format!(
                "SELECT lower(role), {created}, {text} {from} ORDER BY {by_time}{tie_break} LIMIT ?2",
                created = schema.text(table, "created_at"),
            ),
        }
    })
    .collect()
}

/// One byte over the limit, so a cut text can be told from one that just fits.
fn window(limit: usize) -> i64 {
    i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX)
}

/// The first `limit` bytes of a JSON string field; NULL when it is not a string.
fn json_text_sql(field: &str, limit: &str) -> String {
    format!(
        "CASE WHEN json_valid(payload_json) THEN
           CASE WHEN json_type(payload_json, '$.{field}') = 'text'
                THEN substr(CAST(json_extract(payload_json, '$.{field}') AS BLOB), 1, {limit}) END END"
    )
}
