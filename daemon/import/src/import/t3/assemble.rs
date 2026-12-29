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
use budget::share;
use load::Loader;
use survey::survey;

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
}

/// Preview: the threads with something to import, each with the counts commit will write.
pub(super) fn list(cx: &Source<'_>, candidates: Candidates) -> Listing {
    let mut survey = survey(cx, candidates);
    let shares = share(&mut survey.missions);
    let missions = survey.missions.iter().zip(&shares.missions);
    budget::report_cuts(cx.main.report(), missions);
    let threads = survey.missions.into_iter().map(|mission| {
        let mut thread = mission.thread;
        if !thread.outline.is_empty() {
            thread.detail = tree_detail(&thread.outline, thread.message_count, &thread);
        }
        thread
    });
    Listing {
        threads: threads.collect(),
        left: survey.left,
    }
}

/// Commit: one entry per id, empty for a thread `list` would not show; shares ignore the selection.
pub(super) fn load_all(
    cx: &Source<'_>,
    candidates: Candidates,
    ids: &[&str],
    max_messages: usize,
) -> Result<Vec<LoadedThreadTurns>, Rejection> {
    let mut survey = survey(cx, candidates);
    let shares = share(&mut survey.missions);
    let index: HashMap<&str, usize> = survey
        .missions
        .iter()
        .enumerate()
        .map(|(at, mission)| (mission.thread.thread_id.as_str(), at))
        .collect();
    let selected = ids.iter().filter_map(|id| index.get(id));
    let selected = selected.map(|&at| (&survey.missions[at], &shares.missions[at]));
    budget::report_cuts(cx.main.report(), selected);

    let root = TurnShare {
        turns: max_messages,
        bytes: MAX_IMPORT_ROOT_BYTES / ids.len().max(1),
    };
    let mut loader = Loader::new(cx, shares.turns, root);
    let loaded = ids
        .iter()
        .map(|id| match index.get(id) {
            Some(&at) => loader.load(&survey.missions[at], &shares.missions[at]),
            None => Ok(LoadedThreadTurns::default()),
        })
        .collect();
    loader.warn();
    loaded
}
