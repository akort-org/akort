// SPDX-License-Identifier: AGPL-3.0-only
//! Writes a snapshot commit thread by thread while its row stays staged, and settles one that was cut short.

use std::collections::{BTreeMap, HashSet};

use akort_proto::v1;

use super::threads::{commit_threads, has_content};
use super::{CommitItems, Loads, check_commit, commit_projects, item_index};
use crate::error::{Rejection, invalid};
use crate::import::preview::{committed_thread_identities, find_owned_items};
use crate::import::snapshots::{LoadedBatch, LoadedThreadTurns, MigrationPlan};
use crate::import::source::Scan;
use crate::import::store::{self, ImportRow, State};
use crate::import::{
    Admitted, MANIFESTS, WorkspaceClassification, advance, commit_mission, fence_snapshot,
    keeps_both, origin_of, save, write_origins,
};
use crate::storage::{Decision, Tx};

/// One commit whose threads are written in batches before `commit_import` decides the rest.
pub struct BatchedCommit {
    request: v1::CommitImportRequest,
    actor: String,
    scan: Scan,
    workspace_kinds: BTreeMap<String, WorkspaceClassification>,
    /// Loaded threads that no batch wrote, for the final decision.
    left: BTreeMap<String, LoadedThreadTurns>,
    /// State entities written by this run; an earlier run had shares of its own.
    entities: usize,
    batches: usize,
}

impl BatchedCommit {
    pub fn new(
        request: v1::CommitImportRequest,
        actor: String,
        scan: Scan,
        workspace_kinds: BTreeMap<String, WorkspaceClassification>,
    ) -> Self {
        Self {
            request,
            actor,
            scan,
            workspace_kinds,
            left: BTreeMap::new(),
            entities: 0,
            batches: 0,
        }
    }

    /// Batches that passed every check so far.
    pub fn batches(&self) -> usize {
        self.batches
    }

    /// Everything `commit_import` needs after the last batch.
    pub fn into_admitted(self) -> Admitted {
        Admitted {
            scan: Ok(self.scan),
            thread_turns: self.left,
            workspace_kinds: self.workspace_kinds,
        }
    }

    /// Writes one batch in its own transaction; the row stays staged at its revision, so a retry continues it.
    pub fn write(&mut self, tx: &mut Tx, batch: LoadedBatch) -> Result<(), Rejection> {
        let LoadedBatch { paths, mut turns } = batch;
        let meta = &self.request.meta;
        let manifest = self.request.manifest_ref.as_ref();
        let manifest = manifest
            .filter(|r| r.kind == MANIFESTS && !r.id.is_empty())
            .ok_or_else(invalid)?;
        let mut row = store::load(tx.sql(), &manifest.id, &self.actor)?;
        let staged = row.record.manifest.clone();
        // Advanced for the checks only, so they refuse with the same revisions as the final decision.
        let from = advance(&mut row, meta, State::Committed)?;
        fence_snapshot(&row, &self.scan)?;
        commit_mission(tx, &row, meta)?;

        let keep_both = keeps_both(&row);
        let plan = self.scan.migration.as_ref().ok_or_else(invalid)?;
        let committed = committed_thread_identities(tx, row.kind)?;
        let owned = find_owned_items(tx, plan, &committed, Some(&row.record.items))?;
        let scope = scope_of(plan, &paths, &turns);
        let loads = Loads {
            turns: &turns,
            scope: Some(&scope),
            loaded: Some(&paths),
            checks_all: self.batches == 0,
            entities: self.entities,
        };
        let checked = check_commit(
            tx,
            &row,
            plan,
            &owned,
            loads,
            &self.workspace_kinds,
            keep_both,
        )?;
        let index = item_index(&row);
        let items = CommitItems {
            plan,
            item_index_by_path: &index,
            eligible_flags: &checked.eligible,
            keep_both,
        };
        let created_before = row.record.created.len();
        if items.eligible_threads().next().is_some() {
            let kinds = &self.workspace_kinds;
            let project_ids = commit_projects(tx, &mut row, items, Some(&scope), kinds)?;
            commit_threads(tx, &mut row, items, &turns, &project_ids)?;
            row.state = from;
            row.record.manifest = staged;
            store::update(tx.sql(), &row, from, tx.now.timestamp_millis())?;
            let created = &row.record.created[created_before..];
            write_origins(tx, &row, created, &origin_of(&row))?;
        }

        let written = row.record.items.iter().filter(|i| i.copy_ref.is_some());
        let written: HashSet<&str> = written.map(|item| item.source_path.as_str()).collect();
        turns.retain(|path, _| !written.contains(path.as_str()));
        self.left.extend(turns);
        self.entities += checked.entities;
        self.batches += 1;
        Ok(())
    }
}

/// The threads of one batch that have something to import, and the projects they can go to.
fn scope_of<'a>(
    plan: &'a MigrationPlan,
    paths: &[String],
    turns: &BTreeMap<String, LoadedThreadTurns>,
) -> HashSet<&'a str> {
    let paths: HashSet<&str> = paths.iter().map(String::as_str).collect();
    let threads = plan.threads.iter().filter(|thread| {
        // One that is gone is kept, so that its check refuses the batch.
        paths.contains(thread.source_path.as_str())
            && turns.get(&thread.source_path).is_none_or(has_content)
    });
    let threads: Vec<_> = threads.collect();
    let projects = plan.projects.iter().filter(|project| {
        threads.iter().any(|thread| {
            thread.project_key.as_ref() == Some(&project.project_key)
                || (project.workspace_root.is_some()
                    && project.workspace_root == thread.workspace_root)
        })
    });
    let projects = projects.map(|project| project.source_path.as_str());
    let threads = threads.iter().map(|thread| thread.source_path.as_str());
    threads.chain(projects).collect()
}

/// Commits what the batches of a cancelled import already wrote, so that it can be removed as usual.
pub(in crate::import) fn settle_cancelled(
    tx: &mut Tx,
    mut row: ImportRow,
    meta: &Option<v1::CommandMeta>,
) -> Decision {
    let from = advance(&mut row, meta, State::Committed)?;
    let mut skipped = 0usize;
    for item in &mut row.record.items {
        if item.copy_ref.is_none() {
            item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
            skipped += 1;
        }
    }
    tracing::warn!(
        reason = "import_cancel_kept_written",
        import = %row.id,
        created = row.record.created.len(),
        skipped,
        "a cancelled import had already written threads; it is committed with them"
    );
    save(tx, &row, from)
}
