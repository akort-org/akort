// SPDX-License-Identifier: AGPL-3.0-only
//! Setup opens a workspace first and imports its history later, which must join the opened project.

use std::fs;
use std::path::Path;

use super::worktree_tests::{
    TempDir, admit_with_turns, commit_req, list_manifest_items, preview_req, pstr, stage_req,
    write_claude_session, write_t3_db,
};
use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

/// How far the history import was when its workspace was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    /// `RestageAndCommit`: the source is previewed again afterwards.
    Nothing,
    /// `StageAndCommit`.
    Previewed,
    /// `CommitStaged`.
    Staged,
}

fn preview(tx: &mut Tx, kind: SourceKind, path: &str, state: &Path) -> Result<v1::Ref, Rejection> {
    let admitted = Admitted::from_scan(source::scan(kind, path, state));
    let accepted = preview_import(tx, &preview_req(kind, path), admitted)?;
    Ok(accepted.result.expect("manifest"))
}

fn stage(
    tx: &mut Tx,
    kind: SourceKind,
    path: &str,
    state: &Path,
    manifest: v1::Ref,
) -> Result<v1::Ref, Rejection> {
    let items = list_manifest_items(tx, &manifest.id);
    let ids = items
        .iter()
        .filter_map(|item| Some(item.r#ref.as_ref()?.id.clone()));
    let request = stage_req(manifest, ids.collect());
    let admitted = Admitted::from_scan(source::scan(kind, path, state));
    Ok(stage_import(tx, &request, admitted)?
        .result
        .expect("staged"))
}

fn open_workspace(tx: &mut Tx, repo: &str, state: &Path) -> Result<v1::Ref, Rejection> {
    let previewed = preview(tx, SourceKind::Repo, repo, state)?;
    let staged = stage_import(
        tx,
        &stage_req(previewed, Vec::new()),
        Admitted::from_scan(source::scan(SourceKind::Repo, repo, state)),
    )?;
    let admitted = Admitted::from_scan(source::scan(SourceKind::Repo, repo, state));
    let request = commit_req(staged.result.expect("staged"));
    Ok(commit_import(tx, &request, admitted)?
        .result
        .expect("project"))
}

fn assert_history_joins(kind: SourceKind, source: &str, repo: &str, state_dir: &Path) {
    for before in [Before::Nothing, Before::Previewed, Before::Staged] {
        let mut state = DaemonState::default();
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let mut manifest = None;
            if before != Before::Nothing {
                manifest = Some(preview(tx, kind, source, state_dir)?);
            }
            if before == Before::Staged {
                let previewed = manifest.take().expect("previewed");
                manifest = Some(stage(tx, kind, source, state_dir, previewed)?);
            }

            let project = open_workspace(tx, repo, state_dir)?;

            let mut manifest = match manifest {
                Some(manifest) => manifest,
                None => preview(tx, kind, source, state_dir)?,
            };
            if before != Before::Staged {
                manifest = stage(tx, kind, source, state_dir, manifest)?;
            }
            let admitted = admit_with_turns(kind, source, state_dir);
            commit_import(tx, &commit_req(manifest.clone()), admitted)?;

            assert_eq!(tx.rows::<v1::Project>().len(), 1, "{kind:?} {before:?}");
            let missions: Vec<_> = tx.rows::<v1::Mission>().values().collect();
            assert_eq!(missions.len(), 1, "{kind:?} {before:?}");
            assert_eq!(missions[0].project_id, project.id, "{kind:?} {before:?}");
            // The client reports a selected item as lost unless it is imported or verified.
            for item in list_manifest_items(tx, &manifest.id) {
                let kept = item.selected != Some(false)
                    && (item.disposition == Some(v1::ImportItemDisposition::Imported as i32)
                        || item.verified_existing_copy == Some(true));
                assert!(kept, "{kind:?} {before:?}: {item:?}");
            }
            Ok(())
        })
        .expect("run")
        .expect("accepted");
    }
}

#[test]
fn claude_history_joins_the_workspace_that_setup_opened_first() {
    let tmp = TempDir::new("open-then-claude");
    let repo = tmp.path().join("repos/akort");
    fs::create_dir_all(repo.join(".git")).expect("repo");
    let source = tmp.path().join("claude-src");
    let session = source.join("projects/p1/s-1.jsonl");
    write_claude_session(&session, "s-1", &pstr(&repo), "Fix the bug");
    assert_history_joins(
        SourceKind::ClaudeCode,
        &pstr(&source),
        &pstr(&repo),
        &tmp.state_dir(),
    );
}

#[test]
fn t3_history_joins_the_workspace_that_setup_opened_first() {
    let tmp = TempDir::new("open-then-t3");
    let repo = tmp.path().join("repos/akort");
    fs::create_dir_all(repo.join(".git")).expect("repo");
    let source = tmp.path().join("t3-src");
    let at = "2026-04-01T10:00:00Z";
    let sql = format!(
        "INSERT INTO projection_projects VALUES ('p', 'akort', '{}', 'claude', '{at}', '{at}');
         INSERT INTO projection_threads VALUES ('t', 'p', 'Fix the bug', 'claude', '{at}', '{at}');
         INSERT INTO projection_thread_messages VALUES ('m', 't', 'user', 'Fix the bug', '{at}');",
        pstr(&repo)
    );
    write_t3_db(&source, "title", &sql);
    assert_history_joins(
        SourceKind::T3Code,
        &pstr(&source),
        &pstr(&repo),
        &tmp.state_dir(),
    );
}
