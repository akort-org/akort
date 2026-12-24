use tokio::sync::Notify;

/// Wakes the worker after a decide enqueues; the claim runs on the writer, so it always sees the commit.
#[doc(hidden)]
pub static WAKE: Notify = Notify::const_new();

#[doc(hidden)]
pub fn wake() {
    WAKE.notify_one();
}
