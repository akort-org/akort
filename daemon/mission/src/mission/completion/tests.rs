use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_daemon_kernel::test_support::TempDir;
use tokio::sync::Notify;

use super::*;
use crate::mission::set_agent_state;
use crate::state::{AgentMeta, QueuedSendMeta};

mod hooks;
mod property;
pub(in crate::mission) mod rig;

const LEAD: &str = "lead";
const MEMBER: &str = "member";
const WAITER: &str = "waiter";
const WAVE: &str = "wave";
const ACCOUNT: &str = "account";
const ITEM: &str = "item";
const ENDINGS: [AgentState; 3] = [AgentState::Done, AgentState::Failed, AgentState::Stopped];

fn open_store(name: &str) -> (Store, TempDir) {
    let dir = TempDir::new(name);
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some("env"),
        clock: Arc::new(SystemClock),
        outbox_notify: Arc::new(Notify::new()),
        mesh: Default::default(),
    };
    let store = Store::open(options, |_| Ok(())).expect("open store");
    (store, dir)
}

async fn run<R: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, Rejection> {
    let ran = store.run(|writer| writer.internal(work)).await;
    ran.expect("run").expect("storage")
}

fn put_agent(tx: &mut Tx, id: &str, parent: Option<&str>, state: AgentState) {
    let meta = AgentMeta {
        turn_settled: true,
        ..Default::default()
    };
    tx.internal().agents.insert(id.to_owned(), meta);
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: parent.map(str::to_owned),
        wave_id: parent.map(|_| WAVE.to_owned()),
        thread_id: format!("thread-{id}"),
        state: Some(state as i32),
        ..Default::default()
    });
}

fn pin(tx: &mut Tx, agent_id: &str) {
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", agent_id, 1)),
        agent_id: agent_id.to_owned(),
        generation: 1,
        account_key: ACCOUNT.to_owned(),
        ..Default::default()
    });
}

/// An agent queued for the member's account; its message has no body, so trying to start it holds the item.
fn seed_waiter(tx: &mut Tx) {
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", ACCOUNT, 1)),
        health: Some(v1::AccountHealth::Healthy as i32),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    });
    put_agent(tx, WAITER, None, AgentState::Queued);
    pin(tx, WAITER);
    pin(tx, MEMBER);
    tx.put(v1::QueueItem {
        r#ref: Some(tx.make_ref("queue", ITEM, 1)),
        thread_id: format!("thread-{WAITER}"),
        ..Default::default()
    });
    let queued = &mut tx.internal().queued_send_meta;
    queued.insert(ITEM.to_owned(), QueuedSendMeta::default());
}

/// A lead whose sealed wave has one running member.
fn seed(tx: &mut Tx) -> Result<(), Rejection> {
    put_agent(tx, LEAD, None, AgentState::Waiting);
    put_agent(tx, MEMBER, Some(LEAD), AgentState::Running);
    let mut member = tx.get::<v1::Agent>(MEMBER).cloned().expect("member");
    member.overlay = Some(v1::ReconnectingOverlay::default());
    tx.put(member);
    tx.put(v1::Wave {
        r#ref: Some(tx.make_ref("waves", WAVE, 1)),
        parent_id: LEAD.to_owned(),
        generation: 1,
        required_count: 1,
        sealed: true,
        ..Default::default()
    });
    seed_waiter(tx);
    Ok(())
}

fn rows(tx: &Tx) -> (Option<v1::Agent>, Option<v1::Wave>, usize) {
    let inbox = tx.internal_ref().agents[LEAD].system_inbox.len();
    let member = tx.get::<v1::Agent>(MEMBER).cloned();
    (member, tx.get::<v1::Wave>(WAVE).cloned(), inbox)
}

fn waiter_was_tried(tx: &Tx) -> bool {
    tx.get::<v1::QueueItem>(ITEM).expect("item").held
}

#[tokio::test]
async fn set_agent_state_refuses_every_ending_and_writes_nothing() {
    let (store, _dir) = open_store("completion-bypass");
    run(&store, seed).await.expect("seed");
    for state in ENDINGS {
        run(&store, move |tx| {
            let before = rows(tx);
            let refused = set_agent_state(tx, MEMBER, state).expect_err("refused");
            assert_eq!(refused.code(), Some(IssueCode::Unsupported), "{state:?}");
            assert_eq!(rows(tx), before, "{state:?}");
            assert!(!waiter_was_tried(tx), "{state:?}");
            Ok(())
        })
        .await
        .expect("checked");
    }
    store.shutdown();
}

#[tokio::test]
async fn finish_refuses_a_state_that_ends_nothing() {
    let (store, _dir) = open_store("completion-live-state");
    run(&store, seed).await.expect("seed");
    let live = [
        AgentState::Running,
        AgentState::Waiting,
        AgentState::Queued,
        AgentState::NeedsYou,
    ];
    for state in live {
        run(&store, move |tx| {
            let before = rows(tx);
            let refused = finish(tx, MEMBER, state, None).expect_err("refused");
            assert_eq!(refused.code(), Some(IssueCode::Unsupported), "{state:?}");
            assert_eq!(rows(tx), before, "{state:?}");
            Ok(())
        })
        .await
        .expect("checked");
    }
    store.shutdown();
}

#[tokio::test]
async fn finishing_a_running_member_fires_its_wave_and_frees_its_account() {
    for state in ENDINGS {
        let (store, _dir) = open_store("completion-member");
        run(&store, seed).await.expect("seed");
        run(&store, move |tx| {
            let rev = finish(tx, MEMBER, state, None)?;
            let (member, wave, inbox) = rows(tx);
            let (member, wave) = (member.expect("member"), wave.expect("wave"));
            assert_eq!(agent_state(&member), Some(state));
            assert_eq!(member.overlay, None, "{state:?}");
            assert_eq!(rev, Some(revision(&member.r#ref)), "{state:?}");
            assert_eq!(wave.finished_count, 1, "{state:?}");
            assert!(wave.wake_receipt.is_some(), "{state:?}");
            assert_eq!(inbox, 1, "{state:?}: the lead hears of its wave once");
            assert!(waiter_was_tried(tx), "{state:?}");
            let settled = rows(tx);
            assert_eq!(finish(tx, MEMBER, state, None)?, rev, "{state:?}");
            assert_eq!(rows(tx), settled, "{state:?}: a repeat changes nothing");
            Ok(())
        })
        .await
        .expect("finished");
        store.shutdown();
    }
}

#[tokio::test]
async fn finishing_an_idle_member_frees_no_account() {
    let (store, _dir) = open_store("completion-idle");
    run(&store, seed).await.expect("seed");
    run(&store, |tx| {
        set_agent_state(tx, MEMBER, AgentState::Waiting)?;
        // Leaving Running freed the account once; the item goes back to waiting.
        assert!(waiter_was_tried(tx));
        let mut item = tx.get::<v1::QueueItem>(ITEM).cloned().expect("item");
        item.held = false;
        tx.put(item);
        finish(tx, MEMBER, AgentState::Done, None)?;
        assert!(!waiter_was_tried(tx));
        assert!(rows(tx).1.expect("wave").wake_receipt.is_some());
        Ok(())
    })
    .await
    .expect("finished");
    store.shutdown();
}
