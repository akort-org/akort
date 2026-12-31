//! Runs one history op against its manifest as the host has it now, not as it was when the op was made.

use std::collections::{BTreeMap, BTreeSet};

use akort_client::StoreSnapshot;

use super::history_import::wanted_paths;
use super::import_ops::{ImportProgress, committed_items, finish_restage, is_imported};
use super::import_outcome::{CommitState, Earlier, ImportHost, Manifests, commit_state, status_of};
use super::{WorkspaceImportOp, execute_workspace_import_op};
use crate::v1;

const REMOVED: &str = "this import was removed; scan the source again to import it";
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
    host: &ImportHost,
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
    let items = committed_items(host, current, progress).await?;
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

/// Whether an earlier run of a restage left a replacement to go on with, so that nothing is imported twice.
fn replacement_to_finish(
    op: &WorkspaceImportOp,
    imports: &Manifests,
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
    let is_proven = progress.committed.as_ref() == Some(&staged.id);
    let found = look_up(imports, &staged.id, progress)?;
    let is_committed = match commit_state(found, is_proven) {
        CommitState::Committed => true,
        CommitState::Open => false,
        CommitState::Removed => {
            progress.is_over = true;
            return Err(REMOVED.to_owned());
        }
        CommitState::Never => {
            progress.replacement = None;
            return Ok(None);
        }
    };
    if is_committed {
        progress.committed = Some(staged.id);
    }
    let old = look_up(imports, &seen.id, progress)?;
    let old = match (old.and_then(status_of), old.and_then(|m| m.r#ref.clone())) {
        (Some(v1::ImportStatus::Staged), Some(old)) if is_same_revision(&old, seen) => Some(old),
        (Some(v1::ImportStatus::Staged | v1::ImportStatus::Previewed), _) => {
            return Err(CHANGED.to_owned());
        }
        // The old one is gone, but only a committed replacement makes up for it.
        _ if is_committed || progress.has_cancelled_original => None,
        _ => return Ok(None),
    };
    let label = label.clone();
    Ok(Some(Remaining::FinishRestage { label, old }))
}

/// Looks a manifest up in what the host just listed, and notes whether that was an answer.
fn look_up<'a>(
    listed: &'a Manifests,
    id: &str,
    progress: &mut ImportProgress,
) -> Result<Option<&'a v1::ImportManifest>, String> {
    let found = listed.get(id);
    progress.unanswered = found.is_err();
    found.map_err(|error| format!("the import could not be read again: {error}"))
}

/// What is left of `op` when `committed` have already imported a part of its source. Skip never copies twice.
async fn without_imported(
    host: &ImportHost,
    op: WorkspaceImportOp,
    (current, status): (&v1::Ref, Option<v1::ImportStatus>),
    committed: &[String],
    progress: &mut ImportProgress,
) -> Result<WorkspaceImportOp, String> {
    let policy = v1::DuplicatePolicy::Skip;
    let op = match op {
        WorkspaceImportOp::StageAndCommit {
            label,
            manifest_ref,
            selected_item_ids,
            ..
        } if status == Some(v1::ImportStatus::Previewed) => {
            return Ok(WorkspaceImportOp::StageAndCommit {
                label,
                manifest_ref,
                selected_item_ids,
                policy,
            });
        }
        op => op,
    };
    let source_ref = progress.source.clone();
    let source_ref = source_ref.ok_or_else(|| "the import names no source any more".to_owned())?;
    let items = committed_items(host, current.clone(), progress).await?;
    let wanted = wanted_paths(&op, &items.iter().collect::<Vec<_>>());
    let mut left = wanted.ok_or_else(|| CHANGED.to_owned())?;
    for id in committed {
        let earlier = v1::Ref {
            id: id.clone(),
            revision: 0,
            ..current.clone()
        };
        let items = committed_items(host, earlier, progress).await?;
        for item in items.iter().filter(|item| is_imported(item)) {
            left.remove(&item.source_path);
        }
        progress.committed = Some(id.clone());
    }
    let label = op.label().to_owned();
    let manifest_ref = current.clone();
    Ok(match left.is_empty() {
        true => WorkspaceImportOp::CancelUnselectedManifest {
            label,
            manifest_ref,
        },
        false => WorkspaceImportOp::RestageAndCommit {
            label,
            manifest_ref,
            source_ref,
            selected_source_paths: left.into_iter().collect(),
            policy,
        },
    })
}

/// Gives every earlier commit from the source of `op` an outcome before anything else is committed from there, and returns what is left to import.
async fn settle_source(
    host: &ImportHost,
    op: WorkspaceImportOp,
    imports: &mut Manifests,
    progress: &mut ImportProgress,
) -> Result<WorkspaceImportOp, String> {
    let Some(id) = op.manifest_ref().map(|r| r.id.clone()) else {
        return Ok(op);
    };
    let is_restage = matches!(op, WorkspaceImportOp::RestageAndCommit { .. });
    let row = look_up(imports, &id, progress)?;
    let listed = row.and_then(|row| row.source_ref.clone());
    progress.source = match &op {
        WorkspaceImportOp::RestageAndCommit { source_ref, .. } => Some(source_ref.clone()),
        _ => listed,
    };
    if op.is_cleanup() {
        return Ok(op);
    }
    let own = progress.replacement.as_ref().map(|r| r.staged.id.clone());
    let mut keep: Vec<&str> = own.as_deref().into_iter().collect();
    if !is_restage {
        // Its own commit is simply sent again: the host applies it once.
        keep.push(&id);
    }
    // What the first look found is part of `instead` already.
    let target = progress.instead.is_none().then_some(id.as_str());
    let earlier = host.settle_earlier(progress.source.as_ref(), target, &keep);
    let earlier = earlier.await.map_err(|earlier| {
        progress.unanswered = earlier == Earlier::Open;
        earlier.to_string()
    })?;
    if !earlier.called_off.is_empty() {
        progress.has_cancelled_original |= earlier.called_off.contains(&id);
        *imports = list(host, progress).await?;
    }
    let committed: Vec<String> = earlier.committed.into_iter().filter(|c| *c != id).collect();
    let row = look_up(imports, &id, progress)?;
    let current = row.and_then(|row| Some((row.r#ref.clone()?, status_of(row))));
    let Some((current, status)) = current.filter(|_| !committed.is_empty()) else {
        return Ok(op);
    };
    if status == Some(v1::ImportStatus::Committed) {
        return Ok(op);
    }
    let left = without_imported(host, op, (&current, status), &committed, progress).await?;
    // An earlier import may have cancelled it by now, which is what this one would do too.
    progress.has_cancelled_original |= status == Some(v1::ImportStatus::Cancelled);
    progress.instead = Some(left.clone());
    for id in &committed {
        host.sent().acknowledge(id);
    }
    Ok(left)
}

async fn list(host: &ImportHost, progress: &mut ImportProgress) -> Result<Manifests, String> {
    let listed = host.manifests().await;
    progress.unanswered = listed.as_ref().is_err_and(|error| error.is_transport());
    listed.map_err(|error| format!("the import could not be read again: {error}"))
}

/// Reads the manifest again to find out what is left to do.
async fn reconcile(
    host: &ImportHost,
    op: WorkspaceImportOp,
    progress: &mut ImportProgress,
) -> Result<Remaining, String> {
    let id = match op.manifest_ref() {
        Some(manifest_ref) => manifest_ref.id.clone(),
        None => return Err("a folder has no history to import".to_owned()),
    };
    let mut imports = list(host, progress).await?;
    let op = settle_source(host, op, &mut imports, progress).await?;
    if let Some(remaining) = replacement_to_finish(&op, &imports, progress)? {
        return Ok(remaining);
    }
    let Some(manifest) = look_up(&imports, &id, progress)? else {
        return match op.is_cleanup() {
            true => Ok(Remaining::Nothing),
            false => {
                progress.is_over = true;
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
            check_committed(host, &op, progress, current).await?;
        }
        return Ok(Remaining::Nothing);
    }
    if status == Some(v1::ImportStatus::Previewed)
        && is_import_of_everything(&op)
        && progress.everything.is_none()
    {
        match host.import_items(current.clone()).await {
            Ok(listed) if listed.complete => {
                progress.everything = everything_previewed(&op, &host.snapshot());
            }
            Ok(_) => {
                tracing::warn!(manifest_id = %id, "the previewed items were listed only in part")
            }
            Err(error) => {
                tracing::warn!(manifest_id = %id, %error, "the previewed items could not be read");
            }
        }
    }
    if progress.has_cancelled_original
        && status == Some(v1::ImportStatus::Cancelled)
        && matches!(op, WorkspaceImportOp::RestageAndCommit { .. })
    {
        return Ok(Remaining::Submit(op));
    }
    if op.is_cleanup() && progress.instead.is_some() && status == Some(v1::ImportStatus::Staged) {
        // Everything wanted is imported already, so only the original is left to cancel.
        return Ok(Remaining::Submit(op.with_manifest_ref(current)));
    }
    progress.is_over = !op.is_cleanup()
        && matches!(
            status,
            Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed)
        );
    let own_stage = progress.own_stage.as_ref();
    remaining_op(op, own_stage, status, current)
}

/// Runs what is left of `op`; `progress` comes from an earlier run of the same import, if there was one.
pub(super) async fn run_history_op(
    host: &ImportHost,
    env_id: &str,
    op: WorkspaceImportOp,
    mut progress: ImportProgress,
) -> (Result<(), String>, ImportProgress) {
    let op = progress.instead.clone().unwrap_or(op);
    let manifest_id = op.manifest_ref().map(|r| r.id.clone());
    progress.touched = op.manifest_ref().cloned().into_iter().collect();
    let result = match reconcile(host, op, &mut progress).await {
        Ok(Remaining::Submit(op)) => {
            execute_workspace_import_op(host, env_id, op, &mut progress).await
        }
        Ok(Remaining::FinishRestage { label, old }) => {
            finish_restage(host, &label, old, &mut progress).await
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
    host: ImportHost,
    touched: Vec<v1::Ref>,
) -> Result<(), String> {
    let mut is_answering = true;
    if let Err(error) = host.manifests().await {
        is_answering = !error.is_transport();
        tracing::warn!(%error, "imports could not be read back");
    }
    let touched: BTreeMap<String, v1::Ref> =
        touched.into_iter().map(|r| (r.id.clone(), r)).collect();
    for (manifest_id, manifest_ref) in touched {
        if !is_answering {
            tracing::warn!(%manifest_id, "skipped reading import items back from a host that does not answer");
            continue;
        }
        if let Err(error) = host.import_items(manifest_ref).await {
            is_answering = !error.is_transport();
            tracing::warn!(%error, %manifest_id, "import items could not be read back");
        }
    }
    let read = match host.refresh_projects().await {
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
