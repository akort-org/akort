// SPDX-License-Identifier: AGPL-3.0-only
//! Selection, budgets and assembly shared by preview and commit.

mod budget;
mod load;
mod survey;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use super::fork_db::ForkShape;
use super::raw::TurnShare;
use super::reader::Reader;
use super::schema::Schema;
use super::threads::Candidates;
use crate::error::Rejection;
use crate::import::commit::tree::tree_detail;
use crate::import::snapshots::{LoadedThreadTurns, MigrationThread};
use budget::{Shares, share};
use load::Loader;
use survey::{Survey, survey};

/// Shared evenly by the selected roots: 512 KiB for each of 250, eight turns of the largest size.
const MAX_IMPORT_ROOT_BYTES: usize = 128 * 1024 * 1024;

pub(super) struct Source<'c> {
    pub main: &'c Reader<'c>,
    pub schema: &'c Schema,
    pub fork: Option<Fork<'c>>,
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
struct Surveyed {
    survey: Survey,
    shares: Shares,
    fork_failed: bool,
}

/// Preview: the threads with something to import, each with the counts commit will write.
pub(super) fn list(cx: &Source<'_>, candidates: Candidates) -> Listing {
    let surveyed = Surveyed::read(cx, candidates);
    let missions = surveyed.survey.missions.iter();
    budget::report_cuts(cx.main.report(), missions.zip(&surveyed.shares.missions));
    surveyed.into_listing()
}

/// One entry per id, empty for a thread `list` would not show.
pub(super) fn load_all(
    cx: &Source<'_>,
    candidates: Candidates,
    selection: &Selection<'_>,
) -> Result<Vec<LoadedThreadTurns>, Rejection> {
    Surveyed::read(cx, candidates).load(cx, selection)
}

/// Commit: what `list` and `load_all` return, from one survey.
pub(super) fn list_and_load(
    cx: &Source<'_>,
    candidates: Candidates,
    selection: &Selection<'_>,
) -> Result<(Listing, Vec<LoadedThreadTurns>), Rejection> {
    let surveyed = Surveyed::read(cx, candidates);
    let loaded = surveyed.load(cx, selection)?;
    Ok((surveyed.into_listing(), loaded))
}

impl Surveyed {
    fn read(cx: &Source<'_>, candidates: Candidates) -> Self {
        let mut survey = survey(cx, candidates);
        let shares = share(&mut survey.missions);
        let fork = cx.fork.as_ref();
        Self {
            survey,
            shares,
            fork_failed: fork.is_some_and(|fork| fork.reader.failed_any()),
        }
    }

    fn load(
        &self,
        cx: &Source<'_>,
        selection: &Selection<'_>,
    ) -> Result<Vec<LoadedThreadTurns>, Rejection> {
        let Selection { ids, max_messages } = selection;
        let missions = &self.survey.missions;
        let index: HashMap<&str, usize> = missions
            .iter()
            .enumerate()
            .map(|(at, mission)| (mission.thread.thread_id.as_str(), at))
            .collect();
        let selected = ids.iter().filter_map(|id| index.get(id));
        let selected = selected.map(|&at| (&missions[at], &self.shares.missions[at]));
        budget::report_cuts(cx.main.report(), selected);

        let root = TurnShare {
            turns: *max_messages,
            bytes: MAX_IMPORT_ROOT_BYTES / ids.len().max(1),
        };
        let mut loader = Loader::new(cx, self.shares.turns, root);
        let loaded = ids
            .iter()
            .map(|id| match index.get(id) {
                Some(&at) => loader.load(&missions[at], &self.shares.missions[at]),
                None => Ok(LoadedThreadTurns::default()),
            })
            .collect();
        loader.warn();
        loaded
    }

    fn into_listing(self) -> Listing {
        let threads = self.survey.missions.into_iter().map(|mission| {
            let mut thread = mission.thread;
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
