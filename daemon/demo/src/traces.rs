//! What a stopping host still waits for, by name. Only Linux shows which threads and processes are left.

use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;

pub(crate) struct Traces {
    thread_name: String,
    step: Mutex<&'static str>,
    #[cfg(target_os = "linux")]
    children: Mutex<Vec<Process>>,
}

/// `eprintln!` would panic without a stderr and so hide the failure that a test already has.
pub(crate) fn report(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

impl Traces {
    pub(crate) fn new() -> Self {
        static HOSTS: AtomicUsize = AtomicUsize::new(0);
        let number = HOSTS.fetch_add(1, Ordering::Relaxed);
        Self {
            thread_name: format!("demo-rt-{number}"),
            step: Mutex::new("its server to run"),
            #[cfg(target_os = "linux")]
            children: Mutex::default(),
        }
    }

    /// The name of the runtime's threads, which an unnamed thread that they start inherits on Linux; one with its own name is not found.
    pub(crate) fn thread_name(&self) -> &str {
        &self.thread_name
    }

    pub(crate) fn waits_for(&self, step: &'static str) {
        *self.step.lock() = step;
    }

    pub(crate) fn describe(&self) -> String {
        format!("waits for {}; left: {:?}", self.step.lock(), self.left())
    }

    /// Runs on each thread of the runtime as it ends, because its child processes then lose their link to it.
    #[cfg(target_os = "linux")]
    pub(crate) fn note_children(&self) {
        match std::fs::read_to_string("/proc/thread-self/children") {
            Ok(pids) => {
                let found = pids.split_whitespace().filter_map(Process::running);
                self.children.lock().extend(found);
            }
            Err(error) => report(&format!("demo_host_children_unchecked: {error}")),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn note_children(&self) {}

    /// The threads and child processes of the host that still run.
    #[cfg(target_os = "linux")]
    pub(crate) fn left(&self) -> io::Result<Vec<String>> {
        let mut left = Vec::new();
        let threads = std::fs::read_dir("/proc/self/task")?;
        for thread in threads.filter_map(Result::ok) {
            // A thread that ends meanwhile has no name to read.
            let name = std::fs::read_to_string(thread.path().join("comm"));
            if name.is_ok_and(|name| name.trim_end() == self.thread_name) {
                let id = thread.file_name();
                left.push(format!("thread {} ({})", self.thread_name, id.display()));
            }
        }
        for child in self.children.lock().iter() {
            let now = Process::running(&child.pid);
            if let Some(now) = now.filter(|now| now.started == child.started) {
                left.push(format!("process {} ({})", now.name, now.pid));
            }
        }
        Ok(left)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn left(&self) -> io::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

#[cfg(target_os = "linux")]
struct Process {
    pid: String,
    name: String,
    /// Tells it from a later process with the same number.
    started: String,
}

#[cfg(target_os = "linux")]
impl Process {
    /// `None` if it has ended, even if nobody has collected its exit yet.
    fn running(pid: &str) -> Option<Self> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (head, tail) = stat.rsplit_once(')')?;
        let (_, name) = head.split_once('(')?;
        let mut fields = tail.split_whitespace();
        let state = fields.next()?;
        // The start time is field 22 of the line, and the state is field 3.
        let started = fields.nth(18)?;
        (!matches!(state, "Z" | "X")).then(|| Self {
            pid: pid.to_owned(),
            name: name.to_owned(),
            started: started.to_owned(),
        })
    }
}
