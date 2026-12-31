use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_proto::v1;
use tokio::sync::Notify;

use super::*;
use crate::updater::control::test_support::{TempDir, draining_state};
use crate::updater::control::{DaemonActivationOutcome, record_daemon_activation_outcome};

fn open_store(dir: &TempDir) -> Store {
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some("env"),
        clock: Arc::new(SystemClock),
        outbox_notify: Arc::new(Notify::new()),
        mesh: Default::default(),
    };
    Store::open(options, |_| Ok(())).expect("open store")
}

async fn write(
    store: &Store,
    body: impl FnOnce(&mut Tx) -> Result<(), DaemonError> + Send + 'static,
) {
    let done = store.run(move |writer| writer.internal(move |tx| body(tx).map_err(refuse)));
    done.await
        .expect("run")
        .expect("no storage error")
        .expect("accepted");
}

fn refuse(error: DaemonError) -> Rejection {
    refuse_unsaved("run a test write", error)
}

fn rows(store: &Store) -> Vec<(ActivityKind, String)> {
    let state = store.state.read();
    let rows = state.tables.activity.values();
    rows.map(|row| {
        let kind = ActivityKind::try_from(row.kind.expect("kind")).expect("known kind");
        assert_eq!(row.audience, Some(v1::ActivityAudience::Owner as i32));
        (kind, row.subject_title.clone())
    })
    .collect()
}

#[tokio::test]
async fn a_saved_outcome_is_journaled_once_however_often_it_is_reconciled() {
    let dir = TempDir::new("outcome-once");
    let store = open_store(&dir);
    let save = |id: &'static str, kind| {
        move |tx: &mut Tx| UpdateOutcome::of_update(id, kind, "9.0.0", 1).save(tx.sql)
    };
    write(&store, save("upd-1", OutcomeKind::RolledBack)).await;
    assert_eq!(rows(&store), [], "a raw save alone writes no event");
    write(&store, journal_update_outcome).await;
    write(&store, journal_update_outcome).await;
    write(&store, save("upd-1", OutcomeKind::RolledBack)).await;
    write(&store, journal_update_outcome).await;
    let first = (ActivityKind::UpdateRolledBack, "9.0.0".to_owned());
    assert_eq!(rows(&store), [first.clone()]);
    write(&store, save("upd-2", OutcomeKind::Failed)).await;
    write(&store, journal_update_outcome).await;
    let second = (ActivityKind::UpdateFailed, "9.0.0".to_owned());
    assert_eq!(rows(&store), [first, second]);
}

#[tokio::test]
async fn an_unreadable_outcome_is_skipped_and_the_next_one_is_journaled() {
    let dir = TempDir::new("outcome-unreadable");
    let store = open_store(&dir);
    write(&store, |tx| {
        storage::set_meta(tx.sql, OUTCOME_META_KEY, "{not json")
    })
    .await;
    write(&store, journal_update_outcome).await;
    assert_eq!(rows(&store), []);
    write(&store, |tx| {
        UpdateOutcome::of_update("upd-1", OutcomeKind::Installed, "9.0.0", 1).save(tx.sql)
    })
    .await;
    write(&store, journal_update_outcome).await;
    let installed = (ActivityKind::UpdateInstalled, "9.0.0".to_owned());
    assert_eq!(rows(&store), [installed]);
}

#[tokio::test]
async fn an_activation_outcome_is_saved_with_the_state_it_ends() {
    let dir = TempDir::new("outcome-activation");
    let store = open_store(&dir);
    for (update_id, outcome, kind) in [
        (
            "upd-1",
            DaemonActivationOutcome::Completed,
            ActivityKind::UpdateInstalled,
        ),
        (
            "upd-2",
            DaemonActivationOutcome::RolledBack,
            ActivityKind::UpdateRolledBack,
        ),
        (
            "upd-3",
            DaemonActivationOutcome::Failed,
            ActivityKind::UpdateFailed,
        ),
    ] {
        write(&store, move |tx| {
            write_persisted_state(tx.sql, &draining_state(update_id))?;
            let other =
                record_daemon_activation_outcome(tx.sql, "upd-other", outcome, Some("secret"))?;
            assert!(!other, "another update leaves no outcome");
            assert!(record_daemon_activation_outcome(
                tx.sql,
                update_id,
                outcome,
                Some("secret")
            )?);
            announce_update_state(tx)
        })
        .await;
        assert_eq!(rows(&store).last(), Some(&(kind, "9.0.0".to_owned())));
    }
    assert_eq!(rows(&store).len(), 3);
    let state = store.state.read();
    let mut texts = state.tables.activity.values().map(|row| format!("{row:?}"));
    assert!(
        texts.all(|text| !text.contains("secret")),
        "error text stays out of the journal"
    );
}
