//! The real program with real scopes, but a job folder, settings and home of each test's own.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, PipeReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use rustix::fs::{CWD, FileType, Mode, OFlags, fcntl_getfl, fcntl_setfl, mknodat};
use rustix::process::{Pid, Signal, kill_process};

const PATIENCE: Duration = Duration::from_secs(40);
const SMALL: [&str; 2] = ["--mem", "64M"];

struct Place(PathBuf);

impl Place {
    /// `None` only where the caller gave up the proof, as in akort-jobs.
    fn new(case: &str) -> Option<Self> {
        if std::env::var_os("AKORT_JOBS_NO_SYSTEMD").is_some_and(|value| value == "1") {
            eprintln!("NOT PROVEN, AKORT_JOBS_NO_SYSTEMD=1: {case}");
            return None;
        }
        let place = Self::without_systemd();
        let session = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("a login session"));
        for name in ["bus", "systemd"] {
            std::os::unix::fs::symlink(session.join(name), place.runtime().join(name)).unwrap();
        }
        Some(place)
    }

    fn without_systemd() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("akort-run-{}-{count}", std::process::id());
        let base = fs::canonicalize(std::env::temp_dir()).unwrap();
        let place = Self(base.join(name));
        fs::create_dir(&place.0).unwrap();
        fs::create_dir(place.runtime()).unwrap();
        fs::create_dir_all(place.0.join(".config/akort")).unwrap();
        let program = env!("CARGO_BIN_EXE_akort-mcp-bridge");
        std::os::unix::fs::symlink(program, place.0.join("akort-run")).unwrap();
        place
    }

    fn runtime(&self) -> PathBuf {
        self.0.join("runtime")
    }

    fn settings(&self, text: &str) {
        fs::write(self.0.join(".config/akort/jobs.conf"), text).unwrap();
    }

    /// In this place, whatever program it is.
    fn at_home(&self, program: impl AsRef<Path>) -> Command {
        let mut command = Command::new(program.as_ref());
        command
            .current_dir(&self.0)
            .env("PWD", &self.0)
            .env("HOME", &self.0)
            .env("XDG_RUNTIME_DIR", self.runtime())
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null());
        command
    }

    fn akort_run(&self, flags: &[&str], command: &[&str]) -> Command {
        let mut run = self.at_home(self.0.join("akort-run"));
        run.args(flags).arg("--").args(command);
        run
    }

    fn list(&self) -> String {
        let mut list = self.at_home(self.0.join("akort-run"));
        let output = finish(list.arg("--list"));
        assert!(output.status.success(), "{output:?}");
        text(&output.stdout)
    }

    fn job_files(&self) -> Vec<PathBuf> {
        let folder = fs::read_dir(self.runtime().join("akort-jobs")).unwrap();
        let paths = folder.map(|entry| entry.unwrap().path());
        let mut files: Vec<PathBuf> = paths
            .filter(|path| path.extension().is_some_and(|end| end == "job"))
            .collect();
        files.sort();
        files
    }

    /// A job whose two processes hold a FIFO open for as long as they live.
    fn long_job(&self, name: &str, flags: &[&str]) -> (Running, Receiver<String>) {
        self.long_job_of(name, self.akort_run(flags, &[]), Running::start)
    }

    /// `run` gets the job's script as its last arguments.
    fn long_job_of(
        &self,
        name: &str,
        mut run: Command,
        start: fn(&mut Command) -> Running,
    ) -> (Running, Receiver<String>) {
        let fifo = self.0.join(name);
        mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        // The second process, in a session of its own, says itself that it runs.
        let script = format!(
            "exec 9>{}; setsid sh -c 'echo runs >&9; exec sleep 120' & exec sleep 120",
            fifo.display()
        );
        run.args(["sh", "-c", &script]);
        let running = start(run.stdout(Stdio::null()));
        let held = lines(move || File::open(fifo).unwrap());
        assert_eq!(held.recv_timeout(PATIENCE).as_deref(), Ok("runs"));
        (running, held)
    }
}

impl Drop for Place {
    /// Ends what a failed test left of its own jobs; anything left after that is a failure.
    fn drop(&mut self) {
        let mut left = Vec::new();
        if self.runtime().join("akort-jobs").exists() {
            let mut list = self.at_home(self.0.join("akort-run"));
            let ended = list.arg("--list").status();
            if !ended.is_ok_and(|status| status.success()) || !self.job_files().is_empty() {
                left.push("job files".to_owned());
            }
            // Every process of a job starts in this folder, whatever scope it is in.
            for process in fs::read_dir("/proc").unwrap().flatten() {
                if fs::read_link(process.path().join("cwd")).is_ok_and(|cwd| cwd == self.0) {
                    left.push(format!("{:?}", process.file_name()));
                }
            }
        }
        if let Err(error) = fs::remove_dir_all(&self.0) {
            left.push(error.to_string());
        }
        if !left.is_empty() {
            let left = format!("{} left behind: {left:?}", self.0.display());
            assert!(std::thread::panicking(), "{left}");
            eprintln!("{left}");
        }
    }
}

/// An akort-run that a test signals through the handle it kept.
struct Running {
    child: Child,
    says: Receiver<String>,
    /// A full stderr that nobody reads, but that stays open.
    _unread: Option<PipeReader>,
}

impl Running {
    fn start(command: &mut Command) -> Self {
        let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let says = lines(move || stderr);
        Self {
            child,
            says,
            _unread: None,
        }
    }

    /// Its stderr is a pipe without room for one more byte, and nobody reads it.
    fn unheard(command: &mut Command) -> Self {
        let (unread, full) = std::io::pipe().unwrap();
        // All handles of the pipe share this flag, so it goes before akort-run starts.
        let flags = fcntl_getfl(&full).unwrap();
        fcntl_setfl(&full, flags | OFlags::NONBLOCK).unwrap();
        for size in [4096, 1] {
            let error = loop {
                if let Err(error) = (&full).write(&vec![b'.'; size]) {
                    break error;
                }
            };
            assert_eq!(error.kind(), ErrorKind::WouldBlock);
        }
        fcntl_setfl(&full, flags).unwrap();
        Self {
            child: command.stderr(full).spawn().unwrap(),
            says: channel().1,
            _unread: Some(unread),
        }
    }

    fn expect(&self, wanted: &str) {
        let until = Instant::now() + PATIENCE;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let line = self.says.recv_timeout(left);
            let line = line.unwrap_or_else(|error| panic!("no {wanted:?}: {error}"));
            if line.contains(wanted) {
                return;
            }
        }
    }

    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).unwrap();
    }

    fn status(&mut self) -> ExitStatus {
        let until = Instant::now() + PATIENCE;
        while Instant::now() < until {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the program does not end");
    }

    fn code(&mut self) -> Option<i32> {
        self.status().code()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }
    }
}

/// The lines of a pipe; the channel closes when nobody holds its other end any more.
fn lines<R: std::io::Read>(open: impl FnOnce() -> R + Send + 'static) -> Receiver<String> {
    let (send, receive) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(open()).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    receive
}

/// Runs a program to its end; one that does not end in time is ended, and the test fails.
fn finish(command: &mut Command) -> Output {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let (mut child, (_, says)) = (child.unwrap(), channel());
    let stdout = all_of(child.stdout.take().unwrap());
    let stderr = all_of(child.stderr.take().unwrap());
    let mut running = Running {
        child,
        says,
        _unread: None,
    };
    let status = running.status();
    Output {
        status,
        stdout: stdout.recv_timeout(PATIENCE).expect("stdout is closed"),
        stderr: stderr.recv_timeout(PATIENCE).expect("stderr is closed"),
    }
}

fn all_of(mut pipe: impl std::io::Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (send, receive) = channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        pipe.read_to_end(&mut all).unwrap();
        send.send(all)
    });
    receive
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_all_ended(held: &Receiver<String>) {
    assert_eq!(
        held.recv_timeout(PATIENCE),
        Err(RecvTimeoutError::Disconnected),
        "something of the job still runs"
    );
}

/// What `env -0` prints, without `_`, which every shell sets anew for each command.
fn variables(command: &mut Command) -> BTreeMap<String, String> {
    let output = finish(command);
    assert!(output.status.success(), "{output:?}");
    text(&output.stdout)
        .split_terminator('\0')
        .filter_map(|line| line.split_once('='))
        .filter(|(name, _)| *name != "_")
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn env_through_akort_run_equals_plain_env_except_the_card() {
    let Some(place) = Place::new("the command sees its caller's variables") else {
        return;
    };
    let card = [
        ("CUDA_VISIBLE_DEVICES", "-1"),
        ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
    ];
    let cases: [(&[&str], bool); 3] = [(&[], false), (&[], true), (&["--gpu"], false)];
    for (flags, bare) in cases {
        let prepare = |mut command: Command| {
            if bare {
                let path = std::env::var_os("PATH").unwrap();
                command.env_clear().env("PATH", path).env("HOME", &place.0);
                command.env("XDG_RUNTIME_DIR", place.runtime());
            } else {
                command.env("SHLVL", "3").env("OLDPWD", "/is/gone");
                command.env("PWD", "/does/not fit");
                command
                    .env("INVOCATION_ID", "mine")
                    .env("ODD", "a b\n$c 'd'");
                command.env("VK_DRIVER_FILES", "/mine.json");
            }
            command
        };
        let mut plain = place.at_home("env");
        plain.arg("-0");
        let mut wanted = variables(&mut prepare(plain));
        let flags = [&SMALL[..], flags].concat();
        let run = place.akort_run(&flags, &["env", "-0"]);
        let mut found = variables(&mut prepare(run));
        if !flags.contains(&"--gpu") {
            wanted.extend(card.map(|(name, value)| (name.to_owned(), value.to_owned())));
        }
        if bare {
            // bash as /bin/sh adds it if it is missing; --help says so.
            assert!(!wanted.contains_key("SHLVL") && !wanted.contains_key("PWD"));
            found.remove("SHLVL");
        }
        assert_eq!(found, wanted, "{flags:?}, bare: {bare}");
    }
    let said = finish(&mut place.akort_run(&SMALL, &["true"]));
    assert!(text(&said.stderr).contains("the graphics card is hidden"));
    let said = finish(&mut place.akort_run(&["--mem", "64M", "--gpu"], &["true"]));
    assert!(!text(&said.stderr).contains("hidden"));
}

#[test]
fn nproc_and_cargo_build_jobs_are_equal() {
    let Some(place) = Place::new("the command gets as many compile jobs as without it") else {
        return;
    };
    // The blocked and ignored signals belong to what a command gets from its caller, too.
    let script = "nproc; echo ${CARGO_BUILD_JOBS-none}; pwd; ulimit -a; grep -E 'SigBlk|SigIgn|Cpus_allowed:' /proc/self/status; cat; exit 7";
    for jobs in [None, Some("7")] {
        let ask = |mut command: Command| {
            match jobs {
                Some(jobs) => command.env("CARGO_BUILD_JOBS", jobs),
                None => command.env_remove("CARGO_BUILD_JOBS"),
            };
            let input = place.0.join("input");
            fs::write(&input, "from stdin\n").unwrap();
            let input = File::open(input).unwrap();
            let output = finish(command.stdin(input));
            assert_eq!(output.status.code(), Some(7), "{output:?}");
            text(&output.stdout)
        };
        let mut plain = place.at_home("sh");
        plain.args(["-c", script]);
        let wanted = ask(plain);
        assert!(wanted.contains(jobs.unwrap_or("none")) && wanted.ends_with("from stdin\n"));
        let found = ask(place.akort_run(&SMALL, &["sh", "-c", script]));
        assert_eq!(found, wanted);
    }
}

#[test]
fn a_jobserver_and_all_other_handles_reach_the_command() {
    let Some(place) = Place::new("the command can use the handles of its caller") else {
        return;
    };
    // The caller's two handles hold one token; the command takes it, puts one back and takes that.
    let caller = "mkfifo \"$0\"; exec 7<>\"$0\" 8<>\"$0\"; printf x >&8
export MAKEFLAGS='-j2 --jobserver-auth=7,8'; exec \"$@\"";
    let command = "for handle in /proc/$$/fd/*; do echo \"${handle##*/}\"; done
echo \"$MAKEFLAGS\"; head -c 1 <&7; printf y >&8; head -c 1 <&7";
    let ask = |fifo: &str, run: &[&str]| {
        let mut caller_with = place.at_home("sh");
        caller_with.args(["-c", caller, fifo]).args(run);
        let output = finish(caller_with.args(["sh", "-c", command]));
        assert!(output.status.success(), "{output:?}");
        text(&output.stdout)
    };
    let plain = ask("plain", &[]);
    // Whoever runs the tests may pass on more handles, and the command gets those too.
    let has = |handle: &str| plain.lines().any(|line| line == handle);
    assert!(
        has("7") && has("8") && plain.ends_with("=7,8\nxy"),
        "{plain}"
    );
    let run = ["./akort-run", "--mem", "64M", "--"];
    assert_eq!(ask("through", &run), plain);
}

#[test]
fn signals_reach_the_command_as_without_akort_run() {
    let Some(place) = Place::new("no signal is blocked in a job") else {
        return;
    };
    // `timeout` ends its command with SIGTERM, and with 124 of its own.
    for (command, code) in [
        ("kill -INT $$", 130),
        ("kill -TERM $$", 143),
        ("kill -HUP $$", 129),
        ("exec timeout 1 sleep 60", 124),
        ("exec timeout -s INT 1 sleep 60", 124),
        ("exec timeout -s HUP 1 sleep 60", 124),
    ] {
        let output = finish(&mut place.akort_run(&SMALL, &["sh", "-c", command]));
        assert_eq!(output.status.code(), Some(code), "{command}: {output:?}");
    }
}

#[test]
fn a_hangup_that_the_caller_ignores_ends_nothing() {
    let Some(place) = Place::new("a job under nohup outlives its terminal") else {
        return;
    };
    let nohup = |rest: &str| {
        let mut caller = place.at_home("sh");
        let script = format!("trap '' HUP; exec ./akort-run --mem 64M -- {rest}");
        caller.args(["-c", &script, "sh"]);
        caller
    };
    let output = finish(&mut nohup("sh -c 'kill -HUP $$; exit 7'"));
    assert_eq!(output.status.code(), Some(7), "{output:?}");

    let (mut job, held) = place.long_job_of("held", nohup("\"$@\""), Running::start);
    job.signal(Signal::HUP);
    let still = held.recv_timeout(Duration::from_millis(500));
    assert_eq!(still, Err(RecvTimeoutError::Timeout), "the job was ended");
    job.signal(Signal::TERM);
    assert_eq!(job.code(), Some(143), "and not 129");
    assert_all_ended(&held);
}

#[test]
fn the_command_keeps_its_exit_code() {
    let Some(place) = Place::new("the exit code is the command's own") else {
        return;
    };
    for (script, code) in [
        ("exit 0", 0),
        ("exit 75", 75),
        ("exit 124", 124),
        ("exit 125", 125),
        ("kill -TERM $$", 143),
        // The second process keeps the scope, and with it the kernel's counters.
        ("sleep 60 & kill -KILL $$", 137),
        ("exec /nonexistent", 127),
    ] {
        let output = finish(&mut place.akort_run(&SMALL, &["sh", "-c", script]));
        assert_eq!(output.status.code(), Some(code), "{script}: {output:?}");
        let says = text(&output.stderr);
        assert_eq!(says.contains("was not the cause"), code == 137, "{says}");
        let own = format!("it ran; {code} is the command's own code");
        assert_eq!(
            says.contains(&own),
            [75, 124, 125].contains(&code),
            "{says}"
        );
        assert!(!says.contains("NOT RUN"), "{says}");
    }
    assert!(place.job_files().is_empty());
}

#[test]
fn a_caller_that_ignores_sigchld_changes_nothing() {
    let Some(place) = Place::new("an ignored SIGCHLD loses no exit code") else {
        return;
    };
    let mut caller = place.at_home("sh");
    let script = "trap '' CHLD; exec ./akort-run --mem 64M -- sh -c 'exit 7'";
    let output = finish(caller.args(["-c", script]));
    assert_eq!(output.status.code(), Some(7), "{output:?}");
}

#[test]
fn a_timeout_ends_every_descendant_with_124() {
    let Some(place) = Place::new("a job over its time leaves nothing") else {
        return;
    };
    let flags = [&SMALL[..], &["--timeout", "4s"]].concat();
    let (mut job, held) = place.long_job("held", &flags);
    assert_eq!(job.code(), Some(124));
    job.expect("its time limit is over");
    assert_all_ended(&held);
    assert!(place.job_files().is_empty());
}

#[test]
fn ctrl_c_frees_the_place_only_when_the_scope_is_empty() {
    let Some(place) = Place::new("an interrupted job ends before its place is free") else {
        return;
    };
    // A closed terminal sends SIGHUP.
    for (signal, code) in [(Signal::INT, 130), (Signal::HUP, 129), (Signal::TERM, 143)] {
        let (mut job, held) = place.long_job(&format!("held-{code}"), &SMALL);
        // Nobody can free a place while another holds this lock. Freed first, the scope would never end here.
        let admission = File::open(place.runtime().join("akort-jobs/admission.lock")).unwrap();
        admission.lock().unwrap();
        job.signal(signal);
        assert_all_ended(&held);
        assert_eq!(place.job_files().len(), 1, "the place was freed too early");
        assert!(job.child.try_wait().unwrap().is_none());
        admission.unlock().unwrap();
        assert_eq!(job.code(), Some(code));
        assert!(place.job_files().is_empty());
    }
}

#[test]
fn behind_a_pipe_it_ends_with_75_and_keeps_its_place() {
    let Some(place) = Place::new("a job that nobody hears gives up and keeps its place") else {
        return;
    };
    place.settings("pipe_wait = 3s\n");
    let card = ["--mem", "64M", "--gpu", "--timeout", "2m"];
    let (first, _held) = place.long_job("held", &card);
    let blocker = place.job_files();
    let mut kept = Vec::new();
    for _ in 0..2 {
        let began = Instant::now();
        let mut run = place.akort_run(&card, &["touch", "ran"]);
        let mut job = Running::start(run.stdout(Stdio::piped()));
        job.expect("waiting for the graphics card; 1st in line");
        assert!(began.elapsed() < Duration::from_secs(3), "said too late");
        assert_eq!(job.code(), Some(75));
        job.expect("NOT RUN: no place after 3s");
        let mut files = place.job_files();
        files.retain(|file| !blocker.contains(file));
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
        kept.push((files, record["queued_at"].clone()));
        assert!(place.list().contains("its place is kept for 1"));
    }
    assert_eq!(kept[0].0.len(), 1);
    assert_eq!(
        kept[0], kept[1],
        "the same file with the time it first queued"
    );
    assert!(!place.0.join("ran").exists());
    drop(first);
    let output = finish(&mut place.akort_run(&card, &["touch", "ran"]));
    assert!(output.status.success(), "{output:?}");
    assert!(place.0.join("ran").exists(), "the kept place is used");
}

#[test]
fn a_waiting_job_that_is_interrupted_leaves_the_queue() {
    let Some(place) = Place::new("a cancelled job does not wait any more") else {
        return;
    };
    let card = ["--mem", "64M", "--gpu"];
    let (_first, _held) = place.long_job("held", &card);
    let mut run = place.akort_run(&card, &["touch", "ran"]);
    let mut job = Running::start(run.stdout(Stdio::null()));
    job.expect("1st in line");
    job.signal(Signal::INT);
    assert_eq!(job.code(), Some(130));
    job.expect("NOT RUN");
    let list = place.list();
    assert_eq!(place.job_files().len(), 1, "{list}");
    assert!(!place.0.join("ran").exists());
}

#[test]
fn a_killed_akort_run_leaves_nothing_running_after_the_next_look() {
    let Some(place) = Place::new("one look ends what killed launchers left") else {
        return;
    };
    // Three small places; the others wait.
    let names = ["a", "b", "c"];
    let mut running = names.map(|name| place.long_job(name, &SMALL));
    let mut waiting: Vec<Running> = (0..17)
        .map(|_| {
            let mut run = place.akort_run(&SMALL, &["touch", "ran"]);
            Running::start(run.stdout(Stdio::null()))
        })
        .collect();
    for job in &waiting {
        job.expect("waiting for a place");
    }
    assert_eq!(place.job_files().len(), 20);
    for job in running.iter_mut().map(|(job, _)| job).chain(&mut waiting) {
        job.child.kill().unwrap();
        job.child.wait().unwrap();
    }
    for (_, held) in &running {
        let still = held.recv_timeout(Duration::from_millis(100));
        assert_eq!(
            still,
            Err(RecvTimeoutError::Timeout),
            "its command outlived it"
        );
    }
    let began = Instant::now();
    place.list();
    eprintln!(
        "one look at 3 running and 17 waiting dead jobs: {:?}",
        began.elapsed()
    );
    for (_, held) in &running {
        assert_all_ended(held);
    }
    assert!(place.job_files().is_empty());
    assert!(!place.0.join("ran").exists());
}

#[test]
fn a_job_runs_and_ends_even_if_nobody_reads_its_lines() {
    let Some(place) = Place::new("a full stderr holds up no job") else {
        return;
    };
    let run = place.akort_run(&SMALL, &[]);
    let (mut job, held) = place.long_job_of("held", run, Running::unheard);
    job.signal(Signal::TERM);
    assert_eq!(job.code(), Some(143));
    assert_all_ended(&held);
    assert!(place.job_files().is_empty());
}

#[test]
fn a_waiting_job_ends_at_once_even_if_nobody_reads_its_lines() {
    let Some(place) = Place::new("a full stderr holds up no cancel") else {
        return;
    };
    let card = ["--mem", "64M", "--gpu"];
    let (_first, _held) = place.long_job("held", &card);
    let mut run = place.akort_run(&card, &["touch", "ran"]);
    let mut job = Running::unheard(run.stdout(Stdio::null()));
    let until = Instant::now() + PATIENCE;
    while place.job_files().len() < 2 {
        assert!(Instant::now() < until, "it does not queue");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Its first line is stuck by now.
    std::thread::sleep(Duration::from_secs(1));
    let asked = Instant::now();
    job.signal(Signal::TERM);
    assert_eq!(job.code(), Some(143));
    assert!(asked.elapsed() < Duration::from_secs(5), "it ended late");
    let list = place.list();
    assert_eq!(place.job_files().len(), 1, "{list}");
    assert!(!place.0.join("ran").exists());
}

#[test]
fn the_exit_code_is_the_same_if_nobody_reads_the_lines() {
    let Some(place) = Place::new("a full stderr changes no exit code") else {
        return;
    };
    // akort-run has a last line to say about 75, but none about 7.
    for code in [7, 75] {
        let script = format!("exit {code}");
        let mut run = place.akort_run(&SMALL, &["sh", "-c", &script]);
        let mut job = Running::unheard(run.stdout(Stdio::null()));
        assert_eq!(job.code(), Some(code));
        assert!(place.job_files().is_empty());
    }
}

#[test]
fn lines_and_the_commands_own_output_keep_their_order() {
    let Some(place) = Place::new("akort-run speaks before the command does") else {
        return;
    };
    let script = "echo from the command >&2; exit 75";
    let output = finish(&mut place.akort_run(&SMALL, &["sh", "-c", script]));
    let says = text(&output.stderr);
    // The computer's real memory counts here, so the job may have to wait first.
    let waits = |line: &&str| line.starts_with("akort-run: waiting for memory");
    let says: Vec<&str> = says.lines().skip_while(waits).collect();
    assert_eq!(says.len(), 3, "{says:?}");
    assert!(says[0].starts_with("akort-run: running sh"), "{says:?}");
    assert_eq!(says[1], "from the command");
    assert!(says[2].starts_with("akort-run: it ran; 75"), "{says:?}");
}

#[test]
fn the_list_names_each_setting_and_its_origin() {
    let Some(place) = Place::new("the list shows settings and jobs") else {
        return;
    };
    place.settings("mem = 9G\n");
    let (_job, _held) = place.long_job("held", &["--mem", "64M", "--label", "my build"]);
    let list = place.list();
    for wanted in [
        "mem = 9 GB (jobs.conf)\n",
        "max_mem = 15 GB (default)\n",
        "pipe_wait = 24m (default)\n",
        "my build · ",
        "running, queued ",
    ] {
        assert!(list.contains(wanted), "no {wanted:?} in {list}");
    }
}

#[test]
fn without_systemd_it_runs_nothing_and_exits_125() {
    let place = Place::without_systemd();
    let output = finish(&mut place.akort_run(&SMALL, &["touch", "ran"]));
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    let says = text(&output.stderr);
    let missing = "NOT RUN, missing here: systemd user session: ";
    assert!(says.contains(missing), "{says}");
    assert!(!place.0.join("ran").exists());
}
