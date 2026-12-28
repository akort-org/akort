//! The staged, committed and cleaned-up steps of one workspace import.

use std::collections::{BTreeSet, HashSet};

use akort_client::AkortStore;
use akort_proto::{
    onboarding::normalize_workspace_key,
    worktree::{ResolvedWorkspace, collect_known_workspace_roots, resolve_workspace_path},
};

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

fn reconcile_project_source_paths<'a>(
    expected_paths: &BTreeSet<&'a str>,
    old_rows: &[v1::ImportItem],
    refreshed_rows: &'a [v1::ImportItem],
    matched_paths: &mut BTreeSet<&'a str>,
    confirm_paths: &mut BTreeSet<&'a str>,
    seen_ids: &mut HashSet<String>,
    matched_ids: &mut Vec<String>,
) {
    let old_known_roots = collect_known_workspace_roots(
        old_rows
            .iter()
            .filter(|item| item.disposition != Some(v1::ImportItemDisposition::Skipped as i32))
            .filter_map(|item| item.workspace_root.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    );

    for &expected in expected_paths {
        if matched_paths.contains(expected) || !expected.starts_with("project:") {
            continue;
        }
        let Some(old_ws) = old_rows
            .iter()
            .find(|item| {
                item.disposition != Some(v1::ImportItemDisposition::Skipped as i32)
                    && item.source_path == expected
            })
            .and_then(|item| item.workspace_root.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let ResolvedWorkspace::Canonical(resolved_root) =
            resolve_workspace_path(old_ws, &old_known_roots)
        else {
            continue;
        };
        let Some(target_key) = normalize_workspace_key(&resolved_root) else {
            continue;
        };
        let old_key = normalize_workspace_key(old_ws);
        if old_key.as_deref() == Some(target_key.as_str()) {
            continue;
        }
        let matches: Vec<(&v1::ImportItem, &str)> = refreshed_rows
            .iter()
            .filter_map(|item| {
                if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
                    || item.item_kind.as_deref() != Some("project")
                    || item
                        .workspace_root
                        .as_deref()
                        .and_then(normalize_workspace_key)
                        .as_deref()
                        != Some(target_key.as_str())
                {
                    return None;
                }
                let id = item
                    .r#ref
                    .as_ref()
                    .map(|r| r.id.as_str())
                    .filter(|id| !id.is_empty())?;
                Some((item, id))
            })
            .collect();
        if matches.len() != 1 {
            continue;
        }
        let (refreshed, id) = matches[0];
        matched_paths.insert(expected);
        confirm_paths.insert(if refreshed.source_path.is_empty() {
            expected
        } else {
            refreshed.source_path.as_str()
        });
        if seen_ids.insert(id.to_owned()) {
            matched_ids.push(id.to_owned());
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
            let mut matched_paths = BTreeSet::new();
            let mut confirm_paths = BTreeSet::new();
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
                    confirm_paths.insert(item.source_path.as_str());
                    if seen_ids.insert(id.to_owned()) {
                        matched_ids.push(id.to_owned());
                    }
                }
            }
            if matched_paths.len() < expected_paths.len()
                && expected_paths.iter().any(|p| p.starts_with("project:"))
            {
                match store.import_items(manifest_ref.clone()).await {
                    Ok(old_listed) => {
                        reconcile_project_source_paths(
                            &expected_paths,
                            &old_listed.rows,
                            &listed.rows,
                            &mut matched_paths,
                            &mut confirm_paths,
                            &mut seen_ids,
                            &mut matched_ids,
                        );
                    }
                    Err(error) => {
                        tracing::debug!(%label, manifest_id = %manifest_ref.id, %error, "failed to load original staged import items for worktree project reconciliation");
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
            let unconfirmed = confirm_paths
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, kind: &str, source_path: &str, ws: &str) -> v1::ImportItem {
        v1::ImportItem {
            r#ref: Some(v1::Ref {
                kind: "import_items".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            }),
            source_path: source_path.to_owned(),
            item_kind: Some(kind.to_owned()),
            workspace_root: Some(ws.to_owned()),
            disposition: Some(v1::ImportItemDisposition::New as i32),
            ..Default::default()
        }
    }

    #[test]
    fn reconcile_collapses_old_live_worktree_project_to_canonical_project() {
        let base = std::env::temp_dir().join(format!("akort-reconcile-{}", std::process::id()));
        let main = base.join("repo");
        let wt = base.join("wt");
        let wt_git = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt_git.join("gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        let main_norm = normalize_workspace_key(&std::fs::canonicalize(&main).unwrap().to_string_lossy()).unwrap();
        let wt_norm = normalize_workspace_key(&std::fs::canonicalize(&wt).unwrap().to_string_lossy()).unwrap();

        let expected: BTreeSet<&str> = ["project:wt-1", "project:orphan"].into_iter().collect();
        let old_rows = vec![
            row("old-wt", "project", "project:wt-1", &wt_norm),
            row("old-orphan", "project", "project:orphan", "/nowhere/.t3/worktrees/missing/t3-x"),
        ];
        let refreshed_rows = vec![
            row("new-main", "project", "project:main-1", &main_norm),
            row("new-thread", "thread", "thread:1", &main_norm),
        ];
        let (mut matched_paths, mut confirm_paths, mut seen_ids, mut matched_ids) =
            (BTreeSet::new(), BTreeSet::new(), HashSet::new(), Vec::new());
        reconcile_project_source_paths(
            &expected, &old_rows, &refreshed_rows, &mut matched_paths, &mut confirm_paths, &mut seen_ids, &mut matched_ids,
        );
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(matched_paths, BTreeSet::from(["project:wt-1"]));
        assert_eq!(confirm_paths, BTreeSet::from(["project:main-1"]));
        assert_eq!(matched_ids, vec!["new-main"]);
    }

    #[test]
    fn reconcile_does_not_substitute_deleted_non_worktree_project_sharing_root() {
        let expected: BTreeSet<&str> = ["project:deleted-a"].into_iter().collect();
        let old_rows = vec![
            row("old-a", "project", "project:deleted-a", "/projects/shared"),
            row("old-b", "project", "project:kept-b", "/projects/shared"),
        ];
        let refreshed_rows = vec![row("new-b", "project", "project:kept-b", "/projects/shared")];
        let (mut matched_paths, mut confirm_paths, mut seen_ids, mut matched_ids) =
            (BTreeSet::new(), BTreeSet::new(), HashSet::new(), Vec::new());
        reconcile_project_source_paths(
            &expected, &old_rows, &refreshed_rows, &mut matched_paths, &mut confirm_paths, &mut seen_ids, &mut matched_ids,
        );
        assert!(matched_paths.is_empty());
        assert!(confirm_paths.is_empty());
        assert!(matched_ids.is_empty());
    }

    #[test]
    fn reconcile_does_not_substitute_when_multiple_refreshed_projects_share_target_root() {
        let base = std::env::temp_dir().join(format!("akort-reconcile-ambig-{}", std::process::id()));
        let (main, wt) = (base.join("repo"), base.join("wt"));
        let wt_git = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt_git.join("gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        let main_norm = normalize_workspace_key(&std::fs::canonicalize(&main).unwrap().to_string_lossy()).unwrap();
        let wt_norm = normalize_workspace_key(&std::fs::canonicalize(&wt).unwrap().to_string_lossy()).unwrap();
        let expected: BTreeSet<&str> = ["project:wt-1"].into_iter().collect();
        let old_rows = vec![row("old-wt", "project", "project:wt-1", &wt_norm)];
        let refreshed_rows = vec![
            row("new-main-a", "project", "project:main-a", &main_norm),
            row("new-main-b", "project", "project:main-b", &main_norm),
        ];
        let (mut matched_paths, mut confirm_paths, mut seen_ids, mut matched_ids) =
            (BTreeSet::new(), BTreeSet::new(), HashSet::new(), Vec::new());
        reconcile_project_source_paths(
            &expected, &old_rows, &refreshed_rows, &mut matched_paths, &mut confirm_paths, &mut seen_ids, &mut matched_ids,
        );
        let _ = std::fs::remove_dir_all(&base);
        assert!(matched_paths.is_empty());
        assert!(confirm_paths.is_empty());
        assert!(matched_ids.is_empty());
    }
}
