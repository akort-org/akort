// SPDX-License-Identifier: AGPL-3.0-only
//! Selection, budgets and assembly shared by preview and commit.

mod budget;
mod load;
mod survey;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use super::family::Family;
use super::fork_db::ForkShape;
use super::raw::TurnShare;
use super::reader::Reader;
use super::schema::Schema;
use super::threads::Candidates;
use crate::error::Rejection;
use crate::import::commit::tree::tree_detail;
use crate::import::snapshots::{LoadedThreadTurns, MigrationThread};
pub(in crate::import) use budget::{MAX_AGENTS, turn_share};
use budget::{Shares, share};
use load::Loader;
use survey::{Survey, survey};

/// Shared evenly by the selected roots: 512 KiB for each of 250, eight turns of the largest size.
const MAX_IMPORT_ROOT_BYTES: usize = 128 * 1024 * 1024;

pub(super) struct Source<'c> {
    pub main: &'c Reader<'c>,
    pub schema: &'c Schema,
    pub fork: Option<Fork<'c>>,
    /// Decides which threads are listed and which are agents, and of whom.
    pub family: &'c Family,
}

pub(super) struct Fork<'c> {
    pub reader: &'c Reader<'c>,
    pub shape: ForkShape,
}

pub(super) struct Listing {
    pub threads: Vec<MigrationThread>,
    /// At least this many threads were left out by a limit.
    pub left: usize,
    /// A fork read of the survey failed; role lookups of a later load do not count.
    pub fork_failed: bool,
}

/// The threads to load, and how much of each.
pub(super) struct Selection<'a> {
    pub ids: Vec<&'a str>,
    pub max_messages: usize,
}

/// Every listed thread with its share, which ignores any selection.
pub(super) struct Surveyed {
    survey: Survey,
    shares: Shares,
    fork_failed: bool,
}

/// Loads threads of one survey one by one; each has its share of all threads selected at the start.
pub(super) struct SelectedLoader<'c> {
    surveyed: &'c Surveyed,
    index: HashMap<&'c str, usize>,
    loader: Loader<'c>,
}

/// Preview: the threads with something to import, each with the counts commit will write.
#[cfg(test)]
pub(super) fn list(cx: &Source<'_>, candidates: Candidates) -> Result<Listing, Rejection> {
    let surveyed = Surveyed::read(cx, candidates)?;
    surveyed.report_cuts(cx);
    Ok(surveyed.listing())
}

/// Commit: what `list` returns and one entry per selected id, empty for a thread not listed.
#[cfg(test)]
pub(super) fn list_and_load(
    cx: &Source<'_>,
    candidates: Candidates,
    selection: &Selection<'_>,
) -> Result<(Listing, Vec<LoadedThreadTurns>), Rejection> {
    let surveyed = Surveyed::read(cx, candidates)?;
    let mut loader = surveyed.loader(cx, selection);
    let loaded = selection.ids.iter().map(|id| {
        let turns = loader.load(id)?;
        Ok(turns.expect("a survey of the same read fits"))
    });
    let loaded = loaded.collect::<Result<_, Rejection>>();
    loader.warn();
    Ok((surveyed.listing(), loaded?))
}

impl Surveyed {
    pub(super) fn read(cx: &Source<'_>, candidates: Candidates) -> Result<Self, Rejection> {
        let mut survey = survey(cx, candidates)?;
        let shares = share(&mut survey.missions);
        let fork = cx.fork.as_ref();
        Ok(Self {
            survey,
            shares,
            fork_failed: fork.is_some_and(|fork| fork.reader.failed_any()),
        })
    }

    /// Reports what the limits cut from all listed threads.
    pub(super) fn report_cuts(&self, cx: &Source<'_>) {
        let missions = self.survey.missions.iter();
        budget::report_cuts(cx.main.report(), missions.zip(&self.shares.missions));
    }

    /// Reports the cuts of the selected threads only.
    pub(super) fn loader<'c>(
        &'c self,
        cx: &'c Source<'c>,
        selection: &Selection<'_>,
    ) -> SelectedLoader<'c> {
        let missions = &self.survey.missions;
        let index: HashMap<&str, usize> = missions
            .iter()
            .enumerate()
            .map(|(at, mission)| (mission.thread.thread_id.as_str(), at))
            .collect();
        let selected = selection.ids.iter().filter_map(|id| index.get(id));
        let selected = selected.map(|&at| (&missions[at], &self.shares.missions[at]));
        budget::report_cuts(cx.main.report(), selected);

        let root = TurnShare {
            turns: selection.max_messages,
            bytes: MAX_IMPORT_ROOT_BYTES / selection.ids.len().max(1),
        };
        SelectedLoader {
            surveyed: self,
            index,
            loader: Loader::new(cx, self.shares.turns, root),
        }
    }

    pub(super) fn thread_ids(&self) -> impl Iterator<Item = &str> {
        let missions = self.survey.missions.iter();
        missions.map(|mission| mission.thread.thread_id.as_str())
    }

    pub(super) fn listing(&self) -> Listing {
        let threads = self.survey.missions.iter().map(|mission| {
            let mut thread = mission.thread.clone();
            if !thread.outline.is_empty() {
                thread.detail = tree_detail(&thread.outline, thread.message_count, &thread);
            }
            thread
        });
        Listing {
            threads: threads.collect(),
            left: self.survey.left,
            fork_failed: self.fork_failed,
        }
    }
}

impl SelectedLoader<'_> {
    /// For a survey of an earlier scan.
    pub(super) fn reread_agents(&mut self) {
        self.loader.rereads_agents = true;
    }

    /// Empty for a thread that is not listed, None for one that is not what the survey found.
    pub(super) fn load(&mut self, id: &str) -> Result<Option<LoadedThreadTurns>, Rejection> {
        let Some(&at) = self.index.get(id) else {
            return Ok(Some(LoadedThreadTurns::default()));
        };
        let surveyed = self.surveyed;
        let (mission, share) = (&surveyed.survey.missions[at], &surveyed.shares.missions[at]);
        self.loader.load(mission, share)
    }

    /// Logs once what all loads left out.
    pub(super) fn warn(&self) {
        self.loader.warn();
    }
}
