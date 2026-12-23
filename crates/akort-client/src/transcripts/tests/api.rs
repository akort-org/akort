//! The calls existing consumers make on the map type this replaces, and the window state around them.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::support::{row, rows, text};
use crate::transcripts::older::PageToken;
use crate::transcripts::window::Coverage;
use crate::transcripts::{OlderState, ThreadWindow, Transcripts};
use crate::v1::TranscriptItem;

fn sample() -> BTreeMap<String, TranscriptItem> {
    BTreeMap::from([
        ("z".to_owned(), text("one", 1, "first")),
        ("a".to_owned(), text("one", 2, "second")),
        ("m".to_owned(), text("two", 1, "other")),
    ])
}

#[test]
fn it_reads_and_changes_like_the_map_it_replaces() {
    let mut transcript: Arc<Transcripts> = Arc::new(sample().into());
    let shared = Arc::clone(&transcript);
    let keys: Vec<String> = transcript.keys().cloned().collect();
    assert_eq!(keys, ["z", "a", "m"], "thread, then ordinal, then id");
    let key = &keys[0];
    assert_eq!(transcript.get(key).map(|item| item.ordinal), Some(1));
    let of_one = transcript
        .iter()
        .filter(|(_, item)| item.thread_id == "one");
    assert_eq!(
        of_one.map(|(key, _)| key.clone()).collect::<Vec<_>>(),
        ["z", "a"]
    );
    assert_eq!(
        transcript.values().next_back().map(|item| item.ordinal),
        Some(1)
    );

    Arc::make_mut(&mut transcript).insert("n".to_owned(), text("two", 2, "new"));
    Arc::make_mut(&mut transcript)
        .get_mut("n")
        .expect("n")
        .occurred_at = None;
    Arc::make_mut(&mut transcript).retain(|_, item| item.thread_id != "one");
    assert!(transcript.contains_key("n") && !transcript.contains_key("z"));
    assert!(transcript.thread("one").is_none(), "nothing is known of it");
    assert_eq!(
        transcript.threads().map(|(id, _)| id).collect::<Vec<_>>(),
        ["two"]
    );
    assert_eq!(*shared, sample().into_iter().collect());
    assert_eq!(Transcripts::default(), Transcripts::from(BTreeMap::new()));
    assert!(format!("{shared:?}").contains("second"));
}

#[test]
fn an_id_lives_in_one_thread() {
    let mut map: Transcripts = sample().into();
    let previous = map.insert("z".to_owned(), text("two", 9, "moved"));
    assert_eq!(previous.map(|item| item.ordinal), Some(1));
    assert_eq!(map.len(), 3);
    assert_eq!(map.thread("one").map(|window| window.len()), Some(1));
    map.get_mut("a").expect("a").thread_id = "two".to_owned();
    assert!(map.thread("one").is_none());
    assert_eq!(map.keys().collect::<Vec<_>>(), ["m", "a", "z"]);
    drop(map.get_mut("a"));
    assert!(map.get_mut("missing").is_none());
}

#[test]
fn an_equal_row_keeps_its_pointer() {
    let mut window = ThreadWindow::from_rows(rows(0..10));
    let before = window.clone();
    window.install(rows(0..10));
    let (id, item) = row("item-3", text("t", 3, "text"));
    window.upsert(id, item);
    assert!(window.diff(&before).is_unchanged());

    let mut map: Transcripts = sample().into();
    let before = map.clone();
    let previous = map.insert("z".to_owned(), text("one", 1, "first"));
    assert_eq!(previous.as_deref(), before.get("z"));
    let windows = map.threads().zip(before.threads());
    assert!(
        windows
            .into_iter()
            .all(|((_, a), (_, b))| Arc::ptr_eq(a, b))
    );
}

#[test]
fn trimming_forgets_the_older_page_it_cut_off() {
    let mut window = ThreadWindow::from_rows(rows(0..100));
    *window.older_mut() = OlderState {
        has_more: false,
        loading: true,
        error: Some("offline".to_owned()),
        page_token: Some(PageToken("next".to_owned())),
        ..OlderState::default()
    };
    assert_eq!(window.trim_front_to(100), 0);
    assert!(window.older().loading, "nothing was cut");
    assert_eq!(window.trim_front_to(40), 60);
    let cut = OlderState {
        has_more: true,
        ..OlderState::default()
    };
    assert_eq!(window.older(), &cut);
}

#[test]
fn an_emptied_window_stays_while_it_says_something() {
    let mut map: Transcripts = sample().into();
    let coverage = Coverage {
        epoch: Some(Arc::from("epoch")),
        generation: 4,
    };
    map.change_thread("two", |window| {
        window.set_coverage(coverage.clone());
        window.set_stale(true);
    });
    map.remove("m");
    let window = map.thread("two").expect("still resident");
    assert!(window.is_empty() && window.is_stale());
    assert_eq!(window.coverage(), &coverage);
    assert!(map.change_thread("three", |_| ()).is_none());
    assert!(map.remove_thread("two").is_some());
    assert_eq!(map.len(), 2);
}

#[test]
fn snapshots_cross_threads() {
    fn shareable<T: Send + Sync + 'static>() {}
    shareable::<Transcripts>();
    shareable::<crate::transcripts::ThreadSummaries>();
}
