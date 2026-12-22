//! Going back to a thread, and what it shows after the environment's changes were lost, against a scripted host.

mod common;
#[path = "hot_tail/events.rs"]
mod events;
#[path = "history/host.rs"]
mod host;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_client::{ClientError, v1};

use crate::common::{interest_live, until};
use crate::events::Events;
use crate::host::{CHAT, ENVIRONMENT, Host, THREAD, loaded_in, run};

const OTHER: &str = "t-b";

/// The thread was visited and left, and only the environment follows it now.
async fn left(total: u64) -> Host {
    let mut host = Host::in_environment(total).await;
    host.open_chat(CHAT, THREAD, 50).await;
    host.store.close_interest(CHAT);
    assert!(!host.is_stale(THREAD));
    host
}

#[tokio::test]
async fn going_back_to_a_thread_shows_its_messages_at_once() {
    let mut host = Host::in_environment(120).await;
    host.fill(OTHER, 1..=30);
    host.open_chat(CHAT, THREAD, 50).await;
    host.open_chat(CHAT, OTHER, 50).await;
    host.write(121, 1).await;
    host.write(110, 2).await;

    host.show(CHAT, THREAD, 50);
    assert_eq!(host.loaded(), run(71..=121), "before any answer");
    assert_eq!(host.text(110).as_deref(), Some("110 v2"));
    assert!(!host.is_stale(THREAD), "it was followed all the time");
    let ask = host.next_ask().await;
    assert_eq!(host.loaded(), run(71..=121));
    ask.answer_now();
    host.live(CHAT).await;
    assert_eq!(host.loaded(), run(71..=121));
    host.store.close();
}

#[tokio::test]
async fn an_open_interest_holds_every_row_while_others_come_and_go() {
    let mut host = Host::in_environment(400).await;
    host.open_chat(CHAT, THREAD, 400).await;
    host.open_chat("pane", THREAD, 50).await;
    for n in 0..70 {
        let other = format!("other-{n:02}");
        host.fill(&other, 1..=3);
        host.open_chat("visit", &other, 40).await;
    }
    assert_eq!(host.loaded().len(), 400);
    let snapshot = host.store.snapshot();
    assert_eq!(
        snapshot.transcript.threads().len(),
        66,
        "64 and the two shown"
    );
    assert!(loaded_in(&snapshot, "other-04").is_empty());
    assert!(snapshot.thread_summaries.contains_key("other-04"));
    host.store.close_interest(CHAT);
    assert_eq!(host.loaded().len(), 400, "the pane is open");
    host.store.close_interest("pane");
    assert_eq!(host.loaded(), run(201..=400));
    host.store.close();
}

#[tokio::test]
async fn after_a_gap_the_messages_stay_until_the_newest_page_is_there() {
    let mut host = left(100).await;
    host.client
        .push_gap(ENVIRONMENT, "replay_unavailable")
        .await;
    host.until_stale(THREAD).await;
    assert_eq!(host.loaded(), run(51..=100));
    host.fill(THREAD, 101..=103);
    let refresh = host.next_ask().await;
    host.write(104, 1).await;
    assert_eq!(host.loaded(), run(51..=100), "101 to 103 were missed");
    refresh.answer_now();
    host.until_fresh(THREAD).await;
    assert_eq!(host.loaded(), run(51..=104));
    host.store.close();
}

#[tokio::test]
async fn opening_a_stale_thread_shows_it_and_a_page_that_does_not_reach_it_replaces_it() {
    let events = Events::default();
    let _recording = events.record();
    let mut host = left(100).await;
    host.client
        .push_gap(ENVIRONMENT, "replay_unavailable")
        .await;
    let prefetch = host.next_ask().await;
    prefetch.answer(Err(ClientError::Transport("lost".into())));
    host.fill(THREAD, 101..=400);
    let ask = host.ask_chat(CHAT, THREAD, 50).await;
    assert!(host.is_stale(THREAD));
    assert_eq!(host.loaded(), run(51..=100));
    assert_eq!(events.count("window replaced"), 0);
    ask.answer_now();
    host.live(CHAT).await;
    assert!(!host.is_stale(THREAD));
    assert_eq!(host.loaded(), run(351..=400));
    let replaced = events.only("window replaced");
    assert_eq!(replaced["thread_id"], THREAD);
    assert_eq!(
        (&*replaced["rows_dropped"], &*replaced["rows"]),
        ("50", "50")
    );
    host.store.close();
}

#[tokio::test]
async fn a_failed_load_of_the_environment_outdates_its_threads_again() {
    let mut host = left(100).await;
    let failures = Arc::new(AtomicUsize::new(1));
    let left = failures.clone();
    host.client.hooks.list_missions.set(move |_| {
        let fails = left.swap(0, Ordering::SeqCst) == 1;
        Box::pin(async move {
            if fails {
                Err(ClientError::Transport("lost".into()))
            } else {
                Ok(v1::ListMissionsResponse::default())
            }
        })
    });
    let before = host.client.generation(ENVIRONMENT);
    host.client
        .push_gap(ENVIRONMENT, "replay_unavailable")
        .await;
    let refresh = host.next_ask().await;
    assert!(host.client.generation(ENVIRONMENT) >= before + 2);
    assert_eq!(failures.load(Ordering::SeqCst), 0);
    assert!(host.is_stale(THREAD));
    refresh.answer_now();
    host.until_fresh(THREAD).await;
    host.store.close();
}

#[tokio::test]
async fn a_reconnect_the_host_cannot_resume_outdates_and_one_it_can_does_not() {
    let mut host = left(100).await;
    host.client.drop_stream().await;
    let live = host.client.generation(ENVIRONMENT);
    until(&host.store, move |s| {
        interest_live(s, ENVIRONMENT) && s.interest(ENVIRONMENT).unwrap().generation > live
    })
    .await;
    assert!(!host.is_stale(THREAD));
    host.write(101, 1).await;
    assert!(host.has_no_ask());

    // The scripted host always stands at cursor 0, so it cannot resume after 1.
    host.client.drop_stream().await;
    host.until_stale(THREAD).await;
    host.next_ask().await.answer_now();
    host.until_fresh(THREAD).await;
    assert_eq!(host.loaded(), run(51..=101));
    host.store.close();
}

#[tokio::test]
async fn an_overflow_that_resumes_outdates_nothing() {
    let mut host = left(100).await;
    let before = host.client.generation(ENVIRONMENT);
    host.client.push_gap(ENVIRONMENT, "overflow").await;
    until(&host.store, move |s| {
        let status = s.interest(ENVIRONMENT).unwrap();
        status.generation > before && interest_live(s, ENVIRONMENT)
    })
    .await;
    assert!(!host.is_stale(THREAD));
    host.write(101, 1).await;
    assert_eq!(host.loaded(), run(51..=101));
    assert!(host.has_no_ask(), "nothing to load again");
    host.store.close();
}

#[tokio::test]
async fn every_eviction_is_told() {
    let events = Events::default();
    let _recording = events.record();
    let mut host = Host::in_environment(3).await;
    for n in 0..65 {
        let other = format!("other-{n:02}");
        host.fill(&other, 1..=3);
        host.open_chat(CHAT, &other, 40).await;
    }
    assert_eq!(events.count("evicted"), 0, "64 and the one shown");
    host.store.close_interest(CHAT);
    let evicted = events.only("evicted");
    assert_eq!(evicted["thread_id"], "other-00");
    assert_eq!((&*evicted["rows"], &*evicted["reason"]), ("3", "threads"));
    assert_ne!(evicted["bytes"], "0");
    host.store.close();
}

#[tokio::test]
async fn a_pin_dropped_on_another_thread_lets_go_at_once() {
    let mut host = Host::in_environment(300).await;
    host.open_chat(CHAT, THREAD, 300).await;
    let pin = host.store.pin_thread(THREAD);
    host.store.close_interest(CHAT);
    assert_eq!(host.loaded().len(), 300);
    let store = host.store.clone();
    let dropping = std::thread::spawn(move || drop(pin));
    until(&store, |s| loaded_in(s, THREAD).len() == 200).await;
    dropping.join().unwrap();
    assert_eq!(host.loaded(), run(101..=300));
    host.store.close();
}
