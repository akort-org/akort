//! From the command line to the exit code.

use std::ffi::OsString;
use std::io;
use std::mem::discriminant;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use akort_host_fs::worktree::{GitCheckoutKind, inspect_git_checkout};
use akort_jobs::config::{Config, gb};
use akort_jobs::folder::{JobFolder, KEEP_FOR, QueuedJob, Request};
use akort_jobs::job::{Gpu, command_hash};
use akort_jobs::rule::Verdict;
use akort_jobs::scope::{Host, Waited};
use rustix::fs::{FileType, fstat};
use tracing_subscriber::filter::LevelFilter;

use super::args::{self, Asked, Wanted};
use super::list;
use super::say::{AT_ONCE, AT_THE_END, Line, News, say, say_within, time};
use super::signals::{ENDING, Stop};

const NOT_RUN: u8 = 75;
const TIMED_OUT: u8 = 124;
const FAILED: u8 = 125;
/// Between two looks, since free memory sends no event.
const LOOK_EVERY: Duration = Duration::from_secs(2);
const GPU_LIMIT: Duration = Duration::from_secs(5 * 60);
/// The Vulkan loader then takes only the software driver, whatever drivers the caller names; CUDA finds no device.
const HIDE_CARD: [(&str, &str); 2] = [
    ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
    ("CUDA_VISIBLE_DEVICES", "-1"),
];

const HIDDEN: &str = "; the graphics card is hidden from Vulkan and CUDA, --gpu asks for it";
const WAITING: &str = "NOT RUN, ended while waiting";

pub(crate) fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_max_level(LevelFilter::WARN)
        .with_writer(|| Line(AT_ONCE))
        .with_ansi(false)
        .with_target(false)
        .without_time()
        .init();
    let line: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Over(code, why) = answer(&line).unwrap_or_else(|over| over);
    if !why.is_empty() {
        say_within(AT_THE_END, &why);
    }
    ExitCode::from(code)
}

/// The exit code and what there is to say about it.
struct Over(u8, String);

impl From<String> for Over {
    fn from(error: String) -> Self {
        Self(FAILED, error)
    }
}

/// Puts what failed before the error.
pub(super) fn at<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> String {
    move |error| format!("{what}: {error}")
}

fn answer(line: &[OsString]) -> Result<Over, Over> {
    let asked = args::parse(line)?;
    let is_job = matches!(asked, Asked::Run(_));
    let stop = Stop::new(if is_job { &ENDING } else { &[] }).map_err(at("signals"))?;
    match asked {
        Asked::Help => list::print(args::USAGE)?,
        Asked::List => list::show()?,
        Asked::Run(wanted) => return run(&wanted, line, &stop),
    }
    Ok(Over(0, String::new()))
}

pub(super) type Jobs = (Config, Host, JobFolder);

pub(super) fn open_jobs() -> Result<Jobs, String> {
    let config = Config::load(&Config::default_path()?)?;
    let host = Host::probe().map_err(at("NOT RUN, missing here"))?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| Path::new(dir).is_absolute())
        .ok_or("NOT RUN, missing here: XDG_RUNTIME_DIR, the folder of the login session")?;
    let folder = JobFolder::open(Path::new(&runtime)).map_err(at("job folder"))?;
    Ok((config, host, folder))
}

fn run(wanted: &Wanted, line: &[OsString], stop: &Stop) -> Result<Over, Over> {
    let jobs = open_jobs()?;
    let (config, host, folder) = &jobs;
    let here = std::env::current_dir().map_err(at("current folder"))?;
    let parts = [here.as_os_str()].into_iter();
    let request = Request {
        project: project(&here),
        label: wanted.label(),
        mem: config.memory_for(wanted.mem)?,
        gpu: wanted.gpu,
        command: command_hash(parts.chain(line.iter().map(OsString::as_os_str))),
    };
    let (label, size) = (request.label.clone(), gb(request.mem));
    let job = folder.queue(request).map_err(at("job folder"))?;
    let scope = job.id().scope_name();
    let job = wait_for_place(job, &jobs, stop)?;

    let is_gpu = wanted.gpu != Gpu::None;
    let limit = wanted.timeout.or(is_gpu.then_some(GPU_LIMIT));
    let most = limit.map_or_else(String::new, |limit| format!(" and {}", time(limit)));
    let hide = HIDE_CARD.map(|(name, value)| (name.into(), Some(value.into())));
    let (env, card) = match is_gpu {
        true => (&[][..], ""),
        false => (&hide[..], HIDDEN),
    };
    say(&format!("running {label}, at most {size} GB{most}{card}"));
    not_stopped(stop, Duration::ZERO, WAITING)?;
    let until = limit.map(|limit| Instant::now() + limit);
    let mut job = job
        .start(host, &wanted.program, &wanted.args, env)
        .map_err(at("systemd-run"))?;
    let waited = job.wait(until, Some(stop.handle()));
    let over = outcome(waited, &size, stop);
    // Before the outcome is said, since nobody may be reading. Only this or a later look frees the place.
    let mut news = News(None);
    while !job.end().map_err(at(&format!("{scope} is not ended")))? {
        news.tell((), || format!("waiting until all of {scope} has ended"));
    }
    over
}

fn outcome(waited: io::Result<Waited>, size: &str, stop: &Stop) -> Result<Over, Over> {
    let (status, over_limit) = match waited.map_err(at("the command is ended"))? {
        Waited::Exited { status, over_limit } => (status, over_limit),
        Waited::NotStarted(status) => Err(format!("NOT RUN: no scope made, {status}"))?,
        Waited::TimedOut => Err(Over(TIMED_OUT, "ended, its time limit is over".to_owned()))?,
        Waited::Stopped => {
            not_stopped(stop, Duration::ZERO, "ended")?;
            Err("stopped without a signal".to_owned())?
        }
    };
    let signal = status.signal().unwrap_or_default();
    let code = u8::try_from(status.code().unwrap_or(128 + signal)).map_err(at("exit code"))?;
    let cause = match over_limit {
        Some(true) => "was the cause; --mem changes it",
        Some(false) => "was not the cause",
        None => "may be the cause, that is not known",
    };
    let why = match (signal, code) {
        (9, _) => format!("killed by signal 9; its own memory limit of {size} GB {cause}"),
        (0, NOT_RUN | TIMED_OUT | FAILED) => format!("it ran; {code} is the command's own code"),
        _ => String::new(),
    };
    Ok(Over(code, why))
}

/// An error once a signal came, waiting for one at most this long.
fn not_stopped(stop: &Stop, limit: Duration, what: &str) -> Result<(), Over> {
    match stop.within(limit).map_err(at("signals"))? {
        Some((number, name)) => Err(Over(128 + number, format!("{what} by {name}"))),
        None => Ok(()),
    }
}

/// A job that is dropped here leaves the queue by itself.
fn wait_for_place(mut job: QueuedJob, jobs: &Jobs, stop: &Stop) -> Result<QueuedJob, Over> {
    let (config, host, _) = jobs;
    let stdout = fstat(io::stdout()).map_err(at("stdout"))?;
    let nobody_hears = FileType::from_raw_mode(stdout.st_mode) == FileType::Fifo;
    let gives_up = nobody_hears.then(|| Instant::now() + config.pipe_wait);
    let mut news = News(None);
    loop {
        let look = job.try_start(host, config).map_err(at("the queue"))?;
        let own = look.turns.iter().position(|turn| turn.id == *job.id());
        let own = own.ok_or_else(|| "the job is not in its own queue".to_owned())?;
        match &look.turns[own].verdict {
            Verdict::Start => return Ok(job),
            Verdict::Never { needs, total } => Err(format!(
                "NOT RUN: with the reserve it needs {} GB, and this computer has {} GB",
                gb(*needs),
                gb(*total)
            ))?,
            Verdict::Wait(why) => news.tell((discriminant(why), own), || {
                list::waiting(why, own, job.record().queued_at)
            }),
        }
        let left = gives_up.map(|until| until.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            not_stopped(stop, Duration::ZERO, WAITING)?;
            job.keep().map_err(at("its place is not kept"))?;
            let waited = time(config.pipe_wait);
            let kept = time(Duration::from_millis(KEEP_FOR));
            let why = format!(
                "NOT RUN: no place after {waited}. Run the same command again within {kept} to keep its place"
            );
            return Err(Over(NOT_RUN, why));
        }
        let pause = left.map_or(LOOK_EVERY, |left| left.min(LOOK_EVERY));
        not_stopped(stop, pause, WAITING)?;
    }
}

/// All worktrees of a repository are one project: its main folder, or without a repository the current one.
fn project(here: &Path) -> String {
    let why = match inspect_git_checkout(here) {
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: Some(main),
        }) => return main,
        Ok(GitCheckoutKind::None | GitCheckoutKind::Standalone) => None,
        Ok(_) => Some("its main folder was not found".to_owned()),
        Err(error) => Some(format!("its repository cannot be read: {error:?}")),
    };
    let root = here.ancestors().find(|dir| dir.join(".git").exists());
    let root = root.unwrap_or(here).to_string_lossy().into_owned();
    if let Some(why) = why {
        say(&format!("{root} counts as a project of its own, {why}"));
    }
    root
}
