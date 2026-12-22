//! Pages of a thread that arrive in the wrong moment: one test per race of the window rules.

mod common;
#[path = "history/host.rs"]
mod host;

use std::sync::Arc;

use akort_client::v1::event::Change;
use akort_client::{ClientError, Command, LoadOlder, PendingPhase, v1};

use crate::common::{DEVICE, target, until, within};
use crate::host::{CHAT, Host, THREAD, row, run};

const REQUEST: &str = "0195f2c0-0000-7000-8000-0000000000aa";

#[tokio::test]
async fn race_1_a_change_during_an_older_page_survives_its_install() {
    let mut host = Host::opened(120, 40).await;
    let (load, ask) = host.ask_older().await;
    let page = ask.read();
    host.delete(50).await;
    host.write(60, 2).await;
    host.write(70, 2).await;
    host.delete(70).await;
    host.write(20, 2).await;
    host.delete(90).await;
    assert_eq!(host.loaded().len(), 39, "none of them is loaded but 90");
    ask.answer(Ok(page));
    assert_eq!(
        within(load).await.unwrap(),
        Ok(LoadOlder::Loaded { rows: 48 })
    );

    let mut expected = run(31..=120);
    expected.retain(|n| ![50, 70, 90].contains(n));
    assert_eq!(host.loaded(), expected);
    assert_eq!(host.text(60).as_deref(), Some("60 v2"));
    assert_eq!(
        host.load_older().await.0,
        Ok(LoadOlder::Loaded { rows: 30 })
    );
    assert_eq!(host.text(20).as_deref(), Some("20 v2"));
    host.store.close();
}

#[tokio::test]
async fn race_1_a_change_during_the_newest_page_survives_its_install() {
    let mut host = Host::with(120).await;
    let first = host.ask_chat(CHAT, THREAD, 40).await;
    let page = first.read();
    host.write(100, 2).await;
    host.delete(110).await;
    host.write(121, 1).await;
    first.answer(Ok(page));
    host.live(CHAT).await;
    let mut expected = run(81..=121);
    expected.retain(|n| *n != 110);
    assert_eq!(host.loaded(), expected);
    assert_eq!(host.text(100).as_deref(), Some("100 v2"));

    let refresh = host.ask_chat("pane", THREAD, 40).await;
    let page = refresh.read();
    host.delete(105).await;
    host.write(106, 2).await;
    refresh.answer(Ok(page));
    host.live("pane").await;
    expected.retain(|n| *n != 105);
    assert_eq!(host.loaded(), expected, "a loaded row stays deleted too");
    assert_eq!(host.text(106).as_deref(), Some("106 v2"));
    host.store.close();
}

#[tokio::test]
async fn race_1_a_row_deleted_and_written_again_is_shown() {
    let mut host = Host::opened(120, 40).await;
    let (load, ask) = host.ask_older().await;
    let page = ask.read();
    host.delete(50).await;
    host.write(50, 3).await;
    ask.answer(Ok(page));
    assert_eq!(
        within(load).await.unwrap(),
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    assert_eq!(host.loaded(), run(31..=120));
    assert_eq!(host.text(50).as_deref(), Some("50 v3"));
    host.store.close();
}

#[tokio::test]
async fn race_2_a_page_for_a_closed_thread_is_dropped() {
    let mut host = Host::opened(120, 40).await;
    let (load, ask) = host.ask_older().await;
    host.store.close_interest(CHAT);
    assert!(!host.older().loading);
    ask.answer_now();
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    assert_eq!(host.loaded(), run(81..=120), "the rows stay");

    host.open_chat(CHAT, THREAD, 40).await;
    assert_eq!(
        host.load_older().await.0,
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    host.store.close();
}

#[tokio::test]
async fn race_2_a_page_for_a_thread_the_chat_has_left_is_dropped() {
    let mut host = Host::opened(120, 40).await;
    host.fill("t-b", 1..=10);
    let (load, ask) = host.ask_older().await;
    host.open_chat(CHAT, "t-b", 40).await;
    assert!(!host.older().loading);
    ask.answer(Err(ClientError::Transport("lost".into())));
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    assert_eq!(host.older().error, None, "nobody waits for it");
    assert_eq!(host.loaded(), run(81..=120));
    host.store.close();
}

#[tokio::test]
async fn race_2_a_page_for_a_replaced_window_is_dropped() {
    let mut host = Host::opened(120, 40).await;
    let (load, ask) = host.ask_older().await;
    let page = ask.read();
    host.fill(THREAD, 121..=900);
    host.open_chat(CHAT, THREAD, 40).await;
    assert_eq!(host.loaded(), run(861..=900), "never a gap");
    ask.answer(Ok(page));
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    assert_eq!(host.loaded(), run(861..=900));
    let (outcome, asked) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(asked, [("861".to_owned(), 50)]);
    host.store.close();
}

#[tokio::test]
async fn race_2_a_new_epoch_drops_the_page_and_replaces_the_window() {
    let mut host = Host::with(120).await;
    host.world.lock().epoch = Some("one".into());
    for old in host
        .world
        .lock()
        .threads
        .get_mut(THREAD)
        .unwrap()
        .values_mut()
    {
        *old = row(THREAD, old.ordinal, 7);
    }
    host.open_chat(CHAT, THREAD, 40).await;
    let (load, ask) = host.ask_older().await;
    let page = ask.read();

    host.world.lock().threads.clear();
    host.fill(THREAD, 1..=100);
    host.learn_epoch("two").await;
    let stale = host.store.snapshot();
    let window = stale.transcript.thread(THREAD).unwrap();
    assert!(window.is_stale() && !window.older().loading);
    assert_eq!(host.loaded(), run(81..=120), "shown until the page is here");

    let refetch = host.next_ask().await;
    assert_eq!((refetch.token.as_str(), refetch.size), ("", 40));
    ask.answer(Ok(page));
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    refetch.answer_now();
    host.live(CHAT).await;
    assert_eq!(host.loaded(), run(61..=100), "101 to 120 are gone");
    assert_eq!(
        host.text(81).as_deref(),
        Some("81 v1"),
        "a lower revision of the new epoch wins"
    );
    assert!(host.has_no_ask(), "one load");
    host.store.close();
}

#[tokio::test]
async fn race_2_a_newest_page_from_an_ended_epoch_is_dropped() {
    let mut host = Host::with(120).await;
    host.learn_epoch("one").await;
    let ask = host.ask_chat(CHAT, THREAD, 40).await;
    let page = ask.read();
    host.learn_epoch("two").await;
    ask.answer(Ok(page));
    let again = host.next_ask().await;
    assert!(host.store.snapshot().transcript.thread(THREAD).is_none());
    again.answer_now();
    host.live(CHAT).await;
    assert_eq!(host.loaded(), run(81..=120));
    host.store.close();
}

#[tokio::test]
async fn race_3_a_second_call_joins_nothing_and_asks_nothing() {
    let mut host = Host::opened(120, 40).await;
    let first = host.store.load_older(THREAD);
    assert!(host.older().loading, "shown before the future is polled");
    let shown = host.store.snapshot().revision;
    let second = host.store.load_older(THREAD);
    assert_eq!(within(second).await, Ok(LoadOlder::AlreadyLoading));
    drop(host.store.load_older(THREAD));
    assert_eq!(
        within(host.store.load_older("unknown")).await,
        Ok(LoadOlder::NotResident)
    );
    assert!(host.older().loading, "only its own call ends a load");
    assert_eq!(
        host.store.snapshot().revision,
        shown,
        "a refused call wakes no observer"
    );
    assert!(host.has_no_ask());

    let first = tokio::spawn(first);
    host.next_ask().await.answer_now();
    assert_eq!(
        within(first).await.unwrap(),
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    assert!(host.has_no_ask());
    host.store.close();
}

#[tokio::test]
async fn race_4_a_refresh_and_an_older_page_finish_in_either_order() {
    for refresh_first in [true, false] {
        let mut host = Host::opened(120, 40).await;
        let (load, older) = host.ask_older().await;
        let refresh = host.ask_chat("pane", THREAD, 20).await;
        let (older_page, newest_page) = (older.read(), refresh.read());
        if refresh_first {
            refresh.answer(Ok(newest_page));
            host.live("pane").await;
            assert!(host.older().loading, "the same run is still loading");
            older.answer(Ok(older_page));
            within(load).await.unwrap().unwrap();
        } else {
            older.answer(Ok(older_page));
            within(load).await.unwrap().unwrap();
            refresh.answer(Ok(newest_page));
            host.live("pane").await;
        }
        assert_eq!(host.loaded(), run(31..=120));
        let (outcome, asked) = host.load_older().await;
        assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 30 }));
        assert_eq!(asked, [("31".to_owned(), 50)], "the oldest row's token");
        assert_eq!(host.loaded(), run(1..=120));
        host.store.close();
    }
}

#[tokio::test]
async fn race_4_a_longer_refresh_decides_the_token() {
    let mut host = Host::opened(120, 40).await;
    let (load, older) = host.ask_older().await;
    let page = older.read();
    host.open_chat("pane", THREAD, 100).await;
    older.answer(Ok(page));
    assert_eq!(within(load).await.unwrap(), Ok(LoadOlder::Superseded));
    assert_eq!(host.loaded(), run(21..=120));
    let (_, asked) = host.load_older().await;
    assert_eq!(asked, [("21".to_owned(), 50)]);
    host.store.close();
}

#[tokio::test]
async fn race_5_a_pinned_thread_keeps_its_rows_while_others_come_and_go() {
    let mut host = Host::opened(300, 40).await;
    let pins = [host.store.pin_thread(THREAD), host.store.pin_thread(THREAD)];
    while host.older().has_more {
        host.load_older().await.0.unwrap();
    }
    host.store.close_interest(CHAT);
    let [dropped, kept] = pins;
    drop(dropped);
    for n in 0..70 {
        let other = format!("other-{n}");
        host.fill(&other, 1..=3);
        host.open_chat("visit", &other, 40).await;
    }
    let snapshot = host.store.snapshot();
    assert!(snapshot.transcript.thread("other-0").is_none(), "evicted");
    assert_eq!(host.loaded(), run(1..=300));
    drop(kept);
    assert_eq!(host.loaded(), run(101..=300), "now it is one of them");
    host.store.close();
}

#[tokio::test]
async fn race_6_two_interests_of_one_thread_share_its_window() {
    let mut host = Host::opened(120, 60).await;
    host.open_chat("pane", THREAD, 10).await;
    assert_eq!(host.loaded(), run(61..=120), "a short page shrinks nothing");
    let (load, ask) = host.ask_older().await;
    host.store.close_interest("pane");
    assert!(host.older().loading, "the chat still shows the thread");
    ask.answer_now();
    assert_eq!(
        within(load).await.unwrap(),
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    assert_eq!(host.loaded(), run(11..=120));
    host.store.close_interest(CHAT);
    assert_eq!(host.loaded(), run(11..=120));
    host.store.close();
}

#[tokio::test]
async fn race_7_a_send_settles_when_its_row_is_outside_the_window() {
    for row_first in [true, false] {
        let mut host = Host::opened(120, 40).await;
        let mut sent = row(THREAD, 7, 1);
        if let Some(v1::transcript_item::Body::Text(text)) = &mut sent.body {
            text.author_id = "owner".into();
        }
        let receipt = v1::Receipt {
            client_request_id: REQUEST.into(),
            phase: Some(v1::ReceiptPhase::Accepted as i32),
            result: sent.r#ref.clone(),
            ..Default::default()
        };
        let gate = Arc::new(tokio::sync::Notify::new());
        let released = gate.clone();
        host.client.hooks.send.set(move |_| {
            let (receipt, released) = (receipt.clone(), released.clone());
            Box::pin(async move {
                released.notified().await;
                Ok(receipt)
            })
        });
        let sending = tokio::spawn(host.store.submit(Command::Send(v1::SendRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: REQUEST.into(),
                target: Some(v1::Target {
                    thread_id: Some(THREAD.into()),
                    ..target()
                }),
                expected_revision: 0,
                device_id: DEVICE.into(),
            }),
            ..Default::default()
        })));
        until(&host.store, |s| s.pending.contains_key(REQUEST)).await;
        let live = Change::TranscriptItem(sent);
        if row_first {
            host.deliver(Some(REQUEST), live).await;
            gate.notify_one();
            within(sending).await.unwrap().unwrap();
        } else {
            gate.notify_one();
            within(sending).await.unwrap().unwrap();
            let waiting = host.store.snapshot().pending[REQUEST].phase;
            assert_eq!(waiting, PendingPhase::Accepted);
            host.deliver(Some(REQUEST), live).await;
        }
        let settled = host.store.snapshot();
        assert!(settled.pending.is_empty());
        assert_eq!(settled.request_rows.get(REQUEST), Some("t-a-000007"));
        assert_eq!(host.loaded(), run(81..=120));
        host.store.close();
    }
}
