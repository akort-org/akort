//! Pages that arrive after their reads were ended and before the worker looked.

use std::sync::Arc;

use super::TailRead;
use crate::client::idle::IdleClient;
use crate::outbox::DeviceScope;
use crate::store::{AkortStore, ConnectionState};
use crate::v1;
use crate::v1::server_frame::Frame;

const THREAD: &str = "t";

/// What ends the reads in flight.
type End = fn(&AkortStore);

fn new_store() -> AkortStore {
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    AkortStore::new(Arc::new(IdleClient), scope)
}

fn live_store() -> AkortStore {
    make_live(new_store())
}

/// Makes the environment live, with the thread of one agent known.
fn make_live(store: AkortStore) -> AkortStore {
    store.open_environment_interest();
    {
        let mut state = store.inner.state.lock();
        state.table.observe_epoch("one");
        state.follow_epoch();
        state.view.connection = ConnectionState::Live;
        let ready = v1::SubscribeReady {
            interest_id: "environment".into(),
            generation: 1,
            snapshot_cursor: 0,
            stream_epoch: "one".into(),
        };
        state.table.on_frame(v1::ServerFrame {
            frame: Some(Frame::Ready(ready)),
        });
        state.table.snapshot_installed("environment", 1);
        state.follow_feeds();
        let agent = v1::Agent {
            thread_id: THREAD.into(),
            ..Default::default()
        };
        Arc::make_mut(&mut state.view.agents).insert("agent".into(), agent);
        store.inner.publish(&mut state);
    }
    store
}

fn page() -> v1::ListTranscriptResponse {
    let row = v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            id: "m-1".into(),
            ..Default::default()
        }),
        thread_id: THREAD.into(),
        ordinal: 1,
        ..Default::default()
    };
    v1::ListTranscriptResponse {
        rows: vec![row],
        ..Default::default()
    }
}

fn next_reads(store: &AkortStore) -> Vec<TailRead> {
    store.inner.next_tail_reads().1
}

fn close(store: &AkortStore) {
    store.close();
}

fn disconnect(store: &AkortStore) {
    let connection = ConnectionState::Reconnecting { attempt: 1 };
    store.inner.set_connection(connection);
}

fn change_epoch(store: &AkortStore) {
    let mut state = store.inner.state.lock();
    state.table.observe_epoch("two");
    state.follow_epoch();
    store.inner.publish(&mut state);
}

#[test]
fn a_page_that_comes_too_late_changes_nothing_and_its_thread_is_asked_for_once_more() {
    let endings: [(&str, End); 3] = [
        ("closed", close),
        ("disconnected", disconnect),
        ("a new epoch", change_epoch),
    ];
    for (name, end) in endings {
        for by_hand in [true, false] {
            let store = live_store();
            if by_hand {
                store.prefetch_thread(THREAD);
            }
            let mut reads = next_reads(&store);
            assert_eq!(reads.len(), 1, "{name}");
            let read = reads.remove(0);
            assert_eq!(read.by_hand, by_hand);
            let left = store.inner.state.lock().prefetch.round_left;

            end(&store);
            let ended = store.snapshot();
            read.end(Ok(page()));
            let after = store.snapshot();
            assert_eq!(after.revision, ended.revision, "{name}");
            assert!(after.transcript.thread(THREAD).is_none(), "{name}");

            store.inner.state.lock().view.connection = ConnectionState::Live;
            let again = next_reads(&store);
            assert_eq!(again.len(), 1, "{name}, by hand: {by_hand}");
            assert_eq!(again[0].read.thread_id(), THREAD);
            assert_eq!(again[0].by_hand, by_hand);
            assert_eq!(store.inner.state.lock().prefetch.round_left, left);
            assert!(next_reads(&store).is_empty(), "exactly once");
            again.into_iter().for_each(|read| read.end(Ok(page())));
            assert!(store.snapshot().transcript.thread(THREAD).is_some());
        }
    }
}

#[test]
fn a_store_prefetches_by_itself_unless_it_was_built_without() {
    let by_default = next_reads(&live_store());
    assert_eq!(by_default.len(), 1);
    assert!(!by_default[0].by_hand);

    let store = make_live(new_store().without_automatic_prefetch());
    assert!(next_reads(&store).is_empty());
    change_epoch(&store);
    assert!(next_reads(&store).is_empty(), "nor in a new epoch");
    store.prefetch_thread(THREAD);
    assert_eq!(next_reads(&store).len(), 1, "asked for by hand");
}
