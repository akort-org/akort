//! Which threads have older messages than the ones loaded.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_client::{AkortStore, Collection, InterestSpec, v1};
use tokio::sync::{Notify, mpsc};

use crate::common::{HookedClient, interest_live, scope, shadow, target, until, within};

fn open(store: &AkortStore, interest_id: &str, thread_id: &str, page_size: u32) {
    store.open_interest(InterestSpec {
        interest_id: interest_id.into(),
        collection: Collection::Transcript,
        target: v1::Target {
            thread_id: Some(thread_id.into()),
            ..target()
        },
        filter: String::new(),
        page_size,
    });
}

/// The newest `page_size` of `total` messages of the thread `request` names.
fn newest_page(request: &v1::ListTranscriptRequest, total: usize) -> v1::ListTranscriptResponse {
    let window = request.window.clone().unwrap_or_default();
    let thread_id = window.target.and_then(|t| t.thread_id).unwrap_or_default();
    let size = window.page.map_or(50, |page| page.page_size as usize);
    let first = total.saturating_sub(size);
    let row = |ordinal: usize| v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: format!("{thread_id}-{ordinal}"),
            revision: 1,
            environment_id: String::new(),
        }),
        thread_id: thread_id.clone(),
        ordinal: ordinal as u64,
        ..Default::default()
    };
    v1::ListTranscriptResponse {
        rows: (first..total).rev().map(row).collect(),
        page: Some(v1::PageInfo {
            has_more: first > 0,
            next_page_token: if first > 0 { "older" } else { "" }.into(),
            total_count_hint: None,
        }),
        ..Default::default()
    }
}

fn host(total: &Arc<AtomicUsize>) -> (Arc<HookedClient>, AkortStore) {
    let hooked = HookedClient::wrap(shadow().0, true);
    let total = total.clone();
    hooked.hooks.list_transcript.set(move |request| {
        let page = newest_page(&request, total.load(Ordering::SeqCst));
        Box::pin(async move { Ok(page) })
    });
    let store = AkortStore::new(hooked.clone(), scope());
    store.start();
    (hooked, store)
}

fn with_older(store: &AkortStore) -> Vec<String> {
    let snapshot = store.snapshot();
    snapshot.threads_with_older.iter().cloned().collect()
}

#[tokio::test]
async fn a_thread_longer_than_its_page_is_marked_until_a_load_reaches_its_start() {
    let total = Arc::new(AtomicUsize::new(60));
    let (_hooked, store) = host(&total);
    open(&store, "a", "t-a", 50);
    open(&store, "b", "t-b", 200);
    until(&store, |s| interest_live(s, "a") && interest_live(s, "b")).await;
    assert_eq!(with_older(&store), ["t-a"]);

    total.store(30, Ordering::SeqCst);
    open(&store, "a", "t-a", 50);
    until(&store, |s| interest_live(s, "a")).await;
    assert!(with_older(&store).is_empty());
    store.close();
}

#[tokio::test]
async fn a_short_page_of_a_fully_loaded_thread_hides_nothing() {
    let (hooked, store) = host(&Arc::new(AtomicUsize::new(100)));
    hooked.hooks.list_transcript.set(|request| {
        let mut page = newest_page(&request, 100);
        page.page.as_mut().expect("page info").total_count_hint = Some(100);
        Box::pin(async move { Ok(page) })
    });
    open(&store, "chat", "t-a", 200);
    until(&store, |s| interest_live(s, "chat")).await;
    open(&store, "pane", "t-a", 20);
    until(&store, |s| interest_live(s, "pane")).await;
    assert!(with_older(&store).is_empty(), "all 100 are loaded");
    store.close();
}

#[tokio::test]
async fn a_superseded_load_neither_marks_nor_clears() {
    let (hooked, store) = host(&Arc::new(AtomicUsize::new(30)));
    let (entered, mut on_load) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    hooked.hooks.list_transcript.set(move |request| {
        let page = newest_page(&request, 500);
        let (entered, gate) = (entered.clone(), gate.clone());
        Box::pin(async move {
            entered.send(()).ok();
            gate.notified().await;
            Ok(page)
        })
    });
    open(&store, "a", "t-a", 50);
    within(on_load.recv()).await.unwrap();
    hooked.hooks.list_transcript.set(|request| {
        let page = newest_page(&request, 30);
        Box::pin(async move { Ok(page) })
    });
    open(&store, "a", "t-a", 50);
    until(&store, |s| interest_live(s, "a")).await;
    release.notify_one();
    assert!(within(on_load.recv()).await.is_none(), "the old load ended");
    open(&store, "later", "t-b", 50);
    until(&store, |s| interest_live(s, "later")).await;
    assert!(with_older(&store).is_empty());
    assert_eq!(
        store.snapshot().thread_transcript("t-a").len(),
        30,
        "none of the old page's rows"
    );
    store.close();
}
