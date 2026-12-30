//! Runs one history op against its manifest as the host has it now, not as it was when the op was made.

use std::collections::BTreeMap;

use akort_client::AkortStore;

use super::import_ops::{ImportProgress, finish_restage};
use super::{WorkspaceImportOp, execute_workspace_import_op};
use crate::v1;

const CHANGED: &str = "the selection was changed elsewhere; review it and import again";
const OTHER_SELECTION: &str =
    "another selection of this import was imported already; preview the source again for the rest";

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
        (Some(v1::ImportStatus::Removed), _) => {
            Err("this import was removed; scan the source again to import it".to_owned())
        }
        (_, ImportLocalRepo { .. }) => Err("a folder has no history to import".to_owned()),
        (Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged), _) => {
            Err(CHANGED.to_owned())
        }
        (status, _) => Err(format!("the import is in an unexpected state: {status:?}")),
    }
}

/// Fails unless a committed manifest holds what `op` was going to import.
async fn check_committed(
    store: &AkortStore,
    op: &WorkspaceImportOp,
    own_stage: Option<&v1::Ref>,
    current: v1::Ref,
) -> Result<(), String> {
    let staged = match op {
        WorkspaceImportOp::CancelUnselectedManifest { .. } => return Ok(()),
        WorkspaceImportOp::CommitStaged { manifest_ref, .. } => Some(manifest_ref),
        _ => own_stage,
    };
    // A commit is the one step after its stage.
    if staged.is_some_and(|staged| staged.revision.saturating_add(1) == current.revision) {
        return Ok(());
    }
    let (ids, paths): (&[String], &[String]) = match op {
        WorkspaceImportOp::StageAndCommit {
            selected_item_ids, ..
        } => (selected_item_ids, &[]),
        WorkspaceImportOp::RestageAndCommit {
            selected_source_paths,
            ..
        } => (&[], selected_source_paths),
        _ => return Err(CHANGED.to_owned()),
    };
    let listed = store
        .import_items(current)
        .await
        .map_err(|error| format!("the imported items could not be read: {error}"))?;
    if !listed.complete {
        return Err("the list of imported items ended early".to_owned());
    }
    let imported = || listed.rows.iter().filter(|i| i.selected != Some(false));
    let has_id = |id: &String| imported().any(|i| i.r#ref.as_ref().is_some_and(|r| r.id == *id));
    let has_path = |path: &String| imported().any(|i| i.source_path == *path);
    if ids.iter().all(has_id) && paths.iter().all(has_path) {
        Ok(())
    } else {
        Err(OTHER_SELECTION.to_owned())
    }
}

fn status_of(manifest: &v1::ImportManifest) -> Option<v1::ImportStatus> {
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
    let found = imports.get(&staged.id)?;
    let is_committed = match found.and_then(status_of) {
        Some(v1::ImportStatus::Committed) => true,
        Some(v1::ImportStatus::Staged) => false,
        _ => {
            progress.replacement = None;
            return Ok(None);
        }
    };
    if is_committed {
        progress.committed = Some(staged.id);
    }
    let old = imports.get(&seen.id)?;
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

/// The manifests as just read from the host.
struct Imports {
    snapshot: std::sync::Arc<akort_client::StoreSnapshot>,
    is_complete: bool,
}

impl Imports {
    async fn read(store: &AkortStore) -> Result<Self, String> {
        let listed = store.refresh_imports().await;
        let listed =
            listed.map_err(|error| format!("the import could not be read again: {error}"))?;
        Ok(Self {
            snapshot: store.snapshot(),
            is_complete: listed.complete,
        })
    }

    /// `None` only if the host has no such manifest.
    fn get(&self, id: &str) -> Result<Option<&v1::ImportManifest>, String> {
        match self.snapshot.import_manifests.get(id) {
            None if !self.is_complete => {
                Err("the list of imports ended early and does not show this one".to_owned())
            }
            found => Ok(found),
        }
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
    let imports = Imports::read(store).await?;
    if let Some(remaining) = replacement_to_finish(&op, &imports, progress)? {
        return Ok(remaining);
    }
    let Some(manifest) = imports.get(&id)? else {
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
    let own_stage = progress.own_stage.as_ref();
    if status == Some(v1::ImportStatus::Committed) {
        check_committed(store, &op, own_stage, current).await?;
        if !op.is_cleanup() {
            progress.committed = Some(id);
        }
        return Ok(Remaining::Nothing);
    }
    remaining_op(op, own_stage, status, current)
}

/// Runs what is left of `op`; `progress` comes from an earlier run of the same import, if there was one.
pub(super) async fn run_history_op(
    store: &AkortStore,
    env_id: &str,
    op: WorkspaceImportOp,
    mut progress: ImportProgress,
) -> (Result<(), String>, ImportProgress) {
    let manifest_id = op.manifest_ref().map(|r| r.id.clone());
    progress.touched = op.manifest_ref().cloned().into_iter().collect();
    let result = match reconcile(store, op, &mut progress).await {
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
