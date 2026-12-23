//! One thread of numbered messages, delivered live or as the newest page.

use std::sync::Arc;

use super::helpers::reference;
use crate::store::State;
use crate::store::transcript_tail::TranscriptTail;
use crate::sync::{Collection, InterestSpec};
use crate::transcripts::ThreadWindow;
use crate::v1;
use crate::v1::event::Change;
use crate::v1::transcript_item::Body;

pub(super) const THREAD: &str = "th";

pub(super) fn message(ordinal: u64, revision: u64, author: &str) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: reference("transcript", &format!("m-{ordinal}"), revision),
        thread_id: THREAD.into(),
        turn_id: format!("turn-{ordinal}"),
        ordinal,
        occurred_at: Some(prost_types::Timestamp {
            seconds: 1_000 + ordinal as i64,
            nanos: 0,
        }),
        body: Some(Body::Text(v1::TextSegment {
            author_id: author.into(),
            text: format!("message {ordinal} v{revision}"),
            ..Default::default()
        })),
        ..Default::default()
    }
}

pub(super) fn messages(ordinals: impl IntoIterator<Item = u64>) -> Vec<v1::TranscriptItem> {
    let row = |ordinal| message(ordinal, 1, "agent");
    ordinals.into_iter().map(row).collect()
}

pub(super) fn deliver(state: &mut State, change: Change, request_id: Option<&str>) {
    state.apply_event(v1::Event {
        client_request_id: request_id.map(str::to_owned),
        change: Some(change),
        ..Default::default()
    });
}

pub(super) fn deliver_rows(state: &mut State, ordinals: impl IntoIterator<Item = u64>) {
    for item in messages(ordinals) {
        deliver(state, Change::TranscriptItem(item), None);
    }
}

pub(super) fn delete(state: &mut State, ordinal: u64) {
    let row = reference("transcript", &format!("m-{ordinal}"), 0).unwrap();
    deliver(state, Change::Deleted(row), None);
}

/// Installs `rows` as the newest page of a load issued now; its token names its first row.
pub(super) fn install(state: &mut State, rows: Vec<v1::TranscriptItem>, has_more: bool) {
    let generation = state.begin_refresh();
    install_at(state, rows, has_more, generation);
}

pub(super) fn install_at(
    state: &mut State,
    rows: Vec<v1::TranscriptItem>,
    has_more: bool,
    generation: u64,
) {
    let spec = InterestSpec {
        interest_id: "chat".into(),
        collection: Collection::Transcript,
        target: v1::Target {
            thread_id: Some(THREAD.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    };
    let first = rows.iter().map(|row| row.ordinal).min().unwrap_or(0);
    let page = v1::PageInfo {
        has_more,
        next_page_token: if has_more {
            format!("before-{first}")
        } else {
            String::new()
        },
        total_count_hint: None,
    };
    let tail = TranscriptTail::of(&spec, rows, Some(page)).expect("a whole thread");
    state.note_transcript_tail(tail, generation);
}

pub(super) fn window(state: &State) -> &Arc<ThreadWindow> {
    state.view.transcript.thread(THREAD).expect("resident")
}

/// The loaded ordinals, after checking what must agree with the window.
pub(super) fn loaded(state: &State) -> Vec<u64> {
    let window = window(state);
    assert_eq!(
        window.older().has_more,
        state.view.threads_with_older.contains(THREAD)
    );
    let newest = window.newest_key();
    let summary = state.view.thread_summaries.get(THREAD);
    assert_eq!(summary.and_then(|summary| summary.newest()), newest);
    window.rows().map(|row| row.ordinal).collect()
}

pub(super) fn token(state: &State) -> Option<String> {
    let token = window(state).older().page_token.clone();
    token.map(|token| token.0)
}
