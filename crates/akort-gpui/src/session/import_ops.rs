//! The staged, committed and cleaned-up steps of one workspace import.

use std::collections::HashSet;

use akort_client::AkortStore;

use super::{ReceiptOutcome, WorkspaceImportOp, classify_receipt};
use crate::v1;

pub(super) fn require_completed_receipt(label: &str, receipt: &v1::Receipt) -> Result<(), String> {
    match classify_receipt(label, receipt) {
        ReceiptOutcome::Completed => Ok(()),
        ReceiptOutcome::Accepted => Err(format!("{label}: receipt accepted without completion")),
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(message),
    }
}

fn manifest_ref_from_receipt(
    label: &str,
    step: &str,
    receipt: &v1::Receipt,
    fallback: Option<&v1::Ref>,
) -> Result<v1::Ref, String> {
    if let Some(mut r) = receipt
        .result
        .clone()
        .filter(|r| r.kind == "imports" && !r.id.is_empty())
    {
        if r.revision == 0 && receipt.revision > 0 {
            r.revision = receipt.revision;
        }
        return Ok(r);
    }
    if let Some(prev) = fallback {
        let next_rev = if receipt.revision > 0 {
            receipt.revision
        } else {
            prev.revision.saturating_add(1)
        };
        return Ok(v1::Ref {
            revision: next_rev,
            ..prev.clone()
        });
    }
    Err(format!(
        "{label}: {step} receipt did not return a manifest ref"
    ))
}

async fn cancel_temp_import(
    store: &AkortStore,
    label: &str,
    temp_ref: v1::Ref,
    touched: &mut Vec<v1::Ref>,
) {
    match store.cancel_import(temp_ref.clone()).await {
        Ok(receipt) => match require_completed_receipt(label, &receipt) {
            Ok(()) => {
                if let Ok(r) = manifest_ref_from_receipt(label, "cancel", &receipt, Some(&temp_ref))
                {
                    touched.push(r);
                }
            }
            Err(reason) => {
                tracing::warn!(%label, manifest_id = %temp_ref.id, %reason, "cleanup cancel of temporary import manifest did not complete");
            }
        },
        Err(error) => {
            tracing::warn!(%label, manifest_id = %temp_ref.id, %error, "cleanup cancel of temporary import manifest failed");
        }
    }
}

pub(super) async fn execute_workspace_import_op(
    store: &AkortStore,
    env_id: &str,
    op: WorkspaceImportOp,
    touched: &mut Vec<v1::Ref>,
) -> Result<(), String> {
    match op {
        WorkspaceImportOp::StageAndCommit {
            label,
            manifest_ref,
            selected_item_ids,
            policy,
        } => {
            let staged = store
                .stage_import_selected(manifest_ref.clone(), policy, selected_item_ids)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &staged)?;
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&manifest_ref))?;
            touched.push(staged_ref.clone());
            let committed = store
                .commit_import(staged_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &committed)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "commit",
                &committed,
                Some(&staged_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::CommitStaged {
            label,
            manifest_ref,
        } => {
            let committed = store
                .commit_import(manifest_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &committed)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "commit",
                &committed,
                Some(&manifest_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::RestageAndCommit {
            label,
            manifest_ref,
            source_ref,
            selected_source_paths,
            policy,
        } => {
            let expected_paths: std::collections::BTreeSet<&str> = selected_source_paths
                .iter()
                .map(String::as_str)
                .filter(|p| !p.is_empty())
                .collect();
            if expected_paths.is_empty() {
                return Err(format!("{label}: no selected source paths to restage"));
            }
            let previewed = store
                .preview_import(source_ref)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &previewed)?;
            let new_manifest_ref = manifest_ref_from_receipt(&label, "preview", &previewed, None)?;
            touched.push(new_manifest_ref.clone());
            let listed = match store.import_items(new_manifest_ref.clone()).await {
                Ok(listed) => listed,
                Err(e) => {
                    cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                    return Err(format!("{label}: {e}"));
                }
            };
            let mut matched_ids = Vec::new();
            let mut seen_ids = HashSet::new();
            let mut matched_paths = std::collections::BTreeSet::new();
            for item in &listed.rows {
                if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32) {
                    continue;
                }
                if expected_paths.contains(item.source_path.as_str())
                    && let Some(id) = item
                        .r#ref
                        .as_ref()
                        .map(|r| r.id.as_str())
                        .filter(|id| !id.is_empty())
                {
                    matched_paths.insert(item.source_path.as_str());
                    if seen_ids.insert(id.to_owned()) {
                        matched_ids.push(id.to_owned());
                    }
                }
            }
            if matched_paths.len() < expected_paths.len() {
                let missing = expected_paths.len() - matched_paths.len();
                cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                return Err(format!(
                    "{label}: Refreshed source is missing {missing} selected item(s); original staged import was preserved"
                ));
            }
            let staged = match store
                .stage_import_selected(new_manifest_ref.clone(), policy, matched_ids)
                .await
            {
                Ok(receipt) => match require_completed_receipt(&label, &receipt) {
                    Ok(()) => receipt,
                    Err(err) => {
                        cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                        return Err(err);
                    }
                },
                Err(e) => {
                    cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                    return Err(format!("{label}: {e}"));
                }
            };
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&new_manifest_ref))?;
            touched.push(staged_ref.clone());
            let committed = match store.commit_import(staged_ref.clone()).await {
                Ok(receipt) => match require_completed_receipt(&label, &receipt) {
                    Ok(()) => receipt,
                    Err(err) => {
                        cancel_temp_import(store, &label, staged_ref, touched).await;
                        return Err(err);
                    }
                },
                Err(e) => {
                    cancel_temp_import(store, &label, staged_ref, touched).await;
                    return Err(format!("{label}: {e}"));
                }
            };
            let committed_ref =
                manifest_ref_from_receipt(&label, "commit", &committed, Some(&staged_ref))?;
            touched.push(committed_ref.clone());
            let committed_items = store
                .import_items(committed_ref.clone())
                .await
                .map_err(|e| {
                    format!(
                        "{label}: failed to verify committed items ({e}); original staged import was preserved"
                    )
                })?;
            if !committed_items.complete {
                return Err(format!(
                    "{label}: committed item list was truncated; original staged import was preserved"
                ));
            }
            let confirmed_paths: std::collections::BTreeSet<&str> = committed_items
                .rows
                .iter()
                .filter(|item| {
                    item.selected != Some(false)
                        && match item
                            .disposition
                            .and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok())
                        {
                            Some(
                                v1::ImportItemDisposition::Imported
                                | v1::ImportItemDisposition::Duplicate,
                            ) => true,
                            Some(v1::ImportItemDisposition::Skipped) => {
                                item.verified_existing_copy == Some(true)
                            }
                            _ => false,
                        }
                })
                .map(|item| item.source_path.as_str())
                .collect();
            let unconfirmed = expected_paths
                .iter()
                .filter(|p| !confirmed_paths.contains(*p))
                .count();
            if unconfirmed > 0 {
                return Err(format!(
                    "{label}: committed replacement skipped or omitted {unconfirmed} selected item(s); original staged import was preserved"
                ));
            }
            let cancelled = store
                .cancel_import(manifest_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &cancelled)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "cancel",
                &cancelled,
                Some(&manifest_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::ImportLocalRepo {
            label,
            canonical_path,
        } => {
            let source_kind = if std::path::Path::new(&canonical_path).join(".git").exists() {
                "repo"
            } else {
                "dir"
            };
            let source_ref = v1::Ref {
                kind: source_kind.to_owned(),
                id: canonical_path,
                revision: 0,
                environment_id: env_id.to_owned(),
            };
            let previewed = store
                .preview_import(source_ref)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &previewed)?;
            let manifest_ref = manifest_ref_from_receipt(&label, "preview", &previewed, None)?;
            touched.push(manifest_ref.clone());
            let staged = store
                .stage_import(manifest_ref.clone(), v1::DuplicatePolicy::Skip)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &staged)?;
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&manifest_ref))?;
            touched.push(staged_ref.clone());
            let committed = store
                .commit_import(staged_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &committed)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "commit",
                &committed,
                Some(&staged_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::CancelUnselectedManifest {
            label,
            manifest_ref,
        } => {
            let cancelled = store
                .cancel_import(manifest_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &cancelled)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "cancel",
                &cancelled,
                Some(&manifest_ref),
            )?);
            Ok(())
        }
    }
}
