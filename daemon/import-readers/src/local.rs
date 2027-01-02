// SPDX-License-Identifier: AGPL-3.0-only

//! The Git folders of this computer, with or without chats.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use akort_import_format::{
    Content, Detected, Folder, Found, Limits, Millis, ReadError, Reader, Skipped, SourceId, Thread,
    ThreadKey,
};

use crate::dir::{self, Dir, Entry, Kind, Meta};

/// Folders in the home where people keep their repositories.
const ROOTS: [&str; 4] = ["projects", "code", "dev", "src"];
/// For all roots together.
const MAX_ENTRIES: usize = 4_096;

const UNREADABLE: &str = "a folder that cannot be read";
const LINK: &str = "a link, which is not followed";
const TOO_MANY: &str = "more folders than can be looked at";

pub(crate) struct Local {
    home: Option<PathBuf>,
}

impl Local {
    pub(crate) fn new(home: Option<&Path>) -> Self {
        Self {
            home: home.map(Path::to_path_buf),
        }
    }

    /// The roots that exist, each with the path the owner knows it by; a folder that two of them lead to comes once.
    fn roots(&self) -> Vec<(PathBuf, io::Result<Dir>)> {
        let mut roots: Vec<(PathBuf, io::Result<Dir>)> = Vec::new();
        for path in self
            .home
            .iter()
            .flat_map(|home| ROOTS.map(|root| home.join(root)))
        {
            let opened = Dir::open(&path);
            let is_left_out = match &opened {
                Ok(dir) => roots.iter().any(|(_, seen)| {
                    seen.as_ref()
                        .is_ok_and(|seen| seen.real_path() == dir.real_path())
                }),
                Err(error) => {
                    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                }
            };
            if !is_left_out {
                roots.push((path, opened));
            }
        }
        roots
    }

    pub(crate) fn folders_within(&self, mut budget: usize) -> Found<Folder> {
        let mut found = Found::default();
        for (path, root) in self.roots() {
            let listed = root.and_then(|root| Ok((root.entries(&mut budget)?, root)));
            let (listing, root) = match listed {
                Ok(listed) => listed,
                Err(error) => {
                    Skipped::add(&mut found.skipped, dir::reason(&error), Some(1));
                    continue;
                }
            };
            Skipped::add(&mut found.skipped, UNREADABLE, Some(listing.unreadable));
            if listing.is_cut {
                Skipped::add(&mut found.skipped, TOO_MANY, None);
            }
            for entry in listing.entries {
                if entry.name.starts_with('.') {
                    continue;
                }
                let looked_at = match entry.meta.kind {
                    Kind::Dir => repository(&root, &entry),
                    Kind::Link => Ok(Git::Link),
                    Kind::File | Kind::Other => Ok(Git::Nothing),
                };
                match looked_at {
                    Ok(Git::Repository { last_used }) => found.items.push(Folder {
                        path: path.join(&entry.name),
                        last_used,
                    }),
                    Ok(Git::Link) => Skipped::add(&mut found.skipped, LINK, Some(1)),
                    Ok(Git::Nothing) => {}
                    Err(_) => Skipped::add(&mut found.skipped, UNREADABLE, Some(1)),
                }
            }
        }
        found
    }
}

/// What an entry of a root turned out to be.
enum Git {
    /// Also a linked worktree, as opening it leads to its main folder.
    Repository {
        last_used: Option<Millis>,
    },
    /// The entry or its `.git` is a link.
    Link,
    Nothing,
}

fn repository(root: &Dir, entry: &Entry) -> io::Result<Git> {
    let folder = root.child(&entry.name)?;
    let Some(git) = folder.meta(".git")? else {
        return Ok(Git::Nothing);
    };
    let changed = entry.meta.modified.max(git.modified);
    let last_used = match git.kind {
        // Without every time the newest is not known, and an older one would be wrong.
        Kind::Dir => match newest_in(&folder.child(".git")?) {
            Ok(newest) => changed.max(newest),
            Err(_) => None,
        },
        Kind::File => changed,
        Kind::Link => return Ok(Git::Link),
        Kind::Other => return Ok(Git::Nothing),
    };
    Ok(Git::Repository { last_used })
}

/// The newest of the files Git writes while it works; a missing one is normal, but an error if one is there and cannot be looked at.
fn newest_in(git: &Dir) -> io::Result<Option<Millis>> {
    let logs = match git.child("logs") {
        Ok(logs) => logs.meta("HEAD")?,
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut newest = None;
    for name in ["index", "FETCH_HEAD", "HEAD"] {
        newest = newest.max(time_of(git.meta(name)?)?);
    }
    Ok(newest.max(time_of(logs)?))
}

/// An error for a file without a usable time, and for a link, which tells only its own.
fn time_of(file: Option<Meta>) -> io::Result<Option<Millis>> {
    match file {
        None => Ok(None),
        Some(Meta {
            kind: Kind::File,
            modified: Some(time),
            ..
        }) => Ok(Some(time)),
        Some(_) => Err(ErrorKind::InvalidInput.into()),
    }
}

impl Reader for Local {
    fn id(&self) -> SourceId {
        SourceId::Local
    }

    fn detect(&self) -> Detected {
        let mut state = Detected::Absent;
        for (_, root) in self.roots() {
            match root {
                Ok(_) => return Detected::Found,
                Err(error) => state = Detected::Unreadable(dir::reason(&error)),
            }
        }
        state
    }

    fn folders(&self) -> Result<Found<Folder>, ReadError> {
        Ok(self.folders_within(MAX_ENTRIES))
    }

    /// These folders have no chats of their own.
    fn threads(&self, _: &[PathBuf]) -> Result<Found<Thread>, ReadError> {
        Ok(Found::default())
    }

    fn title(&self, _: &ThreadKey) -> Result<Option<String>, ReadError> {
        Err(ReadError::Unsupported)
    }

    fn read(&self, _: &ThreadKey, _: &Limits) -> Result<(Thread, Content), ReadError> {
        Err(ReadError::Unsupported)
    }
}
