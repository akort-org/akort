//! [`SliceFs`] on the systemd user manager and its cgroup v2 folders.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::probe::{CGROUP_ROOT, Tools};
use super::{Names, SliceFs, SliceUsage, page_floor, parse_event, parse_limit, parse_number};

const CALL_LIMIT: Duration = Duration::from_secs(5);
/// systemd answers `set-property` before it has written the values.
const APPLY_LIMIT: Duration = Duration::from_secs(1);
const STEP: Duration = Duration::from_millis(5);

pub struct SystemdSlices {
    tools: Arc<Tools>,
    names: Names,
    manager: PathBuf,
    until: Option<Instant>,
}

impl SystemdSlices {
    /// `manager` is the user manager's own group, relative to the cgroup mount.
    pub fn new(tools: Arc<Tools>, names: Names, manager: &Path) -> Self {
        let relative = manager.strip_prefix("/").unwrap_or(manager);
        Self {
            tools,
            names,
            manager: Path::new(CGROUP_ROOT).join(relative),
            until: None,
        }
    }

    /// Bounds all calls together, for the boot probe.
    pub(in super::super) fn until(mut self, deadline: Instant) -> Self {
        self.until = Some(deadline);
        self
    }

    fn systemctl(&self, args: &[&str]) -> io::Result<()> {
        let limit = self.until.map_or(CALL_LIMIT, |until| {
            until
                .saturating_duration_since(Instant::now())
                .min(CALL_LIMIT)
        });
        self.tools.systemctl(args, limit).map(|_| ())
    }

    fn slice_dir(&self, slice: &str) -> io::Result<PathBuf> {
        Ok(self.manager.join(self.names.slice_path(slice)?))
    }

    /// The scope's folder, if it exists in any of our slices.
    pub(in super::super) fn find_scope(&self, unit: &str) -> io::Result<Option<PathBuf>> {
        if !unit.ends_with(".scope") {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("{unit:?} is not a scope name"),
            ));
        }
        let mut found = self.scopes_with_prefix(unit)?;
        found.retain(|dir| dir.file_name().is_some_and(|name| name == unit));
        Ok(found.pop())
    }

    /// Stops the root slice with **everything** in it and forgets the settings of `slices`. Probe and tests only.
    pub(in super::super) fn discard(&self, slices: &[&str]) -> io::Result<()> {
        let root = self.names.root();
        let stopped = self.systemctl(&["stop", &root]);
        let mut revert = vec!["revert"];
        for slice in slices {
            self.names.check(slice)?;
            revert.push(slice);
        }
        self.systemctl(&revert)?;
        stopped?;
        if self.slice_dir(&root)?.exists() {
            return Err(io::Error::other(format!("{root} is still there")));
        }
        Ok(())
    }
}

impl SliceFs for SystemdSlices {
    fn read(&self, slice: &str) -> io::Result<Option<SliceUsage>> {
        let dir = self.slice_dir(slice)?;
        let files = (
            read_file(&dir, "memory.current")?,
            read_file(&dir, "memory.max")?,
            read_file(&dir, "memory.high")?,
            read_file(&dir, "memory.events")?,
        );
        if let (Some(current), Some(max), Some(high), Some(events)) = files {
            return Ok(Some(SliceUsage {
                current: parse_number(&current)?,
                max: parse_limit(&max)?,
                high: parse_limit(&high)?,
                oom_kill: parse_event(&events, "oom_kill")?,
            }));
        }
        if dir.exists() {
            return Err(io::Error::other(format!(
                "{slice} has no memory controller"
            )));
        }
        Ok(None)
    }

    fn set(&self, slice: &str, max: Option<u64>, high: Option<u64>) -> io::Result<()> {
        let page = rustix::param::page_size() as u64;
        if [max, high].iter().flatten().any(|bytes| *bytes < page) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "a memory limit below one page",
            ));
        }
        if !self.slice_dir(slice)?.exists() {
            self.systemctl(&["start", slice])?;
        }
        let value = |bytes: Option<u64>| bytes.map_or("infinity".to_owned(), |b| b.to_string());
        self.systemctl(&[
            "set-property",
            "--runtime",
            slice,
            &format!("MemoryMax={}", value(max)),
            &format!("MemoryHigh={}", value(high)),
        ])?;
        let wanted = (
            max.map(|bytes| page_floor(bytes, page)),
            high.map(|bytes| page_floor(bytes, page)),
        );
        let deadline = Instant::now() + APPLY_LIMIT;
        loop {
            let seen = self.read(slice)?.map(|usage| (usage.max, usage.high));
            if seen == Some(wanted) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "{slice} should have memory.max and memory.high {wanted:?} but reads back {seen:?}"
                )));
            }
            std::thread::sleep(STEP);
        }
    }

    fn populated(&self, slice: &str) -> io::Result<bool> {
        is_populated(&self.slice_dir(slice)?)
    }

    fn scopes_with_prefix(&self, prefix: &str) -> io::Result<Vec<PathBuf>> {
        self.names.check(prefix)?;
        let mut found = Vec::new();
        collect_scopes(&self.slice_dir(&self.names.root())?, prefix, &mut found)?;
        Ok(found)
    }

    fn end_scope(&self, unit: &str, limit: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + limit;
        let Some(dir) = self.find_scope(unit)? else {
            return Ok(true);
        };
        // systemd removes the folder once it is empty.
        while dir.exists() {
            if is_populated(&dir)? {
                write_file(&dir, "cgroup.kill", "1")?;
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(STEP);
        }
        Ok(true)
    }
}

/// The folder was removed, before or after its file was opened.
fn gone(error: &io::Error) -> bool {
    error.kind() == ErrorKind::NotFound
        || error.raw_os_error() == Some(rustix::io::Errno::NODEV.raw_os_error())
}

fn named(dir: &Path, file: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{}: {error}", dir.join(file).display()),
    )
}

/// `None`: the group or the file does not exist.
pub(in super::super) fn read_file(dir: &Path, file: &str) -> io::Result<Option<String>> {
    match std::fs::read_to_string(dir.join(file)) {
        Ok(text) => Ok(Some(text)),
        Err(error) if gone(&error) => Ok(None),
        Err(error) => Err(named(dir, file, error)),
    }
}

/// A group that is gone counts as written: nothing is left to act on.
pub(in super::super) fn write_file(dir: &Path, file: &str, value: &str) -> io::Result<()> {
    let written = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join(file))
        .and_then(|mut open| io::Write::write_all(&mut open, value.as_bytes()));
    match written {
        Err(error) if !gone(&error) => Err(named(dir, file, error)),
        _ => Ok(()),
    }
}

pub(in super::super) fn is_populated(dir: &Path) -> io::Result<bool> {
    match read_file(dir, "cgroup.events")? {
        Some(events) => Ok(parse_event(&events, "populated")? != 0),
        None => Ok(false),
    }
}

fn collect_scopes(dir: &Path, prefix: &str, found: &mut Vec<PathBuf>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if gone(&error) => return Ok(()),
        Err(error) => return Err(named(dir, "", error)),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if gone(&error) => return Ok(()),
            Err(error) => return Err(named(dir, "", error)),
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.ends_with(".slice") {
            collect_scopes(&entry.path(), prefix, found)?;
        } else if name.ends_with(".scope") && name.starts_with(prefix) {
            found.push(entry.path());
        }
    }
    Ok(())
}
