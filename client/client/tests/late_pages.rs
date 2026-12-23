//! Pages the host answers after the store closed, lost its connection or followed a new stream epoch.

mod common;
#[path = "history/host.rs"]
mod host;

use akort_client::{LoadOlder, v1};

use crate::common::within;
use crate::host::{Ask, CHAT, ENVIRONMENT, Host, THREAD, run};

/// The page as a host that names no epoch would send it, so that only the end of the read can tell it is late.
fn without_epoch(ask: &Ask) -> v1::ListTranscriptResponse {
    v1::ListTranscriptResponse {
        at: None,
        ..ask.read()
    }
}

/// A thread whose page was asked for by hand and is in flight.
async fn prefetching() -> (Host, Ask) {
    let mut host = Host::in_environment(60).await;
    host.store.prefetch_thread(THREAD);
    let ask = host.next_ask().await;
    assert_eq!(ask.thread_id, THREAD);
    (host, ask)
}

fn is_loaded(host: &Host) -> bool {
    host.store.snapshot().transcript.thread(THREAD).is_some()
}

#[tokio::test]
async fn an_older_page_after_close_changes_nothing() {
    let mut host = Host::opened(120, 40).await;
    let (load, ask) = host.ask_older().await;
    host.store.close();
    let closed = host.store.snapshot();
    assert!(!host.older().loading);
    ask.answer_now();
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    host.settle().await;
    assert_eq!(host.store.snapshot().revision, closed.revision);
    assert_eq!(host.loaded(), run(81..=120));

    let (outcome, _) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }), "begun offline");
}

#[tokio::test]
async fn an_older_page_after_a_disconnect_is_dropped_and_a_resumed_store_pages_on() {
    let mut host = Host::opened(120, 40).await;
    let (load, ask) = host.ask_older().await;
    host.client.drop_stream().await;
    host.settle().await;
    assert!(!host.older().loading && host.older().has_more);
    ask.answer_now();
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    assert_eq!(host.loaded(), run(81..=120));

    host.live(CHAT).await;
    let (outcome, asked) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(asked, [("81".to_owned(), 50)], "from where it was");
    assert_eq!(host.loaded(), run(31..=120));
    host.store.close();
}

#[tokio::test]
async fn an_older_page_after_an_epoch_change_is_dropped() {
    let mut host = Host::in_environment(120).await;
    host.open_chat(CHAT, THREAD, 40).await;
    host.store.close_interest(CHAT);
    let (load, ask) = host.ask_older().await;
    let late = without_epoch(&ask);
    host.learn_epoch("two").await;
    assert!(!host.older().loading);
    ask.answer(Ok(late));
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    assert_eq!(host.loaded(), run(81..=120));
    host.store.close();
}

#[tokio::test]
async fn a_prefetched_page_after_close_changes_nothing() {
    let (host, ask) = prefetching().await;
    // Answered first, so that the page is taken in before the worker can stop its read; nothing runs between the calls.
    ask.answer_now();
    host.store.close();
    let closed = host.store.snapshot().revision;
    host.settle().await;
    assert_eq!(host.store.snapshot().revision, closed);
    assert!(!is_loaded(&host));
}

#[tokio::test]
async fn a_prefetch_cut_off_by_a_disconnect_is_asked_for_once_more_after_the_resume() {
    let (mut host, ask) = prefetching().await;
    host.client.drop_stream().await;
    ask.answer_now();
    host.settle().await;
    host.live(ENVIRONMENT).await;
    assert!(!is_loaded(&host));
    let again = host.next_ask().await;
    assert_eq!(again.thread_id, THREAD);
    assert!(host.is_quiet().await, "exactly once");
    again.answer_now();
    host.until_fresh(THREAD).await;
    assert_eq!(host.loaded(), run(11..=60));
    assert!(host.is_quiet().await);
    host.store.close();
}

#[tokio::test]
async fn a_prefetched_page_after_an_epoch_change_is_dropped_and_asked_for_again() {
    let (mut host, ask) = prefetching().await;
    let late = without_epoch(&ask);
    host.learn_epoch("two").await;
    ask.answer(Ok(late));
    host.settle().await;
    assert!(!is_loaded(&host));
    let again = host.next_ask().await;
    assert_eq!(again.thread_id, THREAD);
    assert!(host.is_quiet().await, "exactly once");
    again.answer_now();
    host.until_fresh(THREAD).await;
    assert_eq!(host.loaded(), run(11..=60));
    host.store.close();
}
