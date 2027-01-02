//! The open store: writer mailbox, SQL readers and shutdown.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, oneshot, watch};

use super::events::log_bounds;
use super::flush::CommitBatch;
use super::migrations::{configure, migrate_schema, refuse_foreign_database};
use super::open::{DATABASE_FILE, OpenOptions, PreflightStore, StoreRuntime, load_state};
use super::projection::Projection;
use super::raw_rows;
use super::readers::Readers;
use super::staged::Flushed;
use super::tx::{RollbackHooks, Tx};
use super::wake::Wakes;
use super::writer::{CommitMark, Job, Writer};
use super::writer_failure::{
    FailureReport, WriterContext, WriterFailure, WriterFailureHook, panic_text,
};
use crate::error::DaemonError;
use crate::state::DaemonState;

const EVENT_FANOUT_DEPTH: usize = 1024;

pub(super) const MAILBOX_DEPTH: usize = 256;

type Admitted = (Job, OwnedSemaphorePermit);

pub(super) struct WriterMailbox {
    /// Holds admitted jobs alongside their bounded semaphore permits plus the shutdown flag.
    queue: StdMutex<(VecDeque<Admitted>, bool)>,
    wake: Condvar,
}

impl WriterMailbox {
    fn lock(&self) -> MutexGuard<'_, (VecDeque<Admitted>, bool)> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for the next admitted job; `None` once the mailbox is closed and drained.
    fn next(&self) -> Option<Admitted> {
        let mut state = self.lock();
        while state.0.is_empty() && !state.1 {
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.0.pop_front()
    }

    /// Admits no more jobs; the admitted ones are still drained.
    fn close(&self) {
        self.lock().1 = true;
        self.wake.notify_all();
    }

    /// Closes the mailbox and takes the jobs that will never run, for the caller to drop unlocked.
    fn abandon(&self) -> VecDeque<Admitted> {
        let mut state = self.lock();
        state.1 = true;
        std::mem::take(&mut state.0)
    }
}

/// The writer thread's side of the store.
struct WriterThread {
    mailbox: Arc<WriterMailbox>,
    permits: Arc<Semaphore>,
    failure: Arc<FailureReport>,
}

impl WriterThread {
    fn serve(self, writer: Writer) {
        let _context = WriterContext::enter();
        // Rebound so that the writer also drops inside the context.
        let mut writer = writer;
        while let Some((job, _permit)) = self.mailbox.next() {
            writer.commits.reset();
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| job(&mut writer))) {
                self.fail(&*panic, writer.commits.committed());
                return;
            }
        }
    }

    /// Turns every waiting and later caller away before the hook runs, because the hook may end the process.
    fn fail(&self, panic: &(dyn Any + Send), committed: bool) {
        for job in self.mailbox.abandon() {
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| drop(job))) {
                tracing::error!(
                    code = "writer_job_drop_panicked",
                    panic = %panic_text(&*panic),
                    "dropping a queued job panicked after the writer failed"
                );
            }
        }
        self.permits.close();
        self.failure
            .publish(WriterFailure::from_panic(panic, committed));
    }
}

#[doc(hidden)]
pub struct Store {
    pub env: String,
    pub epoch: String,
    pub path: PathBuf,
    pub state: Arc<Projection>,
    pub events: broadcast::Sender<Arc<CommitBatch>>,
    pub(super) wakes: Arc<Wakes>,
    pub(super) head: Arc<AtomicU64>,
    pub(super) permits: Arc<Semaphore>,
    pub(super) mailbox: Arc<WriterMailbox>,
    pub(super) readers: Readers,
    pub(super) thread: Mutex<Option<JoinHandle<()>>>,
    pub(super) failure: Arc<FailureReport>,
}

impl Store {
    /// Opens (or creates) the state database, checks migrations and machine identity, loads the
    /// projection and lets `prepare` run synchronous host writes (recovery, seeding) before serving.
    #[doc(hidden)]
    pub fn open(
        options: OpenOptions<'_>,
        prepare: impl FnOnce(&mut Writer) -> Result<(), DaemonError>,
    ) -> Result<Self, DaemonError> {
        Self::open_preflight(options.state_dir, options.environment_id)?.finalize_open(
            StoreRuntime {
                clock: options.clock,
                outbox_notify: options.outbox_notify,
                mesh: options.mesh,
            },
            prepare,
        )
    }

    /// Refuses a foreign database before any write, then migrates, checks identity and loads the projection, writing no boot rows.
    #[doc(hidden)]
    pub fn open_preflight(
        state_dir: &Path,
        environment_id: Option<&str>,
    ) -> Result<PreflightStore, DaemonError> {
        std::fs::create_dir_all(state_dir)?;
        let path = state_dir.join(DATABASE_FILE);
        refuse_foreign_database(state_dir)?;
        let mut conn = Connection::open(&path)?;
        configure(&conn)?;
        migrate_schema(&mut conn)?;
        raw_rows::watch(&conn)?;
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT environment_id, stream_epoch FROM environment WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((found, _)) = &existing
            && let Some(expected) = environment_id
            && expected != found
        {
            return Err(DaemonError::IdentityMismatch {
                expected: expected.to_owned(),
                found: found.clone(),
            });
        }
        let head = match &existing {
            Some((env, epoch)) => log_bounds(&conn, env, epoch)?.head,
            None => 0,
        };
        let state = load_state(&conn)?;
        Ok(PreflightStore {
            conn,
            path,
            environment_id: environment_id.map(str::to_owned),
            existing,
            head,
            state,
        })
    }

    pub(super) fn start(
        opened: PreflightStore,
        (env, epoch): (String, String),
        options: StoreRuntime,
        prepare: impl FnOnce(&mut Writer) -> Result<(), DaemonError>,
    ) -> Result<Self, DaemonError> {
        let PreflightStore {
            conn,
            path,
            head,
            state,
            ..
        } = opened;
        let state = Arc::new(Projection::new(state));
        let head_shared = Arc::new(AtomicU64::new(head));
        let (events, _) = broadcast::channel(EVENT_FANOUT_DEPTH);
        let wakes = Arc::new(Wakes::default());
        let mut writer = Writer {
            conn,
            state: state.clone(),
            env: env.clone(),
            epoch: epoch.clone(),
            head,
            head_shared: head_shared.clone(),
            events: events.clone(),
            outbox_notify: options.outbox_notify,
            wakes: wakes.clone(),
            clock: options.clock,
            mesh: options.mesh,
            commits: CommitMark::default(),
        };
        {
            let _context = WriterContext::enter();
            catch_unwind(AssertUnwindSafe(|| prepare(&mut writer))).unwrap_or_else(|panic| {
                WriterFailure::from_panic(&*panic, writer.commits.committed());
                Err(DaemonError::WriterPanicked)
            })?;
        }

        let readers = Readers::open(&path)?;

        let permits = Arc::new(Semaphore::new(MAILBOX_DEPTH));
        let mailbox = Arc::new(WriterMailbox {
            queue: StdMutex::new((VecDeque::with_capacity(MAILBOX_DEPTH), false)),
            wake: Condvar::new(),
        });
        let failure = Arc::new(FailureReport::new());
        let worker = WriterThread {
            mailbox: mailbox.clone(),
            permits: permits.clone(),
            failure: failure.clone(),
        };
        let thread = std::thread::Builder::new()
            .name(format!("akortd-writer-{env}"))
            .spawn(move || worker.serve(writer))?;
        Ok(Self {
            env,
            epoch,
            path,
            state,
            events,
            wakes,
            head: head_shared,
            permits,
            mailbox,
            readers,
            thread: Mutex::new(Some(thread)),
            failure,
        })
    }

    /// Runs `hook` on the writer thread, once, if the writer fails. Set it before any job is submitted.
    ///
    /// # Panics
    /// If a hook is already set, or the writer already failed: that hook would never run.
    pub fn on_writer_failure(&self, hook: WriterFailureHook) {
        self.failure.set_hook(hook);
    }

    /// `None` until the writer fails, then why.
    pub fn writer_failure(&self) -> watch::Receiver<Option<Arc<WriterFailure>>> {
        self.failure.subscribe()
    }

    /// Where a worker registers for the commits that hold its work.
    pub fn wakes(&self) -> &Wakes {
        &self.wakes
    }

    pub fn head(&self) -> u64 {
        self.head.load(Ordering::Acquire)
    }

    pub async fn run<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Writer) -> R + Send + 'static,
    ) -> Result<R, DaemonError> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DaemonError::WriterStopped)?;
        let (reply, response) = oneshot::channel();
        {
            let mut state = self.mailbox.lock();
            if state.1 {
                return Err(DaemonError::WriterStopped);
            }
            state.0.push_back((
                Box::new(move |writer: &mut Writer| {
                    let _ = reply.send(job(writer));
                }),
                permit,
            ));
            self.mailbox.wake.notify_one();
        }
        response.await.map_err(|_| DaemonError::WriterStopped)
    }

    /// Runs `read` on a pooled read-only connection. Lock order is connection, then projection.
    pub async fn read_sql<R: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, DaemonError> {
        self.state
            .assert_unread("wait for a connection while reading the projection");
        self.readers.read(read).await
    }

    /// [`Self::read_sql`] on the calling thread, for callers that cannot await.
    pub fn read_sql_blocking<R>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError>,
    ) -> Result<R, DaemonError> {
        self.state
            .assert_unread("wait for a connection while reading the projection");
        self.readers.read_blocking(read)
    }

    /// Stops accepting new jobs, drains every already-admitted one, then closes the readers; idempotent.
    pub fn shutdown(&self) {
        self.permits.close();
        self.mailbox.close();
        if let Some(thread) = self.thread.lock().take() {
            let _ = thread.join();
        }
        self.readers.close();
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs a decision against a detached projection backed by a throwaway in-memory ledger.
#[doc(hidden)]
pub fn run_detached<R>(
    state: &mut DaemonState,
    env: &str,
    now: DateTime<Utc>,
    decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection>,
) -> Result<Result<R, crate::error::Rejection>, DaemonError> {
    let mut conn = Connection::open_in_memory()?;
    migrate_schema(&mut conn)?;
    let sql = conn.transaction()?;
    let mut tx = Tx {
        state,
        sql: &sql,
        now,
        env,
        actor: "host",
        sender: None,
        device: "host",
        request_id: None,
        next_cursor: 1,
        undo: Vec::new(),
        writes: Vec::new(),
        events: Vec::new(),
        settled_receipts: Vec::new(),
        outbox: Vec::new(),
        wake_outbox: false,
        internal_backup: None,
        epoch: "",
        flushed: Flushed::default(),
        fatal: None,
        failed: None,
        file_lock_before: Default::default(),
        mesh_effects: Vec::new(),
        rollback_hooks: RollbackHooks::default(),
        journal: Default::default(),
    };
    let result = decide(&mut tx);
    let refusal = tx.refusal();
    let mut staged = tx.into_staged();
    if let Some(refusal) = refusal {
        staged.rollback(state);
        return Err(refusal);
    }
    if result.is_err() {
        staged.rollback(state);
    } else {
        staged.disarm_rollback();
    }
    Ok(result)
}
