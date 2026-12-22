//! The open store: writer mailbox, SQL reader and shutdown.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::JoinHandle;

use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, oneshot};

use super::flush::CommitBatch;
use super::migrations::{STATEMENT_CACHE, configure, migrate};
use super::open::{DATABASE_FILE, OpenOptions, PreflightStore, StoreRuntime, load_state};
use super::staged::Flushed;
use super::tx::{RollbackHooks, Tx};
use super::writer::{Job, Writer};
use crate::error::DaemonError;
use crate::state::DaemonState;

const EVENT_FANOUT_DEPTH: usize = 1024;

pub(super) const MAILBOX_DEPTH: usize = 256;

pub(super) struct WriterMailbox {
    /// Holds admitted jobs alongside their bounded semaphore permits plus the shutdown flag.
    queue: StdMutex<(VecDeque<(Job, OwnedSemaphorePermit)>, bool)>,
    wake: Condvar,
}

pub(crate) struct Store {
    pub env: String,
    pub epoch: String,
    pub path: PathBuf,
    pub state: Arc<RwLock<DaemonState>>,
    pub events: broadcast::Sender<Arc<CommitBatch>>,
    pub process_effects_notify: Arc<Notify>,
    pub(super) head: Arc<AtomicU64>,
    pub(super) permits: Arc<Semaphore>,
    pub(super) mailbox: Arc<WriterMailbox>,
    pub(super) reader: Arc<Mutex<Connection>>,
    pub(super) thread: Mutex<Option<JoinHandle<()>>>,
}

impl Store {
    /// Opens (or creates) the state database, checks migrations and machine identity, loads the
    /// projection and lets `prepare` run synchronous host writes (recovery, seeding) before serving.
    pub(crate) fn open(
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

    /// Runs the append-only migrations, checks identity and loads the projection, writing no boot rows.
    pub(crate) fn open_preflight(
        state_dir: &Path,
        environment_id: Option<&str>,
    ) -> Result<PreflightStore, DaemonError> {
        std::fs::create_dir_all(state_dir)?;
        let path = state_dir.join(DATABASE_FILE);
        let mut conn = Connection::open(&path)?;
        configure(&conn)?;
        migrate(&mut conn)?;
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
            Some((env, epoch)) => conn.query_row(
                "SELECT COALESCE(MAX(cursor), 0) FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2",
                params![env, epoch],
                |row| row.get::<_, i64>(0),
            )? as u64,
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
        let state = Arc::new(RwLock::new(state));
        let head_shared = Arc::new(AtomicU64::new(head));
        let (events, _) = broadcast::channel(EVENT_FANOUT_DEPTH);
        let process_effects_notify = Arc::new(Notify::new());
        let mut writer = Writer {
            conn,
            state: state.clone(),
            env: env.clone(),
            epoch: epoch.clone(),
            head,
            head_shared: head_shared.clone(),
            events: events.clone(),
            outbox_notify: options.outbox_notify,
            process_effects_notify: process_effects_notify.clone(),
            clock: options.clock,
            mesh: options.mesh,
        };
        prepare(&mut writer)?;

        let reader = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        reader.busy_timeout(std::time::Duration::from_secs(5))?;
        reader.set_prepared_statement_cache_capacity(STATEMENT_CACHE);

        let permits = Arc::new(Semaphore::new(MAILBOX_DEPTH));
        let mailbox = Arc::new(WriterMailbox {
            queue: StdMutex::new((VecDeque::with_capacity(MAILBOX_DEPTH), false)),
            wake: Condvar::new(),
        });
        let worker_mailbox = mailbox.clone();
        let thread = std::thread::Builder::new()
            .name(format!("akortd-writer-{env}"))
            .spawn(move || {
                loop {
                    let next = {
                        let mut state = worker_mailbox
                            .queue
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        while state.0.is_empty() && !state.1 {
                            state = worker_mailbox
                                .wake
                                .wait(state)
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                        }
                        match state.0.pop_front() {
                            Some(entry) => entry,
                            None => break,
                        }
                    };
                    let (job, _permit) = next;
                    job(&mut writer);
                }
            })?;
        Ok(Self {
            env,
            epoch,
            path,
            state,
            events,
            process_effects_notify,
            head: head_shared,
            permits,
            mailbox,
            reader: Arc::new(Mutex::new(reader)),
            thread: Mutex::new(Some(thread)),
        })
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
            let mut state = self
                .mailbox
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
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

    pub async fn read_sql<R: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, DaemonError> {
        let reader = self.reader.clone();
        tokio::task::spawn_blocking(move || {
            let conn = reader.lock();
            read(&conn)
        })
        .await
        .map_err(|error| DaemonError::Invalid(format!("reader task failed: {error}")))?
    }

    /// [`Self::read_sql`] on the calling thread, for callers that cannot await.
    pub fn read_sql_blocking<R>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError>,
    ) -> Result<R, DaemonError> {
        read(&self.reader.lock())
    }

    /// Stops accepting new jobs and drains every already-admitted job before exiting; idempotent.
    pub fn shutdown(&self) {
        self.permits.close();
        {
            let mut state = self
                .mailbox
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.1 = true;
            self.mailbox.wake.notify_all();
        }
        if let Some(thread) = self.thread.lock().take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs a decision against a detached projection backed by a throwaway in-memory ledger.
pub(crate) fn run_detached<R>(
    state: &mut DaemonState,
    env: &str,
    now: DateTime<Utc>,
    decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection>,
) -> Result<Result<R, crate::error::Rejection>, DaemonError> {
    let mut conn = Connection::open_in_memory()?;
    migrate(&mut conn)?;
    let sql = conn.transaction()?;
    let mut tx = Tx {
        state,
        sql: &sql,
        now,
        env,
        actor: "host",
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
