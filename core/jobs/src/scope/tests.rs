use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;

use super::*;
use crate::config::Config;
use crate::folder::JobFolder;
use crate::job::{Record, State};
use crate::testing::{
    FakeHost, Launcher, MIB, PATIENCE, StopAt, TempDir, make_fifo, plenty, request, take_place,
    within,
};

/// Leaves a second process in the scope.
const LONG: &str = "sleep 120 & exec sleep 120";

/// The real systemd user session with a job folder of our own. `None` only where the caller gave up the proof.
struct Real {
    host: Host,
    folder: JobFolder,
    dir: TempDir,
}

impl Real {
    fn new(case: &str) -> Option<Self> {
        if std::env::var_os("AKORT_JOBS_NO_SYSTEMD").is_some_and(|value| value == "1") {
            eprintln!("NOT PROVEN, AKORT_JOBS_NO_SYSTEMD=1: {case}");
            return None;
        }
        let dir = TempDir::new();
        let mut host = Host::probe().expect("a systemd user session, or AKORT_JOBS_NO_SYSTEMD=1");
        host.meminfo = dir.0.join("meminfo");
        plenty(&host.meminfo);
        let folder = JobFolder::open(&dir.0).unwrap();
        Some(Self { host, folder, dir })
    }

    fn file(&self, id: &JobId) -> PathBuf {
        self.dir.0.join("akort-jobs").join(id.file_name())
    }

    fn launcher(&self, stop: StopAt, command: &str) -> (Launcher, EndsScope) {
        let launcher = Launcher::start(&self.host, &self.dir.0, stop, command);
        let ends = EndsScope(self.host.clone(), launcher.id.clone());
        (launcher, ends)
    }

    fn start(
        &self,
        command: &str,
        env: &[(OsString, Option<OsString>)],
    ) -> (StartedJob, EndsScope) {
        let mut job = self.folder.queue(request("p", 64 * MIB, "")).unwrap();
        take_place(&mut job, &self.host);
        let ends = EndsScope(self.host.clone(), job.id().clone());
        let args = ["-c".into(), command.into()];
        let started = job.start(&self.host, "/bin/sh".as_ref(), &args, env);
        (started.unwrap(), ends)
    }

    fn start_talking(&self, command: &str) -> (StartedJob, EndsScope) {
        let fifo = self.dir.0.join("said");
        if !fifo.exists() {
            make_fifo(&self.dir.0, "said");
        }
        self.start(&format!("echo >{}; {command}", fifo.display()), &[])
    }

    /// Lets a job from [`Self::start_talking`] go; returns once its command runs.
    fn hear(&self, job: &mut StartedJob) {
        let fifo = self.dir.0.join("said");
        let (stop, mut heard) = io::pipe().unwrap();
        let listener = std::thread::spawn(move || {
            within("the command's first line", move || {
                BufReader::new(File::open(fifo).unwrap())
                    .lines()
                    .next()
                    .unwrap()
                    .unwrap()
            });
            heard.write_all(b"x").unwrap();
        });
        let waited = job.wait(soon(), Some(stop.as_fd())).unwrap();
        assert!(matches!(waited, Waited::Stopped), "{waited:?}");
        listener.join().unwrap();
    }

    fn start_and_hear(&self, command: &str) -> (StartedJob, EndsScope) {
        let (mut job, ends) = self.start_talking(command);
        self.hear(&mut job);
        (job, ends)
    }

    fn look(&self) -> Vec<State> {
        let look = self.folder.look(&self.host, &Config::default()).unwrap();
        look.jobs
            .iter()
            .filter_map(|job| Some(job.record.as_ref()?.state))
            .collect()
    }

    fn is_populated(&self, id: &JobId) -> bool {
        let scope = self.host.scope(id).unwrap();
        scope.is_some_and(|scope| scope.is_populated().unwrap())
    }

    /// Ends nothing itself.
    fn wait_until_empty(&self, id: &JobId) {
        if let Some(scope) = self.host.scope(id).unwrap() {
            assert!(
                scope.wait_until_empty(PATIENCE).unwrap(),
                "it ends by itself"
            );
        }
    }

    fn assert_over(&self, id: &JobId) {
        assert!(!self.is_populated(id), "the scope is empty");
        assert!(!self.file(id).exists(), "the place is free");
    }

    /// A systemd-run that waits at a FIFO before it becomes the real one.
    fn stand_in_at_fifo(&mut self) -> PathBuf {
        let (program, fifo) = at_fifo(&self.dir, "systemd-run", &self.host.systemd_run);
        self.host.systemd_run = program;
        fifo
    }
}

fn at_fifo(dir: &TempDir, name: &str, real: &Path) -> (PathBuf, PathBuf) {
    let fifo = make_fifo(&dir.0, &format!("{name}-fifo"));
    let script = format!(
        "read -r line <{}\nexec {} \"$@\"",
        fifo.display(),
        real.display()
    );
    (executable(dir, name, &script), fifo)
}

fn executable(dir: &TempDir, name: &str, script: &str) -> PathBuf {
    let path = dir.0.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).unwrap();
    path
}

/// A unit of this test that stays in its start, so everything ordered after it waits.
struct Blocker(String);

impl Blocker {
    fn start(host: &Host) -> Self {
        let unit = format!("akort-jobs-test-{}.service", uuid::Uuid::now_v7().simple());
        let blocker = Self(unit);
        let mut start = Command::new(&host.systemd_run);
        start.args(["--user", "--quiet", "--no-block", "--collect"]);
        start.args(["--property=Type=oneshot", "--unit", &blocker.0]);
        output(start.args(["sleep", "60"])).unwrap();
        blocker
    }
}

impl Drop for Blocker {
    fn drop(&mut self) {
        let mut stop = Command::new(tool("systemctl").unwrap());
        if let Err(error) = output(stop.args(["--user", "stop", &self.0])) {
            eprintln!("{} may be left: {error}", self.0);
        }
    }
}

/// Ends this test's own scope even if the test fails.
struct EndsScope(Host, JobId);

impl Drop for EndsScope {
    fn drop(&mut self) {
        let scope = self.0.scope(&self.1);
        let ended = scope.and_then(|scope| scope.map_or(Ok(true), |scope| scope.end(END_LIMIT)));
        if !matches!(ended, Ok(true)) {
            eprintln!("{} may be left: {ended:?}", self.1.scope_name());
        }
    }
}

/// `Z`: ended but not collected; `None`: no process has this number.
fn process_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?.1.chars().next()
}

fn wait_for_line(job: &StartedJob) {
    let mut there = [PollFd::new(job.line.as_ref().unwrap(), PollFlags::IN)];
    assert!(cgroup::poll_until(&mut there, soon()).unwrap());
}

/// A systemd-run that runs the start without any scope.
fn without_scopes() -> (FakeHost, JobFolder) {
    let mut fake = FakeHost::new(64 << 30, 40 << 30);
    let script = "while [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"";
    fake.host.systemd_run = executable(&fake.dir, "systemd-run", script);
    fake.host.end_limit = PATIENCE;
    let folder = JobFolder::open(&fake.dir.0).unwrap();
    (fake, folder)
}

fn start_touch(fake: &FakeHost, folder: &JobFolder, file: &Path) -> StartedJob {
    let mut job = folder.queue(request("p", 64 * MIB, "")).unwrap();
    take_place(&mut job, &fake.host);
    let args = [OsString::from(file)];
    job.start(&fake.host, "touch".as_ref(), &args, &[]).unwrap()
}

/// Files that look like the job's correct scope.
fn make_scope(fake: &FakeHost, job: &StartedJob) -> String {
    let scope = fake.scope(job.job.id());
    fake.group(&scope, Some(64 * MIB), 0, 0, false);
    fake.write(&scope, "memory.swap.max", "0");
    fake.write(&scope, "cpu.weight", "20");
    fake.write(&scope, "cgroup.procs", &job.child.id().to_string());
    scope
}

fn soon() -> Option<Instant> {
    Some(Instant::now() + PATIENCE)
}

/// Opens only once the start waits there.
fn open_fifo(fifo: PathBuf) -> File {
    within("the start at the FIFO", move || {
        File::options().write(true).open(fifo).unwrap()
    })
}

#[test]
fn a_running_one_killed_ends_its_scope_first() {
    let Some(real) = Real::new("the next job to look ends a dead launcher's scope") else {
        return;
    };
    let said = format!("echo launcher-test:inside; {LONG}");
    let (mut launcher, ends) = real.launcher(StopAt::Never, &said);
    launcher.expect("inside");
    assert_eq!(real.look(), [State::Started]);
    assert!(real.is_populated(&ends.1), "a look leaves a live job alone");
    launcher.kill();
    assert!(real.is_populated(&ends.1), "its command outlived it");
    real.look();
    real.assert_over(&ends.1);
}

#[test]
fn killed_between_writing_the_name_and_starting_systemd() {
    let Some(real) = Real::new("a launcher that dies before systemd-run leaves nothing") else {
        return;
    };
    let (mut launcher, ends) = real.launcher(StopAt::Named, LONG);
    launcher.expect("named");
    launcher.kill();
    let text = std::fs::read(real.file(&ends.1)).unwrap();
    let record: Record = serde_json::from_slice(&text).unwrap();
    assert_eq!(record.state, State::Started);
    real.look();
    real.assert_over(&ends.1);
}

#[test]
fn killed_while_systemd_run_has_not_made_the_scope_yet() {
    let Some(mut real) = Real::new("a start that outlives its launcher keeps the place") else {
        return;
    };
    let fifo = real.stand_in_at_fifo();
    let (sh, inside) = at_fifo(&real.dir, "sh", Path::new("/bin/sh"));
    real.host.sh = sh;
    let ran = real.dir.0.join("ran");
    let command = format!("echo >{}; {LONG}", ran.display());
    let (mut launcher, ends) = real.launcher(StopAt::Never, &command);
    let mut start = open_fifo(fifo);
    launcher.kill();
    for _ in 0..2 {
        assert_eq!(real.look(), [State::Started], "the start holds the lock");
        assert!(real.file(&ends.1).exists());
    }
    assert!(!real.host.scope_dir(&ends.1).exists());
    start.write_all(b"go\n").unwrap();
    let mut inside = open_fifo(inside);
    assert!(real.is_populated(&ends.1), "the start reached its scope");
    assert_eq!(real.look(), [State::Started], "and still holds the lock");
    inside.write_all(b"go\n").unwrap();
    real.wait_until_empty(&ends.1);
    assert!(!ran.exists(), "nobody let the command go");
    assert!(real.file(&ends.1).exists(), "only a look frees the place");
    real.look();
    real.assert_over(&ends.1);
}

#[test]
fn a_withdrawn_start_keeps_its_place_until_systemd_is_done() {
    let Some(mut real) = Real::new("no start is killed while systemd works on it") else {
        return;
    };
    let fifo = real.stand_in_at_fifo();
    let ran = real.dir.0.join("ran");
    let command = format!("echo >{}; {LONG}", ran.display());
    real.host.end_limit = Duration::from_millis(50);
    for too_slow in [false, true] {
        if too_slow {
            real.host.start_limit = Duration::from_millis(50);
        }
        let (mut job, ends) = real.start(&command, &[]);
        let mut start = open_fifo(fifo.clone());
        if too_slow {
            let error = job.wait(soon(), None).expect_err("systemd is too slow");
            assert!(error.to_string().contains("did not answer"), "{error}");
        }
        assert!(!job.end().unwrap(), "the start is still under way");
        assert_eq!(real.look(), [State::Started]);
        start.write_all(b"go\n").unwrap();
        let waited = job.wait(soon(), None).unwrap();
        assert!(matches!(waited, Waited::NotStarted(_)), "{waited:?}");
        assert!(job.end().unwrap());
        real.assert_over(&ends.1);
        assert!(!ran.exists());
    }
}

#[test]
fn a_start_behind_another_unit_gives_its_place_back() {
    let Some(mut real) = Real::new("systemd itself gives up a start that waits for a unit") else {
        return;
    };
    let blocker = Blocker::start(&real.host);
    let systemd_run = real.host.systemd_run.display();
    let script = format!("exec {systemd_run} --property=After={} \"$@\"", blocker.0);
    real.host.systemd_run = executable(&real.dir, "systemd-run", &script);
    real.host.start_limit = Duration::from_secs(1);
    let ran = real.dir.0.join("ran");
    let (mut job, ends) = real.start(&format!("echo >{}", ran.display()), &[]);
    // Ours and systemd's limit both end after one second, so either may be noticed first.
    match job.wait(soon(), None) {
        Ok(Waited::NotStarted(status)) => assert_eq!(status.code(), Some(1)),
        Err(error) => assert_eq!(
            error.to_string(),
            "systemd did not answer in time, so the start was withdrawn"
        ),
        other => panic!("{other:?}"),
    }
    assert!(
        job.end().unwrap(),
        "the start is over while the unit still blocks"
    );
    real.assert_over(&ends.1);
    assert!(!ran.exists());
}

#[test]
fn a_stop_or_deadline_before_the_go_wins() {
    let Some(real) = Real::new("a command that is no longer wanted never starts") else {
        return;
    };
    let ran = real.dir.0.join("ran");
    let (mut job, ends) = real.start(&format!("echo >{}", ran.display()), &[]);
    let (stop, mut stopper) = io::pipe().unwrap();
    stopper.write_all(b"x").unwrap();
    // As if both came just while the scope was being verified.
    wait_for_line(&job);
    job.check_scope().unwrap();
    assert!(job.line.is_some() && job.job.held.scope.is_some());
    let waited = job.wait(soon(), Some(stop.as_fd())).unwrap();
    assert!(matches!(waited, Waited::Stopped), "{waited:?}");
    let waited = job.wait(Some(Instant::now()), None).unwrap();
    assert!(matches!(waited, Waited::TimedOut), "{waited:?}");
    assert!(job.end().unwrap());
    real.assert_over(&ends.1);
    assert!(!ran.exists());
}

#[test]
fn a_command_outside_its_scope_never_starts() {
    let (fake, folder) = without_scopes();
    let ran = fake.dir.0.join("ran");
    for limits in [
        None,
        Some(("memory.max", "max")),
        Some(("memory.swap.max", "max")),
    ] {
        let mut job = start_touch(&fake, &folder, &ran);
        if let Some((file, value)) = limits {
            let scope = make_scope(&fake, &job);
            fake.write(&scope, file, value);
        }
        let error = job.wait(soon(), None).expect_err("the scope is wrong");
        let wanted = limits.map_or("made no scope", |(file, _)| file);
        assert!(error.to_string().contains(wanted), "{error}");
        assert!(job.end().unwrap());
        assert!(!ran.exists());
    }
}

#[test]
fn nothing_starts_in_a_scope_that_could_not_be_ended() {
    let (fake, folder) = without_scopes();
    let ran = fake.dir.0.join("ran");
    let mut job = start_touch(&fake, &folder, &ran);
    make_scope(&fake, &job);
    let kill = fake.host.scope_dir(job.job.id()).join("cgroup.kill");
    std::fs::remove_file(kill).unwrap();
    let error = job.wait(soon(), None).expect_err("no cgroup.kill");
    assert!(error.to_string().contains("Linux 5.14"), "{error}");
    assert!(job.end().unwrap());
    assert!(!ran.exists());
}

#[test]
fn a_start_that_is_ready_after_its_deadline_gets_no_go() {
    let (mut fake, folder) = without_scopes();
    let ran = fake.dir.0.join("ran");
    fake.host.start_limit = Duration::ZERO;
    for verified in [false, true] {
        let mut job = start_touch(&fake, &folder, &ran);
        make_scope(&fake, &job);
        wait_for_line(&job);
        if verified {
            job.check_scope().unwrap();
        }
        let error = job.wait(soon(), None).expect_err("the deadline is over");
        assert!(error.to_string().contains("did not answer"), "{error}");
        assert!(job.end().unwrap());
        assert!(!ran.exists());
    }
    // The same start in time runs, and values that cannot be read do not change how it ended.
    fake.host.start_limit = PATIENCE;
    let mut job = start_touch(&fake, &folder, &ran);
    let scope = make_scope(&fake, &job);
    fake.write(&scope, "memory.events.local", "oom many\n");
    let Waited::Exited { status, over_limit } = job.wait(soon(), None).unwrap() else {
        panic!("the command did not run");
    };
    assert!(status.success() && over_limit.is_none() && ran.exists());
    assert!(job.end().unwrap());
}

#[test]
fn only_a_hit_of_its_own_limit_and_a_kill_mean_over_the_limit() {
    for (own_hits, kills, wanted) in [
        (Some(0), Some(0), Some(false)),
        (Some(0), Some(3), Some(false)),
        (Some(0), None, Some(false)),
        (Some(2), Some(1), Some(true)),
        (Some(2), Some(0), None),
        (Some(2), None, None),
        (None, Some(1), None),
        (None, None, None),
    ] {
        let found = run::over_limit(own_hits, kills);
        assert_eq!(found, wanted, "{own_hits:?} hits, {kills:?} kills");
    }
}

#[test]
fn a_torn_file_still_names_its_scope() {
    let Some(real) = Real::new("a torn file's scope is found by the file name") else {
        return;
    };
    let said = format!("echo launcher-test:inside; {LONG}");
    let (mut launcher, ends) = real.launcher(StopAt::Never, &said);
    launcher.expect("inside");
    launcher.kill();
    let file = File::options()
        .write(true)
        .open(real.file(&ends.1))
        .unwrap();
    file.set_len(10).unwrap();
    assert!(real.is_populated(&ends.1));
    real.look();
    real.assert_over(&ends.1);
}

#[test]
fn an_oversized_job_ends_alone() {
    let Some(real) = Real::new("a job over its limit ends whole, and no other job does") else {
        return;
    };
    let (mut neighbour, other) = real.start_and_hear(LONG);
    let hungry = "sleep 120 & head -c 300000000 /dev/zero | tail -c 300000000 >/dev/null";
    let (mut big, ends) = real.start(hungry, &[]);
    let waited = big.wait(soon(), None).unwrap();
    let Waited::Exited { status, over_limit } = waited else {
        panic!("{waited:?}");
    };
    eprintln!("over its own limit: {over_limit:?}");
    assert_eq!(status.signal(), Some(9), "{status}");
    assert!(big.end().unwrap());
    real.assert_over(&ends.1);
    assert!(real.is_populated(&other.1));
    assert!(neighbour.end().unwrap());
    real.assert_over(&other.1);
}

#[test]
fn the_command_inherits_no_lock_handle() {
    let Some(mut real) = Real::new("the command does not get the lock") else {
        return;
    };
    let before = real.dir.0.join("before");
    let list = "ls -l /proc/self/fd >";
    let systemd_run = real.host.systemd_run.display();
    let script = format!("{list}{}\nexec {systemd_run} \"$@\"", before.display());
    real.host.systemd_run = executable(&real.dir, "systemd-run", &script);
    let mut held = Vec::new();
    // The second time every number that sh could close is in use.
    for round in 0..2 {
        let listing = real.dir.0.join(format!("inside-{round}"));
        let (mut job, ends) = real.start(&format!("{list}{}", listing.display()), &[]);
        let waited = job.wait(soon(), None).unwrap();
        assert!(
            matches!(waited, Waited::Exited { status, .. } if status.success()),
            "{waited:?}"
        );
        assert!(job.end().unwrap());
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        let name = ends.1.file_name();
        assert!(read(&before).contains(&name), "systemd-run holds the lock");
        let inside = read(&listing);
        assert!(
            inside.contains("inside-") && !inside.contains(&name),
            "{inside}"
        );
        held.extend((0..20).map(|_| File::open("/dev/null").unwrap()));
    }
}

#[test]
fn the_command_keeps_its_callers_variables() {
    let Some(real) = Real::new("systemd's own variable does not reach the command") else {
        return;
    };
    let said = real.dir.0.join("said-variable");
    for (mine, wanted) in [(Some("mine"), "mine go\n"), (None, "none go\n")] {
        let print = format!("echo \"${{INVOCATION_ID-none}} $go\" >{}", said.display());
        let env = [
            (OsString::from("INVOCATION_ID"), mine.map(OsString::from)),
            (OsString::from("go"), Some(OsString::from("go"))),
        ];
        let (mut job, _ends) = real.start(&print, &env);
        let waited = job.wait(soon(), None).unwrap();
        assert!(
            matches!(waited, Waited::Exited { status, .. } if status.success()),
            "{waited:?}"
        );
        assert_eq!(std::fs::read_to_string(&said).unwrap(), wanted);
        assert!(job.end().unwrap());
    }
}

#[test]
fn what_systemd_and_the_shell_rewrite_is_given_back() {
    let Some(real) = Real::new("a shell in between changes no variable of the command") else {
        return;
    };
    let said = real.dir.0.join("said-variables");
    let odd = [
        ("INVOCATION_ID", "-"),
        ("PWD", "/does/not fit"),
        ("OLDPWD", "/is/gone"),
    ];
    for set in [true, false] {
        let env = odd.map(|(name, value)| (name.into(), set.then(|| value.into())));
        // What the command was started with, before its own shell changes anything.
        let print = format!("cat /proc/$$/environ >{}", said.display());
        let (mut job, _ends) = real.start(&print, &env);
        let waited = job.wait(soon(), None).unwrap();
        assert!(
            matches!(waited, Waited::Exited { status, .. } if status.success()),
            "{waited:?}"
        );
        assert!(job.end().unwrap());
        let found = std::fs::read_to_string(&said).unwrap();
        for (name, value) in odd {
            let found = found
                .split('\0')
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
            assert_eq!(found, set.then_some(value), "{name}");
        }
    }
}

#[test]
fn a_process_in_an_inner_group_keeps_the_place() {
    let Some(real) = Real::new("groups inside the scope count and end with it") else {
        return;
    };
    let inner = r#"g=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
mkdir "$g/inner"
sleep 120 & echo $! >"$g/inner/cgroup.procs"; exit 7"#;
    let (mut job, ends) = real.start(inner, &[]);
    let waited = job.wait(soon(), None).unwrap();
    assert!(
        matches!(waited, Waited::Exited { status, .. } if status.code() == Some(7)),
        "{waited:?}"
    );
    let scope = real
        .host
        .scope(&ends.1)
        .unwrap()
        .expect("something still runs in it");
    assert_eq!(scope.read("cgroup.procs").unwrap().as_deref(), Some(""));
    assert!(scope.is_populated().unwrap());
    assert!(real.file(&ends.1).exists());
    let pid = job.child.id();
    assert_eq!(process_state(pid), Some('Z'), "its number is still taken");
    assert!(job.end().unwrap());
    assert_eq!(process_state(pid), None);
    real.assert_over(&ends.1);
}

#[test]
fn a_held_admission_lock_delays_neither_the_go_nor_the_kill() {
    let Some(real) = Real::new("a cancel ends the scope before it waits for any other job") else {
        return;
    };
    let (mut job, ends) = real.start_talking(LONG);
    let admission = File::open(real.dir.0.join("akort-jobs/admission.lock")).unwrap();
    admission.lock().unwrap();
    real.hear(&mut job);
    let cancel = std::thread::spawn(move || job.end().unwrap());
    real.wait_until_empty(&ends.1);
    assert!(real.file(&ends.1).exists(), "the place waits for the lock");
    admission.unlock().unwrap();
    assert!(within("the end", move || cancel.join().unwrap()));
    real.assert_over(&ends.1);
}

#[test]
fn stop_and_time_limit_empty_the_scope() {
    let Some(real) = Real::new("a stopped job and one out of time leave nothing") else {
        return;
    };
    // `start_and_hear` comes back through the stop handle.
    let (mut stopped, first) = real.start_and_hear(LONG);
    let (mut late, second) = real.start_and_hear(LONG);
    let waited = late.wait(Some(Instant::now()), None).unwrap();
    assert!(matches!(waited, Waited::TimedOut), "{waited:?}");
    for (job, ends) in [(&mut stopped, &first), (&mut late, &second)] {
        assert!(real.is_populated(&ends.1));
        assert!(job.end().unwrap());
        real.assert_over(&ends.1);
    }
}

#[test]
fn a_failed_start_keeps_its_number_until_its_place_is_free() {
    let mut fake = FakeHost::new(64 << 30, 40 << 30);
    fake.host.systemd_run = tool("false").unwrap();
    let folder = JobFolder::open(&fake.dir.0).unwrap();
    let fail = || {
        let mut job = start_touch(&fake, &folder, Path::new("never"));
        let waited = job.wait(soon(), None).unwrap();
        assert!(matches!(waited, Waited::NotStarted(_)), "{waited:?}");
        let pid = job.child.id();
        assert_eq!(process_state(pid), Some('Z'));
        (job, pid)
    };
    let (mut job, pid) = fail();
    let scope = fake.scope(job.job.id());
    fake.group(&scope, None, 0, 0, true);
    assert!(!job.end().unwrap(), "a late scope is not empty yet");
    assert_eq!(process_state(pid), Some('Z'));
    fake.group(&scope, None, 0, 0, false);
    assert!(job.end().unwrap());
    assert_eq!(process_state(pid), None);

    let (dropped, pid) = fail();
    drop(dropped);
    folder.look(&fake.host, &Config::default()).unwrap();
    assert_eq!(process_state(pid), Some('Z'), "taken as long as we live");
    let look = folder.look(&fake.host, &Config::default()).unwrap();
    assert!(look.jobs.is_empty());
}

#[test]
fn a_systemd_run_that_gives_up_leaves_nothing() {
    let Some(real) = Real::new("a real systemd-run gives up while systemd works on it") else {
        return;
    };
    let give_up = [(
        OsString::from("SYSTEMD_BUS_TIMEOUT"),
        Some(OsString::from("1us")),
    )];
    let (mut job, ends) = real.start(LONG, &give_up);
    let waited = job.wait(soon(), None).unwrap();
    assert!(matches!(waited, Waited::NotStarted(_)), "{waited:?}");
    let pid = job.child.id();
    assert_eq!(process_state(pid), Some('Z'));
    assert!(job.end().unwrap());
    assert_eq!(process_state(pid), None);
    real.assert_over(&ends.1);
}

#[test]
fn a_systemd_without_a_group_of_its_own_is_refused() {
    let group = |answer: &str| manager_group(answer).map_err(|error| error.missing);
    let good = Ok("/sys/fs/cgroup/user.slice/x.service".into());
    assert_eq!(group("/user.slice/x.service\n"), good);
    for none in ["/\n", "\n", ""] {
        assert_eq!(group(none), Err("systemd user session"));
    }
}
