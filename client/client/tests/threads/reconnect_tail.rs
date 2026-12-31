//! A thread that only the environment follows, across a reconnect that has no cursor to resume from.

use akort_client::shadow::atlas::STREAM_EPOCH;
use akort_client::v1::client_frame::Frame as Sent;
use akort_client::v1::event::Change;
use akort_client::v1::server_frame::Frame;
use akort_client::{
    AkortStore, Collection, ConnectionState, InterestPhase, InterestSpec, StoreSnapshot, v1,
};
use tokio::sync::{mpsc, oneshot};

use crate::client::ScriptedClient;
use crate::common::{HookedClient, interest_live, scope, shadow, target, until, within};

const ENVIRONMENT: &str = "environment";
const CHAT: &str = "chat";
const THREAD: &str = "t-a";
/// The Shadow host refuses pages at a cut it has not reached.
const CUT: u64 = 0;

type Reply = oneshot::Sender<v1::ListTranscriptResponse>;

fn message(ordinal: u64) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: format!("m-{ordinal}"),
            revision: 1,
            ..Default::default()
        }),
        thread_id: THREAD.into(),
        ordinal,
        ..Default::default()
    }
}

/// The newest 50 messages of a thread that ends at `last`.
fn newest_page(last: u64, stream_epoch: &str) -> v1::ListTranscriptResponse {
    v1::ListTranscriptResponse {
        rows: (last - 49..=last).rev().map(message).collect(),
        page: Some(v1::PageInfo {
            has_more: true,
            next_page_token: "older".into(),
            total_count_hint: None,
        }),
        at: Some(v1::Cursor {
            stream_epoch: stream_epoch.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn ready(interest_id: &str, generation: u64, stream_epoch: &str) -> Frame {
    Frame::Ready(v1::SubscribeReady {
        interest_id: interest_id.into(),
        generation,
        snapshot_cursor: CUT,
        stream_epoch: stream_epoch.into(),
    })
}

fn live_message(generation: u64, cursor: u64, ordinal: u64) -> Frame {
    Frame::Delta(v1::DeltaFrame {
        cursor,
        interest_id: ENVIRONMENT.into(),
        generation,
        event: Some(v1::Event {
            event_id: format!("event-{cursor}"),
            client_request_id: None,
            change: Some(Change::TranscriptItem(message(ordinal))),
        }),
    })
}

async fn subscribed(
    client: &ScriptedClient,
    interest_id: &str,
    generation: u64,
) -> v1::SubscribeRequest {
    let pick = |frame: &Sent| match frame {
        Sent::Subscribe(sent) => {
            (sent.interest_id == interest_id && sent.generation == generation).then(|| sent.clone())
        }
        _ => None,
    };
    client.wait_sent(pick).await
}

/// The loaded ordinals and whether they wait for a refresh; fails if a message between them is missing.
fn tail(snapshot: &StoreSnapshot) -> (Vec<u64>, bool) {
    let window = snapshot.transcript.thread(THREAD).expect("resident");
    let ordinals: Vec<u64> = window.rows().map(|row| row.ordinal).collect();
    let is_run = ordinals.windows(2).all(|pair| pair[0] + 1 == pair[1]);
    assert!(is_run, "a hole in {ordinals:?}");
    (ordinals, window.is_stale())
}

fn run(ordinals: std::ops::RangeInclusive<u64>) -> Vec<u64> {
    ordinals.collect()
}

#[tokio::test]
async fn a_reconnect_without_a_cursor_leaves_no_hole_and_shows_at_once_that_messages_may_be_missing()
 {
    let host = HookedClient::wrap(shadow().0, false);
    let (asked, mut asks) = mpsc::unbounded_channel::<Reply>();
    host.hooks.list_transcript.set(move |_| {
        let (reply, answer) = oneshot::channel();
        asked.send(reply).ok();
        Box::pin(async move { Ok(answer.await.expect("the test answers every page")) })
    });
    let client = ScriptedClient::new(host);
    let store = AkortStore::new(client.clone(), scope());
    store.open_environment_interest();
    store.start();
    subscribed(&client, ENVIRONMENT, 2).await;
    client.deliver([ready(ENVIRONMENT, 2, STREAM_EPOCH)]);
    until(&store, |s| interest_live(s, ENVIRONMENT)).await;

    // A new stream epoch voids the environment's cursor and leaves it live; the last one is the host's own.
    for (generation, epoch) in [(1, "epoch-between"), (2, STREAM_EPOCH)] {
        store.open_interest(InterestSpec {
            interest_id: CHAT.into(),
            collection: Collection::Transcript,
            target: v1::Target {
                thread_id: Some(THREAD.into()),
                ..target()
            },
            filter: String::new(),
            page_size: 50,
        });
        subscribed(&client, CHAT, generation).await;
        client.deliver([ready(CHAT, generation, epoch)]);
        let reply = within(asks.recv()).await.expect("the chat's page");
        reply.send(newest_page(100, epoch)).unwrap();
        until(&store, |s| interest_live(s, CHAT)).await;
    }
    store.close_interest(CHAT);
    let left = store.snapshot();
    let environment = left.interest(ENVIRONMENT).unwrap();
    assert_eq!(
        (environment.phase.clone(), environment.applied_cursor),
        (InterestPhase::Live, None)
    );
    assert_eq!(tail(&left), (run(51..=100), false));

    client.deliver_and_end([]);
    let again = subscribed(&client, ENVIRONMENT, 3).await;
    assert_eq!(again.after_cursor, None);
    let unanswered = until(&store, |s| {
        s.connection == ConnectionState::Live && s.interest(ENVIRONMENT).unwrap().generation == 3
    })
    .await;
    assert_eq!(
        tail(&unanswered),
        (run(51..=100), true),
        "before the host has said a word"
    );

    // 101 to 103 were written meanwhile, and 104 is the first one delivered.
    client.deliver([ready(ENVIRONMENT, 3, STREAM_EPOCH), live_message(3, 1, 104)]);
    let refresh = within(asks.recv()).await.expect("the refresh");
    let reduced = until(&store, |s| {
        tail(s);
        s.interest(ENVIRONMENT).unwrap().applied_cursor == Some(1)
    })
    .await;
    assert_eq!(tail(&reduced), (run(51..=100), true));
    let summary = reduced.thread_summaries.get(THREAD).unwrap();
    assert_eq!(summary.newest(), Some((104, "m-104")), "it was reduced");

    refresh.send(newest_page(104, STREAM_EPOCH)).unwrap();
    let refreshed = until(&store, |s| !tail(s).1).await;
    assert_eq!(tail(&refreshed).0, run(51..=104));
    store.close();
}
