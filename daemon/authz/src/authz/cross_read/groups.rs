// SPDX-License-Identifier: AGPL-3.0-only
//! Which transcript rows redact together, and the bounded text around a page they redact with.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::ControlFlow;

use akort_daemon_kernel::redact::is_bearer_char;
use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use prost::Message;

use super::{MAX_AGENT_BEARER_LEN, body_text, free_text};
use crate::DaemonError;
use crate::state::ref_id;
use crate::storage::codec;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct AttemptKey {
    pub(super) attempt_key: String,
    pub(super) turn_id: String,
    pub(super) author_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AdjacentKey {
    pub(super) turn_id: String,
    pub(super) author_id: String,
    pub(super) author_role: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RowClass {
    /// Streamed agent output from `harness::transcript::write_in_tx` (`transcript-{attempt}-{seq}`):
    /// consecutive `seq` values of the same attempt stay linked across intervening events from
    /// other sources, and break only on a non-Text row of the same attempt (such as `Output::Tool`).
    Attempt { key: AttemptKey, seq: u64 },
    /// Legacy/synthetic `Body::Text` rows without attempt provenance (excluding system and owner
    /// notices): only immediately adjacent matching rows join.
    Adjacent(AdjacentKey),
    /// Independent row (`System` notice, `Owner` message, `Tool`, `Spawn`, `Approval`, `Marker`,
    /// `Evidence`, `Handoff`, or `None`): always redacted strictly standalone.
    Independent,
}

pub(super) fn parse_attempt_ref(id: &str) -> Option<(&str, u64)> {
    let rest = id.strip_prefix("transcript-")?;
    let (attempt_key, seq_str) = rest.rsplit_once('-')?;
    if attempt_key.is_empty() || seq_str.is_empty() {
        return None;
    }
    let seq = seq_str.parse::<u64>().ok().filter(|n| *n >= 1)?;
    Some((attempt_key, seq))
}

pub(super) fn classify_row(item: &v1::TranscriptItem) -> RowClass {
    classify(&item.r#ref, &item.turn_id, item.body.as_ref())
}

fn classify(reference: &Option<v1::Ref>, turn_id: &str, body: Option<&Body>) -> RowClass {
    let Some(Body::Text(seg)) = body else {
        return RowClass::Independent;
    };
    let system_role = v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32;
    let owner_role = v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32;
    let agent_role = v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32;
    if matches!(seg.author_role, Some(r) if r == system_role || r == owner_role) {
        return RowClass::Independent;
    }
    if seg.author_role == Some(agent_role) {
        let id = ref_id(reference);
        if let Some((attempt_key, seq)) = parse_attempt_ref(&id) {
            return RowClass::Attempt {
                key: AttemptKey {
                    attempt_key: attempt_key.to_owned(),
                    turn_id: turn_id.to_owned(),
                    author_id: seg.author_id.clone(),
                },
                seq,
            };
        }
    }
    RowClass::Adjacent(AdjacentKey {
        turn_id: turn_id.to_owned(),
        author_id: seg.author_id.clone(),
        author_role: seg.author_role,
    })
}

/// The fields of a stored row that decide how it redacts; attachments and citations are skipped unread.
#[derive(Clone, PartialEq, Message)]
pub(super) struct SpokenRow {
    #[prost(message, optional, tag = "1")]
    r#ref: Option<v1::Ref>,
    #[prost(string, tag = "3")]
    turn_id: String,
    #[prost(oneof = "Body", tags = "7, 8, 9, 10, 11, 12, 13")]
    body: Option<Body>,
}

impl SpokenRow {
    pub(super) fn class(&self) -> RowClass {
        classify(&self.r#ref, &self.turn_id, self.body.as_ref())
    }

    pub(super) fn text(&self) -> &str {
        free_text(self.body.as_ref())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RedactionGroup {
    pub(super) before: String,
    pub(super) members: Vec<usize>,
    pub(super) after: String,
}

impl RedactionGroup {
    fn of(row: usize) -> Self {
        Self {
            members: vec![row],
            ..Self::default()
        }
    }

    pub(super) fn attach(&mut self, side: Side, text: String) {
        match side {
            Side::Before => self.before = text,
            Side::After => self.after = text,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct SelectStats {
    pub(super) rows_decoded: usize,
    pub(super) attempt_lookups: usize,
}

/// Which edge of a page a lookaround leaves from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Before,
    After,
}

/// Text of the anchor's class gathered row by row outwards from a page edge, as far as a secret can reach.
pub(super) struct Lookaround<'k> {
    side: Side,
    anchor: &'k AdjacentKey,
    /// Bytes a secret touching the page can still extend over.
    need: usize,
    pieces: Vec<String>,
    /// Empty rows since the last text.
    silence: usize,
    pub(super) longest_silence: usize,
}

impl<'k> Lookaround<'k> {
    pub(super) fn new(side: Side, anchor: &'k AdjacentKey) -> Self {
        Self {
            side,
            anchor,
            need: MAX_AGENT_BEARER_LEN,
            pieces: Vec::new(),
            silence: 0,
            longest_silence: 0,
        }
    }

    /// Takes the next row outwards; breaks once no row past it can change the page's redaction.
    pub(super) fn visit(&mut self, class: &RowClass, text: &str) -> ControlFlow<()> {
        if !matches!(class, RowClass::Adjacent(key) if key == self.anchor) {
            return ControlFlow::Break(());
        }
        if text.is_empty() {
            self.silence += 1;
            self.longest_silence = self.longest_silence.max(self.silence);
            return ControlFlow::Continue(());
        }
        self.silence = 0;
        let taken = match self.side {
            Side::Before => &text[text.ceil_char_boundary(text.len().saturating_sub(self.need))..],
            Side::After => &text[..text.floor_char_boundary(self.need)],
        };
        self.need -= taken.len();
        self.pieces.push(taken.to_owned());
        let delimited = taken.contains(|c| !is_bearer_char(c));
        if self.need == 0 || delimited || taken.len() < text.len() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    pub(super) fn into_text(mut self) -> String {
        if self.side == Side::Before {
            self.pieces.reverse();
        }
        self.pieces.concat()
    }
}

pub(super) fn group_needs_before(rows: &[v1::TranscriptItem], members: &[usize]) -> bool {
    for &idx in members {
        let text = body_text(&rows[idx]);
        if text.is_empty() {
            continue;
        }
        return text.chars().next().is_some_and(is_bearer_char);
    }
    false
}

pub(super) fn group_needs_after(rows: &[v1::TranscriptItem], members: &[usize]) -> bool {
    for &idx in members.iter().rev() {
        let text = body_text(&rows[idx]);
        if text.is_empty() {
            continue;
        }
        return text.chars().next_back().is_some_and(is_bearer_char);
    }
    false
}

/// The statement both attempt lookups take.
pub(super) const POINT_ROW: &str = "SELECT id, codec, body FROM transcript_items WHERE id = ?1";

/// The decoded body of a row selected as `id, codec, body`.
pub(super) fn stored_body<'r>(row: &'r rusqlite::Row<'_>) -> Result<Cow<'r, [u8]>, DaemonError> {
    let id = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
    let stored = row.get_ref(2)?.as_blob().map_err(rusqlite::Error::from)?;
    codec::decode(&format_args!("transcript {id}"), row.get(1)?, stored)
}

fn stored_item(
    point_stmt: &mut rusqlite::Statement<'_>,
    id: &str,
) -> Result<Option<v1::TranscriptItem>, DaemonError> {
    let mut rows = point_stmt.query([id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    crate::transcript_work::visited();
    crate::transcript_work::decoded();
    Ok(Some(v1::TranscriptItem::decode(&*stored_body(row)?)?))
}

pub(super) fn lookup_attempt_before(
    point_stmt: &mut rusqlite::Statement<'_>,
    thread_id: &str,
    key: &AttemptKey,
    first_seq: u64,
    stats: &mut SelectStats,
) -> Result<String, DaemonError> {
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces: Vec<String> = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for seq in (1..first_seq).rev() {
        let id = format!("transcript-{}-{seq}", key.attempt_key);
        stats.attempt_lookups += 1;
        let Some(item) = stored_item(point_stmt, &id)? else {
            break;
        };
        if item.thread_id != thread_id {
            break;
        }
        match classify_row(&item) {
            RowClass::Attempt {
                key: ref found_key,
                seq: found_seq,
            } if found_key == key && found_seq == seq => {}
            _ => break,
        }
        let text = body_text(&item);
        if text.is_empty() {
            continue;
        }
        let taken = &text[text.ceil_char_boundary(text.len().saturating_sub(need))..];
        if taken.is_empty() {
            break;
        }
        pieces.push(taken.to_owned());
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    let mut out = String::new();
    for piece in pieces.into_iter().rev() {
        out.push_str(&piece);
    }
    Ok(out)
}

pub(super) fn lookup_attempt_after(
    point_stmt: &mut rusqlite::Statement<'_>,
    thread_id: &str,
    key: &AttemptKey,
    last_seq: u64,
    stats: &mut SelectStats,
) -> Result<String, DaemonError> {
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut out = String::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    let mut seq = last_seq;
    while let Some(next_seq) = seq.checked_add(1) {
        seq = next_seq;
        let id = format!("transcript-{}-{seq}", key.attempt_key);
        stats.attempt_lookups += 1;
        let Some(item) = stored_item(point_stmt, &id)? else {
            break;
        };
        if item.thread_id != thread_id {
            break;
        }
        match classify_row(&item) {
            RowClass::Attempt {
                key: ref found_key,
                seq: found_seq,
            } if found_key == key && found_seq == seq => {}
            _ => break,
        }
        let text = body_text(&item);
        if text.is_empty() {
            continue;
        }
        let taken = &text[..text.floor_char_boundary(need)];
        if taken.is_empty() {
            break;
        }
        out.push_str(taken);
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    Ok(out)
}

pub(super) struct AttemptGroupMeta {
    pub(super) group_idx: usize,
    pub(super) key: AttemptKey,
    pub(super) first_seq: u64,
    pub(super) last_seq: u64,
}

/// How a page's rows redact together, and what each group still needs from outside the page.
pub(super) struct Grouping {
    pub(super) groups: Vec<RedactionGroup>,
    pub(super) attempts: Vec<AttemptGroupMeta>,
    /// Groups of adjacent rows at a page edge whose edge text a secret may cross, by index.
    pub(super) edges: Vec<(Side, usize, AdjacentKey)>,
}

pub(super) fn group_rows(rows: &[v1::TranscriptItem]) -> Grouping {
    let mut groups: Vec<RedactionGroup> = Vec::new();
    let mut attempts: Vec<AttemptGroupMeta> = Vec::new();
    let mut open_attempts: HashMap<AttemptKey, usize> = HashMap::new();
    let mut prev_adjacent: Option<(AdjacentKey, usize)> = None;
    let mut edges = Vec::new();

    for (idx, row) in rows.iter().enumerate() {
        match classify_row(row) {
            RowClass::Attempt { key, seq } => {
                prev_adjacent = None;
                let merged = open_attempts
                    .get(&key)
                    .copied()
                    .filter(|&meta_idx| attempts[meta_idx].last_seq.checked_add(1) == Some(seq));
                if let Some(meta_idx) = merged {
                    let meta = &mut attempts[meta_idx];
                    meta.last_seq = seq;
                    groups[meta.group_idx].members.push(idx);
                } else {
                    open_attempts.insert(key.clone(), attempts.len());
                    attempts.push(AttemptGroupMeta {
                        group_idx: groups.len(),
                        key,
                        first_seq: seq,
                        last_seq: seq,
                    });
                    groups.push(RedactionGroup::of(idx));
                }
            }
            RowClass::Adjacent(key) => match &prev_adjacent {
                Some((prev_key, group_idx)) if *prev_key == key => {
                    groups[*group_idx].members.push(idx);
                }
                _ => {
                    prev_adjacent = Some((key, groups.len()));
                    groups.push(RedactionGroup::of(idx));
                }
            },
            RowClass::Independent => {
                prev_adjacent = None;
                groups.push(RedactionGroup::of(idx));
            }
        }
    }

    if let Some(first) = rows.first()
        && let RowClass::Adjacent(key) = classify_row(first)
        && group_needs_before(rows, &groups[0].members)
    {
        edges.push((Side::Before, 0, key));
    }
    if let Some((key, group_idx)) = prev_adjacent
        && group_needs_after(rows, &groups[group_idx].members)
    {
        edges.push((Side::After, group_idx, key));
    }

    Grouping {
        groups,
        attempts,
        edges,
    }
}
