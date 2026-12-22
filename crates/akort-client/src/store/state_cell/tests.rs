use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::outbox::DeviceScope;
use crate::store::{AkortStore, Inner};
use crate::sync::{Collection, InterestPhase, InterestSpec};
use crate::v1;
use crate::v1::client_frame::Frame;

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
    AkortStore::new(Arc::new(crate::shadow::ShadowBackend::atlas().0), scope)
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

#[test]
fn no_call_is_left_behind_when_locks_and_calls_race() {
    const THREADS: usize = 8;
    const CALLS: usize = 500;
    let store = shadow_store();
    let is_done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let holder = scope.spawn(|| {
            while !is_done.load(Ordering::Relaxed) {
                drop(store.inner.state.lock());
            }
        });
        let callers: Vec<_> = (0..THREADS)
            .map(|thread| {
                let store = &store;
                scope.spawn(move || {
                    let id = format!("thread-{thread}");
                    for call in 0..CALLS {
                        store.set_draft(&id, &call.to_string());
                        assert_eq!(store.snapshot().drafts[&id], call.to_string());
                    }
                })
            })
            .collect();
        for caller in callers {
            caller.join().unwrap();
        }
        is_done.store(true, Ordering::Relaxed);
        holder.join().unwrap();
    });
    let cell = &store.inner.state;
    assert!(cell.intake.lock().waiting.is_empty(), "nobody calls again");
    let published = cell.published.read().clone();
    assert_eq!(published.drafts.len(), THREADS);
    for text in published.drafts.values() {
        assert_eq!(*text, (CALLS - 1).to_string());
    }
    assert_eq!(*store.changes().borrow(), published.revision);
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
