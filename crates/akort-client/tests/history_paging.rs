//! Paging a thread back to its first message, through failures, dropped calls and windows without a token.

mod common;
#[path = "history/host.rs"]
mod host;

use akort_client::v1::event::Change;
use akort_client::{ClientError, Collection, InterestSpec, LoadOlder, v1};

use crate::common::{interest_live, target, until, within};
use crate::host::{Ask, CHAT, Host, THREAD, row, run};

fn asked(token: &str, size: u32) -> (String, u32) {
    (token.to_owned(), size)
}

#[tokio::test]
async fn paging_to_the_first_message_gives_every_row_once_while_rows_are_appended() {
    let mut host = Host::opened(1_000, 50).await;
    let mut last = 1_000;
    while host.older().has_more {
        let (load, ask) = host.ask_older().await;
        host.write(last + 1, 1).await;
        let page = ask.read();
        host.write(last + 2, 1).await;
        last += 2;
        ask.answer(Ok(page));
        let outcome = within(load).await.unwrap();
        assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    }
    assert_eq!(host.loaded(), run(1..=last));
    assert_eq!(last, 1_038);
    assert_eq!(
        host.load_older().await,
        (Ok(LoadOlder::NothingOlder), vec![])
    );
    host.store.close();
}

#[tokio::test]
async fn a_failed_page_is_shown_and_asked_for_again() {
    let mut host = Host::opened(120, 40).await;
    let (load, ask) = host.ask_older().await;
    let lost = ClientError::Transport("lost".into());
    ask.answer(Err(lost.clone()));
    assert_eq!(within(load).await.unwrap(), Err(lost.clone()));
    let shown = host.older();
    assert_eq!(shown.error, Some(lost.to_string()));
    assert!(shown.has_more && !shown.loading);

    let retry = host.store.load_older(THREAD);
    assert_eq!(host.older().error, None);
    drop(retry);
    let (outcome, asks) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(asks, [asked("81", 50)], "the same page");
    host.store.close();
}

#[tokio::test]
async fn a_dropped_future_ends_its_load_polled_or_not() {
    let mut host = Host::opened(120, 40).await;
    let never_polled = host.store.load_older(THREAD);
    assert!(host.older().loading);
    drop(never_polled);
    assert!(!host.older().loading);
    assert!(host.has_no_ask());

    let (load, _ask) = host.ask_older().await;
    load.abort();
    assert!(within(load).await.unwrap_err().is_cancelled());
    let older = host.older();
    assert!(!older.loading && older.error.is_none());
    assert_eq!(
        host.load_older().await.0,
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    host.store.close();
}

#[tokio::test]
async fn a_window_without_a_token_is_walked_from_the_newest_message() {
    let mut host = Host::opened(2_000, 1_200).await;
    let (load, ask) = host.ask_older().await;
    let refused = ClientError::InvalidArgument("page_token belongs to another query".into());
    ask.answer(Err(refused.clone()));
    assert_eq!(within(load).await.unwrap(), Err(refused));

    let (outcome, asks) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(
        asks,
        [asked("", 500), asked("1501", 500), asked("1001", 250)]
    );
    assert_eq!(host.loaded(), run(751..=2_000));
    let (_, asks) = host.load_older().await;
    assert_eq!(asks, [asked("751", 50)], "the walk found the token");
    host.store.close();
}

#[tokio::test]
async fn a_walk_checks_the_rows_it_passes() {
    let mut host = Host::opened(1_000, 600).await;
    let (load, ask) = host.ask_older().await;
    ask.answer(Err(ClientError::InvalidPageCut("expired".into())));
    within(load).await.unwrap().unwrap_err();
    {
        let mut world = host.world.lock();
        let rows = world.threads.get_mut(THREAD).unwrap();
        for ordinal in [450, 900] {
            rows.remove(&ordinal);
        }
        for ordinal in [460, 910] {
            rows.insert(ordinal, row(THREAD, ordinal, 2));
        }
    }
    host.load_older().await.0.unwrap();
    let mut expected = run(*host.loaded().first().unwrap()..=1_000);
    expected.retain(|n| ![450, 900].contains(n));
    assert_eq!(host.loaded(), expected);
    for ordinal in [460, 910] {
        assert_eq!(host.text(ordinal), Some(format!("{ordinal} v2")));
    }
    host.store.close();
}

/// The host binds a token to the project the chat names, which an older page does not.
#[tokio::test]
async fn a_chat_scoped_to_a_project_pages_too() {
    let mut host = Host::with(200).await;
    host.store.open_interest(InterestSpec {
        interest_id: CHAT.into(),
        collection: Collection::Transcript,
        target: v1::Target {
            project_id: Some("p".into()),
            thread_id: Some(THREAD.into()),
            ..target()
        },
        filter: String::new(),
        page_size: 40,
    });
    host.next_ask().await.answer_now();
    until(&host.store, |s| interest_live(s, CHAT)).await;
    let (outcome, asks) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(asks, [asked("", 90)]);
    assert_eq!(host.load_older().await.1, [asked("111", 50)]);
    host.store.close();
}

#[tokio::test]
async fn a_window_of_live_rows_pages_back_and_is_confirmed() {
    let mut host = Host::with(120).await;
    host.write(121, 1).await;
    host.write(122, 1).await;
    let live = host.store.snapshot();
    assert!(live.transcript.thread(THREAD).unwrap().is_stale());
    let (outcome, asks) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(asks, [asked("", 52)]);
    assert_eq!(host.loaded(), run(71..=122));
    let snapshot = host.store.snapshot();
    assert!(!snapshot.transcript.thread(THREAD).unwrap().is_stale());
    assert_eq!(host.load_older().await.1, [asked("71", 50)]);
    host.store.close();
}

#[tokio::test]
async fn an_old_live_row_gives_way_to_the_newest_page() {
    let mut host = Host::with(120).await;
    let edit = Change::TranscriptItem(row(THREAD, 7, 2));
    host.deliver(None, edit).await;
    assert_eq!(host.loaded(), [7]);
    let (outcome, asks) = host.load_older().await;
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 51 }));
    assert_eq!(asks, [asked("", 51)]);
    assert_eq!(host.loaded(), run(70..=120), "never a gap");
    host.store.close();
}

#[tokio::test]
async fn a_host_that_repeats_a_page_is_given_up_on() {
    let mut host = Host::with(120).await;
    host.write(121, 1).await;
    let repeat = |_: &Ask| v1::ListTranscriptResponse {
        rows: vec![row(THREAD, 121, 1)],
        page: Some(v1::PageInfo {
            has_more: true,
            next_page_token: "121".into(),
            total_count_hint: None,
        }),
        ..Default::default()
    };
    let (outcome, asks) = host.load_older_with(repeat).await;
    assert!(matches!(outcome, Err(ClientError::IncompatibleProtocol(_))));
    assert_eq!(asks.len(), 64);
    let older = host.older();
    assert!(older.error.is_some() && !older.loading && older.has_more);
    assert_eq!(
        host.load_older().await.0,
        Ok(LoadOlder::Loaded { rows: 50 })
    );
    host.store.close();
}
