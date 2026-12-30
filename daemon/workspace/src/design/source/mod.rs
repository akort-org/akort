// SPDX-License-Identifier: AGPL-3.0-only
//! [`RootedFs`]: the only code that reads a workspace for designs. It is read-only and never follows a link.

use std::ffi::OsStr;
use std::path::{Component, Path};

use akort_design::fs::{DirEntryMeta, FileDigest, FileSection, WorkspaceFs};
use akort_design::limits::{HARD_MAX_PROJECT_FILES, HARD_MAX_PROJECT_TOTAL_BYTES};
use akort_design::{DesignError, DesignLimits, DesignResult};

#[cfg(test)]
mod tests;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(not(any(unix, windows)))]
compile_error!("design sources can only be read safely on Unix and Windows");

const MAX_RELATIVE_BYTES: usize = 1024;

/// Why a root or a path below it was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum SourceError {
    #[error("path is empty")]
    Empty,
    #[error("path is too long")]
    TooLong,
    #[error("path contains NUL")]
    Nul,
    #[error("path contains a backslash")]
    Backslash,
    #[error("path is absolute")]
    Absolute,
    #[error("path contains `..`")]
    Traversal,
    #[error("path has an empty, `.` or `:` segment")]
    BadSegment,
    #[error("path crosses a symlink")]
    Symlink,
    #[error("path does not exist")]
    NotFound,
    #[error("path is not a regular file")]
    NotFile,
    #[error("path is not a folder")]
    NotDirectory,
    #[error("path is neither a regular file nor a folder")]
    Special,
    #[error("name is not UTF-8")]
    NameNotUtf8,
    #[error("entry disappeared while its folder was listed")]
    Vanished,
    #[error("workspace root changed while it was opened")]
    RootChanged,
    #[error("file system or root kind is not supported")]
    Unsupported,
    #[error("{message}")]
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
}

impl SourceError {
    fn other_io(error: &std::io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }

    /// A file used as a folder on the way to a path means the path does not exist.
    fn on_the_way(self) -> Self {
        match self {
            Self::NotDirectory => Self::NotFound,
            other => other,
        }
    }

    fn at(self, path: &str) -> DesignError {
        match self {
            Self::NotFound => DesignError::NotFound(path.to_owned()),
            Self::Vanished => DesignError::Merge(format!("{path}: {self}")),
            Self::Unsupported => DesignError::UnsupportedFeature(format!("{path}: {self}")),
            Self::Io { kind, message } => {
                DesignError::Io(std::io::Error::new(kind, format!("{path}: {message}")))
            }
            refused => DesignError::PathOutsideRoot {
                path: path.to_owned(),
                reason: refused.to_string(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
}

/// Points at which a test hook runs, so races can be staged without sleeping.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The root is open but not verified yet.
    RootOpened,
    /// The n-th folder below the root is open, counted from 1.
    Folder(usize),
    /// The file is open and checked, and nothing has been read.
    FileOpened,
    /// The folder stream returned one more name.
    Name,
    /// A listing admitted its n-th entry, counted from 1, and has not looked at its kind.
    Entry(usize),
}

type StepHook = Box<dyn Fn(Step) + Send + Sync>;

/// A workspace whose root stays open from [`RootedFs::open`] until drop.
pub struct RootedFs {
    display: String,
    root: platform::Root,
    hook: Option<StepHook>,
}

impl RootedFs {
    /// Opens `root` one folder at a time; a link at the root or above it, or a root replaced meanwhile, is refused.
    pub fn open(root: &Path) -> DesignResult<Self> {
        Self::open_inner(root, None)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn open_with_hook(
        root: &Path,
        hook: impl Fn(Step) + Send + Sync + 'static,
    ) -> DesignResult<Self> {
        Self::open_inner(root, Some(Box::new(hook)))
    }

    fn open_inner(root: &Path, hook: Option<StepHook>) -> DesignResult<Self> {
        let display = root.display().to_string();
        let opened = platform::Root::open(root, &|step| run(hook.as_ref(), step));
        match opened {
            Ok(root) => Ok(Self {
                display,
                root,
                hook,
            }),
            Err(error) => Err(error.at(&display)),
        }
    }

    fn step(&self, step: Step) {
        run(self.hook.as_ref(), step);
    }

    /// The section refuses reads once the file differs from what was opened; the pins hold its folders.
    fn open_section(&self, rel_path: &str) -> DesignResult<(FileSection, platform::Pins)> {
        let (file, pins) = validate_relative(rel_path)
            .and_then(|segments| self.root.open_file(&segments, &|step| self.step(step)))
            .map_err(|error| error.at(rel_path))?;
        let section = FileSection::from_file(file, rel_path)?;
        self.step(Step::FileOpened);
        Ok((section, pins))
    }

    /// Allocates once, for exactly the size checked against `max`.
    fn read_whole(&self, rel_path: &str, limit: &'static str, max: usize) -> DesignResult<Vec<u8>> {
        let (section, _pins) = self.open_section(rel_path)?;
        let mut bytes = vec![0; checked_len(&section, limit, max)?];
        section.read_exact_at(0, &mut bytes)?;
        Ok(bytes)
    }
}

impl WorkspaceFs for RootedFs {
    fn root_display(&self) -> String {
        self.display.clone()
    }

    fn read_bytes(&self, rel_path: &str, max_bytes: usize) -> DesignResult<Vec<u8>> {
        self.read_whole(rel_path, "read_bytes", max_bytes)
    }

    fn read_bytes_fixed_cap(&self, rel_path: &str, cap: usize) -> DesignResult<Vec<u8>> {
        self.read_whole(rel_path, "read_bytes_fixed_cap", cap)
    }

    fn read_to_string(&self, rel_path: &str, max_bytes: usize) -> DesignResult<String> {
        String::from_utf8(self.read_bytes(rel_path, max_bytes)?).map_err(|error| {
            DesignError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })
    }

    /// A link or special file is an error, not `false`.
    fn exists(&self, rel_path: &str) -> DesignResult<bool> {
        validate_relative(rel_path)
            .and_then(|segments| self.root.probe(&segments, &|step| self.step(step)))
            .map(|kind| kind.is_some())
            .map_err(|error| error.at(rel_path))
    }

    fn list_dir(&self, rel_path: &str) -> DesignResult<Vec<DirEntryMeta>> {
        self.list_dir_with_limit(rel_path, DesignLimits::default().max_project_files)
    }

    /// Stops at the first entry over the limit; a link, special file or non-UTF-8 name refuses the folder.
    fn list_dir_with_limit(
        &self,
        rel_path: &str,
        max_entries: usize,
    ) -> DesignResult<Vec<DirEntryMeta>> {
        let max_entries = max_entries.min(HARD_MAX_PROJECT_FILES);
        let in_folder = |error: SourceError| error.at(rel_path);
        let segments = validate_folder(rel_path).map_err(in_folder)?;
        let prefix = segments.join("/");
        let mut entries = self
            .root
            .entries(&segments, &|step| self.step(step))
            .map_err(in_folder)?;
        let mut visited = 0;
        let mut found = Vec::new();
        while let Some(name) = entries.next(&|step| self.step(step)).map_err(in_folder)? {
            if visited == max_entries {
                return Err(DesignError::LimitExceeded {
                    limit: "MAX_PROJECT_FILES",
                    actual: visited as u64 + 1,
                    max: max_entries as u64,
                });
            }
            visited += 1;
            self.step(Step::Entry(visited));
            let rel_path = child_path(&prefix, &name);
            if name.to_str().is_none() {
                return Err(SourceError::NameNotUtf8.at(&rel_path));
            }
            let kind = entries
                .kind(&name)
                .and_then(|kind| kind.ok_or(SourceError::Vanished))
                .map_err(|error| error.at(&rel_path))?;
            found.push(DirEntryMeta {
                rel_path,
                is_dir: kind == EntryKind::Dir,
            });
        }
        found.sort();
        Ok(found)
    }

    fn open_stream(&self, rel_path: &str) -> DesignResult<Option<FileSection>> {
        self.open_section(rel_path)
            .map(|(section, _pins)| Some(section))
    }

    fn write_atomic(&self, rel_path: &str, _contents: &[u8]) -> DesignResult<()> {
        Err(DesignError::ReadOnlyViolation(format!(
            "{rel_path}: design sources are read-only"
        )))
    }

    fn stat_digest(&self, rel_path: &str) -> DesignResult<FileDigest> {
        self.stat_digest_with_limit(rel_path, DesignLimits::default().max_project_total_bytes)
    }

    fn stat_digest_with_limit(&self, rel_path: &str, max_bytes: usize) -> DesignResult<FileDigest> {
        let (section, _pins) = self.open_section(rel_path)?;
        let max_bytes = max_bytes.min(HARD_MAX_PROJECT_TOTAL_BYTES);
        checked_len(&section, "MAX_PROJECT_TOTAL_BYTES", max_bytes)?;
        section.digest()
    }
}

fn run(hook: Option<&StepHook>, step: Step) {
    if let Some(hook) = hook {
        hook(step);
    }
}

fn checked_len(section: &FileSection, limit: &'static str, max: usize) -> DesignResult<usize> {
    let actual = section.len();
    usize::try_from(actual)
        .ok()
        .filter(|len| *len <= max)
        .ok_or(DesignError::LimitExceeded {
            limit,
            actual,
            max: max as u64,
        })
}

fn child_path(prefix: &str, name: &OsStr) -> String {
    let name = name.to_string_lossy();
    if prefix.is_empty() {
        name.into_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

/// Like [`validate_relative`], but `""` and `"."` name the root itself.
fn validate_folder(relative: &str) -> Result<Vec<&str>, SourceError> {
    if matches!(relative, "" | ".") {
        return Ok(Vec::new());
    }
    validate_relative(relative)
}

/// Splits a path into segments; `:` is refused because Windows reads it as a drive or an NTFS stream.
fn validate_relative(relative: &str) -> Result<Vec<&str>, SourceError> {
    if relative.is_empty() {
        return Err(SourceError::Empty);
    }
    if relative.len() > MAX_RELATIVE_BYTES {
        return Err(SourceError::TooLong);
    }
    if relative.contains('\0') {
        return Err(SourceError::Nul);
    }
    if relative.contains('\\') {
        return Err(SourceError::Backslash);
    }
    if relative.starts_with('/') || Path::new(relative).is_absolute() {
        return Err(SourceError::Absolute);
    }
    let segments: Vec<&str> = relative.split('/').collect();
    for segment in &segments {
        if *segment == ".." {
            return Err(SourceError::Traversal);
        }
        let mut components = Path::new(segment).components();
        let one_name = matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(_)), None)
        );
        if !one_name || segment.contains(':') {
            return Err(SourceError::BadSegment);
        }
    }
    Ok(segments)
}
