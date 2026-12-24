//! The pool of read-only connections: callers are served in arrival order and a waiting one occupies no thread.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use super::migrations::STATEMENT_CACHE;
use crate::error::DaemonError;

#[doc(hidden)]
pub const READERS: usize = 4;

/// A pooled connection, or `None` after a damaged one was dropped: the next read opens its replacement.
type Slot = Option<Connection>;

/// Takes the slot it is offered, or returns it when its caller is gone.
type Waiter = Box<dyn FnOnce(Slot) -> Result<(), Slot> + Send>;

pub(super) struct Readers {
    pool: Arc<Pool>,
}

struct Pool {
    path: PathBuf,
    queue: Mutex<Queue>,
}

/// `idle` and `waiting` are never both non-empty.
struct Queue {
    idle: Vec<Slot>,
    waiting: VecDeque<Waiter>,
    closed: bool,
}

impl Readers {
    /// Opens every connection up front, so a database that cannot be read fails the open.
    pub(super) fn open(path: &Path) -> Result<Self, DaemonError> {
        let idle = (0..READERS)
            .map(|_| connect(path).map(Some))
            .collect::<Result<_, _>>()?;
        let queue = Queue {
            idle,
            waiting: VecDeque::new(),
            closed: false,
        };
        Ok(Self {
            pool: Arc::new(Pool {
                path: path.to_owned(),
                queue: Mutex::new(queue),
            }),
        })
    }

    /// Runs `read` on the blocking pool once a connection is free; a caller dropped before that never runs it.
    pub(super) async fn read<R: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, DaemonError> {
        let (started, start) = oneshot::channel();
        let (pool, runtime) = (self.pool.clone(), Handle::current());
        self.pool.serve(Box::new(move |slot| {
            if started.is_closed() {
                return Err(slot);
            }
            let lease = Lease::new(pool, slot);
            // A caller that left just now drops the handle; its read still runs and returns the lease.
            let _ = started.send(runtime.spawn_blocking(move || lease.run(read)));
            Ok(())
        }));
        let running = start.await.map_err(|_| DaemonError::ReadersStopped)?;
        running
            .await
            .map_err(|error| DaemonError::Invalid(format!("reader task failed: {error}")))?
    }

    /// [`Self::read`] on the calling thread, queued behind the callers already waiting.
    pub(super) fn read_blocking<R>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError>,
    ) -> Result<R, DaemonError> {
        let (granted, grant) = mpsc::channel();
        let pool = self.pool.clone();
        self.pool.serve(Box::new(move |slot| {
            let _ = granted.send(Lease::new(pool, slot));
            Ok(())
        }));
        let lease = grant.recv().map_err(|_| DaemonError::ReadersStopped)?;
        lease.run(read)
    }

    /// Closes idle connections now and busy ones as their read ends, and refuses waiting and later reads; idempotent.
    pub(super) fn close(&self) {
        let (idle, waiting) = {
            let mut queue = self.pool.queue.lock();
            queue.closed = true;
            (
                std::mem::take(&mut queue.idle),
                std::mem::take(&mut queue.waiting),
            )
        };
        if !waiting.is_empty() {
            tracing::warn!(refused = waiting.len(), "reads refused: the store closed");
        }
        drop((idle, waiting));
    }
}

impl Pool {
    fn serve(&self, waiter: Waiter) {
        let slot = {
            let mut queue = self.queue.lock();
            if queue.closed {
                None
            } else if let Some(slot) = queue.idle.pop() {
                Some(slot)
            } else {
                queue.waiting.push_back(waiter);
                return;
            }
        };
        if let Some(slot) = slot
            && let Err(declined) = waiter(slot)
        {
            self.give_back(declined);
        }
    }

    /// Hands the slot to the longest-waiting caller still there, else parks it.
    fn give_back(&self, mut slot: Slot) {
        loop {
            let waiter = {
                let mut queue = self.queue.lock();
                if queue.closed {
                    break;
                }
                match queue.waiting.pop_front() {
                    Some(waiter) => waiter,
                    None => {
                        queue.idle.push(slot);
                        return;
                    }
                }
            };
            match waiter(slot) {
                Ok(()) => return,
                Err(declined) => slot = declined,
            }
        }
        drop(slot);
    }
}

/// One caller's use of a slot; dropping it gives the slot back, even unused or while unwinding.
struct Lease {
    pool: Arc<Pool>,
    slot: Slot,
    reading: bool,
}

impl Lease {
    fn new(pool: Arc<Pool>, slot: Slot) -> Self {
        Self {
            pool,
            slot,
            reading: false,
        }
    }

    fn run<R>(
        mut self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError>,
    ) -> Result<R, DaemonError> {
        let conn = match self.slot.take() {
            Some(conn) => conn,
            None => connect(&self.pool.path).inspect_err(|error| {
                tracing::error!(%error, "no replacement read connection; the read fails");
            })?,
        };
        let conn = self.slot.insert(conn);
        self.reading = true;
        let result = read(conn);
        self.reading = false;
        result
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut slot = self.slot.take();
        if self.reading {
            tracing::error!("a read panicked; its connection is replaced");
            slot = None;
        } else if let Some(conn) = &slot
            && !conn.is_autocommit()
        {
            match conn.execute_batch("ROLLBACK") {
                Ok(()) => tracing::error!("a read left its transaction open; rolled back"),
                Err(error) => {
                    tracing::error!(%error, "a read left its transaction open; its connection is replaced");
                    slot = None;
                }
            }
        }
        self.pool.give_back(slot);
    }
}

fn connect(path: &Path) -> Result<Connection, DaemonError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    Ok(conn)
}
