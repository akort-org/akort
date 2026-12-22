//! The newest loaded items of a thread, in order; "Show earlier" shows more of them.

use super::*;

pub(super) const DEFAULT_VISIBLE_ITEMS: usize = 60;
pub(super) const VISIBLE_ITEMS_STEP: usize = 60;

#[derive(Default)]
pub(super) struct TranscriptWindowState {
    visible_limits: HashMap<String, usize>,
}

impl Global for TranscriptWindowState {}

#[derive(Default)]
pub(super) struct TranscriptCacheState {
    snapshot_revision: Option<u64>,
    snapshot_transcript: Option<Arc<akort_client::Transcripts>>,
    threads: HashMap<String, Arc<Vec<String>>>,
    #[cfg(test)]
    pub(super) rebuild_count: usize,
}

impl Global for TranscriptCacheState {}

pub(super) fn visible_limit_for(thread_id: &str, cx: &App) -> usize {
    cx.try_global::<TranscriptWindowState>()
        .and_then(|state| state.visible_limits.get(thread_id).copied())
        .unwrap_or(DEFAULT_VISIBLE_ITEMS)
}

pub(super) fn ensure_visible_limit_at_least(thread_id: &str, min_visible: usize, cx: &mut App) {
    let state = cx.default_global::<TranscriptWindowState>();
    let entry = state
        .visible_limits
        .entry(thread_id.to_owned())
        .or_insert(DEFAULT_VISIBLE_ITEMS);
    if *entry < min_visible {
        *entry = min_visible;
    }
}

pub(super) fn expand_visible_limit(thread_id: &str, cx: &mut App) -> usize {
    let state = cx.default_global::<TranscriptWindowState>();
    let entry = state
        .visible_limits
        .entry(thread_id.to_owned())
        .or_insert(DEFAULT_VISIBLE_ITEMS);
    *entry = entry.saturating_add(VISIBLE_ITEMS_STEP);
    *entry
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TranscriptWindow<'a, T> {
    pub(super) visible: &'a [T],
    pub(super) hidden_count: usize,
    pub(super) start_index: usize,
}

pub(super) fn slice_transcript_tail<T>(
    items: &[T],
    visible_limit: usize,
) -> TranscriptWindow<'_, T> {
    let limit = visible_limit.max(1);
    let hidden_count = items.len().saturating_sub(limit);
    TranscriptWindow {
        visible: &items[hidden_count..],
        hidden_count,
        start_index: hidden_count,
    }
}

pub(super) fn earlier_items_label(hidden_count: usize) -> String {
    if hidden_count == 1 {
        "Show 1 earlier item".to_owned()
    } else {
        format!("Show {hidden_count} earlier items")
    }
}

pub(super) fn cmp_transcript_items(a: &v1::TranscriptItem, b: &v1::TranscriptItem) -> Ordering {
    let ts_of = |item: &v1::TranscriptItem| {
        item.occurred_at
            .as_ref()
            .map_or((0i64, 0i32), |t| (t.seconds, t.nanos))
    };
    let a_id = a.r#ref.as_ref().map_or("", |r| r.id.as_str());
    let b_id = b.r#ref.as_ref().map_or("", |r| r.id.as_str());
    a.ordinal
        .cmp(&b.ordinal)
        .then_with(|| ts_of(a).cmp(&ts_of(b)))
        .then_with(|| a_id.cmp(b_id))
}

pub(super) fn ordered_thread_transcript_keys(
    snapshot: &StoreSnapshot,
    thread_id: &str,
) -> Vec<String> {
    #[cfg(test)]
    crate::views::scale_counters::visited(
        crate::views::scale_counters::Surface::AgentChat,
        snapshot.transcript.len(),
    );
    let mut entries: Vec<(&String, &v1::TranscriptItem)> = snapshot
        .transcript
        .iter()
        .filter(|(_, item)| item.thread_id == thread_id)
        .collect();
    entries.sort_by(|(_, a), (_, b)| cmp_transcript_items(a, b));
    entries.into_iter().map(|(key, _)| key.clone()).collect()
}

pub(super) fn cached_thread_transcript_keys(
    snapshot: &StoreSnapshot,
    thread_id: &str,
    cx: &mut App,
) -> Arc<Vec<String>> {
    if let Some(state) = cx.try_global::<TranscriptCacheState>()
        && state
            .snapshot_transcript
            .as_ref()
            .is_some_and(|cached| Arc::ptr_eq(cached, &snapshot.transcript))
        && let Some(cached) = state.threads.get(thread_id)
    {
        return Arc::clone(cached);
    }
    let keys = Arc::new(ordered_thread_transcript_keys(snapshot, thread_id));
    let state = cx.default_global::<TranscriptCacheState>();
    let same_snapshot = state
        .snapshot_transcript
        .as_ref()
        .is_some_and(|cached| Arc::ptr_eq(cached, &snapshot.transcript));
    if !same_snapshot {
        state.snapshot_revision = Some(snapshot.revision);
        state.snapshot_transcript = Some(Arc::clone(&snapshot.transcript));
        state.threads.clear();
    }
    state
        .threads
        .insert(thread_id.to_owned(), Arc::clone(&keys));
    #[cfg(test)]
    {
        state.rebuild_count += 1;
    }
    keys
}

#[cfg(test)]
pub(super) fn ordered_thread_transcript<'a>(
    snapshot: &'a StoreSnapshot,
    thread_id: &str,
) -> Vec<&'a v1::TranscriptItem> {
    let mut items: Vec<&v1::TranscriptItem> = snapshot
        .transcript
        .values()
        .filter(|item| item.thread_id == thread_id)
        .collect();
    items.sort_by(|a, b| cmp_transcript_items(a, b));
    items
}
