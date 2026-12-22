//! Loading the messages before a thread's window.

use std::sync::Arc;

use akort_client::v1::event::Change;
use akort_client::{
    AkortStore, ClientError, Collection, InterestSpec, LoadOlder, StoreSnapshot, v1,
};
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc};

use crate::common::{HookedClient, interest_live, scope, shadow, target, until, within};

const THREAD: &str = "t-a";
const CHAT: &str = "chat";

fn row(ordinal: u64) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: format!("m-{ordinal:04}"),
            revision: 1,
            environment_id: String::new(),
        }),
        thread_id: THREAD.into(),
        ordinal,
        ..Default::default()
    }
}

/// Serves a thread of messages `1..=total`; a token names the first row of the page before it.
fn serve(request: &v1::ListTranscriptRequest, total: u64) -> v1::ListTranscriptResponse {
    let window = request.window.clone().unwrap_or_default();
    assert_eq!(window.direction, Some(v1::Direction::Backward as i32));
    let page = window.page.unwrap_or_default();
    let end = page.page_token.parse().unwrap_or(total + 1);
    let first = end.saturating_sub(page.page_size.into()).max(1);
    let thread_id = window.target.and_then(|t| t.thread_id).unwrap_or_default();
    let row = |ordinal| {
        let mut row = row(ordinal);
        if thread_id != THREAD {
            row.thread_id = thread_id.clone();
            row.r#ref.as_mut().expect("named").id = format!("{thread_id}-{ordinal}");
        }
        row
    };
    v1::ListTranscriptResponse {
        rows: (first..end).rev().map(row).collect(),
        page: Some(v1::PageInfo {
            has_more: first > 1,
            next_page_token: if first > 1 {
                first.to_string()
            } else {
                String::new()
            },
            total_count_hint: Some(total),
        }),
        ..Default::default()
    }
}

fn answer(hooked: &HookedClient, total: u64) {
    hooked.hooks.list_transcript.set(move |request| {
        let page = serve(&request, total);
        Box::pin(async move { Ok(page) })
    });
}

/// A store whose chat loaded the newest `page_size` of `total` messages.
async fn opened(total: u64, page_size: u32) -> (Arc<HookedClient>, AkortStore) {
    let hooked = HookedClient::wrap(shadow().0, true);
    answer(&hooked, total);
    let store = AkortStore::new(hooked.clone(), scope());
    store.start();
    reopen(&store, page_size).await;
    (hooked, store)
}

async fn reopen(store: &AkortStore, page_size: u32) {
    store.open_interest(InterestSpec {
        interest_id: CHAT.into(),
        collection: Collection::Transcript,
        target: v1::Target {
            thread_id: Some(THREAD.into()),
            ..target()
        },
        filter: String::new(),
        page_size,
    });
    until(store, |s| interest_live(s, CHAT)).await;
}

fn ends(snapshot: &StoreSnapshot) -> (u64, u64, usize) {
    let window = snapshot.transcript.thread(THREAD).expect("resident");
    let ordinal = |index| window.row(index).expect("a row").ordinal;
    assert_eq!(
        window.older().has_more,
        snapshot.threads_with_older.contains(THREAD)
    );
    (ordinal(0), ordinal(window.len() - 1), window.len())
}

fn older(snapshot: &StoreSnapshot) -> akort_client::OlderState {
    let window = snapshot.transcript.thread(THREAD).expect("resident");
    window.older().clone()
}

/// Holds every page until `release`; the receiver gets the token each one was asked with.
fn gate(hooked: &HookedClient, total: u64) -> (mpsc::UnboundedReceiver<String>, Arc<Notify>) {
    let (entered, asked) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    hooked.hooks.list_transcript.set(move |request| {
        let page = serve(&request, total);
        let token = request.window.and_then(|window| window.page);
        entered.send(token.unwrap_or_default().page_token).ok();
        let gate = gate.clone();
        Box::pin(async move {
            gate.notified().await;
            Ok(page)
        })
    });
    (asked, release)
}

#[tokio::test]
async fn older_pages_reach_the_first_message() {
    let (_hooked, store) = opened(120, 40).await;
    assert_eq!(ends(&store.snapshot()), (81, 120, 40));
    let load = || within(store.load_older(THREAD));
    assert_eq!(load().await, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(ends(&store.snapshot()), (31, 120, 90));
    assert_eq!(load().await, Ok(LoadOlder::Loaded { rows: 30 }));
    assert_eq!(ends(&store.snapshot()), (1, 120, 120));
    assert!(store.snapshot().threads_with_older.is_empty());
    assert_eq!(load().await, Ok(LoadOlder::NothingOlder));
    assert_eq!(
        within(store.load_older("unknown")).await,
        Ok(LoadOlder::NotResident)
    );
    store.close();
}

#[tokio::test]
async fn one_load_runs_per_thread_and_shows() {
    let (hooked, store) = opened(120, 40).await;
    let (mut asked, release) = gate(&hooked, 120);
    let first = tokio::spawn(store.load_older(THREAD));
    assert_eq!(within(asked.recv()).await.as_deref(), Some("81"));
    assert!(older(&store.snapshot()).loading);
    assert_eq!(
        within(store.load_older(THREAD)).await,
        Ok(LoadOlder::AlreadyLoading)
    );
    release.notify_one();
    assert_eq!(
        within(first).await.unwrap(),
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    assert!(!older(&store.snapshot()).loading);
    store.close();
}

#[tokio::test]
async fn a_failed_load_shows_until_the_next_try() {
    let (hooked, store) = opened(120, 40).await;
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let fail = |error: ClientError| {
        let tokens = tokens.clone();
        hooked.hooks.list_transcript.set(move |request| {
            let page = request.window.and_then(|window| window.page);
            tokens.lock().push(page.unwrap_or_default().page_token);
            let error = error.clone();
            Box::pin(async move { Err(error) })
        });
    };
    let lost = ClientError::Transport("lost".into());
    fail(lost.clone());
    assert_eq!(within(store.load_older(THREAD)).await, Err(lost.clone()));
    let shown = older(&store.snapshot());
    assert_eq!(shown.error, Some(lost.to_string()));
    assert!(shown.has_more && !shown.loading);

    let refused = ClientError::InvalidArgument("page_token belongs to another query".into());
    fail(refused.clone());
    assert_eq!(within(store.load_older(THREAD)).await, Err(refused));
    assert_eq!(*tokens.lock(), ["81", "81"]);

    answer(&hooked, 120);
    let load = within(store.load_older(THREAD)).await;
    assert_eq!(load, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(ends(&store.snapshot()), (31, 120, 90));
    assert_eq!(older(&store.snapshot()).error, None);
    store.close();
}

#[tokio::test]
async fn a_dropped_call_ends_its_load() {
    let (hooked, store) = opened(120, 40).await;
    let (mut asked, _release) = gate(&hooked, 120);
    let load = tokio::spawn(store.load_older(THREAD));
    within(asked.recv()).await.unwrap();
    load.abort();
    assert!(within(load).await.unwrap_err().is_cancelled());
    assert!(!older(&store.snapshot()).loading);
    answer(&hooked, 120);
    assert_eq!(
        within(store.load_older(THREAD)).await,
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    store.close();
}

#[tokio::test]
async fn a_page_for_a_replaced_window_is_dropped() {
    let (hooked, store) = opened(120, 40).await;
    let (mut asked, release) = gate(&hooked, 120);
    let load = tokio::spawn(store.load_older(THREAD));
    within(asked.recv()).await.unwrap();
    answer(&hooked, 900);
    reopen(&store, 40).await;
    assert_eq!(ends(&store.snapshot()), (861, 900, 40));
    release.notify_one();
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    assert_eq!(ends(&store.snapshot()), (861, 900, 40));
    store.close();
}

#[tokio::test]
async fn a_live_window_pages_older_and_is_confirmed_by_it() {
    let (hooked, store) = opened(120, 40).await;
    let mut live = row(7);
    live.thread_id = "t-live".into();
    hooked
        .push_delta(CHAT, 1, Change::TranscriptItem(live))
        .await;
    until(&store, |s| s.transcript.thread("t-live").is_some()).await;
    assert_eq!(
        within(store.load_older("t-live")).await,
        Ok(LoadOlder::Loaded { rows: 51 })
    );
    let snapshot = store.snapshot();
    let window = snapshot.transcript.thread("t-live").expect("resident");
    assert!(!window.is_stale() && window.older().has_more);
    store.close();
}

/// Deltas wait while a page loads and are applied with it, which makes one batch of them.
#[tokio::test]
async fn a_sent_row_and_its_receipt_appear_in_one_snapshot() {
    let (hooked, store) = opened(120, 40).await;
    let (mut asked, release) = gate(&hooked, 120);
    store.open_interest(InterestSpec {
        interest_id: "second".into(),
        collection: Collection::Transcript,
        target: v1::Target {
            thread_id: Some(THREAD.into()),
            ..target()
        },
        filter: String::new(),
        page_size: 40,
    });
    within(asked.recv()).await.unwrap();

    let mut sent = row(121);
    let result = sent.r#ref.clone();
    sent.body = Some(v1::transcript_item::Body::Text(v1::TextSegment {
        author_id: "owner".into(),
        text: "hello".into(),
        ..Default::default()
    }));
    let receipt = v1::Receipt {
        client_request_id: "r1".into(),
        phase: Some(v1::ReceiptPhase::Accepted as i32),
        result,
        ..Default::default()
    };
    let push = |cursor, change| hooked.push_event("second", cursor, Some("r1"), change);
    push(1, Change::Receipt(receipt)).await;
    push(2, Change::TranscriptItem(sent)).await;
    // A row on the live interest shows that the frames before it were read.
    let unknown = v1::Ref {
        kind: "transcript".into(),
        ..Default::default()
    };
    hooked.push_delta(CHAT, 1, Change::Deleted(unknown)).await;
    until(&store, |s| {
        s.interest(CHAT)
            .is_some_and(|chat| chat.applied_cursor == Some(1))
    })
    .await;
    let before = store.snapshot();
    assert!(before.receipts.is_empty() && before.request_rows.is_empty());

    release.notify_one();
    until(&store, |s| interest_live(s, "second")).await;
    let after = store.snapshot();
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.request_rows.get("r1"), Some("m-0121"));
    assert!(after.receipts.contains_key("r1"));
    assert_eq!(ends(&after), (81, 121, 41));
    store.close();
}
