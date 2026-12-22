// SPDX-License-Identifier: AGPL-3.0-only
//! Which transcript rows redact together, and the bounded text around a page they redact with.

use std::collections::HashMap;

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use prost::Message;

use super::{MAX_AGENT_BEARER_LEN, body_text};
use crate::DaemonError;
use crate::harness::pool::is_bearer_char;
use crate::state::ref_id;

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
    let Some(Body::Text(seg)) = &item.body else {
        return RowClass::Independent;
    };
    let system_role = v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32;
    let owner_role = v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32;
    let agent_role = v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32;
    if matches!(seg.author_role, Some(r) if r == system_role || r == owner_role) {
        return RowClass::Independent;
    }
    if seg.author_role == Some(agent_role) {
        let id = ref_id(&item.r#ref);
        if let Some((attempt_key, seq)) = parse_attempt_ref(&id) {
            return RowClass::Attempt {
                key: AttemptKey {
                    attempt_key: attempt_key.to_owned(),
                    turn_id: item.turn_id.clone(),
                    author_id: seg.author_id.clone(),
                },
                seq,
            };
        }
    }
    RowClass::Adjacent(AdjacentKey {
        turn_id: item.turn_id.clone(),
        author_id: seg.author_id.clone(),
        author_role: seg.author_role,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RedactionGroup {
    pub(super) before: String,
    pub(super) members: Vec<usize>,
    pub(super) after: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SelectStats {
    pub(super) rows_visited: usize,
    pub(super) rows_decoded: usize,
    pub(super) attempt_lookups: usize,
    pub(super) scan_vm_steps: i64,
}

pub(super) fn collect_adjacent_before(
    rows: &[v1::TranscriptItem],
    anchor_key: &AdjacentKey,
) -> String {
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for row in rows.iter().rev() {
        match classify_row(row) {
            RowClass::Adjacent(ref key) if key == anchor_key => {}
            _ => break,
        }
        let text = body_text(row);
        if text.is_empty() {
            continue;
        }
        let taken = &text[text.ceil_char_boundary(text.len().saturating_sub(need))..];
        if taken.is_empty() {
            break;
        }
        pieces.push(taken);
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    pieces.iter().rev().copied().collect()
}

pub(super) fn collect_adjacent_after(
    rows: &[v1::TranscriptItem],
    anchor_key: &AdjacentKey,
) -> String {
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for row in rows {
        match classify_row(row) {
            RowClass::Adjacent(ref key) if key == anchor_key => {}
            _ => break,
        }
        let text = body_text(row);
        if text.is_empty() {
            continue;
        }
        let taken = &text[..text.floor_char_boundary(need)];
        if taken.is_empty() {
            break;
        }
        pieces.push(taken);
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    pieces.into_iter().collect()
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

pub(super) fn lookup_attempt_before(
    point_stmt: &mut rusqlite::Statement<'_>,
    thread_id: &str,
    key: &AttemptKey,
    first_seq: u64,
    stats: &mut SelectStats,
) -> Result<String, DaemonError> {
    use rusqlite::OptionalExtension;
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces: Vec<String> = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for seq in (1..first_seq).rev() {
        let id = format!("transcript-{}-{seq}", key.attempt_key);
        stats.attempt_lookups += 1;
        let Some(blob): Option<Vec<u8>> =
            point_stmt.query_row([&id], |row| row.get(0)).optional()?
        else {
            break;
        };
        crate::transcript_work::visited();
        crate::transcript_work::decoded();
        let item = v1::TranscriptItem::decode(blob.as_slice())?;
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
    use rusqlite::OptionalExtension;
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut out = String::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    let mut seq = last_seq;
    while let Some(next_seq) = seq.checked_add(1) {
        seq = next_seq;
        let id = format!("transcript-{}-{seq}", key.attempt_key);
        stats.attempt_lookups += 1;
        let Some(blob): Option<Vec<u8>> =
            point_stmt.query_row([&id], |row| row.get(0)).optional()?
        else {
            break;
        };
        crate::transcript_work::visited();
        crate::transcript_work::decoded();
        let item = v1::TranscriptItem::decode(blob.as_slice())?;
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

pub(super) fn build_redaction_groups(
    rows: &[v1::TranscriptItem],
    adjacent_before: &[v1::TranscriptItem],
    adjacent_after: &[v1::TranscriptItem],
) -> (Vec<RedactionGroup>, Vec<AttemptGroupMeta>) {
    let mut groups: Vec<RedactionGroup> = Vec::new();
    let mut attempt_groups: Vec<AttemptGroupMeta> = Vec::new();
    let mut open_attempts: HashMap<AttemptKey, usize> = HashMap::new();
    let mut prev_adjacent: Option<(AdjacentKey, usize)> = None;

    for (idx, row) in rows.iter().enumerate() {
        match classify_row(row) {
            RowClass::Attempt { key, seq } => {
                prev_adjacent = None;
                let merged = open_attempts.get(&key).copied().filter(|&meta_idx| {
                    attempt_groups[meta_idx].last_seq.checked_add(1) == Some(seq)
                });
                if let Some(meta_idx) = merged {
                    let meta = &mut attempt_groups[meta_idx];
                    meta.last_seq = seq;
                    groups[meta.group_idx].members.push(idx);
                } else {
                    let group_idx = groups.len();
                    groups.push(RedactionGroup {
                        before: String::new(),
                        members: vec![idx],
                        after: String::new(),
                    });
                    let meta_idx = attempt_groups.len();
                    attempt_groups.push(AttemptGroupMeta {
                        group_idx,
                        key: key.clone(),
                        first_seq: seq,
                        last_seq: seq,
                    });
                    open_attempts.insert(key, meta_idx);
                }
            }
            RowClass::Adjacent(key) => {
                if let Some((prev_key, group_idx)) = &prev_adjacent
                    && *prev_key == key
                {
                    groups[*group_idx].members.push(idx);
                } else {
                    let group_idx = groups.len();
                    groups.push(RedactionGroup {
                        before: String::new(),
                        members: vec![idx],
                        after: String::new(),
                    });
                    prev_adjacent = Some((key, group_idx));
                }
            }
            RowClass::Independent => {
                prev_adjacent = None;
                groups.push(RedactionGroup {
                    before: String::new(),
                    members: vec![idx],
                    after: String::new(),
                });
            }
        }
    }

    // Attach bounded adjacent lookaround only if the leading/trailing row is an `Adjacent` group.
    if let Some(first_row) = rows.first()
        && let RowClass::Adjacent(ref key) = classify_row(first_row)
        && let Some(group) = groups.iter_mut().find(|g| g.members.first() == Some(&0))
        && group_needs_before(rows, &group.members)
    {
        group.before = collect_adjacent_before(adjacent_before, key);
    }
    let last_idx = rows.len().saturating_sub(1);
    if let Some(last_row) = rows.last()
        && let RowClass::Adjacent(ref key) = classify_row(last_row)
        && let Some(group) = groups
            .iter_mut()
            .find(|g| g.members.last() == Some(&last_idx))
        && group_needs_after(rows, &group.members)
    {
        group.after = collect_adjacent_after(adjacent_after, key);
    }

    (groups, attempt_groups)
}
