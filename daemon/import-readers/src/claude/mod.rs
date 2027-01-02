// SPDX-License-Identifier: AGPL-3.0-only

//! Claude Code: one folder in `~/.claude/projects` for each folder it worked in, with a file for each session.

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use akort_import_format::{
    Content, Detected, Folder, Found, Limits, ReadError, Reader, SourceId, Thread, ThreadKey,
};

use crate::dir::{Dir, Kind};
use crate::jsonl::{cwd_of, find_in_head};
use crate::{Folders, LINK, open_child, open_source, unreadable};

const MAX_FOLDERS: usize = 4_096;
/// For all folders together.
const MAX_FILES: usize = 200_000;

const UNREADABLE_FOLDER: &str = "a folder that cannot be read";
const UNREADABLE_FILE: &str = "a file that cannot be read";
const TOO_MANY_FOLDERS: &str = "more folders than can be looked at";
const TOO_MANY_FILES: &str = "more files than can be looked at";
const AGENT_FILE: &str = "agent file";
const EMPTY_FILE: &str = "an empty file";
const NO_CWD: &str = "a file that names no folder";
const NO_CHATS: &str = "a folder without chats";
const NO_PATH: &str = "a folder whose chats name no path";

pub(crate) struct Claude {
    home: Option<PathBuf>,
}

impl Claude {
    pub(crate) fn new(home: Option<&Path>) -> Self {
        Self {
            home: home.map(Path::to_path_buf),
        }
    }

    fn projects(&self) -> Result<Option<Dir>, ReadError> {
        match open_source(self.home.as_deref(), ".claude")? {
            Some(root) => open_child(&root, "projects"),
            None => Ok(None),
        }
    }

    fn folders_within(
        &self,
        mut folders: usize,
        mut files: usize,
    ) -> Result<Found<Folder>, ReadError> {
        let mut found = Folders::default();
        let Some(projects) = self.projects()? else {
            return Ok(found.found());
        };
        let listing = projects
            .entries(&mut folders)
            .map_err(|error| unreadable(&error))?;
        found.skip_unlisted(&listing, UNREADABLE_FOLDER, TOO_MANY_FOLDERS);
        for entry in listing.entries {
            match entry.meta.kind {
                Kind::Link => found.skip(LINK),
                Kind::Dir => match projects.child(&entry.name) {
                    Ok(folder) => read_folder(&folder, &mut files, &mut found),
                    Err(error) => found.skip_failed(&error, UNREADABLE_FOLDER),
                },
                Kind::File | Kind::Other => {}
            }
        }
        Ok(found.found())
    }
}

/// The newest session that names a path names it for the whole folder; the folder's own name is ambiguous.
fn read_folder(folder: &Dir, budget: &mut usize, found: &mut Folders) {
    let listing = match folder.entries(budget) {
        Ok(listing) => listing,
        Err(error) => return found.skip_failed(&error, UNREADABLE_FOLDER),
    };
    found.skip_unlisted(&listing, UNREADABLE_FILE, TOO_MANY_FILES);
    let mut sessions = Vec::new();
    for file in listing.entries {
        if !file.name.ends_with(".jsonl") {
            continue;
        }
        match file.meta.kind {
            Kind::Link => found.skip(LINK),
            Kind::File if file.name.starts_with("agent-") => found.skip(AGENT_FILE),
            Kind::File if file.meta.size == 0 => found.skip(EMPTY_FILE),
            Kind::File => sessions.push((file.meta.modified, file.name)),
            Kind::Dir | Kind::Other => found.skip(UNREADABLE_FILE),
        }
    }
    sessions.sort_by(|a, b| b.cmp(a));
    let Some((last_used, _)) = sessions.first() else {
        // A folder that was not listed to its end may have some.
        if !listing.is_cut {
            found.skip(NO_CHATS);
        }
        return;
    };
    for (_, name) in &sessions {
        match find_in_head(folder, name, cwd_of) {
            Ok(Some(path)) => return found.add(path, *last_used),
            Ok(None) => found.skip(NO_CWD),
            Err(error) => found.skip_failed(&error, UNREADABLE_FILE),
        }
    }
    found.skip(NO_PATH);
}

impl Reader for Claude {
    fn id(&self) -> SourceId {
        SourceId::ClaudeCode
    }

    fn detect(&self) -> Detected {
        match self.projects() {
            Ok(Some(_)) => Detected::Found,
            Ok(None) => Detected::Absent,
            Err(error) => Detected::Unreadable(error.reason()),
        }
    }

    fn folders(&self) -> Result<Found<Folder>, ReadError> {
        self.folders_within(MAX_FOLDERS, MAX_FILES)
    }

    fn threads(&self, _: &[PathBuf]) -> Result<Found<Thread>, ReadError> {
        Err(ReadError::Unsupported)
    }

    fn title(&self, _: &ThreadKey) -> Result<Option<String>, ReadError> {
        Err(ReadError::Unsupported)
    }

    fn read(&self, _: &ThreadKey, _: &Limits) -> Result<(Thread, Content), ReadError> {
        Err(ReadError::Unsupported)
    }
}
