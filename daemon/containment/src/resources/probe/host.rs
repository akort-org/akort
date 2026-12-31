//! The probe's steps on Linux.

use std::fmt::Display;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use uuid::Uuid;

use super::super::launch::{LaunchPrefix, Placement};
use super::super::slices::systemd::{is_populated, read_file, write_file};
use super::super::slices::{Names, SliceFs, SystemdSlices, parse_event};
use super::super::{Support, Unavailable};
use super::{CGROUP_ROOT, Tools, check_systemd_version, is_script_safe, parse_ram, pool_bytes};
use crate::exec_path::is_executable_file;

/// Together 5 s; the second part is kept for removing what the first one made.
const STEPS_LIMIT: Duration = Duration::from_millis(3500);
const CLEANUP_LIMIT: Duration = Duration::from_millis(1500);
const STEP: Duration = Duration::from_millis(2);
const TOOL_DIRS: [&str; 3] = ["/usr/bin", "/bin", "/run/current-system/sw/bin"];
const TEST_MAX: u64 = 1 << 30;
const TEST_HIGH: u64 = TEST_MAX - (64 << 20);
/// `systemd-run` or a shell on the way would change these.
const ARGUMENTS: [&str; 5] = ["$$", "${X}", "$@", "%h", "two  words"];
/// Prints what arrived, joins the group named on stdin, and stays until it is ended, 10 s at most.
const PROGRAM: &str = r#"printf '%s\n' "$@" "${XDG_RUNTIME_DIR-none}"
read -r job && echo 0 >"$job/cgroup.procs" && echo joined || exit 95
exec "$0" 10"#;

fn at<E: Display>(step: &'static str) -> impl Fn(E) -> Unavailable {
    move |error| Unavailable {
        step,
        detail: error.to_string(),
    }
}

pub(super) fn run(state_dir: &Path) -> Result<Support, Unavailable> {
    let started = Instant::now();
    let steps_end = started + STEPS_LIMIT;
    std::fs::read_to_string(Path::new(CGROUP_ROOT).join("cgroup.controllers"))
        .map_err(|error| at("cgroup_v2")(format!("{CGROUP_ROOT} is not cgroup v2: {error}")))?;
    let tools = Arc::new(Tools::find()?);
    let version = output_within(
        Command::new(&tools.systemd_run)
            .env_clear()
            .arg("--version"),
        left(steps_end),
    )
    .map_err(at("systemd_version"))?;
    check_systemd_version(&version).map_err(at("systemd_version"))?;
    let meminfo = std::fs::read_to_string("/proc/meminfo").map_err(at("memory"))?;
    let ram =
        parse_ram(&meminfo).ok_or_else(|| at("memory")("no MemTotal line in /proc/meminfo"))?;
    let state_dir = std::fs::canonicalize(state_dir).map_err(at("state_dir"))?;
    let names = Names::new(&state_dir);
    let manager = tools
        .manager_group(left(steps_end))
        .map_err(at("user_manager"))?;
    exercise(&tools, &names.for_probe(Uuid::new_v4()), &manager, started)?;
    Ok(Support {
        slices: Arc::new(SystemdSlices::new(tools.clone(), names.clone(), &manager)),
        tools,
        names,
        pool_bytes: pool_bytes(ram),
    })
}

/// Steps 2 to 4 in the slices of `names`, all of which are removed again.
pub(super) fn exercise(
    tools: &Arc<Tools>,
    names: &Names,
    manager: &Path,
    started: Instant,
) -> Result<(), Unavailable> {
    let slices = |until| SystemdSlices::new(tools.clone(), names.clone(), manager).until(until);
    let steps_end = started + STEPS_LIMIT;
    let placement = Placement {
        slice: names.own("probe"),
        unit: names.session("probe", Uuid::new_v4()),
    };
    let tested = try_steps(tools, &slices(steps_end), &placement, steps_end);
    let cleaned = clean_up(&slices(steps_end + CLEANUP_LIMIT), &placement).map_err(at("cleanup"));
    if let (Err(_), Err(cleanup)) = (&tested, &cleaned) {
        tracing::warn!(
            code = "resource_probe_cleanup_failed",
            detail = %cleanup.detail,
            slice = %names.root(),
            "the failed memory limit probe left something behind"
        );
    }
    tested.and(cleaned)
}

fn try_steps(
    tools: &Tools,
    slices: &SystemdSlices,
    placement: &Placement,
    deadline: Instant,
) -> Result<(), Unavailable> {
    slices
        .set(&placement.slice, Some(TEST_MAX), Some(TEST_HIGH))
        .and_then(|()| slices.set(&placement.slice, None, None))
        .map_err(at("limits"))?;
    let mut launched = Launched::start(tools, placement).map_err(at("scope"))?;
    let scope = launched
        .check_scope(slices, placement, deadline)
        .map_err(|error| at("scope")(launched.explain(&error)))?;
    launched
        .check_job_group(&scope, deadline)
        .map_err(|error| at("job_group")(launched.explain(&error)))
}

fn clean_up(slices: &SystemdSlices, placement: &Placement) -> io::Result<()> {
    let ended = slices.end_scope(&placement.unit, CLEANUP_LIMIT / 3);
    slices.discard(&[&placement.slice])?;
    if !ended? {
        return Err(io::Error::other(format!(
            "{} did not end by cgroup.kill",
            placement.unit
        )));
    }
    Ok(())
}

/// The test program, started through the real launcher prefix. Dropping it kills it.
struct Launched {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Launched {
    fn start(tools: &Tools, placement: &Placement) -> io::Result<Self> {
        let prefix = LaunchPrefix::new(tools, placement);
        let mut child = Command::new(&prefix.argv[0])
            .args(&prefix.argv[1..])
            .arg(&tools.sh)
            .args(["-c", PROGRAM])
            .arg(&tools.sleep)
            .args(ARGUMENTS)
            .env_clear()
            .envs(prefix.env)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("the test program has no pipes"));
        };
        let (send, lines) = channel();
        std::thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }

    fn line(&self, deadline: Instant) -> io::Result<String> {
        self.lines
            .recv_timeout(left(deadline))
            .map_err(|error| io::Error::other(format!("no answer from the test program: {error}")))
    }

    /// The error with what the launcher said on stderr. Ends the program first, so the read cannot hang.
    fn explain(&mut self, error: &io::Error) -> String {
        self.end();
        let mut said = String::new();
        if let (Ok(Some(_)), Some(stderr)) = (self.child.try_wait(), &mut self.child.stderr)
            && let Err(unread) = stderr.take(2048).read_to_string(&mut said)
        {
            said = format!("stderr unreadable: {unread}");
        }
        match said.trim() {
            "" => error.to_string(),
            said => format!("{error}: {said}"),
        }
    }

    /// The tracked pid must be the program itself, in `main` below an otherwise empty scope.
    fn check_scope(
        &self,
        slices: &SystemdSlices,
        placement: &Placement,
        deadline: Instant,
    ) -> io::Result<PathBuf> {
        for sent in ARGUMENTS {
            let got = self.line(deadline)?;
            if got != sent {
                return Err(io::Error::other(format!(
                    "argument {sent:?} arrived as {got:?}"
                )));
            }
        }
        if self.line(deadline)? != "none" {
            return Err(io::Error::other("XDG_RUNTIME_DIR reached the program"));
        }
        let scope = slices
            .find_scope(&placement.unit)?
            .ok_or_else(|| io::Error::other(format!("{} does not exist", placement.unit)))?;
        self.check_group(&scope.join("main"))?;
        let read = |file| read_file(&scope, file).map(Option::unwrap_or_default);
        if !read("cgroup.procs")?.trim().is_empty() {
            return Err(io::Error::other("the scope root still holds processes"));
        }
        if !read("cgroup.subtree_control")?
            .split_whitespace()
            .any(|controller| controller == "memory")
        {
            return Err(io::Error::other(
                "the scope has no memory controller for its groups",
            ));
        }
        Ok(scope)
    }

    fn check_group(&self, group: &Path) -> io::Result<()> {
        let pid = self.child.id();
        let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        let own = text.lines().find_map(|line| line.strip_prefix("0::"));
        let wanted = group.strip_prefix(CGROUP_ROOT).ok();
        if own.map(|own| Path::new(own.trim_start_matches('/'))) != wanted {
            return Err(io::Error::other(format!(
                "process {pid} is in {own:?} instead of {}",
                group.display()
            )));
        }
        Ok(())
    }

    fn check_job_group(&mut self, scope: &Path, deadline: Instant) -> io::Result<()> {
        let job = scope.join(format!("job-{}", Uuid::new_v4().simple()));
        std::fs::create_dir(&job)?;
        writeln!(self.stdin, "{}", job.display())?;
        if self.line(deadline)? != "joined" {
            return Err(io::Error::other("the test program did not join the group"));
        }
        self.check_group(&job)?;
        for (value, frozen) in [("1", 1), ("0", 0)] {
            write_file(&job, "cgroup.freeze", value)?;
            wait_until(deadline, &format!("frozen {frozen}"), || {
                let events = read_file(&job, "cgroup.events")?
                    .ok_or_else(|| io::Error::other("the group vanished"))?;
                Ok(parse_event(&events, "frozen")? == frozen)
            })?;
        }
        write_file(&job, "cgroup.kill", "1")?;
        wait_until(deadline, "populated 0", || Ok(!is_populated(&job)?))?;
        match std::fs::remove_dir(&job) {
            // systemd removes the whole scope as soon as it is empty.
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    fn end(&mut self) {
        let killed = self.child.kill();
        let deadline = Instant::now() + CLEANUP_LIMIT / 5;
        let reaped = wait_until(deadline, "exit", || Ok(self.child.try_wait()?.is_some()));
        if let Err(error) = killed.and(reaped) {
            tracing::warn!(
                code = "resource_probe_program_alive",
                pid = self.child.id(),
                %error,
                "the memory limit probe could not end its test program; it ends by itself within 10 s"
            );
        }
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        self.end();
    }
}

fn left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn wait_until(
    deadline: Instant,
    what: &str,
    mut done: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    while !done()? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no {what} in time"),
            ));
        }
        std::thread::sleep(STEP);
    }
    Ok(())
}

/// Standard output of a command that must succeed in time. For short outputs: the pipe is read after the exit.
fn output_within(command: &mut Command, limit: Duration) -> io::Result<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let waited = wait_until(Instant::now() + limit, "exit", || {
        Ok(child.try_wait()?.is_some())
    });
    if let Err(error) = waited {
        child.kill()?;
        child.wait()?;
        return Err(io::Error::new(
            error.kind(),
            format!("{command:?}: {error}"),
        ));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{command:?} ended with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

impl Tools {
    fn find() -> Result<Self, Unavailable> {
        let search = std::env::var_os("PATH").unwrap_or_default();
        let dirs: Vec<PathBuf> = TOOL_DIRS
            .iter()
            .map(PathBuf::from)
            .chain(std::env::split_paths(&search))
            .collect();
        let tool = |name: &str| find_tool(&dirs, name).map_err(at("tools"));
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .ok_or_else(|| at("user_manager")("XDG_RUNTIME_DIR is not set"))?;
        Ok(Self {
            systemd_run: tool("systemd-run")?,
            systemctl: tool("systemctl")?,
            sh: tool("sh")?,
            sed: tool("sed")?,
            grep: tool("grep")?,
            mkdir: tool("mkdir")?,
            cat: tool("cat")?,
            sleep: tool("sleep")?,
            runtime_dir,
        })
    }

    /// `systemctl --user` with nothing of akortd's environment but the runtime folder.
    pub(in super::super) fn systemctl(&self, args: &[&str], limit: Duration) -> io::Result<String> {
        output_within(
            Command::new(&self.systemctl)
                .env_clear()
                .env("XDG_RUNTIME_DIR", &self.runtime_dir)
                .args(["--user", "--no-pager", "--no-ask-password", "--quiet"])
                .args(args),
            limit,
        )
    }

    /// The user manager's group; its slices are the folders right below.
    pub(super) fn manager_group(&self, limit: Duration) -> io::Result<PathBuf> {
        let group = self.systemctl(&["show", "--property=ControlGroup", "--value"], limit)?;
        let group = PathBuf::from(group.trim());
        if !group.is_absolute() || group == Path::new("/") {
            return Err(io::Error::other(format!(
                "the user manager has no group of its own: {group:?}"
            )));
        }
        Ok(group)
    }
}

pub(super) fn find_tool(dirs: &[PathBuf], name: &str) -> Result<PathBuf, String> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|path| is_script_safe(path) && is_executable_file(path).is_ok())
        .ok_or_else(|| format!("{name} was not found"))
}
