//! Each case runs again in a child process, because the code under test ends the process.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::error::{DaemonError, Rejection};
use akort_daemon_kernel::storage::{OpenOptions, Store, Tx};

use super::*;

const CHILD_DIR: &str = "AKORTD_TEST_WRITER_EXIT_DIR";
const LIMIT: Duration = Duration::from_secs(10);
const PANIC: &str = "the writer broke";

/// In the child, runs `child` and never returns; in the parent, checks how that child ended and returns its directory.
fn exits_70(test: &str, child: impl FnOnce(&Path)) -> PathBuf {
    let (dir, code) = run_in_child(test, |dir| {
        child(dir);
        // Bounds the child even if its parent is gone.
        std::thread::sleep(2 * LIMIT);
        panic!("the process outlived its writer");
    });
    assert_eq!(code, Some(WRITER_FAILED_EXIT), "None is a signal");
    dir
}

fn run_in_child(test: &str, child: impl FnOnce(&Path)) -> (PathBuf, Option<i32>) {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        child(Path::new(&dir));
        std::process::exit(0);
    }
    let dir = std::env::temp_dir().join(format!(
        "akortd-writer-exit-{}",
        uuid::Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let mut command =
        tokio::process::Command::new(std::env::current_exe().expect("test binary path"));
    command
        .args(["--exact", &format!("writer_exit::tests::{test}")])
        .arg("--nocapture")
        .env(CHILD_DIR, &dir)
        .env_remove("RUST_BACKTRACE")
        .kill_on_drop(true);
    let output = tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(async { tokio::time::timeout(LIMIT, command.output()).await })
        .expect("the child ends in time")
        .expect("run the child");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(PANIC),
        "the previous panic hook prints the panic; {}: {stderr}",
        output.status
    );
    (dir, output.status.code())
}

fn remove(dir: &Path) {
    std::fs::remove_dir_all(dir).expect("remove the temp dir");
}

/// Panics inside a transaction that has `callback` to run when it rolls back.
fn break_tx(tx: &mut Tx<'_>, callback: impl FnOnce() + Send + 'static) -> Result<(), Rejection> {
    tx.on_rollback(callback);
    panic!("{PANIC}")
}

/// Waits for a lock that another thread never releases.
fn wait_forever() {
    let lock = Arc::new(Mutex::new(()));
    let held = Arc::clone(&lock);
    let (taken, is_taken) = mpsc::channel();
    std::thread::spawn(move || {
        let _held = held.lock();
        taken.send(()).expect("report the lock");
        loop {
            std::thread::park();
        }
    });
    is_taken.recv().expect("the lock is taken");
    let _never = lock.lock();
}

fn panic_again() {
    panic!("the callback broke too")
}

fn options(dir: &Path) -> OpenOptions<'_> {
    OpenOptions {
        state_dir: dir,
        environment_id: Some("env-writer-exit"),
        clock: Arc::new(SystemClock),
        outbox_notify: Default::default(),
        mesh: Default::default(),
    }
}

/// Opens the store as `main` does: a panicked `prepare` comes back as an error that ends the process.
fn break_prepare(dir: &Path, callback: impl FnOnce() + Send + 'static) {
    arm();
    let opened = Store::open(options(dir), |writer| {
        let _ = writer.internal(|tx| break_tx(tx, callback))?;
        Ok(())
    });
    match opened {
        Err(DaemonError::WriterPanicked) => exit_now(WRITER_FAILED_EXIT),
        Err(error) => panic!("prepare failed otherwise: {error}"),
        Ok(_) => panic!("prepare did not panic"),
    }
}

/// Returns while the writer thread may still be unwinding.
fn break_job(dir: &Path, sockets: Arc<SocketList>, callback: impl FnOnce() + Send + 'static) {
    arm();
    let store = Store::open(options(dir), |_| Ok(())).expect("open the store");
    store.on_writer_failure(failure_hook(sockets));
    let ran = tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(store.run(move |writer| {
            let _ = writer.internal(|tx| break_tx(tx, callback));
        }));
    assert!(matches!(ran, Err(DaemonError::WriterStopped)));
    // Dropping the store would join the writer thread.
    std::mem::forget(store);
}

#[test]
fn a_panic_in_prepare_exits_70() {
    remove(&exits_70("a_panic_in_prepare_exits_70", |dir| {
        break_prepare(dir, || ());
    }));
}

#[test]
fn a_stuck_rollback_in_prepare_exits_70() {
    remove(&exits_70("a_stuck_rollback_in_prepare_exits_70", |dir| {
        break_prepare(dir, wait_forever);
    }));
}

#[test]
fn a_panicking_rollback_in_prepare_exits_70() {
    remove(&exits_70(
        "a_panicking_rollback_in_prepare_exits_70",
        |dir| break_prepare(dir, panic_again),
    ));
}

#[test]
fn a_panic_in_a_job_exits_70() {
    remove(&exits_70("a_panic_in_a_job_exits_70", |dir| {
        break_job(dir, Arc::default(), || ());
    }));
}

#[test]
fn a_stuck_rollback_in_a_job_exits_70() {
    remove(&exits_70("a_stuck_rollback_in_a_job_exits_70", |dir| {
        break_job(dir, Arc::default(), wait_forever);
    }));
}

#[test]
fn a_panicking_rollback_in_a_job_exits_70() {
    remove(&exits_70("a_panicking_rollback_in_a_job_exits_70", |dir| {
        break_job(dir, Arc::default(), panic_again);
    }));
}

#[cfg(unix)]
#[test]
fn a_writer_failure_removes_own_socket_files_and_keeps_a_successors() {
    let dir = exits_70(
        "a_writer_failure_removes_own_socket_files_and_keeps_a_successors",
        |dir| {
            let sockets = Arc::<SocketList>::default();
            for name in ["ours.sock", "replaced.sock"] {
                std::fs::write(dir.join(name), b"").expect("socket file");
                sockets.track(dir.join(name)).expect("identity");
            }
            std::fs::write(dir.join("successor.sock"), b"successor").expect("successor file");
            std::fs::rename(dir.join("successor.sock"), dir.join("replaced.sock"))
                .expect("replace the socket file");
            break_job(dir, sockets, || ());
        },
    );
    assert!(dir.join("akortd.sqlite3").exists(), "the child ran here");
    assert!(!dir.join("ours.sock").exists(), "our own file is removed");
    assert_eq!(
        std::fs::read(dir.join("replaced.sock")).expect("the successor's file stays"),
        b"successor"
    );
    remove(&dir);
}

#[test]
fn a_panic_outside_the_writer_ends_nothing() {
    let (dir, code) = run_in_child("a_panic_outside_the_writer_ends_nothing", |_| {
        arm();
        for _ in 0..2 {
            let panicked = std::thread::spawn(|| panic!("{PANIC}")).join();
            assert!(panicked.is_err());
        }
        std::thread::sleep(EXIT_GRACE + Duration::from_secs(1));
    });
    assert_eq!(code, Some(0));
    remove(&dir);
}
