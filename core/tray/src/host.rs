use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
#[cfg(any(target_os = "macos", test))]
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
#[cfg(any(not(target_os = "macos"), test))]
use std::{sync::mpsc, time::Duration};

use tokio::sync::watch;

use crate::session::{self, Session};
use crate::{TrayPort, TrayState};

/// How long the icon may take to disappear before the worker's value is returned without it.
#[cfg(any(not(target_os = "macos"), test))]
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// As much as a main thread has: the worker is the program itself.
#[cfg(any(target_os = "macos", test))]
const WORKER_STACK: usize = 8 * 1024 * 1024;

/// Runs `worker` on this thread and `tray` on a new one.
#[cfg(any(not(target_os = "macos"), test))]
pub(crate) fn beside<T>(
    port: TrayPort,
    worker: impl FnOnce() -> T,
    tray: impl FnOnce(Session) + Send + 'static,
) -> T {
    beside_within(STOP_TIMEOUT, port, worker, tray)
}

#[cfg(any(not(target_os = "macos"), test))]
fn beside_within<T>(
    stop_timeout: Duration,
    port: TrayPort,
    worker: impl FnOnce() -> T,
    tray: impl FnOnce(Session) + Send + 'static,
) -> T {
    let (session, stop) = Session::new(port);
    let state = session.state();
    let (running, finished) = mpsc::channel::<()>();
    let spawned = thread::Builder::new()
        .name("akort-tray".to_owned())
        .spawn(move || {
            let _running = running;
            guarded(session, tray);
        });
    let tray_runs = match spawned {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(code = "tray_thread_failed", %error, "running without a tray icon");
            session::set_state(&state, TrayState::Unavailable);
            false
        }
    };
    let outcome = catch_unwind(AssertUnwindSafe(worker));
    drop(stop);
    if tray_runs && finished.recv_timeout(stop_timeout) == Err(mpsc::RecvTimeoutError::Timeout) {
        tracing::warn!(
            code = "tray_stop_timeout",
            timeout = ?stop_timeout,
            "the tray icon did not go away in time; leaving it behind"
        );
    } else {
        icon_is_gone(&state);
    }
    outcome.unwrap_or_else(|panic| resume_unwind(panic))
}

/// Runs `tray` on this thread and `worker` on a new one. The tray may return early; the worker is awaited either way.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn around<T: Send + 'static>(
    port: TrayPort,
    worker: impl FnOnce() -> T + Send + 'static,
    tray: impl FnOnce(Session),
) -> T {
    let (session, stop) = Session::new(port);
    let state = session.state();
    // A failed spawn drops its closure, so the worker waits outside of it.
    let slot = Arc::new(Mutex::new(Some(worker)));
    let take = |slot: &Mutex<Option<_>>| {
        let worker = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        worker.expect("the worker is taken once")
    };
    let theirs = Arc::clone(&slot);
    let spawned = thread::Builder::new()
        .name("akort-main".to_owned())
        .stack_size(WORKER_STACK)
        .spawn(move || {
            let _stop = stop;
            take(&theirs)()
        });
    let running = match spawned {
        Ok(running) => running,
        Err(error) => {
            tracing::warn!(code = "tray_thread_failed", %error, "running without a tray icon");
            session.set_state(TrayState::Unavailable);
            return take(&slot)();
        }
    };
    guarded(session, tray);
    let outcome = running.join();
    icon_is_gone(&state);
    outcome.unwrap_or_else(|panic| resume_unwind(panic))
}

fn guarded(session: Session, tray: impl FnOnce(Session)) {
    let state = session.state();
    if catch_unwind(AssertUnwindSafe(|| tray(session))).is_err() {
        tracing::warn!(
            code = "tray_panicked",
            "the tray icon failed; going on without it"
        );
        session::set_state(&state, TrayState::Unavailable);
    }
}

fn icon_is_gone(state: &watch::Sender<TrayState>) {
    if *state.borrow() == TrayState::Visible {
        session::set_state(state, TrayState::Hidden);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::mpsc as tokio_mpsc;

    use super::*;
    use crate::{TrayCommand, TrayView};

    const LIMIT: Duration = Duration::from_secs(10);

    type Tray = Box<dyn FnOnce(Session) + Send>;
    type Worker = Box<dyn FnOnce() -> u32 + Send>;
    type Host = fn(TrayPort, Worker, Tray) -> u32;

    const HOSTS: [Host; 2] = [
        |port, worker, tray| beside(port, worker, tray),
        |port, worker, tray| around(port, worker, tray),
    ];

    fn port() -> (TrayPort, watch::Receiver<TrayState>) {
        let (_, view) = watch::channel(TrayView::default());
        let (commands, _) = tokio_mpsc::unbounded_channel::<TrayCommand>();
        let (state, state_rx) = watch::channel(TrayState::Hidden);
        let port = TrayPort {
            view,
            commands,
            state,
        };
        (port, state_rx)
    }

    /// Runs `host` on a thread of its own, so a hang fails the test.
    fn bounded(host: Host, port: TrayPort, worker: Worker, tray: Tray) -> thread::Result<u32> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(catch_unwind(AssertUnwindSafe(|| host(port, worker, tray)))));
        rx.recv_timeout(LIMIT).expect("host did not return")
    }

    /// Shows an icon until it is told to stop, then takes a moment to remove it.
    fn icon(gone: Arc<AtomicBool>) -> Tray {
        Box::new(move |mut session| {
            session.set_state(TrayState::Visible);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(session.stop.requested());
            thread::sleep(Duration::from_millis(50));
            gone.store(true, Ordering::SeqCst);
        })
    }

    fn wait_for(state: &watch::Receiver<TrayState>, wanted: TrayState) {
        let mut state = state.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime
            .block_on(async {
                tokio::time::timeout(LIMIT, state.wait_for(|state| *state == wanted))
                    .await
                    .map(|found| found.is_ok())
            })
            .unwrap_or_else(|_| panic!("the state never became {wanted:?}"));
    }

    #[test]
    fn the_value_comes_back_after_the_icon_is_gone() {
        for host in HOSTS {
            let (port, state) = port();
            let gone = Arc::new(AtomicBool::new(false));
            let seen = state.clone();
            let worker = Box::new(move || {
                wait_for(&seen, TrayState::Visible);
                7
            });
            let value = bounded(host, port, worker, icon(Arc::clone(&gone))).unwrap();
            assert_eq!(value, 7);
            assert!(gone.load(Ordering::SeqCst));
            assert_eq!(*state.borrow(), TrayState::Hidden);
        }
    }

    #[test]
    fn a_panic_of_the_worker_removes_the_icon_and_is_resumed() {
        for host in HOSTS {
            let (port, _state) = port();
            let gone = Arc::new(AtomicBool::new(false));
            let worker = Box::new(|| panic!("worker down"));
            let panic = bounded(host, port, worker, icon(Arc::clone(&gone))).unwrap_err();
            assert_eq!(panic.downcast_ref(), Some(&"worker down"));
            assert!(gone.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn a_tray_that_fails_leaves_the_worker_running() {
        let panicking: fn() -> Tray = || Box::new(|_| panic!("tray down"));
        let leaving: fn() -> Tray =
            || Box::new(|session| session.set_state(TrayState::Unavailable));
        for host in HOSTS {
            for tray in [panicking, leaving] {
                let (port, state) = port();
                let seen = state.clone();
                let worker = Box::new(move || {
                    wait_for(&seen, TrayState::Unavailable);
                    7
                });
                assert_eq!(bounded(host, port, worker, tray()).unwrap(), 7);
                assert_eq!(*state.borrow(), TrayState::Unavailable);
            }
        }
    }

    #[test]
    fn a_tray_that_never_leaves_delays_the_value_only_for_a_while() {
        let (port, _state) = port();
        let (_held, hold) = mpsc::channel::<()>();
        let tray = Box::new(move |_| {
            let _ = hold.recv_timeout(LIMIT);
        });
        let host: Host =
            |port, worker, tray| beside_within(Duration::from_millis(200), port, worker, tray);
        assert_eq!(bounded(host, port, Box::new(|| 7), tray).unwrap(), 7);
    }
}
