use std::sync::Mutex as StdMutex;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use super::savepoints::{agent, savepoint_store};
use super::*;
use crate::storage::readers::{READERS, Readers};

const DEADLINE: Duration = Duration::from_secs(60);

/// Runs `test` on its own thread and runtime, so a deadlock fails it instead of stalling the suite.
fn bounded<F: Future<Output = ()>>(
    mut runtime: tokio::runtime::Builder,
    test: impl FnOnce() -> F + Send + 'static,
) {
    let (done, finished) = channel();
    let worker = std::thread::spawn(move || {
        let runtime = runtime.enable_all().build().expect("runtime");
        runtime.block_on(test());
        let _ = done.send(());
    });
    match finished.recv_timeout(DEADLINE) {
        Ok(()) => worker.join().expect("worker"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("deadlock"),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("the worker panicked"))
        }
    }
}

type Task<R> = tokio::task::JoinHandle<Result<R, DaemonError>>;

/// A read holding one connection until told to finish.
async fn hold(store: &Arc<Store>) -> (Sender<()>, Task<()>) {
    let (release, released) = channel();
    let (started, running) = oneshot::channel();
    let store = store.clone();
    let task = tokio::spawn(async move {
        let read = move |_: &Connection| {
            let _ = started.send(());
            released.recv_timeout(DEADLINE).expect("released");
            Ok(())
        };
        store.read_sql(read).await
    });
    running.await.expect("the read runs");
    (release, task)
}

async fn hold_all(store: &Arc<Store>) -> Vec<(Sender<()>, Task<()>)> {
    let mut held = Vec::new();
    for _ in 0..READERS {
        held.push(hold(store).await);
    }
    held
}

/// Queues `read` behind every caller already waiting: a poll on this thread is enough to take its place.
async fn queue<R: Send + 'static>(
    store: &Arc<Store>,
    read: impl FnOnce(&Connection) -> Result<R, DaemonError> + Send + 'static,
) -> Task<R> {
    let mut queued = Box::pin({
        let store = store.clone();
        async move { store.read_sql(read).await }
    });
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(queued.as_mut().poll(cx))).await;
    assert!(first.is_pending(), "every connection is busy");
    tokio::spawn(queued)
}

fn store(name: &str) -> (std::path::PathBuf, Arc<Store>) {
    let (dir, store) = savepoint_store(name);
    (dir, Arc::new(store))
}

fn finish((dir, store): (std::path::PathBuf, Arc<Store>)) {
    store.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_read_completes_while_others_are_held_open() {
    bounded(tokio::runtime::Builder::new_multi_thread(), || async {
        let rig = store("readers-parallel");
        let mut held = Vec::new();
        for _ in 0..READERS - 1 {
            held.push(hold(&rig.1).await);
        }
        let one = |sql: &Connection| Ok(sql.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))?);
        assert_eq!(rig.1.read_sql(one).await.expect("a free connection"), 1);
        for (release, task) in held {
            assert!(!task.is_finished());
            release.send(()).expect("release");
            task.await.expect("join").expect("held read");
        }
        finish(rig);
    });
}

#[test]
fn waiting_reads_hold_no_thread_and_run_in_arrival_order() {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.max_blocking_threads(READERS + 1);
    bounded(runtime, || async {
        let rig = store("readers-fair");
        let mut held = hold_all(&rig.1).await;
        let order = Arc::new(StdMutex::new(Vec::new()));
        let mut waiting = Vec::new();
        for n in 0..20 {
            let order = order.clone();
            let read = move |_: &Connection| {
                order.lock().expect("order").push(n);
                Ok(())
            };
            waiting.push(queue(&rig.1, read).await);
        }
        tokio::task::spawn_blocking(|| ())
            .await
            .expect("the spare blocking thread is free");
        let abandoned = waiting.remove(3);
        abandoned.abort();
        assert!(abandoned.await.expect_err("aborted").is_cancelled());

        let (release, first) = held.pop().expect("held");
        release.send(()).expect("release");
        first.await.expect("join").expect("held read");
        for task in waiting {
            task.await.expect("join").expect("waiting read");
        }
        let expected: Vec<_> = (0..20).filter(|n| *n != 3).collect();
        assert_eq!(*order.lock().expect("order"), expected);
        for (release, task) in held {
            release.send(()).expect("release");
            task.await.expect("join").expect("held read");
        }
        finish(rig);
    });
}

#[test]
fn a_blocking_read_on_the_runtime_thread_gets_past_waiting_tasks_that_thread_cannot_poll() {
    bounded(tokio::runtime::Builder::new_current_thread(), || async {
        let rig = store("readers-blocking");
        let held = hold_all(&rig.1).await;
        let mut waiting = Vec::new();
        for _ in 0..2 * READERS {
            waiting.push(queue(&rig.1, |_| Ok(())).await);
        }
        for (release, _) in &held {
            release.send(()).expect("release");
        }
        rig.1.read_sql_blocking(|_| Ok(())).expect("served");
        for task in waiting
            .into_iter()
            .chain(held.into_iter().map(|held| held.1))
        {
            task.await.expect("join").expect("read");
        }
        finish(rig);
    });
}

#[derive(Clone, Default)]
struct Log(Arc<StdMutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What `run` returned and everything it logged on this thread.
fn logged<T>(run: impl FnOnce() -> T) -> (T, String) {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .finish();
    let out = tracing::subscriber::with_default(subscriber, run);
    let text = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf-8");
    (out, text)
}

/// Marks the next connection handed out, or reads its mark: a replaced connection has none.
fn mark(readers: &Readers, value: Option<i64>) -> i64 {
    let read = readers.read_blocking(|sql| {
        assert!(sql.is_autocommit(), "no transaction is inherited");
        if let Some(value) = value {
            sql.pragma_update(None, "cache_size", value)?;
        }
        Ok(sql.query_row("PRAGMA cache_size", [], |row| row.get(0))?)
    });
    read.expect("mark")
}

#[test]
fn damaged_connections_are_repaired_before_reuse_and_reported() {
    let (dir, store) = savepoint_store("readers-damage");
    let readers = &store.readers;
    let unmarked = mark(readers, None);
    assert_eq!(mark(readers, Some(777)), 777);

    let open = "BEGIN; SELECT COUNT(*) FROM entities;";
    let (left, log) = logged(|| readers.read_blocking(|sql| Ok(sql.execute_batch(open)?)));
    left.expect("read");
    assert!(
        log.contains("ERROR") && log.contains("rolled back"),
        "{log}"
    );
    assert_eq!(mark(readers, None), 777, "the same connection, rolled back");

    let panicking = || {
        let read = std::panic::AssertUnwindSafe(|| {
            readers.read_blocking::<()>(|sql| {
                sql.execute_batch(open)?;
                panic!("reader bug")
            })
        });
        std::panic::catch_unwind(read).expect_err("the panic reaches the caller")
    };
    let (_, log) = logged(panicking);
    assert!(log.contains("ERROR") && log.contains("replaced"), "{log}");
    assert_eq!(mark(readers, None), unmarked, "a new connection");

    panicking();
    let (ledger, away) = (store.path.clone(), dir.join("away"));
    std::fs::rename(&ledger, &away).expect("hide the ledger");
    let (refused, log) = logged(|| readers.read_blocking(|_| Ok(())));
    assert!(
        matches!(refused, Err(DaemonError::Sqlite(_))),
        "{refused:?}"
    );
    assert!(log.contains("ERROR"), "{log}");
    std::fs::rename(&away, &ledger).expect("restore the ledger");
    assert_eq!(mark(readers, None), unmarked, "the slot was not lost");

    store.shutdown();
    assert!(Readers::open(&dir.join("missing")).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_panic_reaches_an_async_caller_as_an_error_and_a_read_cannot_write() {
    let rig = store("readers-panic");
    for _ in 0..2 * READERS {
        let failed = rig.1.read_sql::<()>(|_| panic!("reader bug")).await;
        let error = failed.expect_err("panicked").to_string();
        assert!(error.contains("reader task failed"), "{error}");
    }
    let write = |sql: &Connection| Ok(sql.execute("DELETE FROM entities", [])?);
    let refused = rig.1.read_sql(write).await.expect_err("read-only");
    assert!(refused.to_string().contains("readonly"), "{refused}");
    finish(rig);
}

/// Descriptors this process holds on `path`.
#[cfg(target_os = "linux")]
fn descriptors(path: &std::path::Path) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("descriptors")
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target == path)
        .count()
}

#[test]
fn shutdown_closes_every_connection_and_refuses_waiting_and_later_reads() {
    bounded(tokio::runtime::Builder::new_multi_thread(), || async {
        let rig = store("readers-close");
        let held = hold_all(&rig.1).await;
        let waiting = queue(&rig.1, |_| Ok(())).await;
        rig.1.shutdown();
        let refused = waiting.await.expect("join");
        assert!(matches!(refused, Err(DaemonError::ReadersStopped)));
        for (release, task) in held {
            release.send(()).expect("release");
            task.await.expect("join").expect("a started read finishes");
        }
        #[cfg(target_os = "linux")]
        assert_eq!(descriptors(&rig.1.path), 0);
        let refused = rig.1.read_sql(|_| Ok(())).await;
        assert!(matches!(refused, Err(DaemonError::ReadersStopped)));
        let refused = rig.1.read_sql_blocking(|_| Ok(()));
        assert!(matches!(refused, Err(DaemonError::ReadersStopped)));
        finish(rig);
    });
}

#[test]
fn readers_and_writers_on_connection_then_projection_never_deadlock() {
    const ROUNDS: usize = 60;
    bounded(tokio::runtime::Builder::new_multi_thread(), || async {
        let rig = store("readers-order");
        let mut tasks = tokio::task::JoinSet::new();
        for reader in 0..3 * READERS {
            let store = rig.1.clone();
            tasks.spawn(async move {
                for _ in 0..ROUNDS {
                    let state = store.state.clone();
                    let read = move |sql: &Connection| {
                        let tx = sql.unchecked_transaction()?;
                        let known = {
                            let state = state.read();
                            tx.query_row("SELECT 1 FROM environment", [], |_| Ok(()))?;
                            std::thread::yield_now();
                            state.tables.agents.len() as i64
                        };
                        let count = "SELECT COUNT(*) FROM entities WHERE kind = 'agents'";
                        let stored: i64 = tx.query_row(count, [], |row| row.get(0))?;
                        Ok((known, stored))
                    };
                    let (known, stored) = if reader % 4 == 0 {
                        store.read_sql_blocking(read).expect("read")
                    } else {
                        store.read_sql(read).await.expect("read")
                    };
                    assert_eq!(known, stored, "the snapshot equals the projection");
                    let _ = store.state.read().tables.agents.len();
                }
            });
        }
        for writer in 0..2 {
            let store = rig.1.clone();
            tasks.spawn(async move {
                for n in 0..ROUNDS {
                    let id = format!("agent-{writer}-{n}");
                    let put = move |writer: &mut Writer| {
                        writer.internal(|tx| {
                            tx.put(agent(&id));
                            Ok(())
                        })
                    };
                    store
                        .run(put)
                        .await
                        .expect("run")
                        .expect("tx")
                        .expect("accepted");
                }
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.expect("no task panicked");
        }
        assert_eq!(rig.1.state.read().tables.agents.len(), 2 * ROUNDS);
        finish(rig);
    });
}

#[cfg(debug_assertions)]
#[test]
fn debug_builds_refuse_a_nested_projection_read_and_a_connection_under_it() {
    let (dir, store) = savepoint_store("readers-nesting");
    let refused = |attempt: &dyn Fn()| {
        let held = store.state.read();
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(attempt)).is_err();
        drop(held);
        refused
    };
    assert!(refused(&|| drop(store.state.read())));
    assert!(refused(&|| {
        let _ = store.read_sql_blocking(|_| Ok(()));
    }));
    assert!(!refused(&|| ()));
    drop(store.state.read());
    store.read_sql_blocking(|_| Ok(())).expect("released");
    store.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
