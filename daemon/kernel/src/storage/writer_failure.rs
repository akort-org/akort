//! How a writer panic is told apart from any other, and reported once.

use std::any::Any;
use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};

use tokio::sync::watch;

thread_local! {
    static IN_WRITER_CONTEXT: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as doing the writer's work until it drops, also while unwinding.
#[must_use = "the mark ends when the guard drops"]
pub(super) struct WriterContext {
    previous: bool,
    /// Not `Send`: the mark belongs to the thread that took it.
    _thread: PhantomData<*const ()>,
}

impl WriterContext {
    pub(super) fn enter() -> Self {
        Self {
            previous: IN_WRITER_CONTEXT.replace(true),
            _thread: PhantomData,
        }
    }
}

impl Drop for WriterContext {
    fn drop(&mut self) {
        IN_WRITER_CONTEXT.set(self.previous);
    }
}

/// True on the writer thread, and on the thread that opens the store while it runs `prepare`.
pub fn in_writer_context() -> bool {
    IN_WRITER_CONTEXT.get()
}

/// Why the writer thread is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterFailure {
    pub message: String,
    /// The transaction it ran had already committed.
    pub committed: bool,
}

impl WriterFailure {
    /// Logs a panic caught in the writer context, because its text is lost with the payload.
    pub(super) fn from_panic(payload: &(dyn Any + Send), committed: bool) -> Self {
        let message = panic_text(payload);
        tracing::error!(
            code = "writer_panicked",
            panic = %message,
            committed,
            "the writer panicked and runs no more jobs"
        );
        Self { message, committed }
    }
}

pub(super) fn panic_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "the panic carried no text".to_owned())
}

pub type WriterFailureHook = Arc<dyn Fn(&WriterFailure) + Send + Sync>;

pub(super) struct FailureReport {
    published: watch::Sender<Option<Arc<WriterFailure>>>,
    hook: OnceLock<WriterFailureHook>,
}

impl FailureReport {
    pub(super) fn new() -> Self {
        Self {
            published: watch::channel(None).0,
            hook: OnceLock::new(),
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Option<Arc<WriterFailure>>> {
        self.published.subscribe()
    }

    /// Panics rather than drop a hook that could never run.
    pub(super) fn set_hook(&self, hook: WriterFailureHook) {
        assert!(
            self.hook.set(hook).is_ok(),
            "a writer failure hook is already set"
        );
        assert!(
            self.published.borrow().is_none(),
            "a writer failure hook was set after the writer failed"
        );
    }

    /// Publishes first, because the hook may end the process. Only the first failure counts.
    pub(super) fn publish(&self, failure: WriterFailure) {
        let failure = Arc::new(failure);
        let first = self.published.send_if_modified(|published| {
            let first = published.is_none();
            if first {
                *published = Some(Arc::clone(&failure));
            }
            first
        });
        if !first {
            tracing::error!(
                failure = %failure.message,
                committed = failure.committed,
                "the writer failed again after its first failure was reported"
            );
            return;
        }
        if let Some(hook) = self.hook.get() {
            hook(&failure);
        }
    }
}
