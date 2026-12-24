use tokio::sync::Notify;

/// Wakes the worker after a decide enqueues; the claim runs on the writer, so it always sees the commit.
pub(crate) static WAKE: Notify = Notify::const_new();

pub(crate) fn wake() {
    WAKE.notify_one();
}
