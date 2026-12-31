use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Barrier, Weak};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::client::idle::IdleClient;
use crate::outbox::DeviceScope;
use crate::store::{AkortStore, Inner};
use crate::sync::{Collection, InterestPhase, InterestSpec, LoadFailure};
use crate::v1::client_frame::Frame;
use crate::{ClientError, v1};

const LIMIT: Duration = Duration::from_secs(20);

/// Runs a check whenever a snapshot that carries it is freed.
#[derive(Clone, Default)]
pub(in crate::store) struct DropProbe(Option<Arc<dyn Fn() + Send + Sync>>);

impl fmt::Debug for DropProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DropProbe")
    }
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        if let Some(check) = &self.0 {
            check();
        }
    }
}

fn shadow_store() -> AkortStore {
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    AkortStore::new(Arc::new(IdleClient), scope)
}

fn spec(interest_id: &str) -> InterestSpec {
    InterestSpec {
        interest_id: interest_id.to_owned(),
        collection: Collection::Missions,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    }
}

fn connect(store: &AkortStore, capacity: usize) -> mpsc::Receiver<v1::ClientFrame> {
    let (outbound, sent) = mpsc::channel(capacity);
    store.inner.uplink.lock().outbound = Some(outbound);
    sent
}

/// The frames sent so far, as `+id/generation` for a subscribe and `-id/generation` for a close.
fn sent_frames(sent: &mut mpsc::Receiver<v1::ClientFrame>) -> Vec<String> {
    std::iter::from_fn(|| sent.try_recv().ok())
        .map(|frame| match frame.frame {
            Some(Frame::Subscribe(s)) => format!("+{}/{}", s.interest_id, s.generation),
            Some(Frame::Close(c)) => format!("-{}/{}", c.interest_id, c.generation),
            other => panic!("unexpected frame {other:?}"),
        })
        .collect()
}

/// Runs `calls` on another thread; fails if they do not return.
fn returns(store: &AkortStore, calls: impl FnOnce(&AkortStore) + Send + 'static) {
    let (done, finished) = std_mpsc::channel();
    let store = store.clone();
    std::thread::spawn(move || {
        calls(&store);
        done.send(()).ok();
    });
    finished
        .recv_timeout(LIMIT)
        .expect("the caller waited for the state lock");
}

#[test]
fn calls_return_while_the_state_is_held_and_apply_in_order_afterwards() {
    let store = shadow_store();
    store.open_interest(spec("kept"));
    store.open_interest(spec("closed"));
    let mut sent = connect(&store, 16);
    let before = *store.changes().borrow();

    let held = store.inner.state.lock();
    returns(&store, |store| {
        store.set_draft("thread", "first");
        store.open_interest(spec("new"));
    });
    returns(&store, |store| store.close_interest("closed"));
    returns(&store, |store| {
        store.close_interest("new");
        store.open_interest(spec("new"));
        store.set_draft("thread", "last");
        store.set_draft("cleared", "text");
        store.set_draft("cleared", "");
    });
    assert_eq!(*store.changes().borrow(), before, "nothing is published");
    assert!(held.view.drafts.is_empty());
    assert_eq!(sent_frames(&mut sent), [""; 0]);
    let seen = store.snapshot();
    assert_eq!(seen.drafts["thread"], "last", "a caller reads its writes");
    drop(held);

    assert_eq!(*store.changes().borrow(), before + 1, "published together");
    let published = store.snapshot();
    assert_eq!(published.revision, before + 1);
    assert_eq!(published.drafts.len(), 1);
    assert_eq!(published.drafts["thread"], "last");
    assert_eq!(published.interests, seen.interests);
    assert_eq!(
        sent_frames(&mut sent),
        ["+new/1", "-closed/1", "-new/1", "+new/2"]
    );
}

#[test]
fn a_load_of_older_messages_shows_and_ends_while_the_state_is_held() {
    let store = shadow_store();
    let is_loading = |store: &AkortStore| {
        let snapshot = store.snapshot();
        let window = snapshot.transcript.thread("thread").expect("resident");
        window.older().loading
    };
    {
        let mut state = store.inner.state.lock();
        let older = v1::PageInfo {
            has_more: true,
            next_page_token: "before".into(),
            ..Default::default()
        };
        state.install_newest_page("thread", Vec::new(), Some(older), false);
        store.inner.publish(&mut state);
    }
    let before = *store.changes().borrow();
    let held = store.inner.state.lock();
    let (done, load) = std_mpsc::channel();
    returns(&store, move |store| {
        done.send(store.load_older("thread")).ok();
    });
    assert!(is_loading(&store));
    returns(&store, |store| drop(store.load_older("thread")));
    assert!(is_loading(&store), "a refused call ends no load");
    drop(held);
    assert_eq!(*store.changes().borrow(), before + 1);
    assert!(is_loading(&store));

    let held = store.inner.state.lock();
    returns(&store, move |_| drop(load.recv()));
    assert!(!is_loading(&store));
    drop(held);
    assert!(!is_loading(&store));
    assert_eq!(*store.changes().borrow(), before + 2);
}

#[test]
fn a_reopened_interest_reads_as_reopened_before_it_is_applied() {
    let store = shadow_store();
    for _ in 0..3 {
        store.open_interest(spec("a"));
    }
    store.close_interest("a");
    let held = store.inner.state.lock();
    let check = |store: &AkortStore, id: &str, generation: u64| {
        let snapshot = store.snapshot();
        let status = snapshot.interest(id).expect("open").clone();
        assert_eq!(status.generation, generation);
        assert_eq!(status.phase, InterestPhase::Subscribing);
    };
    returns(&store, |store| store.open_interest(spec("a")));
    check(&store, "a", 4);
    returns(&store, |store| store.open_interest(spec("a")));
    check(&store, "a", 5);
    returns(&store, |store| store.close_interest("a"));
    assert!(store.snapshot().interest("a").is_none());
    returns(&store, |store| store.open_interest(spec("b")));
    check(&store, "b", 6);
    let seen = store.snapshot();
    drop(held);
    assert_eq!(store.snapshot().interests, seen.interests);
}

fn fail_for_good(store: &AkortStore, id: &str) {
    let mut state = store.inner.state.lock();
    let generation = state.table.generation(id).expect("open");
    let error = ClientError::InvalidArgument("the answer names no cursor".into());
    let failure = state.table.load_failed(id, generation, &error);
    assert!(matches!(failure, Some(LoadFailure::Stop(_))));
    state.publish();
}

#[test]
fn a_failed_interest_is_reopened_once() {
    let store = shadow_store();
    store.open_interest(spec("a"));
    fail_for_good(&store, "a");
    let mut sent = connect(&store, 16);

    store.reopen_failed_interest(spec("a"));
    store.reopen_failed_interest(spec("a"));
    assert_eq!(sent_frames(&mut sent), ["+a/2"]);

    fail_for_good(&store, "a");
    let held = store.inner.state.lock();
    returns(&store, |store| {
        store.reopen_failed_interest(spec("a"));
        store.reopen_failed_interest(spec("a"));
    });
    let seen = store.snapshot();
    let status = seen.interest("a").expect("open");
    assert_eq!(
        (status.generation, &status.phase),
        (3, &InterestPhase::Subscribing)
    );
    drop(held);
    assert_eq!(store.snapshot().interests, seen.interests);
    assert_eq!(sent_frames(&mut sent), ["+a/3"]);

    store.reopen_failed_interest(spec("missing"));
    assert_eq!(sent_frames(&mut sent), ["+missing/1"]);
}

#[test]
fn a_reconnect_before_the_reopening_is_applied_leaves_one_load() {
    let store = shadow_store();
    store.open_interest(spec("a"));
    fail_for_good(&store, "a");
    let mut sent = connect(&store, 16);

    let mut held = store.inner.state.lock();
    returns(&store, |store| store.reopen_failed_interest(spec("a")));
    for frame in held.table.reconnect() {
        held.send(frame);
    }
    held.publish();
    drop(held);
    assert_eq!(sent_frames(&mut sent), ["+a/2"]);
    let snapshot = store.snapshot();
    let status = snapshot.interest("a").expect("open");
    assert_eq!(status.generation, 2);
    assert_eq!(status.phase, InterestPhase::Subscribing);
}

/// Runs both sides once per round, together, and counts the rounds that left a call unpublished.
fn missed_rounds(
    store: &AkortStore,
    left: impl Fn(&Barrier, &str) + Sync,
    right: impl Fn(&Barrier, &str),
) -> usize {
    const ROUNDS: usize = 5_000;
    let cell = &store.inner.state;
    let (start, end) = (Barrier::new(2), Barrier::new(2));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for round in 0..ROUNDS {
                left(&start, &round.to_string());
                end.wait();
                end.wait();
            }
        });
        let missed = (0..ROUNDS).filter(|round| {
            let text = round.to_string();
            right(&start, &text);
            end.wait();
            // Nobody calls between the two waits, so nothing can pick up a call that was left behind.
            let published = cell.published.read().clone();
            end.wait();
            published.drafts.is_empty() || published.drafts.values().any(|seen| *seen != text)
        });
        missed.count()
    })
}

#[test]
fn no_call_is_left_behind_when_it_races_an_unlock_or_another_call() {
    let store = shadow_store();
    let call = |thread: &'static str| {
        let store = store.clone();
        move |start: &Barrier, text: &str| {
            start.wait();
            store.set_draft(thread, text);
        }
    };
    let unlock = |start: &Barrier, _: &str| {
        let held = store.inner.state.lock();
        start.wait();
        drop(held);
    };
    assert_eq!(missed_rounds(&store, unlock, call("a")), 0);
    assert_eq!(missed_rounds(&store, call("a"), call("b")), 0);
    assert_eq!(store.snapshot().drafts.len(), 2);
}

#[test]
fn a_replaced_snapshot_is_freed_with_no_lock_held() {
    let store = shadow_store();
    let (freed, locked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let weak: Weak<Inner> = Arc::downgrade(&store.inner);
    let check = {
        let (freed, locked) = (freed.clone(), locked.clone());
        move || {
            let Some(inner) = weak.upgrade() else { return };
            let cell = &inner.state;
            let is_free = cell.state.try_lock().is_some()
                && cell.intake.try_lock().is_some()
                && cell.published.try_write().is_some();
            freed.fetch_add(1, Ordering::Relaxed);
            locked.fetch_add(usize::from(!is_free), Ordering::Relaxed);
        }
    };
    store.inner.state.lock().view.drop_probe = DropProbe(Some(Arc::new(check)));

    store.set_draft("thread", "carries the probe");
    assert_eq!(freed.load(Ordering::Relaxed), 0);
    store.set_draft("thread", "replaces it");
    assert_eq!(freed.load(Ordering::Relaxed), 1);

    let mut state = store.inner.state.lock();
    store.inner.publish(&mut state);
    store.inner.publish(&mut state);
    assert_eq!(freed.load(Ordering::Relaxed), 1, "kept until the unlock");
    drop(state);
    assert_eq!(freed.load(Ordering::Relaxed), 3);
    assert_eq!(locked.load(Ordering::Relaxed), 0);
}

#[test]
fn a_full_stream_never_blocks_a_caller_and_is_replaced() {
    let store = shadow_store();
    let mut sent = connect(&store, 1);
    returns(&store, |store| {
        store.open_interest(spec("a"));
        store.open_interest(spec("b"));
        store.open_interest(spec("c"));
    });
    assert!(store.inner.uplink.lock().outbound.is_none());
    assert_eq!(sent_frames(&mut sent), ["+a/1"]);
    assert_eq!(store.snapshot().interests.len(), 3);
}
