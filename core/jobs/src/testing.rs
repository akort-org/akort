//! Shared by the tests: temporary folders, a made-up computer, and launchers in processes of their own.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use rustix::fs::{CWD, FileType, Mode, mknodat};
use uuid::Uuid;

use crate::config::{Config, GIB};
use crate::folder::{JobFolder, Look, QueuedJob, Request};
use crate::job::{Gpu, Job, JobId, Record, State};
use crate::rule::Verdict;
use crate::scope::{Host, Waited};

pub(crate) const PATIENCE: Duration = Duration::from_secs(20);
pub(crate) const MIB: u64 = 1 << 20;

/// A folder that only this test uses; deleted at its end.
pub(crate) struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("akort-jobs-{}", Uuid::now_v7().simple()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!("{} stays behind: {error}", self.0.display());
        }
    }
}

pub(crate) fn request(project: &str, mem: u64, command: &str) -> Request {
    Request {
        project: project.to_owned(),
        label: "test".to_owned(),
        mem,
        gpu: Gpu::None,
        command: command.to_owned(),
    }
}

pub(crate) fn job(name: &str, mem: u64, state: State) -> Job {
    Job {
        id: JobId::named(name),
        record: Some(Record {
            state,
            project: "p".to_owned(),
            label: name.to_owned(),
            mem,
            gpu: Gpu::None,
            command: String::new(),
            queued_at: 0,
            short_of_memory: false,
        }),
    }
}

pub(crate) fn verdict<'a>(look: &'a Look, job: &JobId) -> &'a Verdict {
    let turn = look.turns.iter().find(|turn| turn.id == *job);
    &turn.expect("the job waits").verdict
}

pub(crate) fn make_fifo(dir: &Path, name: &str) -> PathBuf {
    let fifo = dir.join(name);
    mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
    fifo
}

/// Plain files in place of `/proc/meminfo` and the user manager's groups. It cannot start anything.
pub(crate) struct FakeHost {
    pub host: Host,
    pub dir: TempDir,
}

impl FakeHost {
    pub fn new(total: u64, available: u64) -> Self {
        let dir = TempDir::new();
        let host = Host {
            systemd_run: "/nonexistent/systemd-run".into(),
            sh: "/bin/sh".into(),
            manager: dir.0.join("manager"),
            meminfo: dir.0.join("meminfo"),
            end_limit: Duration::from_millis(20),
            start_limit: PATIENCE,
        };
        std::fs::create_dir(&host.manager).unwrap();
        write_meminfo(&host.meminfo, total, available);
        Self { host, dir }
    }

    pub fn scope(&self, id: &JobId) -> String {
        format!("app.slice/{}", id.scope_name())
    }

    pub fn write(&self, group: &str, file: &str, text: &str) {
        std::fs::write(self.host.manager.join(group).join(file), text).unwrap();
    }

    pub fn group(&self, group: &str, limit: Option<u64>, used: u64, cache: u64, populated: bool) {
        std::fs::create_dir_all(self.host.manager.join(group)).unwrap();
        let limit = limit.map_or("max".to_owned(), |limit| limit.to_string());
        let stat = format!("anon 1\nactive_file {cache}\ninactive_file 0\nslab_reclaimable 0\n");
        let populated = format!("populated {}\nfrozen 0\n", u8::from(populated));
        for (file, text) in [
            ("memory.max", limit),
            ("memory.current", used.to_string()),
            ("memory.stat", stat),
            ("cgroup.events", populated),
            ("cgroup.kill", String::new()),
        ] {
            self.write(group, file, &text);
        }
    }
}

pub(crate) fn write_meminfo(path: &Path, total: u64, available: u64) {
    let text = format!(
        "MemTotal: {} kB\nMemAvailable: {} kB\n",
        total / 1024,
        available / 1024
    );
    std::fs::write(path, text).unwrap();
}

/// Runs `work` on a thread, so that a test cannot hang on it.
pub(crate) fn within<T: Send + 'static>(
    what: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (send, receive) = channel();
    std::thread::spawn(move || send.send(work()));
    receive
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|error| panic!("{what}: {error}"))
}

/// Where a launcher process stops and waits to be killed.
#[derive(Clone, Copy)]
pub(crate) enum StopAt {
    Queued,
    Named,
    Never,
}

/// A launcher in a process of its own, so that it can be killed like a real one.
pub(crate) struct Launcher {
    pub id: JobId,
    child: Child,
    _stdin: ChildStdin,
    lines: Receiver<String>,
}

const PREFIX: &str = "launcher-test:";

impl Launcher {
    /// `host` is used as it is; `command` is a shell script, which prints lines with [`PREFIX`] to be heard.
    pub fn start(host: &Host, runtime: &Path, stop: StopAt, command: &str) -> Self {
        let stop = match stop {
            StopAt::Queued => "queued",
            StopAt::Named => "named",
            StopAt::Never => "never",
        };
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "testing::launcher_process",
                "--ignored",
                "--nocapture",
            ])
            .env("JOBS_TEST_RUNTIME", runtime)
            .env("JOBS_TEST_STOP", stop)
            .env("JOBS_TEST_COMMAND", command)
            .env("JOBS_TEST_SYSTEMD_RUN", &host.systemd_run)
            .env("JOBS_TEST_SH", &host.sh)
            .env("JOBS_TEST_MANAGER", &host.manager)
            .env("JOBS_TEST_MEMINFO", &host.meminfo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if let Some((_, said)) = line.split_once(PREFIX)
                    && send.send(said.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        let id = lines.recv_timeout(PATIENCE).expect("the launcher's job");
        Self {
            id: JobId::named(&id),
            child,
            _stdin: stdin,
            lines,
        }
    }

    pub fn expect(&self, wanted: &str) {
        let said = self.lines.recv_timeout(PATIENCE);
        assert_eq!(said.as_deref(), Ok(wanted), "the launcher's next line");
    }

    /// SIGKILL through the handle we kept, and reaped, so its locks are free.
    pub fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        self.kill();
    }
}

fn say(text: &str) {
    println!("\n{PREFIX}{text}");
    std::io::stdout().flush().unwrap();
}

fn wait_to_be_killed() -> ! {
    // The test holds the other end; if it dies, this process ends too.
    let _closed = std::io::stdin().read_line(&mut String::new());
    std::process::exit(1)
}

#[test]
#[ignore = "the process that other tests start and kill"]
fn launcher_process() {
    let var = |name: &str| std::env::var(name).expect("started by another test");
    let host = Host {
        systemd_run: var("JOBS_TEST_SYSTEMD_RUN").into(),
        sh: var("JOBS_TEST_SH").into(),
        manager: var("JOBS_TEST_MANAGER").into(),
        meminfo: var("JOBS_TEST_MEMINFO").into(),
        end_limit: Duration::from_secs(5),
        start_limit: PATIENCE,
    };
    let folder = JobFolder::open(Path::new(&var("JOBS_TEST_RUNTIME"))).unwrap();
    let mut job = folder.queue(request("p", 64 * MIB, "")).unwrap();
    say(&job.id().to_string());
    let stop = var("JOBS_TEST_STOP");
    if stop == "queued" {
        say("queued");
        wait_to_be_killed();
    }
    take_place(&mut job, &host);
    if stop == "named" {
        say("named");
        wait_to_be_killed();
    }
    let args = ["-c".into(), var("JOBS_TEST_COMMAND").into()];
    let mut started = job.start(&host, "/bin/sh".as_ref(), &args, &[]).unwrap();
    let waited = started.wait(None, None).unwrap();
    assert!(matches!(waited, Waited::Exited { .. }), "{waited:?}");
    assert!(started.end().unwrap());
}

/// One pass must be enough.
pub(crate) fn take_place(job: &mut QueuedJob, host: &Host) {
    let look = job.try_start(host, &Config::default()).unwrap();
    assert_eq!(*verdict(&look, job.id()), Verdict::Start);
}

/// Memory enough for every test job, whatever this computer has free.
pub(crate) fn plenty(path: &Path) {
    write_meminfo(path, 1024 * GIB, 1000 * GIB);
}
