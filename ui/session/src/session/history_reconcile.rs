//! Runs one history op against its manifest as the host has it now, not as it was when the op was made.

use std::collections::{BTreeMap, BTreeSet};

use akort_client::{AkortStore, PagedList, StoreSnapshot};

use super::import_ops::{ImportProgress, committed_items, finish_restage, is_imported};
use super::{WorkspaceImportOp, execute_workspace_import_op};
use crate::v1;

const REMOVED: &str = "this import was removed; scan the source again to import it";
const COMMIT_IS_GONE: &str =
    "the host no longer shows this import as committed; retry to import it";
const CHANGED: &str = "the selection was changed elsewhere; review it and import again";
const NOT_ALL_IMPORTED: &str = "this import was committed without some of the selected items; preview the source again to see them";
const SELECTION_UNKNOWN: &str = "it was imported elsewhere and what was selected is no longer known; preview the source again to compare";

/// What a run still has to do.
enum Remaining {
    Nothing,
    Submit(WorkspaceImportOp),
    /// The replacement of an earlier run is there; `old` still waits to be cancelled.
    FinishRestage {
        label: String,
        old: Option<v1::Ref>,
    },
}

fn is_same_revision(a: &v1::Ref, b: &v1::Ref) -> bool {
    (&a.id, a.revision) == (&b.id, b.revision)
}

/// What is left to do for `op` while its manifest is neither committed nor gone.
fn remaining_op(
    op: WorkspaceImportOp,
    own_stage: Option<&v1::Ref>,
    status: Option<v1::ImportStatus>,
    current: v1::Ref,
) -> Result<Remaining, String> {
    use WorkspaceImportOp::{
        CancelUnselectedManifest, CommitStaged, ImportLocalRepo, RestageAndCommit, StageAndCommit,
    };
    match (status, op) {
        (
            Some(v1::ImportStatus::Previewed),
            op @ (StageAndCommit { .. } | CancelUnselectedManifest { .. }),
        ) => Ok(Remaining::Submit(op.with_manifest_ref(current))),
        // The host tells neither who staged a manifest nor under which policy, so only a known revision counts.
        (Some(v1::ImportStatus::Staged), StageAndCommit { label, .. })
            if own_stage.is_some_and(|own| is_same_revision(own, &current)) =>
        {
            Ok(Remaining::Submit(CommitStaged {
                label,
                manifest_ref: current,
            }))
        }
        // A restage cancels the old manifest at its end, so that one must still be what the user saw.
        (Some(v1::ImportStatus::Staged), op @ (CommitStaged { .. } | RestageAndCommit { .. }))
            if op
                .manifest_ref()
                .is_some_and(|seen| is_same_revision(seen, &current)) =>
        {
            Ok(Remaining::Submit(op))
        }
        (
            Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed),
            CancelUnselectedManifest { .. },
        ) => Ok(Remaining::Nothing),
        (Some(v1::ImportStatus::Cancelled), _) => {
            Err("this import was cancelled; scan the source again to import it".to_owned())
        }
        (Some(v1::ImportStatus::Removed), _) => Err(REMOVED.to_owned()),
        (_, ImportLocalRepo { .. }) => Err("a folder has no history to import".to_owned()),
        (Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged), _) => {
            Err(CHANGED.to_owned())
        }
        (status, _) => Err(format!("the import is in an unexpected state: {status:?}")),
    }
}

fn is_import_of_everything(op: &WorkspaceImportOp) -> bool {
    matches!(op, WorkspaceImportOp::StageAndCommit { selected_item_ids, .. } if selected_item_ids.is_empty())
}

/// What an import of everything covers, as long as `snapshot` still shows its manifest previewed.
pub(super) fn everything_previewed(
    op: &WorkspaceImportOp,
    snapshot: &StoreSnapshot,
) -> Option<BTreeSet<String>> {
    let id = &op
        .manifest_ref()
        .filter(|_| is_import_of_everything(op))?
        .id;
    let status = snapshot.import_manifests.get(id).and_then(status_of);
    if status != Some(v1::ImportStatus::Previewed) {
        return None;
    }
    let items = snapshot.import_items_for_manifest(id);
    let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
    let wanted = items.iter().filter(|item| item.disposition != skipped);
    let wanted = wanted.map(|item| item.source_path.clone()).collect();
    (!items.is_empty()).then_some(wanted)
}

/// Fails unless a committed manifest holds what `op` was going to import.
async fn check_committed(
    store: &AkortStore,
    op: &WorkspaceImportOp,
    progress: &mut ImportProgress,
    current: v1::Ref,
) -> Result<(), String> {
    use WorkspaceImportOp::{CommitStaged, RestageAndCommit, StageAndCommit};
    // A commit is the one step after its stage, and it keeps what the stage selected.
    let is_next = |staged: &v1::Ref| staged.revision.saturating_add(1) == current.revision;
    if matches!(op, CommitStaged { manifest_ref, .. } if !is_next(manifest_ref)) {
        return Err(CHANGED.to_owned());
    }
    let items = committed_items(store, current, progress).await?;
    let imported = || items.iter().filter(|item| is_imported(item));
    let has_path = |path: &String| imported().any(|item| item.source_path == *path);
    let has_id =
        |id: &String| imported().any(|item| item.r#ref.as_ref().is_some_and(|r| r.id == *id));
    let missing = match op {
        CommitStaged { .. } => {
            let mut staged = items.iter().filter(|item| item.selected != Some(false));
            staged.any(|item| !is_imported(item))
        }
        StageAndCommit { .. } if is_import_of_everything(op) => {
            let everything = progress.everything.as_ref();
            let everything = everything.ok_or_else(|| SELECTION_UNKNOWN.to_owned())?;
            !everything.iter().all(has_path)
        }
        StageAndCommit {
            selected_item_ids, ..
        } => !selected_item_ids.iter().all(has_id),
        RestageAndCommit {
            selected_source_paths,
            ..
        } => !selected_source_paths.iter().all(has_path),
        WorkspaceImportOp::ImportLocalRepo { .. }
        | WorkspaceImportOp::CancelUnselectedManifest { .. } => false,
    };
    match missing {
        true => Err(NOT_ALL_IMPORTED.to_owned()),
        false => Ok(()),
    }
}

pub(super) fn status_of(manifest: &v1::ImportManifest) -> Option<v1::ImportStatus> {
    let raw = manifest.status?;
    v1::ImportStatus::try_from(raw).ok()
}

/// Whether an earlier run of a restage left a replacement to go on with, so that nothing is imported twice.
fn replacement_to_finish(
    op: &WorkspaceImportOp,
    imports: &Imports,
    progress: &mut ImportProgress,
) -> Result<Option<Remaining>, String> {
    let WorkspaceImportOp::RestageAndCommit {
        label,
        manifest_ref: seen,
        ..
    } = op
    else {
        return Ok(None);
    };
    let Some(replacement) = &progress.replacement else {
        return Ok(None);
    };
    let staged = replacement.staged.clone();
    let found = imports.get(&staged.id, progress)?;
    let is_committed = match found.and_then(status_of) {
        Some(v1::ImportStatus::Committed) => true,
        Some(v1::ImportStatus::Staged) => false,
        // Only a committed import can be removed.
        Some(v1::ImportStatus::Removed) => {
            progress.is_over = true;
            return Err(REMOVED.to_owned());
        }
        _ => {
            progress.replacement = None;
            return Ok(None);
        }
    };
    if is_committed {
        progress.committed = Some(staged.id);
    }
    let old = imports.get(&seen.id, progress)?;
    let old = match (old.and_then(status_of), old.and_then(|m| m.r#ref.clone())) {
        (Some(v1::ImportStatus::Staged), Some(old)) if is_same_revision(&old, seen) => Some(old),
        (Some(v1::ImportStatus::Staged | v1::ImportStatus::Previewed), _) => {
            return Err(CHANGED.to_owned());
        }
        // The old one is gone, but only a committed replacement makes up for it.
        _ if is_committed => None,
        _ => return Ok(None),
    };
    let label = label.clone();
    Ok(Some(Remaining::FinishRestage { label, old }))
}

/// The manifests one listing showed; rows the store had before say nothing about now.
pub(super) struct Imports(PagedList<v1::ImportManifest>);

impl Imports {
    pub(super) async fn read(
        store: &AkortStore,
        progress: &mut ImportProgress,
    ) -> Result<Self, String> {
        let listed = store.refresh_imports().await;
        progress.note_list(&listed);
        listed
            .map(Self)
            .map_err(|error| format!("the import could not be read again: {error}"))
    }

    /// `None` only if the host has no such manifest; a list that ended early still answers for those it shows.
    pub(super) fn get(
        &self,
        id: &str,
        progress: &mut ImportProgress,
    ) -> Result<Option<&v1::ImportManifest>, String> {
        let is_it = |row: &&v1::ImportManifest| row.r#ref.as_ref().is_some_and(|r| r.id == id);
        let found = self.0.rows.iter().find(is_it);
        progress.unanswered = found.is_none() && !self.0.complete;
        if progress.unanswered {
            return Err("the list of imports ended early and does not show this one".to_owned());
        }
        Ok(found)
    }
}

/// Reads the manifest again to find out what is left to do.
async fn reconcile(
    store: &AkortStore,
    op: WorkspaceImportOp,
    progress: &mut ImportProgress,
) -> Result<Remaining, String> {
    let id = match op.manifest_ref() {
        Some(manifest_ref) => manifest_ref.id.clone(),
        None => return Err("a folder has no history to import".to_owned()),
    };
    let imports = Imports::read(store, progress).await?;
    if let Some(remaining) = replacement_to_finish(&op, &imports, progress)? {
        return Ok(remaining);
    }
    let Some(manifest) = imports.get(&id, progress)? else {
        return match op.is_cleanup() {
            true => Ok(Remaining::Nothing),
            false => {
                Err("this import no longer exists; scan the source again to import it".to_owned())
            }
        };
    };
    let status = status_of(manifest);
    let current = manifest.r#ref.clone();
    let current = current.ok_or_else(|| "the import has no reference any more".to_owned())?;
    if status == Some(v1::ImportStatus::Committed) {
        if !op.is_cleanup() {
            // The host did commit it, whether or not that covers the selection.
            progress.committed = Some(id);
            check_committed(store, &op, progress, current).await?;
        }
        return Ok(Remaining::Nothing);
    }
    if status == Some(v1::ImportStatus::Previewed)
        && is_import_of_everything(&op)
        && progress.everything.is_none()
    {
        match store.import_items(current.clone()).await {
            Ok(listed) if listed.complete => {
                progress.everything = everything_previewed(&op, &store.snapshot());
            }
            Ok(_) => {
                tracing::warn!(manifest_id = %id, "the previewed items were listed only in part")
            }
            Err(error) => {
                tracing::warn!(manifest_id = %id, %error, "the previewed items could not be read");
            }
        }
    }
    let own_stage = progress.own_stage.as_ref();
    remaining_op(op, own_stage, status, current)
}

/// Runs what is left of `op`; `progress` comes from an earlier run of the same import, if there was one. With `only_finish` it checks and cancels, but previews, stages and commits nothing.
pub(super) async fn run_history_op(
    store: &AkortStore,
    env_id: &str,
    op: WorkspaceImportOp,
    mut progress: ImportProgress,
    only_finish: bool,
) -> (Result<(), String>, ImportProgress) {
    let manifest_id = op.manifest_ref().map(|r| r.id.clone());
    progress.touched = op.manifest_ref().cloned().into_iter().collect();
    let result = match reconcile(store, op, &mut progress).await {
        // The host no longer has the commit, as after a restored backup; only the user can ask for a new one.
        Ok(Remaining::Submit(_)) if only_finish => Err(COMMIT_IS_GONE.to_owned()),
        Ok(Remaining::FinishRestage { .. }) if only_finish && !progress.is_replaced() => {
            Err(COMMIT_IS_GONE.to_owned())
        }
        Ok(Remaining::Submit(op)) => {
            execute_workspace_import_op(store, env_id, op, &mut progress).await
        }
        Ok(Remaining::FinishRestage { label, old }) => {
            finish_restage(store, &label, old, &mut progress).await
        }
        Ok(Remaining::Nothing) => {
            tracing::info!(?manifest_id, "nothing is left to do for this import");
            Ok(())
        }
        Err(reason) => Err(reason),
    };
    (result, progress)
}

/// Reads back what imports changed; only the project list decides the result, the rest is logged.
pub(super) async fn refresh_imported(
    store: AkortStore,
    touched: Vec<v1::Ref>,
) -> Result<(), String> {
    if let Err(error) = store.refresh_imports().await {
        tracing::warn!(%error, "imports could not be read back");
    }
    let touched: BTreeMap<String, v1::Ref> =
        touched.into_iter().map(|r| (r.id.clone(), r)).collect();
    for (manifest_id, manifest_ref) in touched {
        if let Err(error) = store.import_items(manifest_ref).await {
            tracing::warn!(%error, %manifest_id, "import items could not be read back");
        }
    }
    let read = match store.refresh_projects().await {
        Ok(listed) if listed.complete => Ok(()),
        Ok(listed) => Err(format!(
            "the list ended early, after {} projects",
            listed.rows.len()
        )),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = &read {
        tracing::warn!(%error, "projects could not be read back after an import");
    }
    read
}
