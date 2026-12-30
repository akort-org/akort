use std::any::Any;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{Notify, Semaphore, oneshot};
use tokio::time::{Instant, timeout_at};

use crate::error::DesignHostError;

#[cfg(test)]
mod tests;

/// Nested auto-layout overflows the default 2 MiB, and an overflow aborts the process.
const STACK_BYTES: usize = 64 * 1024 * 1024;
const THREAD_NAME: &str = "akort-design";

/// Runs design work on its own threads, with few slots and one deadline from call to result.
pub struct DesignJobs {
    slots: Arc<Semaphore>,
    deadline: Duration,
    keys: Arc<Keys>,
}

impl DesignJobs {
    /// Panics when `slots` is 0, because no job could ever run.
    pub fn new(slots: usize, deadline: Duration) -> Self {
        assert!(slots > 0, "design jobs need at least one slot");
        Self {
            slots: Arc::new(Semaphore::new(slots)),
            deadline,
            keys: Arc::default(),
        }
    }

    /// Needs a tokio runtime with time enabled. Dropping the future does not stop a job that has started.
    pub async fn run<T: Send + 'static>(
        &self,
        source_key: String,
        job: impl FnOnce() -> Result<T, DesignHostError> + Send + 'static,
    ) -> Result<T, DesignHostError> {
        let deadline = Instant::now() + self.deadline;
        let reservation = self.reserve(source_key, deadline).await?;
        let permit = match timeout_at(deadline, Arc::clone(&self.slots).acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(closed)) => return Err(DesignHostError::Io(closed.to_string())),
            Err(_) => return Err(DesignHostError::Busy),
        };
        if !reservation.start(Instant::now()) {
            return Err(DesignHostError::Busy);
        }

        let (sender, receiver) = oneshot::channel();
        let span = tracing::Span::current();
        std::thread::Builder::new()
            .name(THREAD_NAME.to_owned())
            .stack_size(STACK_BYTES)
            .spawn(move || {
                let held = (permit, reservation);
                let _span = span.enter();
                let result = catch_unwind(AssertUnwindSafe(job))
                    .unwrap_or_else(|payload| Err(panicked(payload.as_ref())));
                if let Err(DesignHostError::Panicked { message }) = &result {
                    tracing::error!(%message, "design job panicked");
                }
                // Released first, so a caller that asks again at once finds the slot and key free.
                drop(held);
                if let Err(Err(error)) = sender.send(result) {
                    tracing::warn!(code = error.code(), %error, "design job failed after its caller left");
                }
            })?;

        match timeout_at(deadline, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(DesignHostError::Panicked {
                message: "the design thread ended without a result".to_owned(),
            }),
            Err(_) => {
                tracing::warn!("design job is past its deadline and keeps its slot until it ends");
                Err(DesignHostError::DeadlineExceeded)
            }
        }
    }

    async fn reserve(
        &self,
        key: String,
        deadline: Instant,
    ) -> Result<Reservation, DesignHostError> {
        loop {
            // Created before the check, so a release in between still wakes it.
            let freed = self.keys.freed.notified();
            let now = Instant::now();
            match self.keys.claim(&key, deadline, now) {
                Claim::Reserved(reservation) => return Ok(reservation),
                Claim::Stalled => return Err(DesignHostError::Stalled),
                Claim::HeldUntil(_) if now >= deadline => return Err(DesignHostError::Busy),
                Claim::HeldUntil(holder_deadline) => {
                    // Woken or timed out, the next round decides.
                    let _ = timeout_at(holder_deadline.min(deadline), freed).await;
                }
            }
        }
    }
}

fn panicked(payload: &(dyn Any + Send)) -> DesignHostError {
    let message = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic without a text message".to_owned());
    DesignHostError::Panicked { message }
}

#[derive(Default)]
struct Keys {
    table: Mutex<KeyTable>,
    freed: Notify,
}

#[derive(Default)]
struct KeyTable {
    last_id: u64,
    holders: HashMap<String, Holder>,
}

struct Holder {
    id: u64,
    deadline: Instant,
    has_started: bool,
}

enum Claim {
    Reserved(Reservation),
    HeldUntil(Instant),
    Stalled,
}

impl Keys {
    /// A holder that is past its deadline without a thread no longer counts and is replaced.
    fn claim(self: &Arc<Self>, key: &str, deadline: Instant, now: Instant) -> Claim {
        let mut table = self.table.lock();
        if let Some(holder) = table.holders.get(key) {
            if holder.deadline > now {
                return Claim::HeldUntil(holder.deadline);
            }
            if holder.has_started {
                return Claim::Stalled;
            }
        }
        table.last_id += 1;
        let id = table.last_id;
        table.holders.insert(
            key.to_owned(),
            Holder {
                id,
                deadline,
                has_started: false,
            },
        );
        Claim::Reserved(Reservation {
            keys: Arc::clone(self),
            key: key.to_owned(),
            id,
        })
    }
}

/// Holds one source key; first owned by the caller's future, then by the job thread.
struct Reservation {
    keys: Arc<Keys>,
    key: String,
    id: u64,
}

impl Reservation {
    /// False when the deadline has passed or another request already took the key over.
    fn start(&self, now: Instant) -> bool {
        let mut table = self.keys.table.lock();
        match table.holders.get_mut(&self.key) {
            Some(holder) if holder.id == self.id && holder.deadline > now => {
                holder.has_started = true;
                true
            }
            _ => false,
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut table = self.keys.table.lock();
        if table
            .holders
            .get(&self.key)
            .is_some_and(|h| h.id == self.id)
        {
            table.holders.remove(&self.key);
        }
        drop(table);
        self.keys.freed.notify_waiters();
    }
}
