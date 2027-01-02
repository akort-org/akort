//! What the record of a sent command says, and what its owner does on a host that answers from a script.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use prost::Message;

use super::helpers::{reference, test_state};
use super::scripted::ScriptedClient;
use crate::command::Command;
use crate::outbox::{
    DeviceScope, DeviceStorage, DraftContent, HeldMessage, LocalBatch, MemoryDeviceStorage,
    PendingIntent,
};
use crate::store::sent::is_conflict;
use crate::store::{
    AkortStore, PendingCommand, PendingPhase, PendingPreview, SentCommand, SentPhase, State,
};
use crate::sync::{Collection, InterestSpec, SyncAction};
use crate::v1::event::Change;
use crate::{ClientError, v1};

fn sent(phase: SentPhase) -> SentCommand {
    SentCommand {
        command: Arc::new(Command::Send(v1::SendRequest::default())),
        phase,
        message: None,
    }
}

fn record(state: &mut State, id: &str, phase: SentPhase) {
    state
        .view
        .change_sent(id, |_, record| *record = Some(sent(phase)));
}

fn phase(state: &State) -> Option<SentPhase> {
    state.view.sent.get("r1").map(|sent| sent.phase.clone())
}

fn refused(code: Option<v1::IssueCode>) -> SentPhase {
    let code = code.map(|code| code as i32);
    SentPhase::Refused(Box::new(v1::Issue {
        code,
        ..Default::default()
    }))
}

fn receipt(phase: v1::ReceiptPhase, code: Option<v1::IssueCode>) -> v1::Receipt {
    v1::Receipt {
        client_request_id: "r1".into(),
        phase: Some(phase as i32),
        issue: code.map(|code| v1::Issue {
            code: Some(code as i32),
            ..Default::default()
        }),
        result: reference("projects", "p1", 1),
        committed_at: Some(v1::Cursor {
            stream_epoch: "one".into(),
            cursor: 7,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn arrive(state: &mut State, change: Change) {
    state.apply_event(v1::Event {
        change: Some(change),
        ..Default::default()
    });
}

#[test]
fn a_late_refusal_changes_a_record_that_is_still_there() {
    use v1::ReceiptPhase::{Accepted, Failed};
    let failed = || Change::Receipt(receipt(Failed, Some(v1::IssueCode::ProviderFailure)));
    let mut state = test_state();
    record(&mut state, "r1", SentPhase::Accepted);
    arrive(&mut state, failed());
    let refused = Some(refused(Some(v1::IssueCode::ProviderFailure)));
    assert_eq!(phase(&state), refused);
    arrive(&mut state, Change::Receipt(receipt(Accepted, None)));
    assert_eq!(phase(&state), refused, "an older answer changes nothing");

    let mut state = test_state();
    arrive(&mut state, failed());
    assert_eq!(phase(&state), None, "a record that has left stays away");
}

#[test]
fn the_oldest_of_201_refused_commands_leaves() {
    let mut state = test_state();
    for n in 0..=200 {
        record(&mut state, &format!("r{n:03}"), refused(None));
    }
    assert_eq!(state.view.sent.len(), 200);
    assert!(!state.view.sent.contains_key("r000"));
    assert!(state.view.sent.contains_key("r200"));
}

/// Loads the whole environment at `cut`.
fn follow_all(state: &mut State, epoch: &str, cut: u64) {
    state.table.observe_epoch(epoch);
    state.table.subscribe(InterestSpec {
        interest_id: "environment".into(),
        collection: Collection::All,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    });
    let generation = state.table.generation("environment").unwrap();
    let ready = v1::SubscribeReady {
        interest_id: "environment".into(),
        generation,
        snapshot_cursor: cut,
        stream_epoch: epoch.into(),
    };
    state.table.on_frame(v1::ServerFrame {
        frame: Some(v1::server_frame::Frame::Ready(ready)),
    });
    let installed = state.table.snapshot_installed("environment", generation);
    assert!(matches!(installed, Some(SyncAction::Apply { .. })));
    state.table.applied("environment", generation, cut);
}

#[test]
fn a_command_is_visible_by_its_result_or_by_the_cursor_of_its_receipt() {
    let accepted = |state: &mut State| {
        record(state, "r1", SentPhase::Accepted);
        arrive(
            state,
            Change::Receipt(receipt(v1::ReceiptPhase::Completed, None)),
        );
    };
    for (epoch, cut, is_visible) in [("one", 6, false), ("one", 7, true), ("two", 9, false)] {
        let mut state = test_state();
        follow_all(&mut state, epoch, cut);
        accepted(&mut state);
        let visible = state.visible_requests().next();
        assert_eq!(visible.is_some(), is_visible, "{epoch} {cut}");
    }

    let mut state = test_state();
    accepted(&mut state);
    arrive(
        &mut state,
        Change::Project(v1::Project {
            r#ref: reference("projects", "p1", 1),
            ..Default::default()
        }),
    );
    state.view.change_sent("r1", |row, _| {
        *row = Some(PendingCommand {
            client_request_id: "r1".into(),
            method: "Hold",
            target: None,
            phase: PendingPhase::Accepted,
            preview: PendingPreview::None,
        });
    });
    state.retire_visible();
    assert_eq!(phase(&state), None);
    assert!(
        !state.view.pending.contains_key("r1"),
        "its tentative row would hide every later change"
    );
}

#[test]
fn a_queue_item_that_has_not_come_yet_is_not_visible() {
    let mut state = test_state();
    record(&mut state, "r1", SentPhase::Accepted);
    let queued = v1::Receipt {
        result: reference("queue", "q1", 1),
        ..receipt(v1::ReceiptPhase::Completed, None)
    };
    arrive(&mut state, Change::Receipt(queued));
    assert!(state.visible_requests().next().is_none());
    assert_eq!(phase(&state), Some(SentPhase::Accepted));
}

type Sends = Vec<Result<v1::Receipt, ClientError>>;
type Lookups = Vec<Result<Option<v1::Receipt>, ClientError>>;

/// Answers each call with the next entry: what a send returns, and what a lookup finds.
struct Script {
    sends: Sends,
    lookups: Lookups,
    calls: Vec<&'static str>,
}

struct Rig {
    script: Arc<Mutex<Script>>,
    storage: MemoryDeviceStorage,
    store: AkortStore,
}

impl Rig {
    fn new(sends: Sends, lookups: Lookups) -> Self {
        let calls = Vec::new();
        let script = Arc::new(Mutex::new(Script {
            sends,
            lookups,
            calls,
        }));
        let host = script.clone();
        let client = ScriptedClient(move |method: &str, _body: Vec<u8>| {
            use v1::receipt_lookup::Lookup;
            let mut host = host.lock();
            match method {
                "send" => {
                    host.calls.push("send");
                    Ok(host.sends.remove(0)?.encode_to_vec())
                }
                "get_receipt" => {
                    host.calls.push("look up");
                    let absent = || v1::ReceiptAbsent {
                        client_request_id: "r1".into(),
                    };
                    let found = host.lookups.remove(0)?;
                    let lookup = found.map_or_else(|| Lookup::Absent(absent()), Lookup::Receipt);
                    let lookup = Some(lookup);
                    Ok(v1::ReceiptLookup { lookup }.encode_to_vec())
                }
                other => panic!("unexpected call of {other}"),
            }
        });
        let scope = DeviceScope {
            environment_id: "env-local".into(),
            principal_id: "owner".into(),
            device_id: "dev".into(),
        };
        let storage = MemoryDeviceStorage::new();
        let store = AkortStore::with_storage(Arc::new(client), scope, Arc::new(storage.clone()));
        Self {
            script,
            storage,
            store,
        }
    }

    fn phase(&self) -> Option<SentPhase> {
        self.store.sent("r1").map(|sent| sent.phase)
    }

    fn calls(&self) -> Vec<&'static str> {
        self.script.lock().calls.clone()
    }
}

fn lost() -> ClientError {
    ClientError::Transport("lost".into())
}

fn message(text: &str) -> HeldMessage {
    HeldMessage {
        request_id: "r1".into(),
        thread_id: "thread-1".into(),
        content: DraftContent {
            text: text.into(),
            ..Default::default()
        },
    }
}

fn queued(body: &str) -> Command {
    Command::Send(v1::SendRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: "r1".into(),
            ..Default::default()
        }),
        message_ref: reference("staged", body, 1),
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        ..Default::default()
    })
}

fn conflict() -> v1::Receipt {
    let code = v1::IssueCode::IdempotencyConflict;
    receipt(v1::ReceiptPhase::Rejected, Some(code))
}

#[tokio::test(start_paused = true)]
async fn a_refusal_without_a_receipt_names_only_a_cause_it_knows() {
    for (error, code) in [
        (
            ClientError::Unauthorized("no".into()),
            Some(v1::IssueCode::PermissionDenied),
        ),
        (ClientError::Conflict("busy".into()), None),
    ] {
        let completed = Ok(receipt(v1::ReceiptPhase::Completed, None));
        let rig = Rig::new(vec![Err(error.clone()), completed], vec![]);
        assert_eq!(rig.store.submit(queued("one")).await, Err(error));
        assert_eq!(rig.phase(), Some(refused(code)));
        assert!(rig.store.snapshot().pending.is_empty());
        assert!(rig.storage.state(rig.store.scope()).intents.is_empty());
        rig.store.retry("r1").await.unwrap();
        assert_eq!(rig.calls(), ["send", "send"], "it never took effect");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_repeat_leaves_the_first_attempt_open() {
    let completed = receipt(v1::ReceiptPhase::Completed, None);
    let rig = Rig::new(
        vec![Err(lost()), Err(ClientError::Unauthorized("no".into()))],
        vec![Ok(None), Ok(Some(completed))],
    );
    let error = rig.store.submit(queued("one")).await.unwrap_err();
    assert!(
        error.is_transport() && error.to_string().contains("unauthorized"),
        "{error}"
    );
    assert_eq!(rig.phase(), Some(SentPhase::Unknown));
    let local = rig.storage.state(rig.store.scope());
    assert!(local.intents.contains_key("r1"));
    rig.store.reconcile_request("r1").await.unwrap();
    assert_eq!(rig.calls(), ["send", "look up", "send", "look up"]);
}

#[tokio::test(start_paused = true)]
async fn a_refused_lookup_does_not_make_a_command_look_refused() {
    let completed = receipt(v1::ReceiptPhase::Completed, None);
    let rig = Rig::new(
        vec![Err(lost()), Ok(completed.clone())],
        vec![Err(ClientError::Unauthorized("no".into())), Ok(None)],
    );
    let error = rig.store.submit(queued("one")).await.unwrap_err();
    assert!(error.is_transport(), "{error}");
    assert_eq!(rig.phase(), Some(SentPhase::Unknown));
    let again = rig.store.retry("r1").await.unwrap();
    assert_eq!(again, completed, "the same id goes out again");
    assert_eq!(rig.calls(), ["send", "look up", "look up", "send"]);
}

#[tokio::test(start_paused = true)]
async fn an_id_used_elsewhere_refuses_the_command_and_keeps_its_text() {
    let rig = Rig::new(vec![Ok(conflict())], vec![]);
    rig.store.begin_send(message("mine")).await.unwrap();
    assert_eq!(rig.store.submit(queued("one")).await, Ok(conflict()));
    let code = Some(v1::IssueCode::IdempotencyConflict);
    let is_kept = || {
        let local = rig.storage.state(rig.store.scope());
        local.intents.is_empty() && local.sending["r1"] == message("mine")
    };
    assert!(is_kept() && rig.phase() == Some(refused(code)));
    // The receipt of the other command may still come, and answers only that one.
    let foreign = receipt(v1::ReceiptPhase::Accepted, None);
    let _ = rig.store.inner.settle_unheld(foreign);
    assert!(is_kept() && rig.phase() == Some(refused(code)));
    assert_eq!(rig.calls(), ["send"], "it is never looked up");
}

#[tokio::test(start_paused = true)]
async fn a_used_id_takes_no_other_command() {
    let found = Ok(Some(receipt(v1::ReceiptPhase::Completed, None)));
    let rig = Rig::new(vec![Err(lost())], vec![Err(lost()), found]);
    rig.store.begin_send(message("one")).await.unwrap();
    rig.store.submit(queued("one")).await.unwrap_err();
    let before = rig.storage.state(rig.store.scope());
    let answer = rig.store.submit(queued("two")).await.unwrap();
    let code = answer.issue.and_then(|issue| issue.code);
    assert_eq!(code, Some(v1::IssueCode::IdempotencyConflict as i32));
    assert_eq!(rig.phase(), Some(SentPhase::Unknown));
    assert_eq!(rig.storage.state(rig.store.scope()), before);
    assert_eq!(rig.calls(), ["send", "look up"]);

    rig.store.reconcile_request("r1").await.unwrap();
    let answer = rig.store.submit(queued("two")).await.unwrap();
    assert_eq!(answer.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(rig.calls(), ["send", "look up", "look up"]);
}

#[tokio::test(start_paused = true)]
async fn a_conflict_after_a_restart_is_looked_up_and_not_refused() {
    let completed = receipt(v1::ReceiptPhase::Completed, None);
    let rig = Rig::new(
        vec![Ok(conflict())],
        vec![Ok(None), Ok(Some(completed.clone()))],
    );
    let mut batch = LocalBatch::new(rig.store.scope().clone());
    batch.put_intents.push(PendingIntent {
        client_request_id: "r1".into(),
        method: "send".into(),
        payload: queued("one").encode(),
    });
    rig.storage.commit(batch).await.unwrap();
    assert_eq!(rig.store.restore_outbox().await, Ok(vec![completed]));
    assert_eq!(rig.calls(), ["look up", "send", "look up"]);
    assert!(rig.storage.state(rig.store.scope()).intents.is_empty());
}

/// Its row goes with the record as soon as the result shows, but the start still waits until the device is clean.
#[tokio::test(start_paused = true)]
async fn a_command_whose_receipt_came_before_the_restore_still_leaves_the_device() {
    let completed = receipt(v1::ReceiptPhase::Completed, None);
    let rig = Rig::new(vec![], vec![]);
    let mut batch = LocalBatch::new(rig.store.scope().clone());
    batch.put_intents.push(PendingIntent {
        client_request_id: "r1".into(),
        method: "send".into(),
        payload: queued("one").encode(),
    });
    rig.storage.commit(batch).await.unwrap();
    arrive(
        &mut rig.store.inner.state.lock(),
        Change::Receipt(completed.clone()),
    );
    assert_eq!(rig.store.restore_outbox().await, Ok(vec![completed]));
    assert!(rig.storage.state(rig.store.scope()).intents.is_empty());
}

/// What is settled is answered here, and never sent again on a guess.
#[tokio::test(start_paused = true)]
async fn a_settled_id_is_answered_without_the_host() {
    let completed = receipt(v1::ReceiptPhase::Completed, None);
    let rig = Rig::new(vec![Ok(completed.clone())], vec![Ok(None)]);
    rig.store.retry("r1").await.unwrap_err();
    assert_eq!(rig.calls(), ["look up"], "an unknown id is never sent");
    rig.store.submit(queued("one")).await.unwrap();
    assert_eq!(rig.phase(), Some(SentPhase::Accepted));
    assert_eq!(rig.store.retry("r1").await, Ok(completed.clone()));
    assert_eq!(rig.store.submit(queued("one")).await, Ok(completed.clone()));
    rig.store.dismiss("r1").await.unwrap();
    assert_eq!(rig.phase(), None);
    assert_eq!(rig.store.retry("r1").await, Ok(completed.clone()));
    assert_eq!(rig.store.submit(queued("one")).await, Ok(completed));
    assert!(is_conflict(&rig.store.submit(queued("two")).await.unwrap()));
    assert_eq!(rig.calls(), ["look up", "send"]);
}

#[tokio::test(start_paused = true)]
async fn a_command_dismissed_in_a_pause_is_gone_and_its_text_is_kept() {
    let rig = Rig::new(vec![Err(lost())], vec![Err(lost())]);
    rig.store.begin_send(message("mine")).await.unwrap();
    rig.store.submit(queued("one")).await.unwrap_err();
    rig.store.dismiss("r1").await.unwrap();
    tokio::time::sleep(Duration::from_secs(60)).await;
    let local = rig.storage.state(rig.store.scope());
    assert!(local.intents.is_empty() && local.sending["r1"] == message("mine"));
    assert_eq!((rig.phase(), rig.calls().len()), (None, 2));
}

/// The host read its older receipt for the lookup, and the final one has come on the stream meanwhile.
#[tokio::test(start_paused = true)]
async fn a_lookup_without_an_owner_tells_the_answer_that_counts() {
    let older = receipt(v1::ReceiptPhase::Accepted, None);
    let rig = Rig::new(vec![], vec![Ok(Some(older))]);
    let failed = receipt(v1::ReceiptPhase::Failed, None);
    let _ = rig.store.inner.settle_unheld(failed.clone());
    assert_eq!(rig.store.reconcile_request("r1").await, Ok(failed));
    assert_eq!(rig.calls(), ["look up"]);
}

/// The host keeps every refusal as the receipt of its id, also one with the code of a conflict. Found by a lookup, that is
/// its last word, whatever went out and whoever waits.
#[tokio::test(start_paused = true)]
async fn a_stored_conflict_refuses_the_command_and_keeps_its_text() {
    let mut variants = 0;
    for is_sent_twice in [false, true] {
        for waits in [false, true] {
            let case = format!("sent twice: {is_sent_twice}, somebody waits: {waits}");
            let stored = Ok(Some(conflict()));
            let (sends, lookups) = match is_sent_twice {
                false => (vec![Err(lost())], vec![stored]),
                true => {
                    let lookups = vec![Err(lost()), Ok(None), stored];
                    (vec![Err(lost()), Err(lost())], lookups)
                }
            };
            let calls = sends.len() + lookups.len();
            let rig = Rig::new(sends, lookups);
            rig.store.begin_send(message("mine")).await.unwrap();
            if is_sent_twice {
                let mut first = queued("one");
                if let Command::Send(send) = &mut first {
                    send.delivery_mode = Some(v1::SendDeliveryMode::Auto as i32);
                }
                rig.store.submit(first).await.unwrap_err();
            }
            // Without patience the command is handed over, and nobody waits for it.
            let patience = Duration::from_secs(if waits { 600 } else { 0 });
            let answer = tokio::time::timeout(patience, rig.store.submit(queued("one"))).await;
            assert_eq!(answer.ok(), waits.then(|| Ok(conflict())), "{case}");
            tokio::time::sleep(Duration::from_secs(600)).await;
            let is_refused = || {
                let refused = refused(Some(v1::IssueCode::IdempotencyConflict));
                rig.phase() == Some(refused) && rig.calls().len() == calls
            };
            assert!(is_refused(), "{case}: {:?} {:?}", rig.phase(), rig.calls());
            let local = rig.storage.state(rig.store.scope());
            assert!(local.intents.is_empty() && local.sending["r1"] == message("mine"));
            // The stream brings the same receipt once more.
            let _ = rig.store.inner.settle_unheld(conflict());
            assert!(is_refused(), "after the next event, {case}");
            variants += 1;
        }
    }
    println!("variants: {variants}");
    assert_eq!(variants, 4);
}
