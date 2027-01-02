// SPDX-License-Identifier: AGPL-3.0-only

//! External source readers for chat and folder import. They only read, and they cannot reach Akort's store.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use akort_import_format::{Folder, Found, Millis, ReadError, Reader, Skipped};
use akort_redact::BearerPrefixes;

// Public because every reader builds on them, also the ones that are still to come.
pub mod dir;
pub mod jsonl;
pub mod time;

mod claude;
mod codex;
mod local;
mod t3;
#[cfg(test)]
mod tests;

use dir::{Dir, Kind, Listing};

const LINK: &str = "a link, which is not followed";
const PROTECTED: &str = "a name that may hold a login";

/// Every source in the order of the list; without a `home` each of them is absent. `_prefixes` is for the ids of chats, which no reader gives yet.
pub fn readers(home: Option<&Path>, _prefixes: BearerPrefixes<'static>) -> [Box<dyn Reader>; 4] {
    [
        Box::new(local::Local::new(home)),
        Box::new(t3::T3::new(home)),
        Box::new(claude::Claude::new(home)),
        Box::new(codex::Codex::new(home)),
    ]
}

/// Folders by their path, each with its newest known use, and what was left out.
#[derive(Default)]
struct Folders {
    by_path: BTreeMap<PathBuf, Option<Millis>>,
    skipped: Vec<Skipped>,
}

impl Folders {
    fn add(&mut self, path: PathBuf, last_used: Option<Millis>) {
        let newest = self.by_path.entry(path).or_default();
        *newest = (*newest).max(last_used);
    }

    fn skip(&mut self, reason: &'static str) {
        Skipped::add(&mut self.skipped, reason, Some(1));
    }

    /// For an entry that could not be opened; one that vanished since it was listed needs no reason.
    fn skip_failed(&mut self, error: &io::Error, reason: &'static str) {
        if error.kind() != ErrorKind::NotFound {
            self.skip(reason);
        }
    }

    /// Counts what a listing could not give.
    fn skip_unlisted(
        &mut self,
        listing: &Listing,
        unreadable: &'static str,
        too_many: &'static str,
    ) {
        Skipped::add(&mut self.skipped, unreadable, Some(listing.unreadable));
        Skipped::add(&mut self.skipped, PROTECTED, Some(listing.protected));
        if listing.is_cut {
            Skipped::add(&mut self.skipped, too_many, None);
        }
    }

    fn found(self) -> Found<Folder> {
        let folder = |(path, last_used)| Folder { path, last_used };
        Found {
            items: self.by_path.into_iter().map(folder).collect(),
            skipped: self.skipped,
        }
    }
}

/// The folder `name` in the home; `None` only if nothing is there.
fn open_source(home: Option<&Path>, name: &str) -> Result<Option<Dir>, ReadError> {
    let Some(home) = home else {
        return Ok(None);
    };
    match Dir::open(&home.join(name)) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unreadable(&error)),
    }
}

/// The folder `name` in `dir`; `None` only if nothing is there.
fn open_child(dir: &Dir, name: &str) -> Result<Option<Dir>, ReadError> {
    match dir.meta(name).map_err(|error| unreadable(&error))? {
        None => Ok(None),
        Some(meta) if meta.kind == Kind::Link => Err(ReadError::Unreadable(LINK)),
        Some(_) => dir
            .child(name)
            .map(Some)
            .map_err(|error| unreadable(&error)),
    }
}

fn unreadable(error: &io::Error) -> ReadError {
    ReadError::Unreadable(dir::reason(error))
}
