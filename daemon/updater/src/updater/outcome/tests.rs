use akort_daemon_kernel::event_scope::ACTIVITY_FLOOR_KEY;
use akort_daemon_kernel::storage::Store;
use akort_proto::v1;

use super::*;
use crate::updater::control::test_support::{TempDir, draining_state, open_store};
use crate::updater::control::{DaemonActivationOutcome, record_daemon_activation_outcome};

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
        move |tx: &mut Tx| UpdateOutcome::of_update(id, kind, Some("9.0.0"), 1).save(tx.sql)
    };
    write(&store, save("upd-1", OutcomeKind::RolledBack)).await;
    assert_eq!(rows(&store), [], "a raw save alone writes no event");
    write(&store, journal_update_outcome).await;
    write(&store, journal_update_outcome).await;
    write(&store, save("upd-1", OutcomeKind::RolledBack)).await;
    write(&store, journal_update_outcome).await;
    let first = (ActivityKind::UpdateRolledBack, "9.0.0".to_owned());
    assert_eq!(rows(&store), std::slice::from_ref(&first));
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
        storage::set_meta(tx.sql, OUTCOMES_META_KEY, "{not json")
    })
    .await;
    write(&store, journal_update_outcome).await;
    assert_eq!(rows(&store), []);
    write(&store, |tx| {
        UpdateOutcome::of_update("upd-1", OutcomeKind::Installed, Some("9.0.0"), 1).save(tx.sql)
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

#[tokio::test]
async fn a_damaged_journal_blocks_no_update_and_gets_the_outcome_once_it_is_repaired() {
    let dir = TempDir::new("outcome-floor");
    let store = open_store(&dir);
    write(&store, |tx| {
        storage::set_meta(tx.sql, ACTIVITY_FLOOR_KEY, "forty")?;
        write_persisted_state(tx.sql, &draining_state("upd-1"))?;
        let failed = DaemonActivationOutcome::Failed;
        assert!(record_daemon_activation_outcome(
            tx.sql, "upd-1", failed, None
        )?);
        announce_update_state(tx)
    })
    .await;
    assert_eq!(rows(&store), []);
    write(&store, |tx| {
        let state = crate::updater::control::read_persisted_state(tx.sql)?;
        assert_eq!(state.phase, v1::UpdatePhase::Failed as i32, "it commits");
        assert_eq!(read_unjournaled(tx.sql)?.len(), 1);
        journal_update_outcome(tx)?;
        assert_eq!(read_unjournaled(tx.sql)?.len(), 1);
        storage::set_meta(tx.sql, ACTIVITY_FLOOR_KEY, "0")
    })
    .await;
    write(&store, journal_update_outcome).await;
    write(&store, journal_update_outcome).await;
    let failed = (ActivityKind::UpdateFailed, "9.0.0".to_owned());
    assert_eq!(rows(&store), [failed]);
}

#[tokio::test]
async fn an_outcome_that_is_journaled_later_keeps_its_own_time() {
    let dir = TempDir::new("outcome-time");
    let store = open_store(&dir);
    write(&store, |tx| {
        let kind = OutcomeKind::RolledBack;
        UpdateOutcome::of_update("upd-1", kind, Some("9.0.0"), 86_400_250).save(tx.sql)
    })
    .await;
    write(&store, journal_update_outcome).await;
    let state = store.state.read();
    let row = state.tables.activity.values().next().expect("a row");
    assert_eq!(row.occurred_at, Some(ms_to_timestamp(86_400_250)));
}

#[tokio::test]
async fn outcomes_wait_in_order_for_a_damaged_journal_and_only_the_oldest_are_lost() {
    let dir = TempDir::new("outcome-list");
    let store = open_store(&dir);
    write(&store, |tx| {
        storage::set_meta(tx.sql, ACTIVITY_FLOOR_KEY, "forty")
    })
    .await;
    for n in 0..MAX_UNJOURNALED + 2 {
        write(&store, move |tx| {
            let (id, version) = (format!("upd-{n}"), format!("9.0.{n}"));
            for _ in 0..2 {
                UpdateOutcome::of_update(&id, OutcomeKind::Failed, Some(&version), 1)
                    .save(tx.sql)?;
            }
            journal_update_outcome(tx)
        })
        .await;
    }
    assert_eq!(rows(&store), []);
    write(&store, |tx| {
        storage::set_meta(tx.sql, ACTIVITY_FLOOR_KEY, "0")
    })
    .await;
    for _ in 0..2 {
        write(&store, |tx| {
            journal_update_outcome(tx)?;
            assert_eq!(read_unjournaled(tx.sql)?, []);
            Ok(())
        })
        .await;
    }
    let expected: Vec<_> = (2..MAX_UNJOURNALED + 2)
        .map(|n| (ActivityKind::UpdateFailed, format!("9.0.{n}")))
        .collect();
    assert_eq!(rows(&store), expected);
    let state = store.state.read();
    assert!(state.tables.activity.values().all(|row| row.count == 1));
}
