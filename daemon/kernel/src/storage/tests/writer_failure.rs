use std::panic::{AssertUnwindSafe, catch_unwind};

use parking_lot::Mutex;

use super::*;
use crate::storage::writer_failure::WriterContext;
use crate::test_support::TempDir;

fn open(
    dir: &TempDir,
    prepare: impl FnOnce(&mut Writer) -> Result<(), DaemonError>,
) -> Result<Store, DaemonError> {
    Store::open(
        OpenOptions {
            state_dir: &dir.0,
            environment_id: Some("env-writer"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        prepare,
    )
}

fn failure(message: &str) -> WriterFailure {
    WriterFailure {
        message: message.to_owned(),
        committed: true,
    }
}

#[tokio::test]
async fn prepare_and_queued_jobs_run_in_the_writer_context_and_the_caller_does_not() {
    let dir = TempDir::new("writer-context");
    assert!(!in_writer_context());
    let mut prepared = false;
    let store = open(&dir, |_| {
        prepared = in_writer_context();
        Ok(())
    })
    .expect("open store");
    assert!(prepared, "prepare runs in the writer context");
    assert!(!in_writer_context(), "opening the store ends the mark");
    assert!(store.run(|_| in_writer_context()).await.expect("job"));
    assert!(!in_writer_context(), "a job marks only the writer thread");
}

#[test]
fn a_failed_or_panicked_prepare_leaves_the_caller_unmarked() {
    let dir = TempDir::new("writer-context-failed");
    let refused = open(&dir, |_| Err(DaemonError::Invalid("refused".into())));
    assert!(matches!(refused, Err(DaemonError::Invalid(_))));
    assert!(!in_writer_context(), "after an error");

    let mut marked = false;
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        open(&dir, |_| {
            marked = in_writer_context();
            panic!("prepare panicked")
        })
    }));
    assert!(panicked.is_err());
    assert!(marked);
    assert!(!in_writer_context(), "after a panic");
}

#[test]
fn a_nested_guard_restores_the_outer_mark() {
    let outer = WriterContext::enter();
    drop(WriterContext::enter());
    assert!(in_writer_context());
    drop(outer);
    assert!(!in_writer_context());
}

#[test]
fn a_failure_is_published_before_the_hook_and_reported_once() {
    let dir = TempDir::new("writer-failure");
    let store = open(&dir, |_| Ok(())).expect("open store");
    let mut watched = store.writer_failure();
    assert_eq!(*watched.borrow_and_update(), None);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let (calls, at_hook) = (Arc::clone(&seen), store.writer_failure());
    store.on_writer_failure(Arc::new(move |failure| {
        let published = at_hook.borrow().as_deref().cloned();
        calls.lock().push((failure.clone(), published));
    }));

    store.failure.publish(failure("first"));
    store.failure.publish(failure("second"));

    assert_eq!(
        *seen.lock(),
        [(failure("first"), Some(failure("first")))],
        "one call, after the failure was published"
    );
    assert!(watched.has_changed().expect("the store is open"));
    assert_eq!(watched.borrow().as_deref(), Some(&failure("first")));
}

#[test]
fn a_hook_that_could_never_run_is_refused() {
    let dir = TempDir::new("writer-hook");
    let store = open(&dir, |_| Ok(())).expect("open store");
    store.on_writer_failure(Arc::new(|_| {}));
    let second = catch_unwind(AssertUnwindSafe(|| {
        store.on_writer_failure(Arc::new(|_| {}));
    }));
    assert!(second.is_err(), "a second hook");

    let dir = TempDir::new("writer-hook-late");
    let store = open(&dir, |_| Ok(())).expect("open store");
    store.failure.publish(failure("first"));
    let late = catch_unwind(AssertUnwindSafe(|| {
        store.on_writer_failure(Arc::new(|_| {}));
    }));
    assert!(late.is_err(), "a hook set after the failure");
}
