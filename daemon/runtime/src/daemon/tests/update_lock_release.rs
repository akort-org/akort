use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use akort_daemon_updater::updater::activate::{
    UpdateLaunchAction, acquire_update_lock, check_update_lock_for_launch,
};

use super::{TempDir, update_lock_state};

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A forked child holds dups of every lock fd until its exec, so closing the fd alone does not release the lock.
#[test]
fn a_released_update_lock_is_free_at_once_while_children_are_forked() {
    let dir = TempDir::new("update-lock-fork");
    akort_daemon_kernel::ipc::open_verified_state_dir(&dir.0).expect("state dir");
    let stop = AtomicBool::new(false);
    let (mut rounds, mut refused) = (0u32, Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    Command::new("true")
                        .stdin(Stdio::null())
                        .status()
                        .expect("spawn a child");
                }
            });
        }
        let _stop = StopOnDrop(&stop);
        let deadline = Instant::now() + Duration::from_secs(5);
        while rounds < 3000 && Instant::now() < deadline {
            rounds += 1;
            acquire_update_lock(&dir.0, update_lock_state(&dir.0))
                .expect("a new activation takes the free lock")
                .clear()
                .expect("clear");
            for after in ["an activation", "a launch check"] {
                match check_update_lock_for_launch(&dir.0) {
                    Ok(action) => assert_eq!(action, UpdateLaunchAction::NormalBoot),
                    Err(error) => refused.push(format!("round {rounds}, after {after}: {error}")),
                }
            }
        }
    });
    assert!(rounds > 0);
    assert!(
        refused.is_empty(),
        "{} refusals in {rounds} rounds, first: {}",
        refused.len(),
        refused[0]
    );
}
