//! The staged, committed and cleaned-up steps of one workspace import.

use std::collections::{BTreeSet, HashSet};

use akort_client::{ClientError, PagedList};
use akort_host_fs::discovery::normalize_workspace_key;
use akort_host_fs::worktree::{
    ResolvedWorkspace, collect_known_workspace_roots, deterministic_cwd_project_key,
    resolve_workspace_path,
};

use super::import_outcome::{
    CommandEnd, CommandError, Earlier, ImportHost, Origin, Settled, is_open,
};
use super::{ReceiptOutcome, WorkspaceImportOp, classify_receipt};
use crate::v1;

/// How far an op got, whether or not it failed; a retry goes on from here.
#[derive(Debug, Clone, Default)]
pub(super) struct ImportProgress {
    /// Manifests that may have moved.
    pub(super) touched: Vec<v1::Ref>,
    /// The op's own manifest as this import's stage left it, so a retry never commits another one's selection.
    pub(super) own_stage: Option<v1::Ref>,
    /// What a restage staged in place of its old manifest.
    pub(super) replacement: Option<Replacement>,
    /// The manifest whose commit was sent last, whether or not an answer came.
    pub(super) sent: Option<String>,
    /// The manifest whose commit the host completed.
    pub(super) committed: Option<String>,
    /// The last commit, read or cancel of the original ended without a final answer.
    pub(super) unanswered: bool,
    /// The manifest is gone for good, so a retry could only say the same again.
    pub(super) is_over: bool,
    /// Where the manifest was read from.
    pub(super) source: Option<v1::Ref>,
    /// What is left to import when an earlier commit from the source turned out to have succeeded.
    pub(super) instead: Option<WorkspaceImportOp>,
    /// The original is cancelled because of this import, so that it need not be there any more.
    pub(super) has_cancelled_original: bool,
    /// For an import of everything: the source paths that were not skipped at preview, which no later listing tells.
    pub(super) everything: Option<BTreeSet<String>>,
}

impl ImportProgress {
    fn note_end(&mut self, end: &CommandEnd) {
        self.unanswered = is_open(end);
    }

    pub(super) fn note_list<T>(&mut self, answer: &Result<PagedList<T>, ClientError>) {
        self.unanswered = match answer {
            Ok(listed) => !listed.complete,
            Err(error) => error.is_transport(),
        };
    }
}

/// True when a committed manifest's item is in Akort. The host deselects duplicates itself, so a verified copy counts anyway.
pub(super) fn is_imported(item: &v1::ImportItem) -> bool {
    let disposition = item
        .disposition
        .and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok());
    match disposition {
        Some(v1::ImportItemDisposition::Imported | v1::ImportItemDisposition::Duplicate) => {
            item.selected != Some(false)
        }
        Some(v1::ImportItemDisposition::Skipped) => item.verified_existing_copy == Some(true),
        _ => false,
    }
}

/// All items of a committed manifest; a part of them proves nothing.
pub(super) async fn committed_items(
    host: &ImportHost,
    manifest_ref: v1::Ref,
    progress: &mut ImportProgress,
) -> Result<Vec<v1::ImportItem>, String> {
    let answer = host.import_items(manifest_ref).await;
    progress.note_list(&answer);
    let listed =
        answer.map_err(|error| format!("the imported items could not be read: {error}"))?;
    match listed.complete {
        true => Ok(listed.rows),
        false => Err("the list of imported items ended early".to_owned()),
    }
}

#[derive(Debug, Clone)]
pub(super) struct Replacement {
    pub(super) staged: v1::Ref,
    /// The staged manifest it stands in for.
    pub(super) original: String,
    /// Source paths its commit has to hold before the old manifest is cancelled.
    confirm_paths: BTreeSet<String>,
}

pub(super) fn require_completed_receipt(label: &str, receipt: &v1::Receipt) -> Result<(), String> {
    match classify_receipt(label, receipt) {
        ReceiptOutcome::Completed => Ok(()),
        ReceiptOutcome::Accepted => Err(format!("{label}: receipt accepted without completion")),
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(message),
    }
}

/// The manifest a finished command left, or why it is not finished.
fn require_done(
    label: &str,
    step: &str,
    end: CommandEnd,
    sent: &v1::Ref,
) -> Result<v1::Ref, String> {
    match end.map_err(|error| format!("{label}: {error}"))? {
        Settled::Answered(receipt) => {
            require_completed_receipt(label, &receipt)?;
            manifest_ref_from_receipt(label, step, &receipt, Some(sent))
        }
        Settled::Proven => Ok(v1::Ref {
            revision: sent.revision.saturating_add(1),
            ..sent.clone()
        }),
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
    host: &ImportHost,
    label: &str,
    temp_ref: v1::Ref,
    touched: &mut Vec<v1::Ref>,
) {
    let ended = host.call_off(temp_ref.clone()).await;
    tracing::info!(%label, manifest_id = %temp_ref.id, ?ended, "called off a temporary import manifest");
    touched.push(temp_ref);
}

fn trimmed_non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn item_ws_key(item: &v1::ImportItem) -> Option<String> {
    trimmed_non_empty(item.workspace_root.as_deref()).and_then(normalize_workspace_key)
}

fn confirmed_refreshed_project_key<'a>(
    expected_paths: &BTreeSet<&str>,
    matched_paths: &BTreeSet<&str>,
    old_rows: &[v1::ImportItem],
    refreshed_rows: &'a [v1::ImportItem],
    old_proj_key: Option<&str>,
    old_key: Option<&str>,
) -> Option<&'a str> {
    let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
    let mut confirmed_key: Option<&'a str> = None;
    for old_thread in old_rows {
        let thread_path = old_thread.source_path.as_str();
        if old_thread.disposition == skipped
            || old_thread.item_kind.as_deref() != Some("thread")
            || !expected_paths.contains(thread_path)
            || !matched_paths.contains(thread_path)
        {
            continue;
        }
        let belongs = match trimmed_non_empty(old_thread.project_key.as_deref()) {
            Some(tk) => old_proj_key == Some(tk),
            None => old_key.is_some() && item_ws_key(old_thread).as_deref() == old_key,
        };
        if !belongs {
            continue;
        }
        for refreshed_thread in refreshed_rows {
            if refreshed_thread.disposition == skipped
                || refreshed_thread.item_kind.as_deref() != Some("thread")
                || refreshed_thread.source_path != thread_path
            {
                continue;
            }
            let Some(new_key) = trimmed_non_empty(refreshed_thread.project_key.as_deref()) else {
                continue;
            };
            match confirmed_key {
                None => confirmed_key = Some(new_key),
                Some(existing) if existing == new_key => {}
                Some(_) => return None,
            }
        }
    }
    confirmed_key
}

struct ReconcileOut<'a, 'b> {
    matched_paths: &'b mut BTreeSet<&'a str>,
    confirm_paths: &'b mut BTreeSet<&'a str>,
    seen_ids: &'b mut HashSet<String>,
    matched_ids: &'b mut Vec<String>,
}

fn reconcile_project_source_paths<'a>(
    source_kind: &str,
    expected_paths: &BTreeSet<&'a str>,
    old_rows: &[v1::ImportItem],
    refreshed_rows: &'a [v1::ImportItem],
    out: &mut ReconcileOut<'a, '_>,
) {
    if !matches!(source_kind, "claude_code" | "codex") {
        return;
    }
    let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
    let old_known_roots = collect_known_workspace_roots(
        old_rows
            .iter()
            .filter(|item| item.disposition != skipped)
            .filter_map(|item| trimmed_non_empty(item.workspace_root.as_deref())),
    );

    for &expected in expected_paths {
        if out.matched_paths.contains(expected) || !expected.starts_with("project:") {
            continue;
        }
        let Some(old_proj) = old_rows.iter().find(|item| {
            item.disposition != skipped
                && item.item_kind.as_deref() == Some("project")
                && item.source_path == expected
        }) else {
            continue;
        };
        let Some(old_ws) = trimmed_non_empty(old_proj.workspace_root.as_deref()) else {
            continue;
        };
        let (old_canon_key, _) = deterministic_cwd_project_key(old_ws);
        if expected != format!("project:{old_canon_key}") {
            continue;
        }
        let ResolvedWorkspace::Canonical(resolved_root) =
            resolve_workspace_path(old_ws, &old_known_roots)
        else {
            continue;
        };
        let Some(target_key) = normalize_workspace_key(&resolved_root) else {
            continue;
        };
        let old_key = normalize_workspace_key(old_ws);
        let (canon_key, _) = deterministic_cwd_project_key(&resolved_root);
        let canon_source_path = format!("project:{canon_key}");
        if canon_source_path == expected {
            continue;
        }
        let old_proj_key = trimmed_non_empty(old_proj.project_key.as_deref())
            .or_else(|| trimmed_non_empty(expected.strip_prefix("project:")));
        if confirmed_refreshed_project_key(
            expected_paths,
            out.matched_paths,
            old_rows,
            refreshed_rows,
            old_proj_key,
            old_key.as_deref(),
        ) != Some(canon_key.as_str())
        {
            continue;
        }
        let matches: Vec<(&v1::ImportItem, &str)> = refreshed_rows
            .iter()
            .filter_map(|item| {
                if item.disposition == skipped
                    || item.item_kind.as_deref() != Some("project")
                    || item.source_path != canon_source_path
                    || trimmed_non_empty(item.project_key.as_deref()) != Some(canon_key.as_str())
                    || item_ws_key(item).as_deref() != Some(target_key.as_str())
                {
                    return None;
                }
                let id = trimmed_non_empty(item.r#ref.as_ref().map(|r| r.id.as_str()))?;
                Some((item, id))
            })
            .collect();
        if matches.len() != 1 {
            continue;
        }
        let (refreshed, id) = matches[0];
        out.matched_paths.insert(expected);
        out.confirm_paths.insert(refreshed.source_path.as_str());
        if out.seen_ids.insert(id.to_owned()) {
            out.matched_ids.push(id.to_owned());
        }
    }
}

async fn stage_selected(
    host: &ImportHost,
    label: &str,
    manifest_ref: v1::Ref,
    policy: v1::DuplicatePolicy,
    selected_item_ids: Vec<String>,
    progress: &mut ImportProgress,
) -> Result<v1::Ref, String> {
    let staged = host
        .stage_import(manifest_ref.clone(), policy, selected_item_ids)
        .await
        .map_err(|e| format!("{label}: {e}"))?;
    require_completed_receipt(label, &staged)?;
    let staged_ref = manifest_ref_from_receipt(label, "stage", &staged, Some(&manifest_ref))?;
    progress.touched.push(staged_ref.clone());
    progress.own_stage = Some(staged_ref.clone());
    Ok(staged_ref)
}

async fn commit_staged(
    host: &ImportHost,
    label: &str,
    staged_ref: v1::Ref,
    replaces: Option<String>,
    progress: &mut ImportProgress,
) -> Result<(), String> {
    progress.sent = Some(staged_ref.id.clone());
    let origin = Origin {
        source: progress.source.clone(),
        replaces,
    };
    let end = host.commit_import(staged_ref.clone(), origin).await;
    progress.note_end(&end);
    let committed_ref = require_done(label, "commit", end, &staged_ref)?;
    progress.committed = Some(staged_ref.id.clone());
    progress.touched.push(committed_ref);
    Ok(())
}

/// Commits the replacement unless that is done, checks it and cancels `old`, unless that one is gone.
pub(super) async fn finish_restage(
    host: &ImportHost,
    label: &str,
    old: Option<v1::Ref>,
    progress: &mut ImportProgress,
) -> Result<(), String> {
    let Some(Replacement {
        staged,
        original,
        confirm_paths,
    }) = progress.replacement.clone()
    else {
        return Err(format!(
            "{label}: nothing was staged in place of the import"
        ));
    };
    if progress.committed.as_ref() != Some(&staged.id)
        && let Err(reason) = commit_staged(
            host,
            label,
            staged.clone(),
            Some(original.clone()),
            progress,
        )
        .await
    {
        // Without an answer the commit may still happen, so the replacement stays for the next run.
        if !progress.unanswered && progress.committed.as_ref() != Some(&staged.id) {
            cancel_temp_import(host, label, staged, &mut progress.touched).await;
        }
        return Err(reason);
    }
    let items = committed_items(host, staged, progress)
        .await
        .map_err(|error| format!("{label}: {error}; original staged import was preserved"))?;
    let confirmed = items.iter().filter(|item| is_imported(item));
    let confirmed: BTreeSet<&str> = confirmed.map(|item| item.source_path.as_str()).collect();
    let is_missing = |path: &&String| !confirmed.contains(path.as_str());
    let unconfirmed = confirm_paths.iter().filter(is_missing).count();
    if unconfirmed > 0 {
        return Err(format!(
            "{label}: committed replacement skipped or omitted {unconfirmed} selected item(s); original staged import was preserved"
        ));
    }
    let Some(old) = old else {
        host.sent().original_gone(&original);
        return Ok(());
    };
    let end = host.cancel_import(old.clone()).await;
    progress.note_end(&end);
    progress
        .touched
        .push(require_done(label, "cancel", end, &old)?);
    Ok(())
}

pub(super) async fn execute_workspace_import_op(
    host: &ImportHost,
    env_id: &str,
    op: WorkspaceImportOp,
    progress: &mut ImportProgress,
) -> Result<(), String> {
    match op {
        WorkspaceImportOp::StageAndCommit {
            label,
            manifest_ref,
            selected_item_ids,
            policy,
        } => {
            let staged_ref = stage_selected(
                host,
                &label,
                manifest_ref,
                policy,
                selected_item_ids,
                progress,
            )
            .await?;
            commit_staged(host, &label, staged_ref, None, progress).await
        }
        WorkspaceImportOp::CommitStaged {
            label,
            manifest_ref,
        } => commit_staged(host, &label, manifest_ref, None, progress).await,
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
            let source_kind = source_ref.kind.clone();
            let previewed = host
                .preview_import(source_ref)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &previewed)?;
            let new_manifest_ref = manifest_ref_from_receipt(&label, "preview", &previewed, None)?;
            progress.touched.push(new_manifest_ref.clone());
            let listed = match host.import_items(new_manifest_ref.clone()).await {
                Ok(listed) => listed,
                Err(e) => {
                    cancel_temp_import(host, &label, new_manifest_ref, &mut progress.touched).await;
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
                && matches!(source_kind.as_str(), "claude_code" | "codex")
                && expected_paths.iter().any(|p| p.starts_with("project:"))
            {
                match host.import_items(manifest_ref.clone()).await {
                    Ok(old_listed) => {
                        let mut out = ReconcileOut {
                            matched_paths: &mut matched_paths,
                            confirm_paths: &mut confirm_paths,
                            seen_ids: &mut seen_ids,
                            matched_ids: &mut matched_ids,
                        };
                        reconcile_project_source_paths(
                            &source_kind,
                            &expected_paths,
                            &old_listed.rows,
                            &listed.rows,
                            &mut out,
                        );
                    }
                    Err(error) => {
                        tracing::debug!(%label, manifest_id = %manifest_ref.id, %error, "failed to load original staged import items for worktree project reconciliation");
                    }
                }
            }
            if matched_paths.len() < expected_paths.len() {
                let missing = expected_paths.len() - matched_paths.len();
                cancel_temp_import(host, &label, new_manifest_ref, &mut progress.touched).await;
                return Err(format!(
                    "{label}: Refreshed source is missing {missing} selected item(s); original staged import was preserved"
                ));
            }
            let origin = Origin {
                source: progress.source.clone(),
                replaces: Some(manifest_ref.id.clone()),
            };
            host.sent().note_replacement(&new_manifest_ref, &origin);
            let staged = match host
                .stage_import(new_manifest_ref.clone(), policy, matched_ids)
                .await
            {
                Ok(receipt) => match require_completed_receipt(&label, &receipt) {
                    Ok(()) => receipt,
                    Err(err) => {
                        cancel_temp_import(host, &label, new_manifest_ref, &mut progress.touched)
                            .await;
                        return Err(err);
                    }
                },
                Err(e) => {
                    cancel_temp_import(host, &label, new_manifest_ref, &mut progress.touched).await;
                    return Err(format!("{label}: {e}"));
                }
            };
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&new_manifest_ref))?;
            progress.touched.push(staged_ref.clone());
            progress.replacement = Some(Replacement {
                staged: staged_ref,
                original: manifest_ref.id.clone(),
                confirm_paths: confirm_paths.into_iter().map(str::to_owned).collect(),
            });
            finish_restage(host, &label, Some(manifest_ref), progress).await
        }
        WorkspaceImportOp::ImportLocalRepo {
            label,
            canonical_path,
            has_history: _,
        } => {
            match std::fs::metadata(&canonical_path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(format!("{label}: {canonical_path} is not a folder")),
                Err(error) => {
                    return Err(format!("{label}: {canonical_path} cannot be read: {error}"));
                }
            }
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
            let previewed = host
                .preview_import(source_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &previewed)?;
            let manifest_ref = manifest_ref_from_receipt(&label, "preview", &previewed, None)?;
            progress.touched.push(manifest_ref.clone());
            let staged = host
                .stage_import(manifest_ref.clone(), v1::DuplicatePolicy::Skip, Vec::new())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &staged)?;
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&manifest_ref))?;
            progress.touched.push(staged_ref.clone());
            let origin = Origin {
                source: Some(source_ref),
                replaces: None,
            };
            let end = host.commit_import(staged_ref.clone(), origin).await;
            if matches!(end, Err(CommandError::Earlier(Earlier::Committed))) {
                tracing::info!(%label, "an earlier import of this folder was completed after all");
                cancel_temp_import(host, &label, staged_ref, &mut progress.touched).await;
                return Ok(());
            }
            let committed = require_done(&label, "commit", end, &staged_ref)?;
            progress.touched.push(committed);
            Ok(())
        }
        WorkspaceImportOp::CancelUnselectedManifest {
            label,
            manifest_ref,
        } => {
            let end = host.cancel_import(manifest_ref.clone()).await;
            progress.note_end(&end);
            progress
                .touched
                .push(require_done(&label, "cancel", end, &manifest_ref)?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, sp: &str, ws: &str, key: Option<&str>) -> v1::ImportItem {
        let kind = sp.split(':').next().unwrap_or("project").to_owned();
        v1::ImportItem {
            r#ref: Some(v1::Ref {
                kind: "import_items".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            }),
            source_path: sp.to_owned(),
            item_kind: Some(kind),
            workspace_root: Some(ws.to_owned()),
            project_key: key.map(str::to_owned),
            disposition: Some(v1::ImportItemDisposition::New as i32),
            ..Default::default()
        }
    }

    fn pk(ws: &str) -> (String, String) {
        let k = deterministic_cwd_project_key(ws).0;
        let sp = format!("project:{k}");
        (k, sp)
    }

    fn wt_roots(tag: &str) -> (std::path::PathBuf, String, String) {
        let b = std::env::temp_dir().join(format!("akort-reconcile-{tag}-{}", std::process::id()));
        let (main, wt) = (b.join("repo"), b.join("wt"));
        let g = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&g).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(g.join("commondir"), "../..\n").unwrap();
        let gf = format!("{}\n", wt.join(".git").display());
        let wf = format!("gitdir: {}\n", g.display());
        std::fs::write(g.join("gitdir"), gf).unwrap();
        std::fs::write(wt.join(".git"), wf).unwrap();
        let norm = |d: &std::path::Path| {
            normalize_workspace_key(&std::fs::canonicalize(d).unwrap().to_string_lossy()).unwrap()
        };
        let (m, w) = (norm(&main), norm(&wt));
        (b, m, w)
    }

    fn run<'a>(
        kind: &str,
        exp: &[&'a str],
        old: &[v1::ImportItem],
        fresh: &'a [v1::ImportItem],
        pre: &[&'a str],
    ) -> (BTreeSet<&'a str>, BTreeSet<&'a str>, Vec<String>) {
        let exp: BTreeSet<&'a str> = exp.iter().copied().collect();
        let (mut m, mut c, mut s, mut i) = (
            pre.iter().copied().collect(),
            BTreeSet::new(),
            HashSet::new(),
            Vec::new(),
        );
        let mut out = ReconcileOut {
            matched_paths: &mut m,
            confirm_paths: &mut c,
            seen_ids: &mut s,
            matched_ids: &mut i,
        };
        reconcile_project_source_paths(kind, &exp, old, fresh, &mut out);
        (m, c, i)
    }

    #[test]
    fn only_a_missing_or_unfinished_answer_leaves_a_call_unanswered() {
        let receipt = |phase| {
            Ok(Settled::Answered(Box::new(v1::Receipt {
                phase: Some(phase as i32),
                ..Default::default()
            })))
        };
        let list = |complete| {
            Ok(PagedList::<()> {
                rows: Vec::new(),
                complete,
                next_page_token: None,
            })
        };
        let lost = || ClientError::Transport("lost".into());
        let refused = || ClientError::NotFound("gone".into());
        let mut progress = ImportProgress::default();
        for (answer, expected) in [
            (receipt(v1::ReceiptPhase::Accepted), true),
            (receipt(v1::ReceiptPhase::Completed), false),
            (Err(CommandError::Call(ClientError::Closed)), true),
            (Ok(Settled::Proven), false),
            (receipt(v1::ReceiptPhase::Rejected), false),
            (Err(CommandError::Call(lost())), true),
            (receipt(v1::ReceiptPhase::Failed), false),
            (Err(CommandError::Call(lost())), true),
            (Err(CommandError::Call(refused())), false),
            (Err(CommandError::Earlier(Earlier::Open)), true),
            (Err(CommandError::Earlier(Earlier::Committed)), false),
        ] {
            progress.note_end(&answer);
            assert_eq!(progress.unanswered, expected, "{answer:?}");
        }
        for (answer, expected) in [
            (list(false), true),
            (list(true), false),
            (Err(lost()), true),
            (Err(refused()), false),
        ] {
            progress.note_list(&answer);
            assert_eq!(progress.unanswered, expected, "{answer:?}");
        }
    }

    #[test]
    fn reconcile_never_substitutes_t3_project_even_when_thread_reassigned() {
        let (b, main, wt) = wt_roots("t3-no-sub");
        let old = [
            row("a", "project:proj-a", &wt, Some("proj-a")),
            row("t", "thread:1", &wt, Some("proj-a")),
        ];
        let fresh = [
            row("b", "project:proj-b", &main, Some("proj-b")),
            row("t2", "thread:1", &main, Some("proj-b")),
        ];
        let exp = ["project:proj-a", "thread:1"];
        let (m, c, ids) = run("t3_code", &exp, &old, &fresh, &["thread:1"]);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(m, BTreeSet::from(["thread:1"]));
        assert!(c.is_empty() && ids.is_empty());
    }

    #[test]
    fn reconcile_collapses_old_claude_live_worktree_project_to_canonical_project() {
        let (b, main, wt) = wt_roots("collapse");
        let ((wk, wsp), (mk, msp)) = (pk(&wt), pk(&main));
        let orphan = "/nowhere/.t3/worktrees/missing/t3-x";
        let old = [
            row("old-wt", &wsp, &wt, Some(&wk)),
            row("old-t", "thread:1", &wt, Some(&wk)),
            row("o", "project:orphan", orphan, None),
        ];
        let fresh = [
            row("new-main", &msp, &main, Some(&mk)),
            row("new-t", "thread:1", &main, Some(&mk)),
        ];
        let exp = [wsp.as_str(), "project:orphan", "thread:1"];
        let (m, c, ids) = run("claude_code", &exp, &old, &fresh, &["thread:1"]);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(m, BTreeSet::from([wsp.as_str(), "thread:1"]));
        assert_eq!(c, BTreeSet::from([msp.as_str()]));
        assert_eq!(ids, vec!["new-main"]);
    }

    #[test]
    fn reconcile_does_not_substitute_deleted_worktree_project_when_only_unrelated_project_survives()
    {
        let (b, main, wt) = wt_roots("deleted-wt");
        let (wk, wsp) = pk(&wt);
        let old = [
            row("old-wt", &wsp, &wt, Some(&wk)),
            row("o", "project:other", &main, Some("other")),
            row("ot", "thread:other", &main, Some("other")),
        ];
        let fresh = [
            row("no", "project:other", &main, Some("other")),
            row("nt", "thread:other", &main, Some("other")),
        ];
        let (m, c, ids) = run("claude_code", &[wsp.as_str()], &old, &fresh, &[]);
        let _ = std::fs::remove_dir_all(&b);
        assert!(m.is_empty() && c.is_empty() && ids.is_empty());
    }

    #[test]
    fn reconcile_does_not_substitute_deleted_non_worktree_project_sharing_root() {
        let (sk, ssp) = pk("/projects/shared");
        let s = "/projects/shared";
        let old = [
            row("a", &ssp, s, Some(&sk)),
            row("b", "project:kept-b", s, None),
        ];
        let fresh = [row("nb", "project:kept-b", s, None)];
        let (m, c, ids) = run("claude_code", &[ssp.as_str()], &old, &fresh, &[]);
        assert!(m.is_empty() && c.is_empty() && ids.is_empty());
    }

    #[test]
    fn reconcile_does_not_substitute_when_multiple_refreshed_projects_share_target_root() {
        let (b, main, wt) = wt_roots("ambig");
        let ((wk, wsp), (mk, msp)) = (pk(&wt), pk(&main));
        let old = [
            row("old-wt", &wsp, &wt, Some(&wk)),
            row("old-t", "thread:1", &wt, Some(&wk)),
        ];
        let fresh = [
            row("a", &msp, &main, Some(&mk)),
            row("b", &msp, &main, Some(&mk)),
            row("t", "thread:1", &main, Some(&mk)),
        ];
        let exp = [wsp.as_str(), "thread:1"];
        let (m, c, ids) = run("claude_code", &exp, &old, &fresh, &["thread:1"]);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(m, BTreeSet::from(["thread:1"]));
        assert!(c.is_empty() && ids.is_empty());
    }

    #[test]
    fn reconcile_does_not_substitute_when_linked_threads_disagree_on_project_key() {
        let (b, main, wt) = wt_roots("conflict");
        let ((wk, wsp), (mk, msp)) = (pk(&wt), pk(&main));
        let old = [
            row("old-wt", &wsp, &wt, Some(&wk)),
            row("t1", "thread:1", &wt, Some(&wk)),
            row("t2", "thread:2", &wt, Some(&wk)),
        ];
        let fresh = [
            row("na", &msp, &main, Some(&mk)),
            row("nb", "project:other-b", &main, Some("other-b")),
            row("nt1", "thread:1", &main, Some(&mk)),
            row("nt2", "thread:2", &main, Some("other-b")),
        ];
        let (exp, pre) = (
            [wsp.as_str(), "thread:1", "thread:2"],
            ["thread:1", "thread:2"],
        );
        let (m, c, ids) = run("claude_code", &exp, &old, &fresh, &pre);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(m, BTreeSet::from(pre));
        assert!(c.is_empty() && ids.is_empty());
    }
}
