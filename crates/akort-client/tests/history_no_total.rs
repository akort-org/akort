//! Windows of a thread whose host never counts its messages: `total_count_hint` is `None` on every page.

mod common;
#[path = "history/host.rs"]
mod host;

use akort_client::v1::event::Change;
use akort_client::{LoadOlder, StoreSnapshot, v1};

use crate::common::{interest_live, until, within};
use crate::host::{Ask, CHAT, Host, THREAD, run};

/// How a page shorter than the window arrives.
#[derive(Clone, Copy, Debug)]
enum Short {
    /// A second view of the thread asks for fewer messages.
    SecondInterest,
    /// The chat loads its newest page again after the connection was lost and messages were missed.
    ReloadAfterGap,
}

const BOTH: [Short; 2] = [Short::SecondInterest, Short::ReloadAfterGap];
const MISSED: u64 = 5;

/// The page a request gets, after checking that it says "more" with this token and counts nothing.
fn uncounted(ask: &Ask, token: u64) -> v1::ListTranscriptResponse {
    let page = ask.read();
    let info = page.page.clone().expect("page info");
    assert_eq!(info.total_count_hint, None);
    assert!(info.has_more);
    assert_eq!(info.next_page_token, token.to_string());
    page
}

/// Brings a short newest page over the window of messages up to `last`; returns the newest message now.
async fn bring(host: &mut Host, short: Short, last: u64) -> u64 {
    match short {
        Short::SecondInterest => {
            let ask = host.ask_chat("pane", THREAD, 10).await;
            let page = uncounted(&ask, last - 9);
            ask.answer(Ok(page));
            host.live("pane").await;
            last
        }
        Short::ReloadAfterGap => {
            let generation =
                |s: &StoreSnapshot| s.interest(CHAT).expect("the chat is open").generation;
            // The host answers with position 0, so a chat that applied change 1 cannot resume and reloads.
            let unknown = v1::Ref {
                kind: "transcript".into(),
                ..Default::default()
            };
            host.client
                .push_delta(CHAT, 1, Change::Deleted(unknown))
                .await;
            until(&host.store, |s| {
                s.interest(CHAT)
                    .is_some_and(|chat| chat.applied_cursor == Some(1))
            })
            .await;
            let before = generation(&host.store.snapshot());
            host.client.drop_stream().await;
            let last = last + MISSED;
            host.fill(THREAD, last - MISSED + 1..=last);
            let ask = host.next_ask().await;
            assert_eq!((ask.token.as_str(), ask.size), ("", 40));
            let page = uncounted(&ask, last - 39);
            ask.answer(Ok(page));
            until(&host.store, move |s| {
                interest_live(s, CHAT) && generation(s) > before
            })
            .await;
            last
        }
    }
}

fn is_marked(host: &Host) -> bool {
    host.store.snapshot().threads_with_older.contains(THREAD)
}

#[tokio::test]
async fn a_new_thread_shows_older_messages_and_loads_them_from_its_token() {
    let mut host = Host::with(120).await;
    let ask = host.ask_chat(CHAT, THREAD, 40).await;
    let page = uncounted(&ask, 81);
    ask.answer(Ok(page));
    host.live(CHAT).await;
    assert_eq!(host.loaded(), run(81..=120));
    assert!(host.older().has_more && is_marked(&host));

    let (load, ask) = host.ask_older().await;
    assert_eq!((ask.token.as_str(), ask.size), ("81", 50));
    let page = uncounted(&ask, 31);
    ask.answer(Ok(page));
    let outcome = within(load).await.unwrap();
    assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }));
    assert_eq!(host.loaded(), run(31..=120));
    host.store.close();
}

#[tokio::test]
async fn a_short_page_over_a_whole_thread_brings_no_older_messages_back() {
    for short in BOTH {
        let mut host = Host::opened(120, 40).await;
        while host.older().has_more {
            host.load_older().await.0.unwrap();
        }
        assert_eq!(host.loaded(), run(1..=120));

        let last = bring(&mut host, short, 120).await;
        assert_eq!(host.loaded(), run(1..=last), "{short:?}");
        assert!(!host.older().has_more && !is_marked(&host), "{short:?}");
        let again = host.load_older().await;
        assert_eq!(again, (Ok(LoadOlder::NothingOlder), vec![]), "{short:?}");
        host.store.close();
    }
}

#[tokio::test]
async fn a_short_page_over_a_longer_window_leaves_its_token() {
    for short in BOTH {
        let mut host = Host::opened(200, 40).await;
        host.load_older().await.0.unwrap();
        assert_eq!(host.loaded(), run(111..=200));

        let last = bring(&mut host, short, 200).await;
        assert_eq!(host.loaded(), run(111..=last), "{short:?}");
        assert!(host.older().has_more && is_marked(&host), "{short:?}");
        let (outcome, asked) = host.load_older().await;
        assert_eq!(asked, [("111".to_owned(), 50)], "{short:?}");
        assert_eq!(outcome, Ok(LoadOlder::Loaded { rows: 50 }), "{short:?}");
        assert_eq!(host.loaded(), run(61..=last), "{short:?}");
        host.store.close();
    }
}

#[tokio::test]
async fn paging_to_the_first_message_gives_every_row_once_and_then_stops() {
    let mut host = Host::opened(320, 40).await;
    let mut tokens = Vec::new();
    for (first, rows) in [(231, 50), (181, 50), (131, 50), (81, 50), (31, 50), (1, 30)] {
        assert!(host.older().has_more && is_marked(&host));
        let (outcome, asked) = host.load_older().await;
        assert_eq!(outcome, Ok(LoadOlder::Loaded { rows }));
        assert_eq!(host.loaded(), run(first..=320));
        tokens.extend(asked.into_iter().map(|(token, _)| token));
    }
    assert_eq!(tokens, ["281", "231", "181", "131", "81", "31"]);
    assert!(!host.older().has_more && !is_marked(&host));
    let end = host.load_older().await;
    assert_eq!(end, (Ok(LoadOlder::NothingOlder), vec![]));
    host.store.close();
}
