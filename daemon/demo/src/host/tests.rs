use std::panic::{AssertUnwindSafe, catch_unwind};

use super::*;

const LIMIT: Duration = Duration::from_secs(20);

fn failure(stop: impl FnOnce()) -> String {
    let stopped = catch_unwind(AssertUnwindSafe(stop));
    let problem = stopped.expect_err("the host does not stop");
    let text = problem.downcast::<String>();
    *text.expect("a message")
}

#[test]
fn a_host_that_does_not_stop_fails_the_test_within_10_s() {
    let host = DemoHost::start();
    let (entered, running) = channel();
    let (release, blocked) = channel::<()>();
    host.runtime.spawn_blocking(move || {
        entered.send(()).expect("the test waits");
        let _ = blocked.recv_timeout(3 * LIMIT);
    });
    running.recv_timeout(LIMIT).expect("the work has begun");

    let asked = Instant::now();
    let problem = failure(|| host.stop());
    let waited = asked.elapsed();
    drop(release);
    assert!(problem.contains("demo_host_stop_timed_out"), "{problem}");
    assert!(problem.contains("blocking work"), "{problem}");
    #[cfg(target_os = "linux")]
    assert!(problem.contains("thread demo-rt-"), "{problem}");
    let limit = STOP_LIMIT..STOP_LIMIT + Duration::from_secs(2);
    assert!(limit.contains(&waited), "{waited:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_thread_and_a_process_left_behind_are_named() {
    let mut host = DemoHost::start();
    let (send, started) = channel();
    let (release, blocked) = channel::<()>();
    host.runtime.spawn_blocking(move || {
        thread::spawn(move || {
            let _ = blocked.recv_timeout(3 * LIMIT);
        });
        let child = std::process::Command::new("sleep").arg("60").spawn();
        send.send(child).expect("the test waits");
    });
    let state = host.daemon.state_dir().to_path_buf();
    let child = started.recv_timeout(LIMIT).expect("both have begun");
    let mut child = child.expect("start sleep");

    // Joined here, not ended through the host: only its owner thread knows when it has decided about the folder.
    let owner = host.owner.get_mut().take().expect("it runs");
    let deadline = Instant::now() + Duration::from_secs(1);
    owner.stop.send(deadline).expect("the owner waits");
    let ended = owner.thread.join().expect("the owner does not panic");
    let problem = ended.expect_err("something is left").to_string();
    assert!(state.exists(), "what is left may still use its folder");
    drop(release);
    child.kill().expect("end sleep");
    child.wait().expect("collect sleep");
    assert!(problem.contains("that it started"), "{problem}");
    assert!(problem.contains("thread demo-rt-"), "{problem}");
    assert!(problem.contains("process sleep"), "{problem}");
    std::fs::remove_dir_all(&state).expect("delete the kept folder");
}
