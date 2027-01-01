//! One cgroup through an open handle, so that everything read, waited for and killed is the same group.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

/// The group was removed, before or after its file was opened.
pub(crate) fn gone(error: &io::Error) -> bool {
    error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(Errno::NODEV.raw_os_error())
}

fn unless_gone<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if gone(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

const NO_KILL: &str = "the kernel offers no cgroup.kill for the job's group; ending a whole group needs Linux 5.14 or newer";

/// A folder through a handle that no later change of the path affects.
pub(crate) fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(rustix::fs::open(path, flags, Mode::empty())?)
}

#[derive(Debug)]
pub(crate) struct Group(OwnedFd);

impl Group {
    /// `None`: it does not exist.
    pub fn open(path: &Path) -> io::Result<Option<Self>> {
        unless_gone(open_dir(path).map(Self))
    }

    fn file(&self, name: &str, access: OFlags) -> io::Result<Option<File>> {
        let flags = access | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let opened = rustix::fs::openat(&self.0, name, flags, Mode::empty());
        unless_gone(opened.map(File::from).map_err(io::Error::from))
    }

    /// `None`: the group or the file is gone.
    pub fn read(&self, name: &str) -> io::Result<Option<String>> {
        let Some(mut file) = self.file(name, OFlags::RDONLY)? else {
            return Ok(None);
        };
        let mut text = String::new();
        unless_gone(file.read_to_string(&mut text)).map(|read| read.map(|_| text))
    }

    /// Whether a process runs in it or in a group inside it.
    pub fn is_populated(&self) -> io::Result<bool> {
        let events = self.read("cgroup.events")?;
        events.map_or(Ok(false), |text| Ok(value(&text, "populated")? != 0))
    }

    /// An error if nothing could end it later; so nothing may start in it.
    pub fn expect_endable(&self) -> io::Result<()> {
        let kill = self.file("cgroup.kill", OFlags::WRONLY)?;
        kill.map(drop).ok_or_else(|| io::Error::other(NO_KILL))
    }

    /// Kills everything in it, then waits until it is empty. `false`: it still is not.
    pub fn end(&self, limit: Duration) -> io::Result<bool> {
        match self.file("cgroup.kill", OFlags::WRONLY)? {
            Some(mut kill) => {
                unless_gone(kill.write_all(b"1"))?;
            }
            // Without a kill, waiting for the end would be waiting for the command.
            None if self.is_populated()? => return Err(io::Error::other(NO_KILL)),
            None => {}
        }
        self.wait_until_empty(limit)
    }

    pub fn wait_until_empty(&self, limit: Duration) -> io::Result<bool> {
        let until = Instant::now() + limit;
        let Some(events) = self.file("cgroup.events", OFlags::RDONLY)? else {
            return Ok(true);
        };
        loop {
            // Only a read through the same handle makes the next change wake the poll.
            let mut text = [0; 1024];
            let Some(length) = unless_gone(events.read_at(&mut text, 0))? else {
                return Ok(true);
            };
            if value(&String::from_utf8_lossy(&text[..length]), "populated")? == 0 {
                return Ok(true);
            }
            let mut changed = [PollFd::new(&events, PollFlags::PRI)];
            if !poll_until(&mut changed, Some(until))? {
                return Ok(false);
            }
        }
    }
}

pub(crate) fn number(text: &str) -> io::Result<u64> {
    text.trim()
        .parse()
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, format!("{text:?} is not a number")))
}

/// The `key value` line of `cgroup.events`, `memory.events` or `memory.stat`.
pub(crate) fn value(text: &str, key: &str) -> io::Result<u64> {
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, format!("no {key} line")))?;
    number(value)
}

/// Waits for one of `fds`; `false`: `until` passed first. `None` waits without an end.
pub(crate) fn poll_until(fds: &mut [PollFd<'_>], until: Option<Instant>) -> io::Result<bool> {
    loop {
        let left = until
            .map(|until| Timespec::try_from(until.saturating_duration_since(Instant::now())))
            .transpose()
            .map_err(io::Error::other)?;
        match poll(fds, left.as_ref()) {
            Ok(ready) => return Ok(ready > 0),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}
