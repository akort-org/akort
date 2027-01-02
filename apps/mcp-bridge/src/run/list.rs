//! `akort-run --list`.

use std::io::{ErrorKind, Write as _};
use std::path::Path;
use std::time::Duration;

use akort_jobs::config::{Config, gb};
use akort_jobs::folder::{Look, now};
use akort_jobs::job::{Gpu, Job, State};
use akort_jobs::rule::{Verdict, Why};

use super::launch::{at, open_jobs};
use super::say::{nth, time};

/// How long ago, for a moment in milliseconds since boot.
fn since(moment: u64) -> String {
    time(Duration::from_millis(now().saturating_sub(moment)))
}

pub(super) fn waiting(why: &Why, place: usize, queued_at: u64) -> String {
    format!("{why}; {} in line, {}", nth(place + 1), since(queued_at))
}

/// Like any look it first ends what dead launchers left.
pub(super) fn show() -> Result<(), String> {
    let (config, host, folder) = open_jobs()?;
    let mut look = folder.look(&host, &config).map_err(at("the queue"))?;
    let mut lines = settings(&config);
    lines.extend(look.jobs.is_empty().then(|| "no jobs".to_owned()));
    let place = |job: &Job| look.turns.iter().position(|turn| turn.id == job.id);
    look.jobs
        .sort_by_key(|job| (!job.is_active(), place(job).unwrap_or(usize::MAX)));
    lines.extend(look.jobs.iter().map(|job| line(job, &look)));
    print(&(lines.join("\n") + "\n"))
}

fn settings(config: &Config) -> Vec<String> {
    [
        ("mem", format!("{} GB", gb(config.mem))),
        ("max_mem", format!("{} GB", gb(config.max_mem))),
        ("pipe_wait", time(config.pipe_wait)),
    ]
    .map(|(key, value)| {
        let set = config.from_file.contains(&key);
        let origin = if set { "jobs.conf" } else { "default" };
        format!("{key} = {value} ({origin})")
    })
    .to_vec()
}

fn line(job: &Job, look: &Look) -> String {
    let Some(record) = &job.record else {
        return format!(
            "{}: its file is torn, so it counts as the largest job",
            job.id
        );
    };
    let queued = since(record.queued_at);
    let state = match record.state {
        State::Started => format!("running, queued {queued} ago"),
        State::Ending => format!("ending, queued {queued} ago"),
        State::Kept { until } => {
            let left = time(Duration::from_millis(until.saturating_sub(now())));
            format!("not run, its place is kept for {left}")
        }
        State::Waiting => {
            let own = look.turns.iter().position(|turn| turn.id == job.id);
            match own.map(|own| (own, &look.turns[own].verdict)) {
                Some((own, Verdict::Wait(why))) => waiting(why, own, record.queued_at),
                Some((_, Verdict::Never { .. })) => "too large for this computer".to_owned(),
                Some((_, Verdict::Start)) | None => "about to start".to_owned(),
            }
        }
    };
    let card = match record.gpu {
        Gpu::None => "",
        Gpu::Shared => " · card, shared",
        Gpu::Alone => " · card",
    };
    let project = Path::new(&record.project).file_name().unwrap_or_default();
    let (label, project) = (&record.label, project.to_string_lossy());
    format!(
        "{label} · {project} · {} GB{card} · {state}",
        gb(record.mem)
    )
}

pub(super) fn print(text: &str) -> Result<(), String> {
    match std::io::stdout().write_all(text.as_bytes()) {
        // The reader, such as `head`, has seen enough.
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
        written => written.map_err(at("stdout")),
    }
}
