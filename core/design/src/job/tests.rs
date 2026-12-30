use std::pin::{Pin, pin};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::task::Poll;

use super::*;

const DEADLINE: Duration = Duration::from_secs(15);
/// Real time, for waits that only end early when the code is right.
const PATIENCE: Duration = Duration::from_secs(60);

type JobResult = Result<u32, DesignHostError>;

/// A job that reports its start and then blocks its thread until told to go on.
fn gated(value: u32) -> (impl FnOnce() -> JobResult + Send + 'static, Gate) {
    let (started_sender, started) = channel();
    let (open, opened) = channel::<()>();
    let job = move || {
        started_sender.send(()).unwrap();
        opened.recv_timeout(PATIENCE).unwrap();
        Ok(value)
    };
    (job, Gate { started, open })
}

struct Gate {
    started: Receiver<()>,
    open: Sender<()>,
}

impl Gate {
    fn wait_started(&self) {
        self.started.recv_timeout(PATIENCE).unwrap();
    }

    fn has_started(&self) -> bool {
        self.started.try_recv().is_ok()
    }

    fn open(&self) {
        self.open.send(()).unwrap();
    }
}

async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|context| Poll::Ready(future.as_mut().poll(context))).await
}

async fn bounded<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(PATIENCE, future)
        .await
        .expect("the wait must end")
}

async fn until_free(jobs: &DesignJobs, key: &str) {
    bounded(async {
        loop {
            let freed = jobs.keys.freed.notified();
            if !jobs.keys.table.lock().holders.contains_key(key) {
                return;
            }
            freed.await;
        }
    })
    .await;
}

fn assert_send(_: &impl Send) {}

#[test]
fn the_future_can_cross_threads() {
    let jobs = DesignJobs::new(1, PATIENCE);
    assert_send(&jobs.run(key("a"), || Ok(1)));
}

fn key(name: &str) -> String {
    name.to_owned()
}

#[tokio::test]
async fn two_equal_requests_run_in_turn_on_one_slot_and_both_succeed() {
    let jobs = DesignJobs::new(2, PATIENCE);
    let (first_job, first_gate) = gated(1);
    let (second_job, second_gate) = gated(2);
    let mut first = pin!(jobs.run(key("a"), first_job));
    let mut second = pin!(jobs.run(key("a"), second_job));

    assert!(poll_once(first.as_mut()).await.is_pending());
    first_gate.wait_started();
    assert!(poll_once(second.as_mut()).await.is_pending());
    assert_eq!(jobs.slots.available_permits(), 1);
    assert!(!second_gate.has_started());

    let (other_job, other_gate) = gated(3);
    other_gate.open();
    assert_eq!(bounded(jobs.run(key("b"), other_job)).await, Ok(3));

    first_gate.open();
    second_gate.open();
    let (first, second) = bounded(async { tokio::join!(first, second) }).await;
    assert_eq!((first, second), (Ok(1), Ok(2)));
}

#[tokio::test(start_paused = true)]
async fn a_stuck_job_keeps_slot_and_key_until_its_thread_ends() {
    let jobs = DesignJobs::new(1, DEADLINE);
    let (job, gate) = gated(1);
    let mut stuck = pin!(jobs.run(key("a"), job));
    let begun = Instant::now();
    assert!(poll_once(stuck.as_mut()).await.is_pending());
    gate.wait_started();

    tokio::time::advance(Duration::from_secs(5)).await;
    let waiting = jobs.run(key("a"), || Ok(2));
    let (stuck, waiting) = tokio::join!(stuck, waiting);
    assert_eq!(stuck, Err(DesignHostError::DeadlineExceeded));
    assert_eq!(waiting, Err(DesignHostError::Stalled));
    let waited = begun.elapsed();
    assert!(waited >= DEADLINE && waited < DEADLINE + Duration::from_secs(1));

    let mut equal = pin!(jobs.run(key("a"), || Ok(3)));
    assert_eq!(
        poll_once(equal.as_mut()).await,
        Poll::Ready(Err(DesignHostError::Stalled))
    );
    assert_eq!(
        jobs.run(key("b"), || Ok(4)).await,
        Err(DesignHostError::Busy)
    );

    tokio::time::resume();
    gate.open();
    until_free(&jobs, "a").await;
    assert_eq!(bounded(jobs.run(key("a"), || Ok(5))).await, Ok(5));
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_leaves_after_the_start_leaves_the_key_with_the_thread() {
    let jobs = DesignJobs::new(2, DEADLINE);
    let (job, gate) = gated(1);
    {
        let mut left = pin!(jobs.run(key("a"), job));
        assert!(poll_once(left.as_mut()).await.is_pending());
        gate.wait_started();
    }
    assert_eq!(jobs.slots.available_permits(), 1);
    assert_eq!(
        jobs.run(key("a"), || Ok(2)).await,
        Err(DesignHostError::Stalled)
    );

    tokio::time::resume();
    gate.open();
    until_free(&jobs, "a").await;
    assert_eq!(jobs.slots.available_permits(), 2);
    assert_eq!(bounded(jobs.run(key("a"), || Ok(3))).await, Ok(3));
}

#[tokio::test]
async fn a_caller_that_leaves_before_the_start_frees_the_key_and_never_runs() {
    let jobs = DesignJobs::new(1, PATIENCE);
    let (blocker_job, blocker_gate) = gated(1);
    let mut blocker = pin!(jobs.run(key("blocker"), blocker_job));
    assert!(poll_once(blocker.as_mut()).await.is_pending());
    blocker_gate.wait_started();

    let (left_job, left_gate) = gated(2);
    let mut equal = pin!(jobs.run(key("a"), || Ok(3)));
    {
        let mut left = pin!(jobs.run(key("a"), left_job));
        assert!(poll_once(left.as_mut()).await.is_pending());
        assert!(poll_once(equal.as_mut()).await.is_pending());
    }
    // Disconnected, not just silent: the job was dropped without running.
    assert!(left_gate.started.recv_timeout(PATIENCE).is_err());

    blocker_gate.open();
    let (blocker, equal) = bounded(async { tokio::join!(blocker, equal) }).await;
    assert_eq!((blocker, equal), (Ok(1), Ok(3)));
}

#[tokio::test(start_paused = true)]
async fn a_request_that_never_started_does_not_stall_an_equal_one() {
    let jobs = DesignJobs::new(1, DEADLINE);
    let (blocker_job, blocker_gate) = gated(1);
    let mut blocker = pin!(jobs.run(key("blocker"), blocker_job));
    assert!(poll_once(blocker.as_mut()).await.is_pending());
    blocker_gate.wait_started();

    let (late_job, late_gate) = gated(2);
    let mut late = pin!(jobs.run(key("a"), late_job));
    assert!(poll_once(late.as_mut()).await.is_pending());
    tokio::time::advance(DEADLINE).await;

    let mut equal = pin!(jobs.run(key("a"), || Ok(3)));
    assert!(poll_once(equal.as_mut()).await.is_pending());

    tokio::time::resume();
    blocker_gate.open();
    until_free(&jobs, "blocker").await;
    assert_eq!(late.await, Err(DesignHostError::Busy));
    assert!(!late_gate.has_started());
    assert_eq!(bounded(equal).await, Ok(3));
}

#[tokio::test(start_paused = true)]
async fn waiting_for_a_slot_ends_at_the_deadline_as_busy() {
    let jobs = DesignJobs::new(1, DEADLINE);
    let (job, gate) = gated(1);
    let mut holder = pin!(jobs.run(key("a"), job));
    assert!(poll_once(holder.as_mut()).await.is_pending());
    gate.wait_started();
    assert_eq!(
        jobs.run(key("b"), || Ok(2)).await,
        Err(DesignHostError::Busy)
    );
    assert!(!jobs.keys.table.lock().holders.contains_key("b"));
    gate.open();
}

#[tokio::test]
async fn a_panic_is_an_error_and_the_next_equal_request_runs() {
    let jobs = DesignJobs::new(1, PATIENCE);
    let result: JobResult = bounded(jobs.run(key("a"), || panic!("bad node {}", 7))).await;
    assert_eq!(
        result,
        Err(DesignHostError::Panicked {
            message: "bad node 7".to_owned()
        })
    );
    assert_eq!(bounded(jobs.run(key("a"), || Ok(1))).await, Ok(1));
}

#[tokio::test]
async fn slot_and_key_are_free_as_soon_as_the_answer_arrives() {
    let jobs = DesignJobs::new(1, DEADLINE);
    for _ in 0..200 {
        bounded(jobs.run(key("again"), || Ok(1))).await.unwrap();
        assert!(jobs.keys.table.lock().holders.is_empty());
        assert_eq!(jobs.slots.available_permits(), 1);
    }
}

#[tokio::test]
async fn a_job_runs_on_its_own_named_thread_and_its_error_comes_back() {
    let jobs = DesignJobs::new(1, PATIENCE);
    let name = bounded(jobs.run(key("a"), || {
        Ok(std::thread::current().name().map(str::to_owned))
    }))
    .await;
    assert_eq!(name, Ok(Some(THREAD_NAME.to_owned())));
    let failed: JobResult =
        bounded(jobs.run(key("a"), || Err(DesignHostError::Io("gone".to_owned())))).await;
    assert_eq!(failed, Err(DesignHostError::Io("gone".to_owned())));
}

#[cfg(unix)]
mod depth {
    use std::path::PathBuf;

    use akort_design::{DesignEngine, RenderBackend, RenderRequest};

    use super::*;

    struct TempFolder(PathBuf);

    impl TempFolder {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("akort-jobs-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempFolder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// One artboard with `depth` auto-layout frames inside each other.
    fn nested(depth: usize) -> String {
        let mut source =
            "design \"D\" version=1 {\nartboard \"A\" id=\"a\" w=400 h=400 layout=column {\n"
                .to_owned();
        for level in 0..depth {
            source += &format!("frame \"F\" id=\"f{level}\" w=hug h=hug layout=column p=1 {{\n");
        }
        source += &"}\n".repeat(depth + 2);
        source
    }

    async fn render(depth: usize) -> Result<[u32; 2], DesignHostError> {
        let folder = TempFolder::new();
        std::fs::write(folder.0.join("deep.akd"), nested(depth)).unwrap();
        let root = folder.0.clone();
        let jobs = DesignJobs::new(1, PATIENCE);
        bounded(jobs.run(key("deep"), move || {
            let engine = DesignEngine::with_config(root, crate::engine_config())?;
            let request = RenderRequest {
                backend: RenderBackend::Cpu,
                scale: 1.0,
                ..RenderRequest::default()
            };
            let picture = engine
                .render_direct("deep.akd", Some("a"), &request)?
                .output
                .image;
            Ok([picture.width, picture.height])
        }))
        .await
    }

    #[tokio::test]
    async fn auto_layout_nested_126_deep_renders() {
        assert_eq!(render(126).await, Ok([400, 400]));
    }

    #[tokio::test]
    async fn auto_layout_nested_129_deep_is_refused() {
        assert_eq!(render(129).await.unwrap_err().code(), "LIMIT_EXCEEDED");
    }
}
