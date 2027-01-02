use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::savepoints::{agent, savepoint_outcome};
use super::writer_failure::open;
use super::*;
use crate::test_support::TempDir;

async fn within<T>(wait: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), wait)
        .await
        .expect("finished in time")
}

fn ready(dir: &TempDir) -> Arc<Store> {
    Arc::new(open(dir, |_| Ok(())).expect("open store"))
}

async fn reported(store: &Store) -> WriterFailure {
    let mut watched = store.writer_failure();
    let failure = within(watched.wait_for(Option::is_some))
        .await
        .expect("the store is open")
        .as_deref()
        .cloned();
    failure.expect("a failure")
}

/// Runs on its own thread, so that a stuck join fails the test instead of hanging it.
fn shut_down(store: &Arc<Store>) -> oneshot::Receiver<()> {
    let (done, finished) = oneshot::channel();
    let store = Arc::clone(store);
    std::thread::spawn(move || {
        store.shutdown();
        drop(store);
        let _ = done.send(());
    });
    finished
}

/// A job that holds the writer until the returned sender fires, then runs `then`.
async fn hold_writer(
    store: &Arc<Store>,
    then: impl FnOnce(&mut Writer) + Send + 'static,
) -> (mpsc::Sender<()>, JoinHandle<Result<(), DaemonError>>) {
    let (gate, opened) = mpsc::channel::<()>();
    let (started, running) = oneshot::channel::<()>();
    let held = Arc::clone(store);
    let job = tokio::spawn(async move {
        held.run(move |writer| {
            let _ = started.send(());
            let _ = opened.recv();
            then(writer);
        })
        .await
    });
    within(running).await.expect("the writer took the job");
    (gate, job)
}

async fn until(reached: impl Fn() -> bool) {
    within(async {
        while !reached() {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

fn envelope() -> CommandEnvelope {
    CommandEnvelope {
        method: "SendRequest",
        actor: "owner".into(),
        sender: crate::identity::ActorKind::Owner,
        device: "desktop-local".into(),
        request_id: akort_proto::new_request_id(),
        target: None,
        request: b"panic".to_vec(),
        redacted_request: None,
    }
}

/// Agent ids, logged events and receipts, as stored.
async fn stored(store: &Store) -> (Vec<String>, i64, i64) {
    let (agents, events, _) = savepoint_outcome(store).await;
    let receipts = store
        .read_sql(|sql| Ok(sql.query_row("SELECT COUNT(*) FROM receipts", [], |row| row.get(0))?))
        .await
        .expect("count receipts");
    (agents, events, receipts)
}

#[tokio::test]
async fn a_panic_turns_every_waiting_and_later_write_away_and_is_reported_once() {
    const WAITING: usize = 300;
    let dir = TempDir::new("writer-panic");
    let store = ready(&dir);
    let hooked = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let calls = Arc::clone(&hooked);
    store.on_writer_failure(Arc::new(move |failure| {
        calls.lock().push((failure.clone(), in_writer_context()));
    }));

    let (gate, panicking) = hold_writer(&store, |_| panic!("the job broke")).await;
    let (submitted, ran) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let waiting: Vec<_> = (0..WAITING)
        .map(|_| {
            let (store, submitted, ran) = (store.clone(), submitted.clone(), ran.clone());
            tokio::spawn(async move {
                submitted.fetch_add(1, Ordering::AcqRel);
                store
                    .run(move |_| {
                        ran.fetch_add(1, Ordering::AcqRel);
                    })
                    .await
            })
        })
        .collect();
    until(|| submitted.load(Ordering::Acquire) == WAITING).await;
    assert_eq!(store.permits.available_permits(), 0, "the queue is full");

    gate.send(()).expect("release the writer");
    timeout(Duration::from_secs(2), async {
        for write in waiting.into_iter().chain([panicking]) {
            let refused = write.await.expect("join");
            assert!(matches!(refused, Err(DaemonError::WriterStopped)));
        }
        let later = store.run(|_| ()).await;
        assert!(matches!(later, Err(DaemonError::WriterStopped)));
    })
    .await
    .expect("every write is refused within 2 s");

    let expected = WriterFailure {
        message: "the job broke".into(),
        committed: false,
    };
    assert_eq!(reported(&store).await, expected);
    within(shut_down(&store)).await.expect("shutdown");
    assert_eq!(*hooked.lock(), [(expected, true)]);
    assert_eq!(ran.load(Ordering::Acquire), 0, "no queued job ran");
}

#[tokio::test]
async fn a_command_that_panics_before_its_commit_leaves_nothing_and_runs_fresh_on_retry() {
    let dir = TempDir::new("writer-panic-before");
    let store = ready(&dir);
    let request = envelope();
    let command = request.clone();
    let lost = within(store.run::<()>(move |writer| {
        let _ = writer.command(&command, |tx| {
            tx.put(agent("lost"));
            let before = "before";
            panic!("{before} the commit")
        });
    }))
    .await;
    assert!(matches!(lost, Err(DaemonError::WriterStopped)));
    assert_eq!(
        reported(&store).await,
        WriterFailure {
            message: "before the commit".into(),
            committed: false,
        }
    );
    within(shut_down(&store)).await.expect("shutdown");
    drop(store);

    let store = ready(&dir);
    assert_eq!(within(stored(&store)).await, (vec![], 0, 0));
    let retried = within(store.run(move |writer| {
        writer.command(&request, |tx| {
            tx.put(agent("kept"));
            Ok(Accepted::completed(1, None))
        })
    }))
    .await
    .expect("run")
    .expect("the retry decides again");
    assert_eq!(retried.phase, Some(v1::ReceiptPhase::Completed as i32));
    let (agents, _, receipts) = within(stored(&store)).await;
    assert_eq!((agents, receipts), (vec!["kept".to_owned()], 1));
    within(shut_down(&store)).await.expect("shutdown");
}

#[tokio::test]
async fn a_command_that_panics_after_its_commit_is_kept_and_its_retry_replays_the_receipt() {
    let dir = TempDir::new("writer-panic-after");
    let store = ready(&dir);
    let request = envelope();
    let command = request.clone();
    let committed = Arc::new(parking_lot::Mutex::new(None));
    let receipt = Arc::clone(&committed);
    let lost = within(store.run::<()>(move |writer| {
        let done = writer.command(&command, |tx| {
            tx.put(agent("kept"));
            Ok(Accepted::completed(1, None))
        });
        *receipt.lock() = Some(done.expect("commit"));
        panic!("after the commit")
    }))
    .await;
    assert!(matches!(lost, Err(DaemonError::WriterStopped)));
    assert_eq!(
        reported(&store).await,
        WriterFailure {
            message: "after the commit".into(),
            committed: true,
        }
    );
    within(shut_down(&store)).await.expect("shutdown");
    drop(store);

    let store = ready(&dir);
    let before = within(stored(&store)).await;
    assert_eq!((&before.0, before.2), (&vec!["kept".to_owned()], 1));
    let replayed = within(store.run(move |writer| {
        writer.command(&request, |_| panic!("the retry must not decide again"))
    }))
    .await
    .expect("run")
    .expect("replay");
    assert_eq!(Some(replayed), committed.lock().take());
    assert_eq!(within(stored(&store)).await, before);
    within(shut_down(&store)).await.expect("shutdown");
}

#[tokio::test]
async fn a_panic_while_shutdown_drains_ends_it_and_ignores_the_previous_jobs_commit() {
    let dir = TempDir::new("writer-panic-drain");
    let store = ready(&dir);
    let (gate, first) = hold_writer(&store, |writer| {
        let written = writer.internal(|tx| {
            tx.put(agent("first"));
            Ok(())
        });
        written.expect("commit").expect("accepted");
    })
    .await;
    let draining = Arc::clone(&store);
    let panicking =
        tokio::spawn(async move { draining.run::<()>(|_| panic!("while draining")).await });
    until(|| store.permits.available_permits() == MAILBOX_DEPTH - 2).await;
    let queued = Arc::clone(&store);
    let behind = tokio::spawn(async move { queued.run(|_| ()).await });
    until(|| store.permits.available_permits() == MAILBOX_DEPTH - 3).await;

    let finished = shut_down(&store);
    until(|| store.permits.is_closed()).await;
    gate.send(()).expect("release the writer");
    within(finished).await.expect("shutdown");

    assert!(within(first).await.expect("join").is_ok());
    for refused in [panicking, behind] {
        let refused = within(refused).await.expect("join");
        assert!(matches!(refused, Err(DaemonError::WriterStopped)));
    }
    assert_eq!(
        reported(&store).await,
        WriterFailure {
            message: "while draining".into(),
            committed: false,
        }
    );
}

/// Writes to the store when dropped, then panics.
struct WritesOnDrop(Arc<Store>, Arc<AtomicUsize>);

impl Drop for WritesOnDrop {
    fn drop(&mut self) {
        let write = std::pin::pin!(self.0.run(|_| ()));
        let polled = write.poll(&mut Context::from_waker(Waker::noop()));
        if matches!(polled, Poll::Ready(Err(DaemonError::WriterStopped))) {
            self.1.fetch_add(1, Ordering::AcqRel);
        }
        panic!("a queued job's destructor broke");
    }
}

#[tokio::test]
async fn a_queued_job_that_uses_the_store_and_panics_when_dropped_does_not_hide_the_failure() {
    let dir = TempDir::new("writer-panic-destructor");
    let store = ready(&dir);
    let (gate, panicking) = hold_writer(&store, |_| panic!("the first panic")).await;
    let refused = Arc::new(AtomicUsize::new(0));
    let (queued, on_drop) = (
        Arc::clone(&store),
        WritesOnDrop(Arc::clone(&store), Arc::clone(&refused)),
    );
    let behind = tokio::spawn(async move { queued.run(move |_| drop(on_drop)).await });
    until(|| store.permits.available_permits() == MAILBOX_DEPTH - 2).await;

    gate.send(()).expect("release the writer");
    assert_eq!(reported(&store).await.message, "the first panic");
    for write in [panicking, behind] {
        let write = within(write).await.expect("join");
        assert!(matches!(write, Err(DaemonError::WriterStopped)));
    }
    assert_eq!(refused.load(Ordering::Acquire), 1);
    within(shut_down(&store)).await.expect("shutdown");
}
