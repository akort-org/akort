//! A sent command is followed until its result is visible, over a connection that fails, and the host carries it out once.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use akort_client::shadow::ShadowControls;
use akort_client::shadow::atlas::{AGENT_COORDINATOR, PROJECT_ATLAS, THREAD_COORDINATOR};
use akort_client::{
    AkortClient, AkortStore, ClientError, Command, ConnectionState, DeviceScope, DeviceStorage,
    DraftContent, HeldMessage, LocalBatch, LocalState, PendingCommand, PendingPhase, Rpc,
    SentPhase, StoreSnapshot, v1,
};
use akort_demo::{DemoHost, FaultClient, PausedReply};
use parking_lot::Mutex;

use crate::common::{
    DEVICE, HookedClient, live_env, meta, phase, project_rev, queued_send, scope, shadow, target,
    until, within,
};
use crate::storage::{Step, TestStorage, Write};

mod late;
mod orders;

struct Rig {
    host: DemoHost,
    client: Arc<FaultClient>,
    storage: TestStorage,
    store: AkortStore,
}

impl Rig {
    async fn start() -> Self {
        let host = DemoHost::start();
        let client = FaultClient::wrap(host.client());
        let storage = TestStorage::new();
        let store = open(&client, &storage);
        store.open_environment_interest();
        store.start();
        until(&store, live_env).await;
        Self {
            host,
            client,
            storage,
            store,
        }
    }

    fn phase(&self, id: &str) -> Option<SentPhase> {
        self.store.sent(id).map(|sent| sent.phase)
    }

    fn submit(&self, command: &Command) -> Submitting {
        tokio::spawn(self.store.submit(command.clone()))
    }

    fn lookups(&self) -> usize {
        self.client.calls("get_receipt")
    }

    async fn cleaned(&self, id: &str) {
        let cleaned = Step::Cleaned(id.to_owned());
        self.storage
            .wait_for(|steps| steps.contains(&cleaned))
            .await;
    }

    /// Holds the next call of `command` before the host sees it or after, and every event.
    fn hang(&self, command: &Command, is_committed: bool) -> PausedReply {
        self.client.hold_events();
        match is_committed {
            false => self.client.hold_next_call(command.method()),
            true => self.client.pause_next_reply(command.method()),
        }
    }

    /// Fails the next lookup and holds the answer to the one after it, until the returned reply is dropped.
    fn stop_lookups(&self) -> PausedReply {
        self.client.fail_next_call("get_receipt");
        self.client.pause_next_reply("get_receipt")
    }

    /// The host carries `command` out, but neither its reply nor an event says so.
    async fn lose_everything(&self, command: &Command) -> PausedReply {
        self.client.hold_events();
        self.client.lose_next_reply(command.method());
        self.submit_unanswered(command).await
    }

    /// The host never sees `command`.
    async fn lose_request(&self, command: &Command) -> PausedReply {
        self.client.fail_next_call(command.method());
        self.submit_unanswered(command).await
    }

    async fn submit_unanswered(&self, command: &Command) -> PausedReply {
        let next_lookup = self.stop_lookups();
        let sent = within(self.submit(command)).await.unwrap();
        assert!(sent.expect_err("nobody answered").is_transport());
        let id = command.client_request_id();
        assert_eq!(self.phase(id), Some(SentPhase::Unknown));
        let pending = self.store.snapshot().pending[id].phase;
        assert_eq!(pending, PendingPhase::Unknown);
        next_lookup
    }

    async fn reconnect(&self) {
        let connections = self.store.snapshot().live_connections;
        self.client.cut_streams();
        until(&self.store, move |s| s.live_connections > connections).await;
    }

    /// Reconnects and returns once the lookup that follows at once has its answer.
    async fn reconnect_and_look_up(&self) {
        let mut lookup = self.client.pause_next_reply("get_receipt");
        self.reconnect().await;
        within(lookup.arrived()).await;
    }

    /// Ends the test: the record and the intent are gone, and the host's ledger has one receipt and one result.
    async fn assert_shown_once(self, id: &str, kind: &'static str) {
        let shown = gone(&self.store, id).await;
        let written = shown.projects.get("proj-sent").map(project_rev);
        assert!(matches!(written, None | Some(1)));
        self.cleaned(id).await;
        assert_eq!(self.ledger(id, kind), (1, 1));
        self.store.close();
    }

    /// How many receipts of the request the host keeps, and how many rows of `kind` it made.
    fn ledger(&self, id: &str, kind: &'static str) -> (i64, i64) {
        let id = id.to_owned();
        self.host.change(move |tx| {
            let receipts = "SELECT COUNT(*) FROM receipts WHERE client_request_id = ?1";
            let receipts = tx.sql().query_row(receipts, [&id], |row| row.get(0));
            let results = "SELECT COUNT(DISTINCT aggregate_id) FROM event_log
                 WHERE client_request_id = ?1 AND aggregate_kind = ?2";
            let results = tx
                .sql()
                .query_row(results, [id.as_str(), kind], |row| row.get(0));
            Ok((receipts.unwrap(), results.unwrap()))
        })
    }
}

/// Its result never comes, so a record waits for it.
fn receipt(id: &str, phase: v1::ReceiptPhase) -> v1::Receipt {
    v1::Receipt {
        client_request_id: id.to_owned(),
        phase: Some(phase as i32),
        result: Some(v1::Ref {
            kind: "queue".into(),
            id: "unseen".into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A host whose event stream says only what the test pushes.
struct Streamed {
    host: Arc<dyn AkortClient>,
    controls: ShadowControls,
    cursor: AtomicU64,
    client: Arc<FaultClient>,
    hooked: Arc<HookedClient>,
    storage: TestStorage,
    store: AkortStore,
}

impl Streamed {
    async fn start() -> Self {
        let (host, controls) = shadow();
        let hooked = HookedClient::wrap(host.clone(), true);
        let client = FaultClient::wrap(hooked.clone());
        let storage = TestStorage::new();
        let store = open(&client, &storage);
        store.open_environment_interest();
        store.start();
        until(&store, live_env).await;
        Self {
            host,
            controls,
            cursor: AtomicU64::new(1),
            client,
            hooked,
            storage,
            store,
        }
    }

    async fn push(&self, receipt: v1::Receipt) {
        let cursor = self.cursor.fetch_add(1, Ordering::Relaxed);
        let change = v1::event::Change::Receipt(receipt);
        let pushed = self.hooked.push_event("environment", cursor, None, change);
        pushed.await;
        settle_down().await;
    }

    fn reply(&self, reply: Result<v1::Receipt, ClientError>) {
        let reply = move |_| -> Rpc<v1::Receipt> { Box::pin(std::future::ready(reply.clone())) };
        self.hooked.hooks.send.set(reply);
    }

    fn calls(&self) -> (usize, usize) {
        (self.client.calls("send"), self.client.calls("get_receipt"))
    }
}

type Submitting = tokio::task::JoinHandle<Result<v1::Receipt, ClientError>>;

/// A store that is not started, so nothing follows its commands.
fn open(client: &Arc<FaultClient>, storage: &TestStorage) -> AkortStore {
    AkortStore::with_storage(client.clone(), scope(), Arc::new(storage.clone()))
}

async fn gone(store: &AkortStore, id: &str) -> Arc<StoreSnapshot> {
    let id = id.to_owned();
    until(store, move |s| !s.sent.contains_key(&id)).await
}

async fn in_phase(store: &AkortStore, id: &str, phase: SentPhase) {
    let id = id.to_owned();
    until(store, move |s| {
        s.sent.get(&id).is_some_and(|sent| sent.phase == phase)
    })
    .await;
}

/// A command that is never sent again unasked.
fn new_project(project_id: &str, expected_revision: u64) -> (String, Command) {
    let target = v1::Target {
        project_id: Some(project_id.to_owned()),
        ..target()
    };
    let meta = meta(target, expected_revision);
    let id = meta.as_ref().unwrap().client_request_id.clone();
    let command = Command::UpsertProject(v1::UpsertProjectRequest {
        meta,
        name: project_id.to_owned(),
        ..Default::default()
    });
    assert!(!command.resend_eligible());
    (id, command)
}

/// A queued message, which may be sent again.
async fn message(store: &AkortStore) -> (String, Command) {
    let body = b"Check the offline state".to_vec();
    let staged = within(store.stage(v1::StagePurpose::MessageBody, body)).await;
    let target = v1::Target {
        thread_id: Some(THREAD_COORDINATOR.to_owned()),
        entity_id: Some(AGENT_COORDINATOR.to_owned()),
        ..target()
    };
    let meta = meta(target, 0);
    let id = meta.as_ref().unwrap().client_request_id.clone();
    let command = Command::Send(queued_send(meta, staged.expect("stage the body")));
    assert!(command.resend_eligible());
    (id, command)
}

fn held_message(id: &str) -> HeldMessage {
    HeldMessage {
        request_id: id.to_owned(),
        thread_id: THREAD_COORDINATOR.to_owned(),
        content: DraftContent {
            text: "Check the offline state".to_owned(),
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn a_lost_reply_is_found_by_the_follower() {
    let rig = Rig::start().await;
    let (id, command) = new_project("proj-sent", 0);
    drop(rig.lose_everything(&command).await);
    in_phase(&rig.store, &id, SentPhase::Accepted).await;
    rig.client.release_events();
    assert!(
        gone(&rig.store, &id)
            .await
            .projects
            .contains_key("proj-sent")
    );
    assert_eq!(rig.client.calls("upsert_project"), 1);
    rig.assert_shown_once(&id, "projects").await;
}

/// A disk that finishes a write also when nobody waits for it any more, as the desktop's does.
struct Disk(TestStorage);

impl DeviceStorage for Disk {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.0.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        let write = self.0.commit(batch);
        Box::pin(async move { tokio::spawn(write).await.expect("the write ends") })
    }
}

#[tokio::test]
async fn a_save_that_outlives_its_caller_leaves_a_command_that_is_followed() {
    let rig = Rig::start().await;
    rig.store.close();
    let disk = Arc::new(Disk(rig.storage.clone()));
    let store = AkortStore::with_storage(rig.client.clone(), scope(), disk);
    let (id, command) = new_project("proj-sent", 0);
    let (started, release) = rig.storage.hold_next(Write::Intent);
    let sending = tokio::spawn(store.submit(command));
    within(started).await.unwrap();
    sending.abort();
    assert!(within(sending).await.unwrap_err().is_cancelled());
    let snapshot = store.snapshot();
    assert!(snapshot.pending.is_empty() && snapshot.sent.is_empty());
    release.send(()).unwrap();
    in_phase(&store, &id, SentPhase::Accepted).await;
    rig.cleaned(&id).await;
    assert_eq!(rig.ledger(&id, "projects"), (1, 1));
}

/// Every way to ask again joins a command that the device is still saving: one save, one send, one answer.
#[tokio::test]
async fn a_retry_during_the_save_joins_it() {
    let rig = Rig::start().await;
    let (id, command) = new_project("proj-sent", 0);
    let (started, release) = rig.storage.hold_next(Write::Intent);
    let first = rig.submit(&command);
    within(started).await.unwrap();
    let others = [tokio::spawn(rig.store.retry(&id)), rig.submit(&command)];
    settle_down().await;
    assert!(others.iter().all(|other| !other.is_finished()));
    assert_eq!((rig.client.calls("upsert_project"), rig.lookups()), (0, 0));
    release.send(()).unwrap();
    let first = within(first).await.unwrap().unwrap();
    for other in others {
        assert_eq!(within(other).await.unwrap().unwrap(), first);
    }
    let saved = Step::Recorded(id.clone());
    let saves = rig.storage.steps().into_iter().filter(|s| *s == saved);
    assert_eq!((saves.count(), rig.client.calls("upsert_project")), (1, 1));
    rig.assert_shown_once(&id, "projects").await;
}

/// On a paused clock: the answer stands, and only the device is tried again, after the pause.
#[tokio::test(start_paused = true)]
async fn a_device_that_could_not_be_cleaned_is_cleaned_while_the_app_runs() {
    let (client, storage) = (FaultClient::wrap(shadow().0), TestStorage::new());
    let store = open(&client, &storage);
    let (id, command) = message(&store).await;
    storage.refuse_next(Write::Cleanup);
    let error = within(store.submit(command)).await.unwrap_err();
    assert!(matches!(error, ClientError::DeviceStorage(_)), "{error}");
    let (refused_at, mut changes) = (tokio::time::Instant::now(), store.changes());
    assert_eq!(store.sent(&id).unwrap().phase, SentPhase::Accepted);
    assert!(storage.state().intents.contains_key(&id));
    let cleaned = Step::Cleaned(id.clone());
    storage.wait_for(|steps| steps.contains(&cleaned)).await;
    assert_eq!(refused_at.elapsed().as_secs(), 2);
    assert!(storage.state().intents.is_empty());
    // Views that list what the device holds read it again.
    within(changes.changed()).await.unwrap();
    assert_eq!((client.calls("send"), client.calls("get_receipt")), (1, 0));
}

/// On a paused clock: a closed store asks the host nothing, whoever asks; what is saved stays on the device.
#[tokio::test(start_paused = true)]
async fn after_the_close_nothing_goes_out_even_if_somebody_asks() {
    let (client, storage) = (FaultClient::wrap(shadow().0), TestStorage::new());
    let store = open(&client, &storage);
    let (id, command) = message(&store).await;
    let (unsaved, other) = message(&store).await;
    client.fail_next_call("send");
    client.fail_next_call("get_receipt");
    within(store.submit(command.clone())).await.unwrap_err();
    store.close();
    for asked in [
        store.reconcile_request(&id),
        store.retry(&id),
        store.submit(command),
    ] {
        assert!(within(asked).await.unwrap_err().is_transport());
    }
    within(store.find_receipt(&id)).await.unwrap_err();
    assert_eq!(within(store.submit(other)).await, Err(ClientError::Closed));
    tokio::time::advance(Duration::from_secs(600)).await;
    settle_down().await;
    assert_eq!((client.calls("send"), client.calls("get_receipt")), (1, 1));
    assert_eq!(store.sent(&id).unwrap().phase, SentPhase::Unknown);
    let snapshot = store.snapshot();
    assert!(!snapshot.pending.contains_key(&unsaved) && !snapshot.sent.contains_key(&unsaved));
    assert!(storage.state().intents.into_keys().eq([id]));
}

#[tokio::test]
async fn a_command_dismissed_during_its_save_is_never_sent() {
    let rig = Rig::start().await;
    let (id, command) = new_project("proj-sent", 0);
    let (started, release) = rig.storage.hold_next(Write::Intent);
    let sending = rig.submit(&command);
    within(started).await.unwrap();
    let dismissing = tokio::spawn(rig.store.dismiss(&id));
    settle_down().await;
    release.send(()).unwrap();
    within(dismissing).await.unwrap().unwrap();
    within(sending).await.unwrap().unwrap_err();
    assert!(rig.storage.state().intents.is_empty() && rig.phase(&id).is_none());
    assert_eq!(rig.client.calls("upsert_project"), 0);
}

#[tokio::test]
async fn an_event_before_the_reply_settles_the_command_without_a_lookup() {
    let rig = Rig::start().await;
    let (id, command) = new_project("proj-sent", 0);
    let mut reply = rig.client.pause_next_reply("upsert_project");
    let sending = rig.submit(&command);
    within(reply.arrived()).await;
    let shown = until(&rig.store, |s| s.projects.contains_key("proj-sent")).await;
    assert!(!shown.pending.contains_key(&id));
    gone(&rig.store, &id).await;
    rig.cleaned(&id).await;
    assert_eq!(rig.lookups(), 0);
    assert!(!sending.is_finished(), "who submitted gets the reply");
    reply.release();
    within(sending).await.unwrap().unwrap();
    rig.assert_shown_once(&id, "projects").await;
}

/// The host accepts a message and then fails it; the older answer is still on its way when the final one is here.
#[tokio::test]
async fn a_late_acceptance_does_not_take_the_text_of_a_failed_message() {
    let host = DemoHost::start();
    let hooked = HookedClient::wrap(host.client(), false);
    let storage = TestStorage::new();
    let store = AkortStore::with_storage(hooked.clone(), scope(), Arc::new(storage.clone()));
    store.open_environment_interest();
    store.start();
    until(&store, live_env).await;
    let (id, command) = message(&store).await;
    let answer = |phase: v1::ReceiptPhase| v1::Receipt {
        client_request_id: id.clone(),
        phase: Some(phase as i32),
        ..Default::default()
    };
    let (accepted, failed) = (
        answer(v1::ReceiptPhase::Accepted),
        answer(v1::ReceiptPhase::Failed),
    );
    let release = Arc::new(tokio::sync::Notify::new());
    let released = release.clone();
    hooked.hooks.send.set(move |_| {
        let (accepted, released) = (accepted.clone(), released.clone());
        Box::pin(async move {
            released.notified().await;
            Ok(accepted)
        })
    });
    let held = held_message(&id);
    within(store.begin_send(held.clone())).await.unwrap();
    let sending = tokio::spawn(store.submit(command));
    in_phase(&store, &id, SentPhase::Sending).await;
    host.change(move |tx| {
        tx.settle_receipt("principal-owner", DEVICE, failed);
        Ok(())
    });
    let refused = SentPhase::Refused(Box::default());
    in_phase(&store, &id, refused.clone()).await;
    release.notify_one();
    let receipt = within(sending).await.unwrap().unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Failed);
    assert_eq!(store.sent(&id).unwrap().phase, refused);
    assert_eq!(storage.state().sending.get(&id), Some(&held));
    store.close();
}

#[tokio::test]
async fn a_reply_before_the_row_is_accepted_but_not_shown() {
    let rig = Rig::start().await;
    rig.client.hold_events();
    let (project, command) = new_project("proj-sent", 0);
    within(rig.submit(&command)).await.unwrap().unwrap();
    let (queued, command) = message(&rig.store).await;
    within(rig.submit(&command)).await.unwrap().unwrap();
    for id in [&project, &queued] {
        assert_eq!(rig.phase(id), Some(SentPhase::Accepted));
    }
    rig.client.release_events();
    gone(&rig.store, &project).await;
    assert_eq!(rig.ledger(&project, "projects"), (1, 1));
    rig.assert_shown_once(&queued, "queue").await;
}

#[tokio::test]
async fn a_refused_command_stays_until_it_is_dismissed() {
    let rig = Rig::start().await;
    let (id, command) = new_project(PROJECT_ATLAS, 999);
    let receipt = within(rig.submit(&command)).await.unwrap().unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected);
    let refused = SentPhase::Refused(Box::new(receipt.issue.unwrap()));
    assert_eq!(rig.phase(&id), Some(refused.clone()));
    rig.reconnect().await;
    assert_eq!(rig.phase(&id), Some(refused));
    within(rig.store.dismiss(&id)).await.unwrap();
    assert_eq!(rig.phase(&id), None);
    assert_eq!(rig.ledger(&id, "projects"), (1, 0));
    rig.store.close();
}

#[tokio::test]
async fn a_command_the_host_never_got_is_sent_again_by_the_follower() {
    let rig = Rig::start().await;
    let (id, command) = message(&rig.store).await;
    let lookup = rig.lose_request(&command).await;
    assert_eq!(rig.ledger(&id, "queue"), (0, 0));
    drop(lookup);
    gone(&rig.store, &id).await;
    assert_eq!(rig.client.calls("send"), 2);
    rig.assert_shown_once(&id, "queue").await;
}

#[tokio::test]
async fn a_cut_after_the_commit_is_settled_on_the_next_connection() {
    let rig = Rig::start().await;
    let (id, command) = message(&rig.store).await;
    let lookup = rig.lose_everything(&command).await;
    rig.reconnect().await;
    assert_eq!(rig.phase(&id), Some(SentPhase::Unknown));
    drop(lookup);
    in_phase(&rig.store, &id, SentPhase::Accepted).await;
    rig.client.release_events();
    gone(&rig.store, &id).await;
    assert_eq!(rig.client.calls("send"), 1);
    rig.assert_shown_once(&id, "queue").await;
}

#[tokio::test]
async fn a_stored_intent_is_followed_after_a_restart() {
    let rig = Rig::start().await;
    let (id, command) = message(&rig.store).await;
    let held = held_message(&id);
    let before = open(&rig.client, &rig.storage);
    // Or the event stream of the other store brings the receipt first.
    rig.client.hold_events();
    within(before.begin_send(held.clone())).await.unwrap();
    rig.client.lose_next_reply("send");
    rig.client.fail_next_call("get_receipt");
    within(before.submit(command.clone())).await.unwrap_err();
    assert_eq!(before.sent(&id).unwrap().message.as_deref(), Some(&held));
    drop(before);

    let lookup = rig.stop_lookups();
    let restored = within(rig.store.restore_outbox()).await;
    assert!(restored.expect_err("the lookup fails").is_transport());
    let sent = rig.store.sent(&id).unwrap();
    assert_eq!(sent.phase, SentPhase::Unknown);
    assert_eq!(*sent.command, command);
    assert_eq!(sent.message.as_deref(), Some(&held));
    drop(lookup);
    rig.client.release_events();
    gone(&rig.store, &id).await;
    assert_eq!(rig.client.calls("send"), 1);
    let storage = rig.storage.clone();
    rig.assert_shown_once(&id, "queue").await;
    let local = storage.state();
    assert!(local.sending.is_empty() && local.handed_over.is_empty());
}

#[tokio::test]
async fn a_command_that_may_not_be_sent_again_stays_unknown_until_retry() {
    let rig = Rig::start().await;
    let (id, command) = new_project("proj-sent", 0);
    drop(rig.lose_request(&command).await);
    // The second lookup starts only after the first one has settled nothing.
    rig.reconnect_and_look_up().await;
    rig.reconnect_and_look_up().await;
    assert_eq!(rig.phase(&id), Some(SentPhase::Unknown));
    assert_eq!(rig.client.calls("upsert_project"), 1);
    assert_eq!(rig.ledger(&id, "projects"), (0, 0));

    let receipt = within(rig.store.retry(&id)).await.unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    assert_eq!(rig.client.calls("upsert_project"), 2);
    rig.assert_shown_once(&id, "projects").await;
}

/// Lets every other task run until it waits; the tests have one thread.
async fn settle_down() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// The views' own followers join the call that runs, before the host has the command and after.
#[tokio::test]
async fn followers_during_an_attempt_join_it() {
    let mut variants = 0;
    for is_committed in [false, true] {
        let rig = Rig::start().await;
        let (id, command) = new_project("proj-sent", 0);
        let mut held = rig.hang(&command, is_committed);
        let first = rig.submit(&command);
        within(held.arrived()).await;
        assert_eq!(rig.ledger(&id, "projects").0, i64::from(is_committed));
        let lookup = rig.store.receipt(v1::ReceiptQuery {
            environment_id: scope().environment_id,
            device_id: scope().device_id,
            client_request_id: id.clone(),
        });
        let looking = tokio::spawn(lookup);
        let reconciling = tokio::spawn(rig.store.reconcile_request(&id));
        settle_down().await;
        assert!(!looking.is_finished() && !reconciling.is_finished());
        assert_eq!(rig.phase(&id), Some(SentPhase::Sending));
        held.release();
        let first = within(first).await.unwrap().unwrap();
        assert_eq!(within(reconciling).await.unwrap().unwrap(), first);
        let found = within(looking).await.unwrap().unwrap().lookup;
        assert_eq!(found, Some(v1::receipt_lookup::Lookup::Receipt(first)));
        assert_eq!((rig.client.calls("upsert_project"), rig.lookups()), (1, 0));
        rig.client.release_events();
        rig.assert_shown_once(&id, "projects").await;
        variants += 1;
    }
    println!("variants: {variants}");
    assert_eq!(variants, 2);
}

/// Retry does not wait for a call that hangs: one look, then the same id again if the host never got it.
#[tokio::test]
async fn a_retry_during_a_hanging_call_looks_once_and_runs_once() {
    let mut variants = 0;
    for is_committed in [false, true] {
        let rig = Rig::start().await;
        let (id, command) = new_project("proj-sent", 0);
        let mut held = rig.hang(&command, is_committed);
        let first = rig.submit(&command);
        within(held.arrived()).await;
        let retried = [
            tokio::spawn(rig.store.retry(&id)),
            rig.submit(&command),
            tokio::spawn(rig.store.retry(&id)),
        ];
        let answer = within(first).await.unwrap().unwrap();
        for retried in retried {
            assert_eq!(within(retried).await.unwrap().unwrap(), answer);
        }
        let sends = 1 + usize::from(!is_committed);
        assert_eq!(rig.client.calls("upsert_project"), sends);
        assert_eq!(rig.lookups(), 1);
        // The first call arrives after all.
        held.release();
        rig.client.release_events();
        rig.assert_shown_once(&id, "projects").await;
        variants += 1;
    }
    println!("variants: {variants}");
    assert_eq!(variants, 2);
}

#[tokio::test]
async fn a_reconnect_during_a_hanging_call_looks_once_and_waits_on() {
    let mut variants = 0;
    for is_committed in [false, true] {
        let rig = Rig::start().await;
        let (id, command) = message(&rig.store).await;
        let mut held = rig.hang(&command, is_committed);
        let sending = rig.submit(&command);
        within(held.arrived()).await;
        rig.reconnect_and_look_up().await;
        if !is_committed {
            settle_down().await;
            assert!(!sending.is_finished());
            assert_eq!(rig.phase(&id), Some(SentPhase::Sending));
            held.release();
        }
        within(sending).await.unwrap().unwrap();
        assert_eq!((rig.client.calls("send"), rig.lookups()), (1, 1));
        rig.client.release_events();
        rig.assert_shown_once(&id, "queue").await;
        variants += 1;
    }
    println!("variants: {variants}");
    assert_eq!(variants, 2);
}

/// A person presses Send again right after an unknown outcome, as the desktop does it: a message whose turn is over
/// comes back as a queued one under the same id.
#[tokio::test]
async fn pressing_send_again_after_an_unknown_outcome_sends_nothing_twice() {
    let mut variants = 0;
    for is_committed in [false, true] {
        let rig = Rig::start().await;
        let (id, queued) = message(&rig.store).await;
        let mut first = queued.clone();
        if let Command::Send(send) = &mut first {
            send.delivery_mode = Some(v1::SendDeliveryMode::Auto as i32);
        }
        let lookup = match is_committed {
            false => rig.lose_request(&first).await,
            true => rig.lose_everything(&first).await,
        };
        let sends = rig.client.calls("send");
        drop(lookup);
        let mut lookup = rig.client.pause_next_reply("get_receipt");
        let pressed = [
            rig.submit(&queued),
            rig.submit(&queued),
            rig.submit(&queued),
        ];
        within(lookup.arrived()).await;
        let lookups = rig.lookups();
        lookup.release();
        let mut answers = Vec::new();
        for pressed in pressed {
            answers.push(within(pressed).await.unwrap().unwrap());
        }
        assert!(answers.iter().all(|answer| *answer == answers[0]));
        assert_eq!(phase(&answers[0]), v1::ReceiptPhase::Completed);
        assert_eq!(rig.client.calls("send"), sends + usize::from(!is_committed));
        assert_eq!(rig.lookups(), lookups, "one lookup answers all");
        rig.client.release_events();
        rig.assert_shown_once(&id, "queue").await;
        variants += 1;
    }
    println!("variants: {variants}");
    assert_eq!(variants, 2);
}

/// The record has left: the same command gets its receipt, another one is refused, and the host hears of neither.
#[tokio::test]
async fn a_shown_command_submitted_again_runs_once_and_another_keeps_its_text() {
    let rig = Rig::start().await;
    let (id, command) = message(&rig.store).await;
    let first = within(rig.submit(&command)).await.unwrap().unwrap();
    gone(&rig.store, &id).await;
    let again = within(rig.submit(&command)).await.unwrap().unwrap();
    assert_eq!((&again.result, again.phase), (&first.result, first.phase));
    gone(&rig.store, &id).await;

    let mut other = command.clone();
    if let Command::Send(send) = &mut other {
        send.fresh_context = true;
    }
    let held = held_message(&id);
    within(rig.store.begin_send(held.clone())).await.unwrap();
    let refused = within(rig.submit(&other)).await.unwrap().unwrap();
    assert_eq!(phase(&refused), v1::ReceiptPhase::Rejected);
    assert_eq!((rig.client.calls("send"), rig.lookups()), (1, 0));
    assert_eq!(rig.storage.state().sending.get(&id), Some(&held));
    assert_eq!(rig.ledger(&id, "queue"), (1, 1));
}

#[tokio::test]
async fn a_command_dismissed_during_a_lookup_is_never_sent() {
    let rig = Rig::start().await;
    let (id, command) = message(&rig.store).await;
    within(rig.store.begin_send(held_message(&id)))
        .await
        .unwrap();
    let mut lookup = rig.lose_request(&command).await;
    let looking = tokio::spawn(rig.store.reconcile_request(&id));
    within(lookup.arrived()).await;
    let dismissing = tokio::spawn(rig.store.dismiss(&id));
    settle_down().await;
    lookup.release();
    within(looking).await.unwrap().unwrap_err();
    within(dismissing).await.unwrap().unwrap();
    assert_eq!(rig.phase(&id), None);
    assert!(!rig.store.snapshot().pending.contains_key(&id));
    let local = rig.storage.state();
    assert!(!local.intents.contains_key(&id));
    assert!(local.sending.contains_key(&id), "its text is kept");
    assert_eq!(rig.client.calls("send"), 1);
    assert_eq!(rig.ledger(&id, "queue"), (0, 0));
    rig.store.close();
}

#[tokio::test]
async fn a_command_dismissed_while_it_is_sent_is_settled_with_its_answer() {
    let rig = Rig::start().await;
    let (id, command) = message(&rig.store).await;
    within(rig.store.begin_send(held_message(&id)))
        .await
        .unwrap();
    rig.client.hold_events();
    let mut reply = rig.client.pause_next_reply("send");
    let sending = rig.submit(&command);
    within(reply.arrived()).await;
    let dismissing = tokio::spawn(rig.store.dismiss(&id));
    settle_down().await;
    assert!(!dismissing.is_finished());
    reply.release();
    within(sending).await.unwrap().unwrap();
    within(dismissing).await.unwrap().unwrap();
    assert_eq!(rig.phase(&id), None);
    let local = rig.storage.state();
    assert!(local.sending.is_empty() && local.handed_over.is_empty());
    rig.client.release_events();
    rig.assert_shown_once(&id, "queue").await;
}

/// On a paused clock, where only waiting takes time: without a connection the command is unknown, and the lookup
/// starts with the connection, before the pause of 2 s is over.
#[tokio::test(start_paused = true)]
async fn a_command_sent_without_a_connection_is_looked_up_on_reconnect() {
    let (host, controls) = shadow();
    let client = FaultClient::wrap(host);
    let store = open(&client, &TestStorage::new());
    let (id, command) = message(&store).await;
    client.fail_next_call("send");
    client.fail_next_call("get_receipt");
    let failed_at = tokio::time::Instant::now();
    within(store.submit(command)).await.unwrap_err();
    assert_eq!(store.sent(&id).unwrap().phase, SentPhase::Unknown);
    assert_ne!(store.snapshot().connection, ConnectionState::Live);
    let sends = (client.calls("send"), client.calls("get_receipt"));
    assert_eq!(sends, (1, 1));
    store.open_environment_interest();
    store.start();
    gone(&store, &id).await;
    assert!(failed_at.elapsed() < Duration::from_secs(2));
    assert_eq!(client.calls("get_receipt"), 2);
    assert_eq!(client.calls("send"), 2);
    assert_eq!(controls.dispatch_count("send"), 1);
    store.close();
}

/// On a paused clock: one lookup gets no answer, and the other command goes on at once.
#[tokio::test(start_paused = true)]
async fn a_silent_lookup_holds_up_no_other_command() {
    let client = FaultClient::wrap(shadow().0);
    let store = open(&client, &TestStorage::new());
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (id, command) = message(&store).await;
        client.lose_next_reply("send");
        client.fail_next_call("get_receipt");
        within(store.submit(command)).await.unwrap_err();
        ids.push(id);
    }
    let mut silent = client.pause_next_reply("get_receipt");
    let asked_at = tokio::time::Instant::now();
    let reconciling = tokio::spawn(store.reconcile_pending());
    within(silent.arrived()).await;
    let settled = until(&store, move |s| {
        let open = ids.iter().filter(|id| {
            let sent = s.sent.get(*id);
            sent.is_some_and(|sent| sent.phase == SentPhase::Unknown)
        });
        open.count() == 1
    })
    .await;
    assert!(asked_at.elapsed() < Duration::from_secs(1));
    assert_eq!(settled.connection, ConnectionState::default());
    assert!(!reconciling.is_finished());
    drop(silent);
    assert_eq!(within(reconciling).await.unwrap().unwrap().len(), 2);
}

/// On a paused clock: the host never answers the first send, while lookups and the event stream go on.
async fn send_to_a_silent_host(may_resend: bool, limit: Duration) {
    let (host, _controls) = shadow();
    let hooked = HookedClient::wrap(host.clone(), false);
    let client = FaultClient::wrap(hooked.clone());
    let store = open(&client, &TestStorage::new());
    store.open_environment_interest();
    store.start();
    let connections = until(&store, live_env).await.live_connections;
    let (id, mut command) = message(&store).await;
    if let Command::Send(send) = &mut command
        && !may_resend
    {
        send.delivery_mode = None;
    }
    assert_eq!(command.resend_eligible(), may_resend);
    let is_first = Mutex::new(true);
    hooked.hooks.send.set(move |request| {
        if std::mem::take(&mut *is_first.lock()) {
            return Box::pin(std::future::pending());
        }
        host.send(request)
    });
    let sent_at = tokio::time::Instant::now();
    let sending = tokio::spawn(store.submit(command));
    in_phase(&store, &id, SentPhase::Sending).await;
    // Who waits hears at once what one look finds, and a message that may be sent again is.
    let answer = tokio::time::timeout(Duration::from_secs(600), sending).await;
    let answer = answer.expect("the attempt ends by itself").unwrap();
    assert_eq!(answer.is_ok(), may_resend);
    let since_end = || (sent_at.elapsed() - limit).as_secs();
    assert_eq!((since_end(), client.calls("get_receipt")), (0, 1));
    if may_resend {
        gone(&store, &id).await;
    } else {
        let mut looked_again = client.pause_next_reply("get_receipt");
        within(looked_again.arrived()).await;
        assert_eq!(since_end(), 2);
    }
    assert_eq!(client.calls("send"), 1 + usize::from(may_resend));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.connection, ConnectionState::Live);
    assert_eq!(snapshot.live_connections, connections);
    let is_unknown = snapshot.sent.contains_key(&id);
    assert_eq!(is_unknown, !may_resend);
    store.close();
}

/// On a paused clock: without a caller who waits, a late call has 2 s to arrive before the look.
#[tokio::test(start_paused = true)]
async fn a_lost_call_nobody_waits_for_is_looked_up_after_two_seconds() {
    let client = FaultClient::wrap(shadow().0);
    let store = open(&client, &TestStorage::new());
    let (id, command) = message(&store).await;
    client.lose_next_reply("send");
    let mut reply = client.pause_next_reply("send");
    let sending = tokio::spawn(store.submit(command));
    within(reply.arrived()).await;
    sending.abort();
    within(sending).await.unwrap_err();
    reply.release();
    in_phase(&store, &id, SentPhase::Unknown).await;
    let lost_at = tokio::time::Instant::now();
    let mut lookup = client.pause_next_reply("get_receipt");
    within(lookup.arrived()).await;
    assert_eq!(lost_at.elapsed().as_secs(), 2);
    assert_eq!(client.calls("send"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_silent_host_makes_a_command_unknown_while_events_go_on() {
    send_to_a_silent_host(false, Duration::from_secs(150)).await;
}

#[tokio::test(start_paused = true)]
async fn a_message_to_a_silent_host_is_sent_again() {
    send_to_a_silent_host(true, Duration::from_secs(30)).await;
}
