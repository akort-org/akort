//! A host whose answers the test hands out one by one, so that every order of events is forced.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::v1::event::Change;
use akort_client::{
    AkortStore, ClientError, Collection, InterestSpec, LoadOlder, OlderState, StoreSnapshot, v1,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::common::{HookedClient, interest_live, scope, shadow, target, until, within};

pub const THREAD: &str = "t-a";
pub const CHAT: &str = "chat";
pub const ENVIRONMENT: &str = "environment";
/// Delivers the live changes of every thread, as the environment's own interest does.
const FEED: &str = "feed";

type Reply = Result<v1::ListTranscriptResponse, ClientError>;
type Load = JoinHandle<Result<LoadOlder, ClientError>>;
type Loaded = (Result<LoadOlder, ClientError>, Vec<(String, u32)>);

#[derive(Default)]
pub struct World {
    pub threads: BTreeMap<String, BTreeMap<u64, v1::TranscriptItem>>,
    pub epoch: Option<String>,
}

/// One page request the store waits on.
pub struct Ask {
    pub token: String,
    pub size: u32,
    pub thread_id: String,
    world: Arc<Mutex<World>>,
    reply: oneshot::Sender<Reply>,
}

impl Ask {
    /// The page as the host's rows are now; a token names the first row of the page before it.
    pub fn read(&self) -> v1::ListTranscriptResponse {
        let world = self.world.lock();
        let empty = BTreeMap::new();
        let rows = world.threads.get(&self.thread_id).unwrap_or(&empty);
        let end = self.token.parse().unwrap_or(u64::MAX);
        let page: Vec<_> = rows
            .range(..end)
            .rev()
            .take(self.size as usize)
            .map(|(_, row)| row.clone())
            .collect();
        let first = page.last().map_or(0, |row| row.ordinal);
        let has_more = rows.range(..first).next().is_some();
        v1::ListTranscriptResponse {
            rows: page,
            page: Some(v1::PageInfo {
                has_more,
                next_page_token: if has_more {
                    first.to_string()
                } else {
                    String::new()
                },
                total_count_hint: Some(rows.len() as u64),
            }),
            at: world.epoch.clone().map(|stream_epoch| v1::Cursor {
                stream_epoch,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The store has dropped the call.
    pub fn is_abandoned(&self) -> bool {
        self.reply.is_closed()
    }

    /// Hands over a page read earlier, or a failure.
    pub fn answer(self, reply: Reply) {
        self.reply.send(reply).ok();
    }

    pub fn answer_now(self) {
        let page = self.read();
        self.answer(Ok(page));
    }
}

pub struct Host {
    pub store: AkortStore,
    pub client: Arc<HookedClient>,
    pub world: Arc<Mutex<World>>,
    asks: mpsc::UnboundedReceiver<Ask>,
    /// The interest that delivers the live changes.
    feed: &'static str,
    cursor: u64,
}

pub fn row(thread_id: &str, ordinal: u64, revision: u64) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: format!("{thread_id}-{ordinal:06}"),
            revision,
            environment_id: String::new(),
        }),
        thread_id: thread_id.into(),
        ordinal,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "agent".into(),
            text: format!("{ordinal} v{revision}"),
            ..Default::default()
        })),
        ..Default::default()
    }
}

impl Host {
    /// A connected store and a host whose thread has the messages `1..=total`.
    pub async fn with(total: u64) -> Self {
        let host = Self::connected(total, FEED);
        host.store.open_interest(InterestSpec {
            interest_id: FEED.into(),
            collection: Collection::Missions,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
        host.live(FEED).await;
        host
    }

    /// `with`, but the environment's own interest delivers the live changes.
    pub async fn in_environment(total: u64) -> Self {
        let host = Self::connected(total, ENVIRONMENT);
        host.open_environment().await;
        host
    }

    pub async fn open_environment(&self) {
        self.store.open_environment_interest();
        self.live(ENVIRONMENT).await;
    }

    /// A store that is connected, or about to be, and has no interest open.
    pub fn connected(total: u64, feed: &'static str) -> Self {
        let host = Self::offline(total, feed);
        host.store.start();
        host
    }

    pub fn offline(total: u64, feed: &'static str) -> Self {
        let client = HookedClient::wrap(shadow().0, true);
        let world = Arc::<Mutex<World>>::default();
        let (entered, asks) = mpsc::unbounded_channel();
        let rows = world.clone();
        client.hooks.list_transcript.set(move |request| {
            assert!(request.bounds.is_none(), "bounded reads are for agents");
            let window = request.window.unwrap_or_default();
            assert_eq!(window.direction, Some(v1::Direction::Backward as i32));
            let page = window.page.unwrap_or_default();
            let (reply, answer) = oneshot::channel();
            let ask = Ask {
                token: page.page_token,
                size: page.page_size,
                thread_id: window.target.and_then(|t| t.thread_id).unwrap_or_default(),
                world: rows.clone(),
                reply,
            };
            entered.send(ask).ok();
            Box::pin(async move { answer.await.expect("the test answers every page") })
        });
        let store = AkortStore::new(client.clone(), scope());
        let host = Self {
            store,
            client,
            world,
            asks,
            feed,
            cursor: 0,
        };
        host.fill(THREAD, 1..=total);
        host
    }

    /// `with`, and a chat that loaded the newest `page_size` of them.
    pub async fn opened(total: u64, page_size: u32) -> Self {
        let mut host = Self::with(total).await;
        host.open_chat(CHAT, THREAD, page_size).await;
        host
    }

    pub fn fill(&self, thread_id: &str, ordinals: impl IntoIterator<Item = u64>) {
        let mut world = self.world.lock();
        let rows = world.threads.entry(thread_id.to_owned()).or_default();
        rows.extend(ordinals.into_iter().map(|n| (n, row(thread_id, n, 1))));
    }

    /// Loads another, empty thread, whose page tells the store the host's stream epoch.
    pub async fn learn_epoch(&mut self, epoch: &str) {
        self.world.lock().epoch = Some(epoch.into());
        self.open_chat("epoch", "t-epoch", 1).await;
    }

    /// Opens an interest in a thread and waits for nothing.
    pub fn show(&self, interest_id: &str, thread_id: &str, page_size: u32) {
        self.store.open_interest(InterestSpec {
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

    /// Opens an interest and returns its newest page's request.
    pub async fn ask_chat(&mut self, interest_id: &str, thread_id: &str, page_size: u32) -> Ask {
        self.show(interest_id, thread_id, page_size);
        let ask = self.next_ask().await;
        assert_eq!((ask.token.as_str(), ask.size), ("", page_size));
        ask
    }

    pub async fn open_chat(&mut self, interest_id: &'static str, thread_id: &str, page_size: u32) {
        self.ask_chat(interest_id, thread_id, page_size)
            .await
            .answer_now();
        self.live(interest_id).await;
    }

    pub async fn live(&self, interest_id: &'static str) {
        until(&self.store, move |s| interest_live(s, interest_id)).await;
    }

    pub async fn next_ask(&mut self) -> Ask {
        within(self.asks.recv()).await.expect("a page request")
    }

    pub fn has_no_ask(&mut self) -> bool {
        self.asks.try_recv().is_err()
    }

    pub fn try_ask(&mut self) -> Option<Ask> {
        self.asks.try_recv().ok()
    }

    /// Lets the store do all it can without another answer; every task here runs on one thread.
    pub async fn settle(&self) {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    }

    /// Whether the store asks for nothing, however long it is given.
    pub async fn is_quiet(&mut self) -> bool {
        self.settle().await;
        self.has_no_ask()
    }

    /// Starts a load and returns the request of its first page.
    pub async fn ask_older(&mut self) -> (Load, Ask) {
        let load = tokio::spawn(self.store.load_older(THREAD));
        (load, self.next_ask().await)
    }

    /// Runs one load to its end, answering every page; returns the token and size of each request too.
    pub async fn load_older(&mut self) -> Loaded {
        self.load_older_with(|ask| ask.read()).await
    }

    /// `load_older` with pages of the test's own making.
    pub async fn load_older_with(
        &mut self,
        page: impl Fn(&Ask) -> v1::ListTranscriptResponse,
    ) -> Loaded {
        let mut load = tokio::spawn(self.store.load_older(THREAD));
        let mut asked = Vec::new();
        let run = async {
            loop {
                tokio::select! {
                    biased;
                    Some(ask) = self.asks.recv() => {
                        asked.push((ask.token.clone(), ask.size));
                        let page = page(&ask);
                        ask.answer(Ok(page));
                    }
                    outcome = &mut load => return outcome.expect("the load does not panic"),
                }
            }
        };
        let outcome = within(run).await;
        (outcome, asked)
    }

    /// Delivers a live change and waits until the store applied it.
    pub async fn deliver(&mut self, request_id: Option<&str>, change: Change) {
        self.cursor += 1;
        let cursor = self.cursor;
        self.client
            .push_event(self.feed, cursor, request_id, change)
            .await;
        let feed = self.feed;
        until(&self.store, move |s| {
            s.interest(feed)
                .is_some_and(|feed| feed.applied_cursor == Some(cursor))
        })
        .await;
    }

    /// Adds or edits a message at the host and live.
    pub async fn write(&mut self, ordinal: u64, revision: u64) {
        self.write_in(THREAD, ordinal, revision).await;
    }

    pub async fn write_in(&mut self, thread_id: &str, ordinal: u64, revision: u64) {
        let row = row(thread_id, ordinal, revision);
        {
            let mut world = self.world.lock();
            let rows = world.threads.entry(thread_id.into()).or_default();
            rows.insert(ordinal, row.clone());
        }
        self.deliver(None, Change::TranscriptItem(row)).await;
    }

    /// Deletes a message at the host and live.
    pub async fn delete(&mut self, ordinal: u64) {
        let row = self
            .world
            .lock()
            .threads
            .get_mut(THREAD)
            .and_then(|rows| rows.remove(&ordinal))
            .expect("the host has the message");
        // The daemon names no revision in a deletion.
        let deleted = v1::Ref {
            revision: 0,
            ..row.r#ref.unwrap_or_default()
        };
        self.deliver(None, Change::Deleted(deleted)).await;
    }

    pub fn is_stale(&self, thread_id: &str) -> bool {
        is_stale(&self.store.snapshot(), thread_id)
    }

    pub async fn until_stale(&self, thread_id: &str) {
        let thread_id = thread_id.to_owned();
        until(&self.store, move |s| is_stale(s, &thread_id)).await;
    }

    pub async fn until_fresh(&self, thread_id: &str) {
        let thread_id = thread_id.to_owned();
        let is_fresh = move |s: &StoreSnapshot| {
            s.transcript.thread(&thread_id).is_some() && !is_stale(s, &thread_id)
        };
        until(&self.store, is_fresh).await;
    }

    pub fn loaded(&self) -> Vec<u64> {
        loaded(&self.store.snapshot())
    }

    pub fn older(&self) -> OlderState {
        let snapshot = self.store.snapshot();
        let window = snapshot.transcript.thread(THREAD).expect("resident");
        window.older().clone()
    }

    pub fn text(&self, ordinal: u64) -> Option<String> {
        let snapshot = self.store.snapshot();
        let row = snapshot.transcript.get(&format!("{THREAD}-{ordinal:06}"))?;
        match row.body.as_ref()? {
            v1::transcript_item::Body::Text(text) => Some(text.text.clone()),
            _ => None,
        }
    }
}

fn is_stale(snapshot: &StoreSnapshot, thread_id: &str) -> bool {
    let window = snapshot.transcript.thread(thread_id);
    window.is_some_and(|window| window.is_stale())
}

pub fn loaded_in(snapshot: &StoreSnapshot, thread_id: &str) -> Vec<u64> {
    let window = snapshot.transcript.thread(thread_id);
    window.map_or_else(Vec::new, |window| {
        window.rows().map(|row| row.ordinal).collect()
    })
}

/// The loaded ordinals in order, after checking what must agree with the window.
pub fn loaded(snapshot: &StoreSnapshot) -> Vec<u64> {
    for (thread_id, window) in snapshot.transcript.threads() {
        assert_eq!(
            window.older().has_more,
            snapshot.threads_with_older.contains(thread_id),
            "{thread_id}"
        );
    }
    let window = snapshot.transcript.thread(THREAD).expect("resident");
    window.rows().map(|row| row.ordinal).collect()
}

pub fn run(ordinals: std::ops::RangeInclusive<u64>) -> Vec<u64> {
    ordinals.collect()
}
