//! The full-scan selection that index seeks replaced, kept as the oracle for `comparison`.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};

use akort_proto::MAX_TRANSCRIPT_READ_ITEMS;
use akort_proto::v1;
use akort_proto::v1::transcript_read_bounds::Start;
use prost::Message;

use super::TranscriptWindow;
use crate::DaemonError;
use crate::authz::cross_read::groups::{
    AdjacentKey, AttemptGroupMeta, AttemptKey, RedactionGroup, RowClass, SelectStats, classify_row,
    group_needs_after, group_needs_before, lookup_attempt_after, lookup_attempt_before,
};
use crate::authz::cross_read::{MAX_AGENT_BEARER_LEN, body_text};
use crate::harness::pool::is_bearer_char;

#[derive(Clone)]
struct KeyedBlob {
    key: (u64, usize),
    blob: Vec<u8>,
}

impl PartialEq for KeyedBlob {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for KeyedBlob {}

impl PartialOrd for KeyedBlob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KeyedBlob {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

fn peek_text_segment_is_empty(mut buf: &[u8]) -> Option<bool> {
    use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
    let mut non_empty = false;
    while !buf.is_empty() {
        let (tag, wire_type) = decode_key(&mut buf).ok()?;
        if tag == 2 && wire_type == WireType::LengthDelimited {
            let len = decode_varint(&mut buf).ok()? as usize;
            let _ = buf.get(..len)?;
            buf = &buf[len..];
            if len > 0 {
                non_empty = true;
            }
        } else {
            skip_field(wire_type, tag, &mut buf, DecodeContext::default()).ok()?;
        }
    }
    Some(!non_empty)
}

/// Fast zero-allocation protobuf header peek for `v1::TranscriptItem`: extracts `thread_id` (tag 2),
/// `ordinal` (tag 5), and whether the row is an empty `Body::Text` segment (tag 7 with empty text)
/// without decoding `body` strings or `attachments`.
fn peek_transcript_header(mut buf: &[u8]) -> Option<(&str, u64, bool)> {
    use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
    let mut thread_id: &str = "";
    let mut ordinal: u64 = 0;
    let mut is_empty_text = false;
    while !buf.is_empty() {
        let (tag, wire_type) = decode_key(&mut buf).ok()?;
        match (tag, wire_type) {
            (2, WireType::LengthDelimited) => {
                let len = decode_varint(&mut buf).ok()? as usize;
                let bytes = buf.get(..len)?;
                buf = &buf[len..];
                thread_id = std::str::from_utf8(bytes).ok()?;
            }
            (5, WireType::Varint) => {
                ordinal = decode_varint(&mut buf).ok()?;
            }
            (7, WireType::LengthDelimited) => {
                let len = decode_varint(&mut buf).ok()? as usize;
                let bytes = buf.get(..len)?;
                buf = &buf[len..];
                is_empty_text = peek_text_segment_is_empty(bytes)?;
            }
            _ => {
                skip_field(wire_type, tag, &mut buf, DecodeContext::default()).ok()?;
            }
        }
    }
    Some((thread_id, ordinal, is_empty_text))
}

fn push_smallest_evict(
    heap: &mut BinaryHeap<KeyedBlob>,
    cap: usize,
    entry: KeyedBlob,
) -> Option<KeyedBlob> {
    if cap == 0 {
        return Some(entry);
    }
    if heap.len() < cap {
        heap.push(entry);
        None
    } else if let Some(top) = heap.peek()
        && entry.key < top.key
    {
        let evicted = heap.pop();
        heap.push(entry);
        evicted
    } else {
        Some(entry)
    }
}

fn push_largest_evict(
    heap: &mut BinaryHeap<Reverse<KeyedBlob>>,
    cap: usize,
    entry: KeyedBlob,
) -> Option<KeyedBlob> {
    if cap == 0 {
        return Some(entry);
    }
    if heap.len() < cap {
        heap.push(Reverse(entry));
        None
    } else if let Some(Reverse(top)) = heap.peek()
        && entry.key > top.key
    {
        let evicted = heap.pop().map(|Reverse(k)| k);
        heap.push(Reverse(entry));
        evicted
    } else {
        Some(entry)
    }
}

fn collect_adjacent_before(rows: &[v1::TranscriptItem], anchor_key: &AdjacentKey) -> String {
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

fn collect_adjacent_after(rows: &[v1::TranscriptItem], anchor_key: &AdjacentKey) -> String {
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

fn build_redaction_groups(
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

/// Tracks the top-2 distinct `RowClass`es with the largest `(ordinal, idx)` keys among empty
/// `Body::Text` rows preceding the page. By pigeonhole, for any anchor `RowClass`, at least one
/// slot gives the exact highest-key foreign empty-row barrier in strict O(1) memory (`F314`/`F438`).
#[derive(Default)]
struct EmptyBarrierMax {
    slots: [Option<(RowClass, (u64, usize))>; 2],
}

impl EmptyBarrierMax {
    fn might_improve(&self, key: (u64, usize)) -> bool {
        self.slots[1].as_ref().is_none_or(|(_, k)| key > *k)
    }

    fn record(&mut self, class: RowClass, key: (u64, usize)) {
        for slot in &mut self.slots {
            if let Some((c, k)) = slot
                && *c == class
            {
                if key > *k {
                    *k = key;
                }
                self.sort_desc();
                return;
            }
        }
        if self.slots[1].as_ref().is_none_or(|(_, k)| key > *k) {
            self.slots[1] = Some((class, key));
            self.sort_desc();
        }
    }

    fn sort_desc(&mut self) {
        if let (Some((_, k0)), Some((_, k1))) = (&self.slots[0], &self.slots[1]) {
            if k1 > k0 {
                self.slots.swap(0, 1);
            }
        } else if self.slots[0].is_none() && self.slots[1].is_some() {
            self.slots.swap(0, 1);
        }
    }

    fn barrier_for(&self, anchor: &RowClass) -> Option<(u64, usize)> {
        self.slots
            .iter()
            .flatten()
            .find(|(class, _)| class != anchor)
            .map(|(_, key)| *key)
    }
}

/// Mirror of [`EmptyBarrierMax`] tracking the bottom-2 distinct `RowClass`es with the smallest
/// keys among empty `Body::Text` rows following the page.
#[derive(Default)]
struct EmptyBarrierMin {
    slots: [Option<(RowClass, (u64, usize))>; 2],
}

impl EmptyBarrierMin {
    fn might_improve(&self, key: (u64, usize)) -> bool {
        self.slots[1].as_ref().is_none_or(|(_, k)| key < *k)
    }

    fn record(&mut self, class: RowClass, key: (u64, usize)) {
        for slot in &mut self.slots {
            if let Some((c, k)) = slot
                && *c == class
            {
                if key < *k {
                    *k = key;
                }
                self.sort_asc();
                return;
            }
        }
        if self.slots[1].as_ref().is_none_or(|(_, k)| key < *k) {
            self.slots[1] = Some((class, key));
            self.sort_asc();
        }
    }

    fn sort_asc(&mut self) {
        if let (Some((_, k0)), Some((_, k1))) = (&self.slots[0], &self.slots[1]) {
            if k1 < k0 {
                self.slots.swap(0, 1);
            }
        } else if self.slots[0].is_none() && self.slots[1].is_some() {
            self.slots.swap(0, 1);
        }
    }

    fn barrier_for(&self, anchor: &RowClass) -> Option<(u64, usize)> {
        self.slots
            .iter()
            .flatten()
            .find(|(class, _)| class != anchor)
            .map(|(_, key)| *key)
    }
}

/// The page, its lookaround and its redaction groups as a scan of every row in the thread selects them.
pub(super) fn select_by_full_scan(
    sql: &rusqlite::Connection,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> Result<(TranscriptWindow, SelectStats), DaemonError> {
    let max_items = bounds.max_items.unwrap_or(MAX_TRANSCRIPT_READ_ITEMS) as usize;
    let mut stats = SelectStats::default();
    let mut newest: Option<u64> = None;

    let mut page_blobs: Vec<KeyedBlob>;
    let mut before_heap: BinaryHeap<Reverse<KeyedBlob>> = BinaryHeap::new();
    let mut after_heap: BinaryHeap<KeyedBlob> = BinaryHeap::new();
    let mut before_empty = EmptyBarrierMax::default();
    let mut after_empty = EmptyBarrierMin::default();
    let mut tail_after_blobs: Option<Vec<KeyedBlob>> = None;

    let record_before_empty = |tracker: &mut EmptyBarrierMax,
                               key: (u64, usize),
                               blob: &[u8]|
     -> Result<(), DaemonError> {
        if tracker.might_improve(key) {
            crate::transcript_work::decoded();
            let item = v1::TranscriptItem::decode(blob)?;
            tracker.record(classify_row(&item), key);
        }
        Ok(())
    };
    let record_after_empty = |tracker: &mut EmptyBarrierMin,
                              key: (u64, usize),
                              blob: &[u8]|
     -> Result<(), DaemonError> {
        if tracker.might_improve(key) {
            crate::transcript_work::decoded();
            let item = v1::TranscriptItem::decode(blob)?;
            tracker.record(classify_row(&item), key);
        }
        Ok(())
    };

    let mut stmt = sql.prepare_cached(
        "SELECT id, body FROM transcript_items WHERE thread_id = ?1 ORDER BY ordinal, id",
    )?;
    stmt.reset_status(rusqlite::StatementStatus::VmStep);

    match bounds.start {
        Some(Start::Tail(tail)) => {
            let tail_len = tail as usize;
            let mut tail_heap: BinaryHeap<Reverse<KeyedBlob>> = BinaryHeap::with_capacity(tail_len);
            let mut rows = stmt.query([thread_id])?;
            let mut idx = 0usize;
            while let Some(row) = rows.next()? {
                stats.rows_visited += 1;
                crate::transcript_work::visited();
                let cur_idx = idx;
                idx += 1;
                let blob = row
                    .get_ref(1)?
                    .as_bytes()
                    .map_err(|_| DaemonError::Invalid("transcript body must be BLOB".into()))?;
                let Some((row_thread, ordinal, empty_text)) = peek_transcript_header(blob) else {
                    continue;
                };
                if row_thread != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(ordinal, |n| n.max(ordinal)));
                let key = (ordinal, cur_idx);
                let enters_tail = tail_heap.len() < tail_len
                    || tail_heap.peek().is_some_and(|Reverse(top)| key > top.key);
                if enters_tail {
                    if let Some(evicted) = push_largest_evict(
                        &mut tail_heap,
                        tail_len,
                        KeyedBlob {
                            key,
                            blob: blob.to_vec(),
                        },
                    ) {
                        if peek_transcript_header(&evicted.blob).is_some_and(|(_, _, e)| e) {
                            record_before_empty(&mut before_empty, evicted.key, &evicted.blob)?;
                        } else {
                            push_largest_evict(&mut before_heap, MAX_AGENT_BEARER_LEN, evicted);
                        }
                    }
                } else if empty_text {
                    record_before_empty(&mut before_empty, key, blob)?;
                } else {
                    let enters_before = before_heap.len() < MAX_AGENT_BEARER_LEN
                        || before_heap.peek().is_some_and(|Reverse(top)| key > top.key);
                    if enters_before {
                        push_largest_evict(
                            &mut before_heap,
                            MAX_AGENT_BEARER_LEN,
                            KeyedBlob {
                                key,
                                blob: blob.to_vec(),
                            },
                        );
                    }
                }
            }
            let mut tail_items: Vec<KeyedBlob> =
                tail_heap.into_iter().map(|Reverse(k)| k).collect();
            tail_items.sort_unstable_by_key(|k| k.key);
            if tail_items.len() > max_items {
                tail_after_blobs = Some(tail_items.split_off(max_items));
            } else {
                tail_after_blobs = Some(Vec::new());
            }
            page_blobs = tail_items;
        }
        Some(Start::AfterOrdinal(after)) => {
            let mut page_heap: BinaryHeap<KeyedBlob> = BinaryHeap::with_capacity(max_items);
            let mut rows = stmt.query([thread_id])?;
            let mut idx = 0usize;
            while let Some(row) = rows.next()? {
                stats.rows_visited += 1;
                crate::transcript_work::visited();
                let cur_idx = idx;
                idx += 1;
                let blob = row
                    .get_ref(1)?
                    .as_bytes()
                    .map_err(|_| DaemonError::Invalid("transcript body must be BLOB".into()))?;
                let Some((row_thread, ordinal, empty_text)) = peek_transcript_header(blob) else {
                    continue;
                };
                if row_thread != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(ordinal, |n| n.max(ordinal)));
                let key = (ordinal, cur_idx);
                if ordinal <= after {
                    if empty_text {
                        record_before_empty(&mut before_empty, key, blob)?;
                    } else {
                        let enters_before = before_heap.len() < MAX_AGENT_BEARER_LEN
                            || before_heap.peek().is_some_and(|Reverse(top)| key > top.key);
                        if enters_before {
                            push_largest_evict(
                                &mut before_heap,
                                MAX_AGENT_BEARER_LEN,
                                KeyedBlob {
                                    key,
                                    blob: blob.to_vec(),
                                },
                            );
                        }
                    }
                    continue;
                }
                let enters_page = page_heap.len() < max_items
                    || page_heap.peek().is_some_and(|top| key < top.key);
                if enters_page {
                    if let Some(evicted) = push_smallest_evict(
                        &mut page_heap,
                        max_items,
                        KeyedBlob {
                            key,
                            blob: blob.to_vec(),
                        },
                    ) {
                        if peek_transcript_header(&evicted.blob).is_some_and(|(_, _, e)| e) {
                            record_after_empty(&mut after_empty, evicted.key, &evicted.blob)?;
                        } else {
                            push_smallest_evict(&mut after_heap, MAX_AGENT_BEARER_LEN, evicted);
                        }
                    }
                } else if empty_text {
                    record_after_empty(&mut after_empty, key, blob)?;
                } else {
                    let enters_after = after_heap.len() < MAX_AGENT_BEARER_LEN
                        || after_heap.peek().is_some_and(|top| key < top.key);
                    if enters_after {
                        push_smallest_evict(
                            &mut after_heap,
                            MAX_AGENT_BEARER_LEN,
                            KeyedBlob {
                                key,
                                blob: blob.to_vec(),
                            },
                        );
                    }
                }
            }
            page_blobs = page_heap.into_vec();
            page_blobs.sort_unstable_by_key(|k| k.key);
        }
        None => {
            let mut page_heap: BinaryHeap<KeyedBlob> = BinaryHeap::with_capacity(max_items);
            let mut rows = stmt.query([thread_id])?;
            let mut idx = 0usize;
            while let Some(row) = rows.next()? {
                stats.rows_visited += 1;
                crate::transcript_work::visited();
                let cur_idx = idx;
                idx += 1;
                let blob = row
                    .get_ref(1)?
                    .as_bytes()
                    .map_err(|_| DaemonError::Invalid("transcript body must be BLOB".into()))?;
                let Some((row_thread, ordinal, empty_text)) = peek_transcript_header(blob) else {
                    continue;
                };
                if row_thread != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(ordinal, |n| n.max(ordinal)));
                let key = (ordinal, cur_idx);
                let enters_page = page_heap.len() < max_items
                    || page_heap.peek().is_some_and(|top| key < top.key);
                if enters_page {
                    if let Some(evicted) = push_smallest_evict(
                        &mut page_heap,
                        max_items,
                        KeyedBlob {
                            key,
                            blob: blob.to_vec(),
                        },
                    ) {
                        if peek_transcript_header(&evicted.blob).is_some_and(|(_, _, e)| e) {
                            record_after_empty(&mut after_empty, evicted.key, &evicted.blob)?;
                        } else {
                            push_smallest_evict(&mut after_heap, MAX_AGENT_BEARER_LEN, evicted);
                        }
                    }
                } else if empty_text {
                    record_after_empty(&mut after_empty, key, blob)?;
                } else {
                    let enters_after = after_heap.len() < MAX_AGENT_BEARER_LEN
                        || after_heap.peek().is_some_and(|top| key < top.key);
                    if enters_after {
                        push_smallest_evict(
                            &mut after_heap,
                            MAX_AGENT_BEARER_LEN,
                            KeyedBlob {
                                key,
                                blob: blob.to_vec(),
                            },
                        );
                    }
                }
            }
            page_blobs = page_heap.into_vec();
            page_blobs.sort_unstable_by_key(|k| k.key);
        }
    }
    stats.scan_vm_steps = i64::from(stmt.get_status(rusqlite::StatementStatus::VmStep));
    drop(stmt);

    let decode_blob =
        |blob: &[u8], stats: &mut SelectStats| -> Result<v1::TranscriptItem, DaemonError> {
            stats.rows_decoded += 1;
            crate::transcript_work::decoded();
            Ok(v1::TranscriptItem::decode(blob)?)
        };

    let mut rows: Vec<v1::TranscriptItem> = Vec::with_capacity(page_blobs.len());
    for entry in &page_blobs {
        rows.push(decode_blob(&entry.blob, &mut stats)?);
    }
    if rows.is_empty() {
        return Ok((
            TranscriptWindow {
                thread_id: thread_id.to_owned(),
                rows: Vec::new(),
                groups: Vec::new(),
                newest,
            },
            stats,
        ));
    }

    // Only decode bounded adjacent lookaround rows when the leading/trailing row is an `Adjacent`
    // row (Attempt rows use O(log N) PK lookups and Independent rows need zero lookaround),
    // stopping at any foreign-speaker/turn/role empty-row barrier.
    let adjacent_before = if let Some(first) = rows.first()
        && let class @ RowClass::Adjacent(_) = classify_row(first)
    {
        let barrier = before_empty.barrier_for(&class);
        let mut blobs: Vec<KeyedBlob> = before_heap
            .into_iter()
            .map(|Reverse(k)| k)
            .filter(|k| barrier.is_none_or(|b| k.key > b))
            .collect();
        blobs.sort_unstable_by_key(|k| k.key);
        let mut decoded = Vec::with_capacity(blobs.len());
        for entry in &blobs {
            decoded.push(decode_blob(&entry.blob, &mut stats)?);
        }
        decoded
    } else {
        Vec::new()
    };

    let adjacent_after = if let Some(last) = rows.last()
        && let class @ RowClass::Adjacent(_) = classify_row(last)
    {
        let blobs: Vec<KeyedBlob> = match tail_after_blobs {
            Some(extra) => extra,
            None => {
                let barrier = after_empty.barrier_for(&class);
                let mut items: Vec<KeyedBlob> = after_heap
                    .into_iter()
                    .filter(|k| barrier.is_none_or(|b| k.key < b))
                    .collect();
                items.sort_unstable_by_key(|k| k.key);
                items
            }
        };
        let mut decoded = Vec::with_capacity(blobs.len());
        for entry in &blobs {
            decoded.push(decode_blob(&entry.blob, &mut stats)?);
        }
        decoded
    } else {
        Vec::new()
    };

    let (mut groups, attempt_groups) =
        build_redaction_groups(&rows, &adjacent_before, &adjacent_after);

    if !attempt_groups.is_empty() {
        let mut point_stmt =
            sql.prepare_cached("SELECT body FROM transcript_items WHERE id = ?1")?;
        for meta in attempt_groups {
            let group = &mut groups[meta.group_idx];
            if meta.first_seq > 1 && group_needs_before(&rows, &group.members) {
                group.before = lookup_attempt_before(
                    &mut point_stmt,
                    thread_id,
                    &meta.key,
                    meta.first_seq,
                    &mut stats,
                )?;
            }
            if group_needs_after(&rows, &group.members) {
                group.after = lookup_attempt_after(
                    &mut point_stmt,
                    thread_id,
                    &meta.key,
                    meta.last_seq,
                    &mut stats,
                )?;
            }
        }
    }

    Ok((
        TranscriptWindow {
            thread_id: thread_id.to_owned(),
            rows,
            groups,
            newest,
        },
        stats,
    ))
}
