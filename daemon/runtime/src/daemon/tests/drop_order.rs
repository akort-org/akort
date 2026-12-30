use std::sync::mpsc;
use std::task::{Context, Waker};
use std::time::{Duration, Instant};

use super::*;
use crate::file_lock::HeldFileLock;

fn state_lock_is_free(dir: &Path) -> bool {
    let file =
        akort_daemon_kernel::ipc::open_private_lock_file(dir, LOCK_FILE).expect("open lock file");
    HeldFileLock::try_exclusive(file).expect("try lock").is_ok()
}

#[tokio::test]
async fn dropping_the_daemon_stops_the_writer_before_it_frees_the_lock() {
    const PROBE: Duration = Duration::from_millis(300);
    let dir = TempDir::new("drop-order");
    let daemon = open_seeded(&dir);
    let (gone, lock_dir) = (Arc::downgrade(&daemon), dir.0.clone());
    let (report, reported) = mpsc::channel();
    let mut job = Box::pin(daemon.store.run(move |_| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while gone.strong_count() > 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let dropping = gone.strong_count() == 0;
        let deadline = Instant::now() + PROBE;
        let mut freed = false;
        while !freed && Instant::now() < deadline {
            freed = state_lock_is_free(&lock_dir);
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = report.send((dropping, freed));
    }));
    // One poll enqueues the job; nothing awaits it, so the drop itself has to drain the writer.
    assert!(
        job.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(job);
    drop(daemon);

    let (dropping, freed) = reported
        .recv_timeout(Duration::from_secs(10))
        .expect("the writer runs the admitted job");
    assert!(dropping, "the job outlasted the last daemon handle");
    assert!(!freed, "the state lock was free while the writer still ran");
    assert!(
        state_lock_is_free(&dir.0),
        "a dropped daemon frees its lock"
    );
}

#[tokio::test]
async fn a_surviving_core_keeps_the_state_lock_and_the_writer() {
    let dir = TempDir::new("surviving-core");
    let daemon = open_seeded(&dir);
    let gone = Arc::downgrade(&daemon);
    let core = Arc::clone(daemon.core());
    drop(daemon);

    assert!(gone.upgrade().is_none(), "the core keeps no daemon alive");
    assert!(!state_lock_is_free(&dir.0), "the core still holds the lock");
    core.host(|_| Ok(()))
        .await
        .expect("the writer still runs")
        .expect("write");
    assert!(!state_lock_is_free(&dir.0));
    drop(core);
    assert!(state_lock_is_free(&dir.0), "the last core frees the lock");
}
