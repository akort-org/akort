//! Loads of older messages that end with the connection, the store or the stream epoch.

use super::helpers::{seed, shadow_store};
use super::transcript_support::*;
use crate::store::history::walk::{Step, Walk};
use crate::store::{AkortStore, ConnectionState};
use crate::transcripts::{LoadOlder, ReadId};
use crate::v1;

fn older(store: &AkortStore) -> crate::OlderState {
    let snapshot = store.snapshot();
    let window = snapshot.transcript.thread(THREAD).expect("resident");
    window.older().clone()
}

/// Loading older messages over a live connection.
fn loading() -> (AkortStore, ReadId, Walk) {
    let store = shadow_store();
    let mut state = store.inner.state.lock();
    state.table.observe_epoch("one");
    install(&mut state, messages(51..=100), true);
    let load = ReadId::next();
    let walk = state.begin_older(THREAD, load).expect("begins");
    drop(state);
    seed(&store, |view| view.connection = ConnectionState::Live);
    assert!(older(&store).loading);
    (store, load, walk)
}

fn assert_too_late(store: &AkortStore, load: ReadId, walk: &Walk) {
    let mut state = store.inner.state.lock();
    let page = v1::ListTranscriptResponse {
        rows: messages(1..=50),
        ..Default::default()
    };
    let step = state.install_older(THREAD, load, page, &walk.ask);
    assert!(matches!(step, Ok(Step::Done(LoadOlder::Superseded))));
    assert_eq!(window(&state).len(), 50);
}

#[test]
fn the_snapshot_that_shows_the_loss_of_the_connection_shows_no_load() {
    let lost = [
        ConnectionState::Reconnecting { attempt: 1 },
        ConnectionState::Closed,
    ];
    for connection in lost {
        let (store, load, walk) = loading();
        let before = store.snapshot().revision;
        store.inner.set_connection(connection);
        let shown = store.snapshot();
        assert_eq!(shown.revision, before + 1);
        assert_eq!(shown.connection, connection);
        let state = older(&store);
        assert!(!state.loading && state.has_more && state.error.is_none());
        assert!(state.page_token.is_some(), "it can go on from here");
        assert_too_late(&store, load, &walk);
    }
}

#[test]
fn a_new_epoch_ends_the_load_and_forgets_its_place() {
    let (store, load, walk) = loading();
    let mut state = store.inner.state.lock();
    state.table.observe_epoch("two");
    assert!(state.follow_epoch());
    drop(state);
    assert_too_late(&store, load, &walk);
    let state = store.inner.state.lock();
    assert!(!window(&state).older().loading && token(&state).is_none());
}

#[test]
fn a_load_begun_offline_goes_on_while_the_store_reconnects() {
    let (store, load, walk) = loading();
    let connect = |attempt| {
        let connection = ConnectionState::Reconnecting { attempt };
        store.inner.set_connection(connection);
    };
    connect(1);
    let mut state = store.inner.state.lock();
    assert!(!state.end_older(THREAD, load));
    let again = ReadId::next();
    state.begin_older(THREAD, again).expect("begins");
    store.inner.publish(&mut state);
    drop(state);
    connect(2);
    assert!(older(&store).loading);
    let mut state = store.inner.state.lock();
    let page = v1::ListTranscriptResponse {
        rows: messages(1..=50),
        ..Default::default()
    };
    let step = state.install_older(THREAD, again, page, &walk.ask);
    assert!(matches!(
        step,
        Ok(Step::Done(LoadOlder::Loaded { rows: 50 }))
    ));
}

/// An interest in the thread loads again by its own generation, so its page still counts what changed meanwhile.
#[test]
fn the_page_of_an_interest_keeps_its_changes_through_a_disconnect() {
    let store = shadow_store();
    let read = {
        let mut state = store.inner.state.lock();
        state.view.connection = ConnectionState::Live;
        crate::store::page_reads::PageRead::for_interest(&store.inner, &mut state, THREAD)
    };
    delete(&mut store.inner.state.lock(), 7);
    let connection = ConnectionState::Reconnecting { attempt: 1 };
    store.inner.set_connection(connection);
    let mut state = store.inner.state.lock();
    assert!(state.takes_page(THREAD, read.id(), None));
    install(&mut state, messages(1..=10), false);
    assert!(!loaded(&state).contains(&7));
    read.finish(&mut state);
    assert!(state.page_reads.changes(THREAD).is_none());
}
