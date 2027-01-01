// SPDX-License-Identifier: AGPL-3.0-only
//! Hands one read of a snapshot source over in parts: the complete scan, then its selected threads in plan order.

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;

use super::dir::{Dir, split};
use super::header::ReadBudget;
use super::nest::{ChildFormat, ChildMap, TreeLoader};
use super::plan::finalize_plan;
use super::session::SessionFile;
use super::types::{LoadedThreadTurns, MigrationPlan};
use super::{Fingerprint, Scan, SourceKind, thread_key};
use crate::error::{Rejection, invalid};

/// What [`super::stream_snapshot`] reads, and how many threads each part holds.
pub struct StreamRequest<'a> {
    pub thread_source_paths: &'a [String],
    pub max_messages_per_thread: usize,
    pub first_batch: usize,
    pub later_batches: usize,
}

impl StreamRequest<'_> {
    /// Loads no thread.
    pub(super) fn scan_only() -> Self {
        Self {
            thread_source_paths: &[],
            max_messages_per_thread: 0,
            first_batch: 1,
            later_batches: 1,
        }
    }
}

pub enum Streamed {
    Scan(Box<Scan>),
    Threads(LoadedBatch),
}

/// The threads of one part; a path without turns is gone from its source.
#[derive(Debug, Default)]
pub struct LoadedBatch {
    pub paths: Vec<String>,
    pub turns: BTreeMap<String, LoadedThreadTurns>,
}

/// Loads one thread, `None` when its file is gone.
pub(super) type LoadThread<'l> =
    dyn FnMut(&str) -> Result<Option<LoadedThreadTurns>, Rejection> + 'l;

/// The receiving side of one read, which may stop it at any part.
pub(in crate::import) struct Feed<'a> {
    pub(super) path: String,
    pub(super) identity: (u64, u64),
    pub(super) request: &'a StreamRequest<'a>,
    pub(super) emit: &'a mut dyn FnMut(Streamed) -> ControlFlow<()>,
}

impl<'a> Feed<'a> {
    pub(in crate::import) fn request(&self) -> &'a StreamRequest<'a> {
        self.request
    }

    /// Hands the scan over and returns the threads to load, newest first; none once the receiver stopped.
    pub(in crate::import) fn scanned(
        &mut self,
        plan: MigrationPlan,
        version: &str,
    ) -> Result<Vec<String>, Rejection> {
        let (plan, items, digest) = finalize_plan(&self.path, plan, version);
        if items.is_empty() {
            return Err(invalid());
        }
        let ordered = in_plan_order(&plan, self.request.thread_source_paths);
        let (dev, ino) = self.identity;
        let scan = Scan {
            path: self.path.clone(),
            resolved_workspace_root: None,
            resolved_fingerprint: None,
            fingerprint: Fingerprint {
                dev,
                ino,
                mtime_ns: 0,
                size: 0,
                digest,
            },
            turns: Vec::new(),
            items,
            migration: Some(plan),
        };
        if (self.emit)(Streamed::Scan(Box::new(scan))).is_break() {
            return Ok(Vec::new());
        }
        Ok(ordered)
    }

    /// Loads `paths` in order; `seal` checks the source and completes each batch before it is handed over.
    pub(in crate::import) fn threads(
        &mut self,
        paths: &[String],
        load: &mut LoadThread<'_>,
        mut seal: impl FnMut(&mut LoadedBatch) -> Result<(), Rejection>,
    ) -> Result<(), Rejection> {
        let mut rest = paths;
        let mut size = self.request.first_batch;
        while !rest.is_empty() {
            let (now, later) = rest.split_at(size.clamp(1, rest.len()));
            let mut batch = LoadedBatch {
                paths: now.to_vec(),
                turns: BTreeMap::new(),
            };
            for path in now {
                if let Some(turns) = load(path)? {
                    batch.turns.insert(path.clone(), turns);
                }
            }
            seal(&mut batch)?;
            if (self.emit)(Streamed::Threads(batch)).is_break() {
                return Ok(());
            }
            rest = later;
            size = self.request.later_batches;
        }
        Ok(())
    }
}

/// The selected threads as the plan orders them, then those the plan does not list.
fn in_plan_order(plan: &MigrationPlan, selected: &[String]) -> Vec<String> {
    let mut left: HashSet<&str> = selected.iter().map(String::as_str).collect();
    let listed = plan.threads.iter().map(|thread| &thread.source_path);
    let mut ordered: Vec<String> = listed
        .filter(|path| left.remove(path.as_str()))
        .cloned()
        .collect();
    let unlisted = selected.iter().filter(|path| left.remove(path.as_str()));
    ordered.extend(unlisted.cloned());
    ordered
}

/// How Claude Code and Codex read the file of a root session.
pub(super) trait SessionFormat: ChildFormat {
    const SOURCE: SourceKind;

    /// Header and turns of one opened file, so that the folder belongs to the turns.
    fn load_root(
        file: &SessionFile,
        rel_path: &str,
        budget: &ReadBudget,
        max_messages: usize,
    ) -> Result<LoadedThreadTurns, Rejection>;
}

/// The session files below `root`, or the single file `root`.
pub(super) struct SessionRoot<'a> {
    pub root: &'a Path,
    pub is_dir: bool,
    pub children: &'a ChildMap,
    pub max_messages: usize,
}

/// Gives `run` a loader whose read budgets cover all of `paths`, however it splits them.
pub(super) fn with_sessions<F: SessionFormat, R>(
    format: &F,
    source: &SessionRoot<'_>,
    paths: &[String],
    run: impl FnOnce(&mut LoadThread<'_>) -> Result<R, Rejection>,
) -> Result<R, Rejection> {
    let max_messages = source.max_messages;
    let budget = ReadBudget::for_scan();
    if !source.is_dir {
        let (parent, name) = split(source.root)?;
        let dir = Dir::open(parent)?;
        return run(&mut |requested| {
            if thread_key(requested)? != name {
                return Ok(None);
            }
            let file = SessionFile::open(&dir, name)?;
            F::load_root(&file, name, &budget, max_messages).map(Some)
        });
    }

    let dir = Dir::open(source.root)?;
    let selected = paths.iter().map(String::as_str);
    let mut trees = TreeLoader::new(F::SOURCE, &dir, source.children, format, selected);
    let out = run(&mut |requested| {
        let rel_path = thread_key(requested)?;
        let Ok(file) = SessionFile::open(&dir, rel_path) else {
            tracing::warn!(
                reason = "session_file_missing",
                source = F::SOURCE.as_str(),
                "a selected session file can no longer be opened"
            );
            return Ok(None);
        };
        let mut turns = F::load_root(&file, rel_path, &budget, max_messages)?;
        trees.add(requested, &mut turns);
        Ok(Some(turns))
    });
    trees.report();
    out
}

#[cfg(test)]
mod tests;
