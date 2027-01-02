//! Which waiting workers a commit wakes.

use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use tokio::sync::Notify;

/// One store's waiting workers by key. A permit is only a hint: register, read the table, then wait.
#[derive(Default)]
pub struct Wakes(Mutex<Vec<Registration>>);

struct Registration {
    keys: Box<[&'static str]>,
    permit: Weak<Notify>,
}

impl Wakes {
    /// One permit per commit that enqueued an outbox kind in `keys` or called [`super::Tx::wake`] with one; ends when dropped.
    #[must_use]
    pub fn on(&self, keys: &[&'static str]) -> Arc<Notify> {
        let permit = Arc::new(Notify::new());
        let mut registrations = self.0.lock();
        // A store without keyed commits never reaches the clean-up in `committed`.
        registrations.retain(|registration| registration.permit.strong_count() > 0);
        registrations.push(Registration {
            keys: keys.into(),
            permit: Arc::downgrade(&permit),
        });
        permit
    }

    /// Wakes the workers registered for `key` at once, for a cause that is no row; change what they read first.
    pub fn now(&self, key: &'static str) {
        self.committed(&[key]);
    }

    pub(super) fn committed<K: AsRef<str>>(&self, woken: &[K]) {
        if woken.is_empty() {
            return;
        }
        self.0.lock().retain(|registration| {
            let Some(permit) = registration.permit.upgrade() else {
                return false;
            };
            let matches = |key: &&str| woken.iter().any(|woken| woken.as_ref() == *key);
            if registration.keys.iter().any(matches) {
                permit.notify_one();
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::time::Duration;

    use akort_proto::v1;

    use super::*;
    use crate::error::{DaemonError, Rejection, invalid};
    use crate::storage::{Accepted, CommandEnvelope, Decision, OpenOptions, Store, Tx};
    use crate::test_support::TempDir;

    const KIND: &str = "made_up_kind";
    const NAME: &str = "made_up_name";

    fn open(label: &str) -> (TempDir, Store) {
        let dir = TempDir::new(label);
        let store = Store::open(
            OpenOptions {
                state_dir: &dir.0,
                environment_id: Some("env"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");
        (dir, store)
    }

    async fn internal(
        store: &Store,
        decide: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static,
    ) -> Result<Result<(), Rejection>, DaemonError> {
        store
            .run(move |writer| writer.internal(decide))
            .await
            .expect("run")
    }

    async fn command(
        store: &Store,
        decide: impl FnOnce(&mut Tx) -> Decision + Send + 'static,
    ) -> Result<v1::Receipt, DaemonError> {
        let envelope = CommandEnvelope {
            method: "SendRequest",
            actor: "owner".into(),
            sender: crate::identity::ActorKind::Owner,
            device: "desktop-local".into(),
            request_id: akort_proto::new_request_id(),
            target: None,
            request: Vec::new(),
            redacted_request: None,
        };
        store
            .run(move |writer| writer.command(&envelope, decide))
            .await
            .expect("run")
    }

    /// Takes the stored permit, if there is one.
    async fn woke(permit: &Notify) -> bool {
        tokio::time::timeout(Duration::ZERO, permit.notified())
            .await
            .is_ok()
    }

    fn stage(tx: &mut Tx, intent: &str) {
        tx.enqueue(intent, KIND, ("agents", "a1"), Vec::new());
        tx.wake(NAME);
    }

    fn outbox_rows(store: &Store) -> i64 {
        store
            .read_sql_blocking(|sql| {
                Ok(sql.query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))?)
            })
            .expect("read")
    }

    /// A deferred foreign key fails the COMMIT itself, after every row was written.
    fn refuse_the_commit(tx: &mut Tx) {
        tx.sql
            .execute(
                "INSERT INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor)
                 VALUES ('orphan', 'o', 'x', 0, 0, 1)",
                [],
            )
            .expect("deferred until the commit");
    }

    fn assert_foreign_key_refusal(error: DaemonError) {
        let DaemonError::Sqlite(error) = error else {
            panic!("not an SQLite error: {error}");
        };
        assert_eq!(
            error.sqlite_error().map(|e| i32::from(e.extended_code)),
            Some(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_commit_gives_one_permit_to_each_registration_it_holds_work_for() {
        let (_dir, store) = open("wake-commit");
        let kind = store.wakes().on(&[KIND]);
        let name = store.wakes().on(&[NAME]);
        let both = store.wakes().on(&[KIND, NAME]);
        let other = store.wakes().on(&["other"]);

        // An armed wait takes the first wake, so a second one would stay behind as a permit.
        let mut first = pin!(both.notified());
        assert!(!first.as_mut().enable());
        internal(&store, |tx| {
            stage(tx, "by-internal");
            Ok(())
        })
        .await
        .expect("commit")
        .expect("accepted");
        assert!(first.as_mut().enable(), "the armed wait was woken");
        assert!(!woke(&both).await, "one permit, however many keys match");
        assert!(woke(&kind).await);
        assert!(woke(&name).await);

        let mut first = pin!(both.notified());
        assert!(!first.as_mut().enable());
        command(&store, |tx| {
            stage(tx, "by-command");
            Ok(Accepted::completed(1, None))
        })
        .await
        .expect("commit");
        assert!(first.as_mut().enable(), "the armed wait was woken");
        assert!(!woke(&both).await, "one permit, however many keys match");
        assert!(woke(&kind).await);
        assert!(woke(&name).await);
        assert_eq!(outbox_rows(&store), 2, "each path stored its own row");

        internal(&store, |tx| {
            tx.wake(NAME);
            Ok(())
        })
        .await
        .expect("commit")
        .expect("accepted");
        assert!(!woke(&kind).await, "only its own key wakes a worker");
        assert!(woke(&name).await, "a wake needs no row");
        assert!(!woke(&other).await);
    }

    #[tokio::test]
    async fn a_rejection_wakes_nobody() {
        let (_dir, store) = open("wake-rejected");
        let permit = store.wakes().on(&[KIND, NAME]);
        let refused = internal(&store, |tx| {
            stage(tx, "intent");
            Err(invalid())
        })
        .await;
        assert!(refused.expect("no storage error").is_err());
        assert!(!woke(&permit).await);

        let receipt = command(&store, |tx| {
            stage(tx, "intent");
            tx.savepoint(|tx| {
                stage(tx, "intent");
                Ok::<_, DaemonError>(())
            })
            .expect("savepoint usable")
            .expect("kept");
            Err(invalid())
        })
        .await
        .expect("a rejection still commits a receipt");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert!(!woke(&permit).await);
    }

    #[tokio::test]
    async fn a_rolled_back_savepoint_wakes_nobody_and_a_kept_one_does() {
        let (_dir, store) = open("wake-savepoint");
        let kind = store.wakes().on(&[KIND]);
        let name = store.wakes().on(&[NAME]);
        let outer = store.wakes().on(&["outer"]);
        internal(&store, |tx| {
            tx.wake("outer");
            let refused = tx
                .savepoint(|tx| {
                    tx.savepoint(|tx| {
                        stage(tx, "intent");
                        Ok::<_, DaemonError>(())
                    })
                    .expect("savepoint usable")
                    .expect("kept by its parent");
                    stage(tx, "intent");
                    Err::<(), _>(DaemonError::Invalid("refused".into()))
                })
                .expect("savepoint usable");
            assert!(refused.is_err());
            Ok(())
        })
        .await
        .expect("commit")
        .expect("accepted");
        assert!(!woke(&kind).await);
        assert!(!woke(&name).await);
        assert_eq!(outbox_rows(&store), 0);
        assert!(woke(&outer).await, "what came before the savepoint stays");

        internal(&store, |tx| {
            tx.savepoint(|tx| {
                stage(tx, "intent");
                Ok::<_, DaemonError>(())
            })
            .expect("savepoint usable")
            .expect("kept");
            Ok(())
        })
        .await
        .expect("commit")
        .expect("accepted");
        assert!(woke(&kind).await, "the kind a savepoint flushed wakes");
        assert!(woke(&name).await, "the key a savepoint named wakes");
        assert_eq!(outbox_rows(&store), 1);
    }

    #[tokio::test]
    async fn a_failed_commit_wakes_nobody() {
        let (_dir, store) = open("wake-failed-commit");
        let permit = store.wakes().on(&[KIND, NAME]);
        let failed = internal(&store, |tx| {
            stage(tx, "intent");
            refuse_the_commit(tx);
            Ok(())
        })
        .await;
        assert_foreign_key_refusal(failed.expect_err("commit refused"));
        assert!(!woke(&permit).await);
        assert_eq!(outbox_rows(&store), 0);

        let failed = command(&store, |tx| {
            stage(tx, "intent");
            refuse_the_commit(tx);
            Ok(Accepted::completed(1, None))
        })
        .await;
        assert_foreign_key_refusal(failed.expect_err("commit refused"));
        assert!(!woke(&permit).await);
        assert_eq!(outbox_rows(&store), 0);
    }

    #[tokio::test]
    async fn work_committed_between_register_and_wait_is_seen() {
        let (_dir, store) = open("wake-between");
        let permit = store.wakes().on(&[KIND]);
        assert_eq!(outbox_rows(&store), 0);
        internal(&store, |tx| {
            stage(tx, "intent");
            Ok(())
        })
        .await
        .expect("commit")
        .expect("accepted");
        tokio::time::timeout(Duration::from_secs(10), permit.notified())
            .await
            .expect("the permit was kept for the wait");
        assert_eq!(outbox_rows(&store), 1);
    }

    #[tokio::test]
    async fn two_stores_in_one_process_do_not_wake_each_other() {
        let (_dir_a, a) = open("wake-store-a");
        let (_dir_b, b) = open("wake-store-b");
        let (on_a, on_b) = (a.wakes().on(&[KIND]), b.wakes().on(&[KIND]));
        internal(&a, |tx| {
            stage(tx, "intent");
            Ok(())
        })
        .await
        .expect("commit")
        .expect("accepted");
        assert!(woke(&on_a).await);
        assert!(!woke(&on_b).await);
    }

    #[tokio::test]
    async fn a_wake_without_a_commit_is_kept_for_its_key_alone() {
        let wakes = Wakes::default();
        let (named, other) = (wakes.on(&[KIND, NAME]), wakes.on(&[KIND]));
        wakes.now(NAME);
        wakes.now(NAME);
        assert!(woke(&named).await, "it came before the wait");
        assert!(!woke(&named).await, "two wakes before a wait are one");
        assert!(!woke(&other).await);
    }

    #[test]
    fn a_dropped_registration_is_forgotten() {
        let wakes = Wakes::default();
        let kept = wakes.on(&[NAME]);
        for _ in 0..3 {
            drop(wakes.on(&[KIND]));
        }
        assert_eq!(
            wakes.0.lock().len(),
            2,
            "without a commit, the next one removes it"
        );
        wakes.committed(&["other".to_owned()]);
        assert_eq!(wakes.0.lock().len(), 1, "a commit for others removes it");
        drop(kept);
        wakes.committed(&[NAME.to_owned()]);
        assert!(wakes.0.lock().is_empty(), "a commit for it removes it");
    }
}
