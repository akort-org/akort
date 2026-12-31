//! A host with a journal and an event log that changes at chosen moments of a load.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, MutexGuard};
use prost::Message;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::client::idle::IdleClient;
use crate::client::{AkortClient, Inbound, Rpc};
use crate::outbox::DeviceScope;
use crate::store::AkortStore;
use crate::sync::{Collection, InterestSpec};
use crate::v1::client_frame::Frame as ClientFrame;
use crate::v1::event::Change;
use crate::v1::server_frame::Frame;
use crate::{ClientError, for_each_unary_rpc, v1};

/// Rows the host's journal has room for in these tests.
pub(in crate::store) const LIMIT: usize = 5;
const ACTIVITY: &str = "activity";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::store) enum Moment {
    /// The interest is ready and the call has not read yet.
    BeforeRead,
    /// The answer is on its way; the client gets these events before it.
    AfterRead,
    /// The client gets these events only once it has installed the answer.
    Installing,
}

type Step = Box<dyn FnOnce(&mut State) + Send>;
type FrameTx = mpsc::Sender<Result<v1::ServerFrame, ClientError>>;

pub(in crate::store) struct Backup {
    rows: BTreeMap<String, v1::ActivityEvent>,
    floor: u64,
    head: u64,
}

struct Subscription {
    session: u64,
    interest_id: String,
    generation: u64,
    is_journal: bool,
    has_lagged: bool,
}

pub(in crate::store) struct State {
    pub(in crate::store) rows: BTreeMap<String, v1::ActivityEvent>,
    pub(in crate::store) floor: u64,
    pub(in crate::store) head: u64,
    pub(in crate::store) epoch: String,
    pub(in crate::store) is_served: bool,
    /// Calls of `GetActivity` that were answered.
    pub(in crate::store) reads: usize,
    /// `after_cursor` of each subscription to the journal.
    pub(in crate::store) subscribed_after: Vec<Option<u64>>,
    /// Changes the next answer.
    pub(in crate::store) tamper: Option<fn(&mut v1::ActivityJournal)>,
    /// The next answer waits for this after it was read.
    pub(in crate::store) hold: Option<oneshot::Receiver<()>>,
    /// Whether `Ready` carries the epoch.
    pub(in crate::store) names_epoch: bool,
    unique: u64,
    log: Vec<(u64, v1::Event)>,
    sessions: BTreeMap<u64, FrameTx>,
    next_session: u64,
    subscriptions: Vec<Subscription>,
    steps: BTreeMap<Moment, Step>,
}

pub(in crate::store) fn event(cursor: u64, unique: u64, evicted_through: u64) -> v1::ActivityEvent {
    v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            kind: ACTIVITY.into(),
            id: format!("{cursor:020}-00000000000070008000{unique:012x}"),
            revision: 1,
            environment_id: "env-local".into(),
        }),
        kind: Some(v1::ActivityKind::AgentFailed as i32),
        severity: Some(v1::ActivitySeverity::Error as i32),
        audience: Some(v1::ActivityAudience::HostReaders as i32),
        count: 1,
        evicted_through,
        ..Default::default()
    }
}

impl State {
    fn emit(&mut self, change: Change) {
        self.head += 1;
        let event = v1::Event {
            event_id: format!("{}:{}", self.epoch, self.head),
            client_request_id: None,
            change: Some(change),
        };
        self.log.push((self.head, event.clone()));
        for to in &self.subscriptions {
            if to.is_journal && !to.has_lagged {
                self.send(to.session, delta(to, self.head, event.clone()));
            }
        }
    }

    fn send(&self, session: u64, frame: Frame) {
        if let Some(tx) = self.sessions.get(&session) {
            let frame = v1::ServerFrame { frame: Some(frame) };
            tx.try_send(Ok(frame)).expect("the client keeps up");
        }
    }

    /// Writes one row and evicts the oldest ones, so that `limit` remain.
    pub(in crate::store) fn write(&mut self, limit: usize) {
        self.unique += 1;
        let excess = (self.rows.len() + 1).saturating_sub(limit);
        let evicted: Vec<String> = self.rows.keys().take(excess).cloned().collect();
        if let Some(newest) = evicted.last() {
            self.floor = newest[..20].parse().unwrap();
        }
        let row = event(self.head + 1, self.unique, self.floor);
        let id = row.r#ref.as_ref().unwrap().id.clone();
        self.rows.insert(id, row.clone());
        self.emit(Change::Activity(row));
        for id in evicted {
            self.remove(&id);
        }
    }

    /// Sends a row that the table does not have.
    pub(in crate::store) fn send_forged(&mut self, row: v1::ActivityEvent) {
        self.emit(Change::Activity(row));
    }

    /// Lets the host do other things, so that the row lands `cursors` further on.
    pub(in crate::store) fn skip_and_write(&mut self, cursors: u64) {
        self.head += cursors - 1;
        self.write(usize::MAX);
    }

    fn remove(&mut self, id: &str) {
        self.rows.remove(id);
        self.emit(Change::Deleted(v1::Ref {
            kind: ACTIVITY.into(),
            id: id.into(),
            ..Default::default()
        }));
    }

    /// Removes a row as the removal of an import does, which is no eviction.
    pub(in crate::store) fn remove_newest(&mut self) {
        if let Some(id) = self.rows.keys().next_back().cloned() {
            self.remove(&id);
        }
    }

    /// The live channel falls behind: the client gets nothing more until it subscribes again.
    pub(in crate::store) fn lag(&mut self) {
        let head = self.head;
        let mut gaps = Vec::new();
        for to in &mut self.subscriptions {
            if to.is_journal && !std::mem::replace(&mut to.has_lagged, true) {
                let gap = v1::GapFrame {
                    interest_id: to.interest_id.clone(),
                    generation: to.generation,
                    from_cursor: head,
                    to_cursor: head,
                    reason: "overflow".into(),
                };
                gaps.push((to.session, Frame::Gap(gap)));
            }
        }
        for (session, gap) in gaps {
            self.send(session, gap);
        }
    }

    pub(in crate::store) fn backup(&self) -> Backup {
        Backup {
            rows: self.rows.clone(),
            floor: self.floor,
            head: self.head,
        }
    }

    pub(in crate::store) fn disconnect(&mut self) {
        self.sessions.clear();
        self.subscriptions.clear();
    }

    pub(in crate::store) fn restore(&mut self, backup: Backup) {
        self.disconnect();
        self.log.retain(|(cursor, _)| *cursor <= backup.head);
        self.rows = backup.rows;
        self.floor = backup.floor;
        self.head = backup.head;
    }

    fn subscribe(&mut self, session: u64, request: v1::SubscribeRequest) {
        let is_journal = request.collection == ACTIVITY;
        if is_journal {
            self.subscribed_after.push(request.after_cursor);
        }
        let to = Subscription {
            session,
            interest_id: request.interest_id,
            generation: request.generation,
            is_journal,
            has_lagged: false,
        };
        let is_known = request.stream_epoch.is_none_or(|epoch| epoch == self.epoch);
        let resumed = request
            .after_cursor
            .filter(|after| is_known && *after <= self.head);
        let ready = v1::SubscribeReady {
            interest_id: to.interest_id.clone(),
            generation: to.generation,
            snapshot_cursor: resumed.unwrap_or(self.head),
            stream_epoch: if self.names_epoch {
                self.epoch.clone()
            } else {
                Default::default()
            },
        };
        self.send(session, Frame::Ready(ready));
        if let Some(after) = resumed.filter(|_| is_journal) {
            for (cursor, event) in self.log.iter().filter(|(cursor, _)| *cursor > after) {
                self.send(session, delta(&to, *cursor, event.clone()));
            }
        }
        let caught_up = v1::CaughtUpFrame {
            interest_id: to.interest_id.clone(),
            generation: to.generation,
            cursor: self.head,
        };
        self.send(session, Frame::CaughtUp(caught_up));
        self.subscriptions
            .retain(|known| known.interest_id != to.interest_id);
        self.subscriptions.push(to);
    }

    fn close(&mut self, close: &v1::Close) {
        self.subscriptions
            .retain(|s| s.interest_id != close.interest_id || s.generation != close.generation);
    }

    fn read(&mut self) -> v1::ActivityJournal {
        self.reads += 1;
        let mut journal = v1::ActivityJournal {
            rows: self.rows.values().cloned().collect(),
            at: Some(v1::Cursor {
                environment_id: "env-local".into(),
                stream_epoch: self.epoch.clone(),
                cursor: self.head,
            }),
            evicted_through: self.floor,
        };
        if let Some(tamper) = self.tamper.take() {
            tamper(&mut journal);
        }
        journal
    }
}

fn delta(to: &Subscription, cursor: u64, event: v1::Event) -> Frame {
    Frame::Delta(v1::DeltaFrame {
        cursor,
        interest_id: to.interest_id.clone(),
        generation: to.generation,
        event: Some(event),
    })
}

#[derive(Clone)]
pub(in crate::store) struct Host(Arc<Mutex<State>>);

impl Host {
    pub(in crate::store) fn with_rows(count: usize) -> Self {
        let mut state = State {
            rows: BTreeMap::new(),
            floor: 0,
            head: 10,
            epoch: "epoch-1".into(),
            is_served: true,
            reads: 0,
            subscribed_after: Vec::new(),
            tamper: None,
            hold: None,
            names_epoch: true,
            unique: 0,
            log: Vec::new(),
            sessions: BTreeMap::new(),
            next_session: 0,
            subscriptions: Vec::new(),
            steps: BTreeMap::new(),
        };
        for _ in 0..count {
            state.write(usize::MAX);
        }
        Self(Arc::new(Mutex::new(state)))
    }

    pub(in crate::store) fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock()
    }

    /// Runs `step` once, at this moment of the next load.
    pub(in crate::store) fn at(
        &self,
        moment: Moment,
        step: impl FnOnce(&mut State) + Send + 'static,
    ) {
        self.state().steps.insert(moment, Box::new(step));
    }

    fn reach(&self, moment: Moment) {
        let mut state = self.state();
        if let Some(step) = state.steps.remove(&moment) {
            step(&mut state);
        }
    }

    async fn answer(self) -> v1::ActivityJournal {
        self.reach(Moment::BeforeRead);
        settle().await;
        let (journal, hold) = {
            let mut state = self.state();
            (state.read(), state.hold.take())
        };
        if let Some(released) = hold {
            released.await.expect("the test releases the answer");
        }
        self.reach(Moment::AfterRead);
        settle().await;
        self.reach(Moment::Installing);
        journal
    }

    fn open_session(&self, mut outbound: ReceiverStream<v1::ClientFrame>) -> Inbound {
        let (tx, rx) = mpsc::channel(1024);
        let session = {
            let mut state = self.state();
            state.next_session += 1;
            let session = state.next_session;
            state.sessions.insert(session, tx);
            session
        };
        let host = self.clone();
        tokio::spawn(async move {
            while let Some(frame) = outbound.next().await {
                let mut state = host.state();
                match frame.frame {
                    Some(ClientFrame::Subscribe(request)) => state.subscribe(session, request),
                    Some(ClientFrame::Close(close)) => state.close(&close),
                    _ => {}
                }
            }
            let mut state = host.state();
            state.sessions.remove(&session);
            state.subscriptions.retain(|s| s.session != session);
        });
        Box::pin(ReceiverStream::new(rx))
    }
}

macro_rules! impl_host {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for Host {
            $($(
                fn $method(&self, _request: v1::$req) -> Rpc<v1::$resp> {
                    empty(stringify!($method))
                }
            )*)*

            fn list_project_records(
                &self,
                _request: v1::ListProjectRecordsRequest,
            ) -> Rpc<v1::ListProjectRecordsResponse> {
                empty("list_project_records")
            }

            fn list_scheduled_tasks(
                &self,
                _request: v1::ListScheduledTasksRequest,
            ) -> Rpc<v1::ListScheduledTasksResponse> {
                empty("list_scheduled_tasks")
            }

            fn get_activity(&self, request: v1::GetActivityRequest) -> Rpc<v1::ActivityJournal> {
                if !self.state().is_served {
                    // Has only the trait's own answer, like a client from before this call.
                    return IdleClient.get_activity(request);
                }
                let answer = self.clone().answer();
                Box::pin(async move { Ok(answer.await) })
            }

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let inbound = self.open_session(outbound);
                Box::pin(async move { Ok(inbound) })
            }
        }
    };
}
for_each_unary_rpc!(impl_host);

/// Every list is empty, but for one mission and the provider a host must have.
fn empty<R: Message + Default + 'static>(method: &str) -> Rpc<R> {
    let body = match method {
        "list_missions" => {
            let id = v1::Ref {
                kind: "mission".into(),
                id: "mission-1".into(),
                revision: 1,
                ..Default::default()
            };
            let mission = v1::Mission {
                r#ref: Some(id),
                ..Default::default()
            };
            let missions = v1::ListMissionsResponse {
                rows: vec![mission],
                ..Default::default()
            };
            missions.encode_to_vec()
        }
        "list_account_sources" => {
            let sources = v1::ListAccountSourcesResponse {
                providers: vec![v1::ProviderDescriptor::default()],
                ..Default::default()
            };
            sources.encode_to_vec()
        }
        _ => Vec::new(),
    };
    let answer = R::decode(body.as_slice()).unwrap();
    Box::pin(async move { Ok(answer) })
}

pub(in crate::store) fn journal_interest() -> InterestSpec {
    InterestSpec {
        interest_id: ACTIVITY.into(),
        collection: Collection::Activity,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    }
}

pub(in crate::store) fn open(host: &Host) -> AkortStore {
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    let store = AkortStore::new(Arc::new(host.clone()), scope);
    store.open_interest(journal_interest());
    store.start();
    store
}

/// Paused time moves on only once every task waits, so all sent frames have been handled then.
pub(in crate::store) async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// Longer than a few retries wait.
pub(in crate::store) async fn quiet() {
    tokio::time::sleep(Duration::from_secs(60)).await;
}
