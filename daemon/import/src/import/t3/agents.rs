// SPDX-License-Identifier: AGPL-3.0-only
//! Loads the transcripts and identities of the kept child agents.

#[cfg(test)]
mod tests;
mod text;

use self::text::{Messages, SubText, non_blank, note, status_suffix, title};
use super::provider::{ResolvedProvider, resolve_provider_info};
use super::raw::{AgentSource, KeptAgent, RawGroup, RawSub, RawThread, SourceStatus, TurnShare};
use super::reader::{Query, Reader};
use super::roles::{Role, Roles};
use super::schema::Schema;
use super::threads::bounds::{TITLE_BYTES, window_sql};
use super::threads::sql::{id_columns, payload_text};
use super::turns::{Message, MessageSource, bounded_turn, message_sources};
use crate::error::{Rejection, invalid};
use crate::import::snapshots::MigrationTurn;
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
    totals: &mut AgentTotals,
) -> Result<Vec<LoadedAgent>, Rejection> {
    let loader = Loader {
        main,
        schema,
        share: *share,
        turn_cap: MAX_CHILD_TURN_BYTES.min(share.bytes / 2),
    };
    let mut agents = Vec::with_capacity(kept.len());
    for agent in kept {
        let (thread, sub) = resolve(group, agent.source)?;
        let id = thread
            .map(|thread| thread.id.as_str())
            .or_else(|| sub.and_then(|sub| sub.child_thread.as_deref()));
        let role = roles.of(id);
        // Only a thread can have a role, and only the fork database knows it.
        if roles.known() && id.is_some() {
            totals.count_role(&role);
        }
        agents.push(loader.load(agent, thread, sub, &role, totals)?);
    }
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

/// Sums over the missions of one import, so each reason is logged once.
#[derive(Default)]
pub(super) struct AgentTotals {
    messages_found: usize,
    messages_kept: usize,
    /// Some thread has more messages than were counted.
    more: bool,
    shortened: usize,
    unreadable: usize,
    texts_unread: usize,
    roles_unknown: usize,
    roles_missing: usize,
}

impl AgentTotals {
    fn count_role(&mut self, role: &Role) {
        match (role.mapped, &role.slug) {
            (true, _) => {}
            (false, Some(_)) => self.roles_unknown += 1,
            (false, None) => self.roles_missing += 1,
        }
    }

    pub(super) fn warn(&self) {
        if self.messages_kept < self.messages_found || self.more || self.shortened > 0 {
            tracing::warn!(
                reason = "umcode_child_turns_capped",
                found = self.messages_found,
                kept = self.messages_kept,
                found_is_minimum = self.more,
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
        totals: &mut AgentTotals,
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
        if messages.earlier > 0 || messages.more || messages.turns.is_empty() {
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
        totals.more |= messages.more;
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
        let ([model], long_model) = id_columns([payload_text("$.model")]);
        let sql = format!(
            "SELECT {prompt}, {result}, {title}, {model},
                    CASE WHEN json_valid(payload_json)
                         THEN COALESCE(json_type(payload_json, '$.remoteChild'), 'null') <> 'null'
                         ELSE 0 END,
                    NOT COALESCE(json_valid(payload_json), 0), {long_model}
             FROM {SUBAGENTS} WHERE subagent_id = ?1",
            prompt = window_sql(&payload_text("$.prompt"), self.turn_cap),
            result = window_sql(&payload_text("$.result"), self.turn_cap),
            title = window_sql(&payload_text("$.title"), TITLE_BYTES),
        );
        let query = Query {
            name: "subagent_text",
            sql: &sql,
        };
        let read = self.main.content_one(query, &[&sub.id], |row| {
            self.main
                .ids_too_long("subagent_text", usize::from(row.get::<_, bool>(6)?));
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
        for source in message_sources(self.schema, self.turn_cap) {
            let total = source.count(self.main, thread_id)?;
            if total.rows > 0 {
                let mut messages = self.newest(&source, thread_id, total.rows)?;
                messages.more = total.more;
                return Ok(messages);
            }
        }
        Ok(Messages::default())
    }

    /// Keeps messages, newest first, until the first one that does not fit in the share.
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
        let mut left = self.share.bytes;
        let mut visited = 0;
        let mut full = false;
        source.each_newest(self.main, thread_id, self.share.turns, |message| {
            match message {
                _ if full => return,
                Message::Turn(turn, _) if turn.text.len() > left => {
                    full = true;
                    return;
                }
                Message::Turn(turn, cut) => {
                    left -= turn.text.len();
                    out.turns.push((turn, cut));
                }
                Message::Blank => {}
                Message::Unreadable => out.unreadable += 1,
            }
            visited += 1;
        })?;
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
