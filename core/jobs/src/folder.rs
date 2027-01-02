//! `$XDG_RUNTIME_DIR/akort-jobs`: a file per job. A free lock means a dead launcher and no scope to come.

use std::fs::{DirBuilder, File, TryLockError};
use std::io::{self, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::Path;
use std::sync::Arc;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, openat, unlinkat};
use rustix::time::{ClockId, clock_gettime};

use crate::cgroup::{self, Group};
use crate::config::Config;
use crate::job::{Gpu, Job, JobId, Record, State};
use crate::memory;
use crate::rule::{Turn, Verdict, Why, decide};
use crate::scope::Host;

#[cfg(test)]
mod tests;

const ADMISSION: &str = "admission.lock";
/// How long the place of a job that gave up is kept, in milliseconds.
pub const KEEP_FOR: u64 = 15 * 60_000;

/// Milliseconds since boot, sleep included; setting the clock does not change it.
pub fn now() -> u64 {
    let time = clock_gettime(ClockId::Boottime);
    let (seconds, nanos) = (time.tv_sec.unsigned_abs(), time.tv_nsec.unsigned_abs());
    seconds * 1000 + nanos / 1_000_000
}

/// What a new job asks for.
#[derive(Debug, Clone)]
pub struct Request {
    pub project: String,
    pub label: String,
    pub mem: u64,
    pub gpu: Gpu,
    /// From [`crate::job::command_hash`].
    pub command: String,
}

/// All jobs after one pass, and the waiting ones in their order.
#[derive(Debug, Clone)]
pub struct Look {
    pub jobs: Vec<Job>,
    pub turns: Vec<Turn>,
}

#[derive(Debug, Clone)]
pub struct JobFolder(Arc<OwnedFd>);

/// Held for one pass or one change, never while a scope is ending.
struct Admission(File);

impl Drop for Admission {
    fn drop(&mut self) {
        unlock(&self.0);
    }
}

/// Unlocks at once: a process that another thread is just starting still holds a copy of the handle.
fn unlock(file: &File) {
    if let Err(error) = file.unlock() {
        tracing::warn!(
            code = "job_unlock_failed",
            %error,
            "a job lock stays until every copy of its handle is closed"
        );
    }
}

impl JobFolder {
    /// Makes the folder if needed. Refuses one that others own or may write to.
    pub fn open(runtime_dir: &Path) -> io::Result<Self> {
        let path = runtime_dir.join("akort-jobs");
        match DirBuilder::new().mode(0o700).create(&path) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let dir = cgroup::open_dir(&path)?;
        let found = fstat(&dir)?;
        if found.st_uid != rustix::process::geteuid().as_raw() || found.st_mode & 0o022 != 0 {
            let detail = format!("others own {} or may write to it", path.display());
            return Err(io::Error::new(ErrorKind::PermissionDenied, detail));
        }
        Ok(Self(Arc::new(dir)))
    }

    fn file(&self, name: &str, create: OFlags) -> io::Result<File> {
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | create;
        let opened = openat(&*self.0, name, flags, Mode::RUSR | Mode::WUSR)?;
        Ok(opened.into())
    }

    fn remove(&self, id: &JobId) -> io::Result<()> {
        Ok(unlinkat(&*self.0, id.file_name(), AtFlags::empty())?)
    }

    fn admission(&self) -> io::Result<Admission> {
        let file = self.file(ADMISSION, OFlags::CREATE)?;
        file.lock()?;
        Ok(Admission(file))
    }

    /// Queues a job. The same command takes its kept place over, with the time it first queued.
    pub fn queue(&self, request: Request) -> io::Result<QueuedJob> {
        self.queue_at(request, now())
    }

    fn queue_at(&self, request: Request, now: u64) -> io::Result<QueuedJob> {
        let mut record = Record {
            state: State::Waiting,
            project: request.project,
            label: request.label,
            mem: request.mem,
            gpu: request.gpu,
            command: request.command,
            queued_at: now,
            short_of_memory: false,
        };
        let _admission = self.admission()?;
        let (id, file) = match self.kept_place(&record.command, now)? {
            Some((id, kept, file)) => {
                record.queued_at = kept.queued_at;
                record.short_of_memory = kept.short_of_memory;
                (id, file)
            }
            None => {
                let id = JobId::new();
                let file = self.file(&id.file_name(), OFlags::CREATE | OFlags::EXCL)?;
                file.try_lock()?;
                (id, file)
            }
        };
        let held = Held {
            folder: self.clone(),
            file,
            id,
            scope: None,
        };
        held.write(&record)?;
        Ok(QueuedJob { held, record })
    }

    /// The oldest kept place of this command, locked for us. The caller holds the admission lock.
    fn kept_place(&self, command: &str, now: u64) -> io::Result<Option<(JobId, Record, File)>> {
        let mut found: Option<(JobId, Record, File)> = None;
        for id in self.ids()? {
            let (file, text) = self.read(&id)?;
            let Ok(record) = serde_json::from_slice::<Record>(&text) else {
                continue;
            };
            let kept = matches!(record.state, State::Kept { until } if until > now);
            let is_older = found
                .as_ref()
                .is_none_or(|(_, other, _)| record.queued_at < other.queued_at);
            if kept && record.command == command && is_older {
                found = Some((id, record, file));
            }
        }
        if let Some((_, _, file)) = &found {
            file.try_lock()?;
        }
        Ok(found)
    }

    /// Anything but a regular file with a job's name is reported and never touched.
    fn ids(&self) -> io::Result<Vec<JobId>> {
        let mut ids = Vec::new();
        for entry in Dir::read_from(&*self.0)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy();
            if [".", "..", ADMISSION].contains(&&*name) {
                continue;
            }
            match JobId::from_file_name(&name) {
                Some(id) if entry.file_type() == FileType::RegularFile => ids.push(id),
                _ => tracing::warn!(
                    code = "job_file_unknown",
                    name = &*name,
                    "an entry in the job folder is not a job"
                ),
            }
        }
        Ok(ids)
    }

    fn read(&self, id: &JobId) -> io::Result<(File, Vec<u8>)> {
        let mut file = self.file(&id.file_name(), OFlags::empty())?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        Ok((file, text))
    }

    /// One pass without a job of our own: ends what dead launchers left and shows the rest.
    pub fn look(&self, host: &Host, config: &Config) -> io::Result<Look> {
        self.pass(host, config, None, now())
    }

    fn pass(
        &self,
        host: &Host,
        config: &Config,
        own: Option<&mut QueuedJob>,
        now: u64,
    ) -> io::Result<Look> {
        let mut dead = Vec::new();
        let look = self.admit(host, config, own, now, &mut dead);
        for (mut held, mut record) in dead {
            let scope = held.id.scope_name();
            match held.finish(host, record.as_mut()) {
                Ok(true) => {}
                Ok(false) => tracing::warn!(
                    code = "job_scope_still_busy",
                    scope,
                    "a dead launcher's job does not end; it keeps its place until the next pass"
                ),
                Err(error) => tracing::warn!(
                    code = "job_scope_end_failed",
                    scope,
                    %error,
                    "a dead launcher's job could not be ended; the next pass tries again"
                ),
            }
        }
        look
    }

    /// The part of a pass under the admission lock. Jobs of dead launchers that may have a scope go to `dead`, locked.
    fn admit(
        &self,
        host: &Host,
        config: &Config,
        own: Option<&mut QueuedJob>,
        now: u64,
        dead: &mut Vec<(Held, Option<Record>)>,
    ) -> io::Result<Look> {
        let _admission = self.admission()?;
        let mut jobs: Vec<Job> = own.iter().map(|own| own.job()).collect();
        for id in self.ids()? {
            if own.as_ref().is_some_and(|own| own.held.id == id) {
                continue;
            }
            jobs.extend(self.examine(id, now, dead)?);
        }
        let turns = decide(&jobs, &memory::read(host, &jobs, config.max_mem)?, now);
        if let Some(own) = own
            && let Some(turn) = turns.iter().find(|turn| turn.id == own.held.id)
        {
            own.apply(&turn.verdict)?;
            jobs[0] = own.job();
        }
        Ok(Look { jobs, turns })
    }

    /// `None`: the file is gone now, because nothing can belong to it any more.
    fn examine(
        &self,
        id: JobId,
        now: u64,
        dead: &mut Vec<(Held, Option<Record>)>,
    ) -> io::Result<Option<Job>> {
        let (file, text) = self.read(&id)?;
        let mut record = match serde_json::from_slice::<Record>(&text) {
            Ok(record) => Some(record),
            Err(error) => {
                tracing::warn!(
                    code = "job_file_unreadable",
                    job = %id,
                    %error,
                    "a job file is torn; it counts as the largest job until its scope is empty"
                );
                None
            }
        };
        let state = record.as_ref().map(|record| record.state);
        let alive = match state {
            Some(State::Kept { until }) => until > now,
            _ => match file.try_lock() {
                Err(TryLockError::WouldBlock) => true,
                Err(TryLockError::Error(error)) => return Err(error),
                Ok(()) => false,
            },
        };
        if !alive {
            if matches!(state, Some(State::Waiting | State::Kept { .. })) {
                self.remove(&id)?;
                return Ok(None);
            }
            let held = Held {
                folder: self.clone(),
                file,
                id: id.clone(),
                scope: None,
            };
            dead.push((held, record.clone()));
            if let Some(record) = &mut record {
                record.state = State::Ending;
            }
        }
        Ok(Some(Job { id, record }))
    }
}

/// A job's locked file, and with it the right to end the scope of that name.
#[derive(Debug)]
pub(crate) struct Held {
    folder: JobFolder,
    /// Never unlocked by hand once a start was tried: the start shares this lock.
    pub(crate) file: File,
    id: JobId,
    /// Open from the moment it is known, so that the end cannot meet another one.
    pub(crate) scope: Option<Group>,
}

impl Held {
    /// In place, since a rename would lose the lock. The caller holds the admission lock.
    fn write(&self, record: &Record) -> io::Result<()> {
        let mut text = serde_json::to_vec(record).map_err(io::Error::other)?;
        text.push(b'\n');
        self.file.write_all_at(&text, 0)?;
        self.file.set_len(text.len() as u64)
    }

    /// The one way to free a place: only an empty scope deletes the file. No start may be under way any more.
    fn finish(&mut self, host: &Host, record: Option<&mut Record>) -> io::Result<bool> {
        if self.scope.is_none() {
            self.scope = host.scope(&self.id)?;
        }
        // First of all, so that nobody who holds the admission lock can keep the job alive.
        let empty = match &self.scope {
            Some(scope) => scope.end(host.end_limit)?,
            None => true,
        };
        let _admission = self.folder.admission()?;
        if empty {
            self.folder.remove(&self.id)?;
        } else if let Some(record) = record {
            record.state = State::Ending;
            self.write(record)?;
        }
        Ok(empty)
    }
}

/// A job of this process. Dropping it is like dying: the next pass cleans up after it.
#[derive(Debug)]
pub struct QueuedJob {
    pub(crate) held: Held,
    record: Record,
}

impl QueuedJob {
    pub fn id(&self) -> &JobId {
        &self.held.id
    }

    pub fn record(&self) -> &Record {
        &self.record
    }

    fn job(&self) -> Job {
        Job {
            id: self.held.id.clone(),
            record: Some(self.record.clone()),
        }
    }

    fn apply(&mut self, verdict: &Verdict) -> io::Result<()> {
        match verdict {
            Verdict::Start => self.record.state = State::Started,
            Verdict::Wait(Why::Memory { .. }) if !self.record.short_of_memory => {
                self.record.short_of_memory = true;
            }
            _ => return Ok(()),
        }
        self.held.write(&self.record)
    }

    /// One pass. After [`Verdict::Start`] the place and the memory are taken, and [`Self::start`] must follow.
    pub fn try_start(&mut self, host: &Host, config: &Config) -> io::Result<Look> {
        self.try_start_at(host, config, now())
    }

    fn try_start_at(&mut self, host: &Host, config: &Config, now: u64) -> io::Result<Look> {
        self.expect(State::Waiting)?;
        let folder = self.held.folder.clone();
        folder.pass(host, config, Some(self), now)
    }

    pub(crate) fn expect(&self, state: State) -> io::Result<()> {
        if self.record.state == state {
            return Ok(());
        }
        let detail = format!(
            "job {} is {:?}, not {state:?}",
            self.id(),
            self.record.state
        );
        Err(io::Error::new(ErrorKind::InvalidInput, detail))
    }

    /// Gives up but keeps the place for the same command, without a lock.
    pub fn keep(self) -> io::Result<()> {
        self.keep_at(now())
    }

    fn keep_at(mut self, now: u64) -> io::Result<()> {
        self.expect(State::Waiting)?;
        let _admission = self.held.folder.admission()?;
        let until = now.saturating_add(KEEP_FOR);
        self.record.state = State::Kept { until };
        self.held.write(&self.record)?;
        unlock(&self.held.file);
        Ok(())
    }

    pub(crate) fn finish(&mut self, host: &Host) -> io::Result<bool> {
        self.held.finish(host, Some(&mut self.record))
    }
}
