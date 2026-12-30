// SPDX-License-Identifier: AGPL-3.0-only
//! Folders that become a linked worktree and threads that vanish after their import was previewed.

use std::fs;
use std::path::PathBuf;

use akort_proto::v1::IssueCode;

use super::worktree_tests::{
    TempDir, admit_with_turns, commit_req, items_of_kind, list_manifest_items, make_live_worktree,
    preview_req, pstr, stage_req, write_claude_session, write_codex_rollout, write_t3_db,
};
use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
    Dir,
    Claude,
    Codex,
    T3,
    /// The parent repository already is a project of its own.
    T3WithParent,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Selected {
    All,
    ProjectOnly,
    ThreadOnly,
}

struct Fixture {
    tmp: TempDir,
    kind: SourceKind,
    path: String,
    main_repo: PathBuf,
    folder: PathBuf,
}

impl Fixture {
    fn new(source: Source) -> Self {
        let tmp = TempDir::new("folder-to-worktree");
        let main_repo = tmp.path().join("repos/horizonmc");
        let folder = tmp.path().join("dirs/workspace");
        fs::create_dir_all(&folder).expect("folder");
        fs::create_dir_all(main_repo.join(".git")).expect("main repo");
        let root = tmp.path().join("source");
        let (cwd, main) = (pstr(&folder), pstr(&main_repo));
        let (kind, path) = match source {
            Source::Dir => (SourceKind::Dir, folder.clone()),
            Source::Claude => {
                write_claude_session(&root.join("projects/p/s.jsonl"), "s", &cwd, "Task");
                (SourceKind::ClaudeCode, root)
            }
            Source::Codex => {
                let rollout = root.join("sessions/2026/04/01/r.jsonl");
                write_codex_rollout(&rollout, "r", &cwd, "Task");
                (SourceKind::Codex, root)
            }
            Source::T3 | Source::T3WithParent => {
                let parent = if source == Source::T3WithParent {
                    format!(
                        "INSERT INTO projection_projects VALUES ('p-main', 'horizonmc', '{main}', NULL, '1', '1');"
                    )
                } else {
                    String::new()
                };
                let sql = format!(
                    "INSERT INTO projection_projects VALUES ('p', 'workspace', '{cwd}', NULL, '1', '1');
                     {parent}
                     INSERT INTO projection_threads VALUES ('t', 'p', 'Task', NULL, '1', '1');
                     INSERT INTO projection_thread_messages VALUES ('m', 't', 'user', 'hi', '1');"
                );
                write_t3_db(&root, "title", &sql);
                (SourceKind::T3Code, root)
            }
        };
        let path = pstr(&path);
        Self {
            tmp,
            kind,
            path,
            main_repo,
            folder,
        }
    }

    fn become_worktree(&self) {
        make_live_worktree(&self.main_repo, &self.folder, "converted");
    }

    fn admit(&self) -> Admitted {
        let state_dir = self.tmp.state_dir();
        if self.kind.is_snapshot() {
            admit_with_turns(self.kind, &self.path, &state_dir)
        } else {
            Admitted::from_scan(source::scan(self.kind, &self.path, &state_dir))
        }
    }

    fn preview(&self, tx: &mut Tx) -> v1::Ref {
        let preview = preview_import(tx, &preview_req(self.kind, &self.path), self.admit());
        preview.expect("preview").result.expect("manifest")
    }

    fn stage(&self, tx: &mut Tx, manifest: v1::Ref, selected: Selected) -> Decision {
        let items = list_manifest_items(tx, &manifest.id);
        let folder = pstr(&self.folder);
        let of = |kind| {
            let found = items_of_kind(&items, kind);
            let found = found.into_iter();
            let found = found.filter(|item| item.workspace_root.as_ref() == Some(&folder));
            let paths: Vec<String> = found.map(|item| item.source_path.clone()).collect();
            assert_eq!(paths.len(), 1, "{kind}");
            paths
        };
        let selected = match selected {
            Selected::All => Vec::new(),
            Selected::ProjectOnly => of("project"),
            Selected::ThreadOnly => of("thread"),
        };
        stage_import(tx, &stage_req(manifest, selected), self.admit())
    }

    /// Stages everything and returns the manifest to commit.
    fn commit_ready(&self, tx: &mut Tx, manifest: v1::Ref) -> Result<v1::Ref, Rejection> {
        let staged = stage_import(tx, &stage_req(manifest, Vec::new()), self.admit())?;
        Ok(staged.result.expect("staged"))
    }

    fn commit(&self, tx: &mut Tx, staged: v1::Ref) -> Decision {
        commit_import(tx, &commit_req(staged), self.admit())
    }
}

fn assert_refused(tx: &Tx, result: Decision, before: &v1::Ref, state: State, case: &str) {
    assert!(tx.rows::<v1::Project>().is_empty(), "{case}");
    assert_drifted(tx, result, before, state, case);
}

fn assert_drifted(tx: &Tx, result: Decision, before: &v1::Ref, state: State, case: &str) {
    let rejection = result.expect_err(case);
    let expected = revision_conflict(before.revision).with_reason(ITEM_DRIFTED);
    assert_eq!(rejection.code(), Some(IssueCode::RevisionConflict));
    assert_eq!(rejection, expected, "{case}");
    assert!(tx.rows::<v1::Mission>().is_empty(), "{case}");
    assert!(tx.rows::<v1::Agent>().is_empty(), "{case}");
    let row = store::load(tx.sql(), &before.id, tx.actor).expect("row");
    assert_eq!(row.state, state, "{case}");
    assert_eq!(row.record.revision(), before.revision, "{case}");
}

#[test]
fn a_folder_that_becomes_a_worktree_refuses_stage_and_commit_until_a_new_preview() {
    use Selected::{All, ProjectOnly, ThreadOnly};
    let mut cases = vec![(Source::Dir, All)];
    for source in [
        Source::Claude,
        Source::Codex,
        Source::T3,
        Source::T3WithParent,
    ] {
        cases.extend([All, ProjectOnly, ThreadOnly].map(|selected| (source, selected)));
    }
    for (source, selected) in cases {
        for after_stage in [false, true] {
            let case = format!("{source:?} {selected:?} after_stage={after_stage}");
            let fixture = Fixture::new(source);
            let mut state = DaemonState::default();
            run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
                let manifest = fixture.preview(tx);
                if after_stage {
                    let staged = fixture.stage(tx, manifest, selected)?;
                    let staged = staged.result.expect("staged");
                    fixture.become_worktree();
                    let result = fixture.commit(tx, staged.clone());
                    assert_refused(tx, result, &staged, State::Staged, &case);
                } else {
                    fixture.become_worktree();
                    let result = fixture.stage(tx, manifest.clone(), selected);
                    assert_refused(tx, result, &manifest, State::Previewed, &case);
                }

                let manifest = fixture.preview(tx);
                let request = stage_req(manifest, Vec::new());
                let staged = stage_import(tx, &request, fixture.admit())?;
                fixture.commit(tx, staged.result.expect("staged"))?;
                let main = pstr(&fixture.main_repo);
                let projects: Vec<&v1::Project> = tx.rows::<v1::Project>().values().collect();
                assert_eq!(projects.len(), 1, "{case}");
                let workspace = projects[0].workspace_ref.as_ref().expect("workspace");
                assert_eq!(workspace.id, main, "{case}");
                let id = &projects[0].r#ref.as_ref().expect("ref").id;
                let missions = tx.rows::<v1::Mission>();
                assert_eq!(missions.len(), usize::from(source != Source::Dir), "{case}");
                assert!(missions.values().all(|m| &m.project_id == id), "{case}");
                Ok(())
            })
            .expect("run")
            .expect("accepted");
        }
    }
}

#[test]
fn a_moved_item_that_is_not_selected_does_not_block_the_others() {
    let fixture = Fixture::new(Source::Claude);
    let other = fixture.tmp.path().join("dirs/other");
    fs::create_dir_all(&other).expect("other folder");
    let session = PathBuf::from(&fixture.path).join("projects/q/o.jsonl");
    write_claude_session(&session, "o", &pstr(&other), "Other");
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let manifest = fixture.preview(tx);
        let items = list_manifest_items(tx, &manifest.id);
        let kept = items
            .iter()
            .filter(|item| item.workspace_root.as_deref() == Some(pstr(&other).as_str()));
        let kept: Vec<String> = kept.map(|item| item.source_path.clone()).collect();
        assert_eq!(kept.len(), 2);
        fixture.become_worktree();
        let staged = stage_import(tx, &stage_req(manifest, kept), fixture.admit())?;
        fixture.commit(tx, staged.result.expect("staged"))?;
        let titles: Vec<&str> = tx
            .rows::<v1::Mission>()
            .values()
            .map(|mission| mission.title.as_str())
            .collect();
        assert_eq!(titles, ["Other"]);
        Ok(())
    })
    .expect("run")
    .expect("accepted");
}

#[test]
fn a_folder_that_becomes_a_worktree_after_the_admission_is_refused() {
    let snapshots = [Source::Claude, Source::Codex, Source::T3];
    for source in [Source::Dir].into_iter().chain(snapshots) {
        for at_stage in [true, false] {
            // The stage of a snapshot binds nothing, and its commit scans again.
            if at_stage && source != Source::Dir {
                continue;
            }
            let case = format!("{source:?} at_stage={at_stage}");
            let fixture = Fixture::new(source);
            let mut state = DaemonState::default();
            run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
                let manifest = fixture.preview(tx);
                if at_stage {
                    let admitted = fixture.admit();
                    fixture.become_worktree();
                    let request = stage_req(manifest.clone(), Vec::new());
                    let result = stage_import(tx, &request, admitted);
                    assert_refused(tx, result, &manifest, State::Previewed, &case);
                    return Ok(());
                }
                let staged = fixture.stage(tx, manifest, Selected::All)?;
                let staged = staged.result.expect("staged");
                let admitted = fixture.admit();
                fixture.become_worktree();
                let result = commit_import(tx, &commit_req(staged.clone()), admitted);
                assert_refused(tx, result, &staged, State::Staged, &case);
                Ok(())
            })
            .expect("run")
            .expect("accepted");
        }
    }
}

#[test]
fn a_move_into_an_already_imported_project_is_refused_and_not_a_duplicate() {
    for selected in [Selected::All, Selected::ProjectOnly] {
        let case = format!("{selected:?}");
        let fixture = Fixture::new(Source::T3);
        let mut state = DaemonState::default();
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            create_project(tx, &pstr(&fixture.main_repo), REPO_BINDING_KIND)?;
            let manifest = fixture.preview(tx);
            fixture.become_worktree();
            let result = fixture.stage(tx, manifest.clone(), selected);
            assert_drifted(tx, result, &manifest, State::Previewed, &case);
            assert_eq!(tx.rows::<v1::Project>().len(), 1, "{case}");
            Ok(())
        })
        .expect("run")
        .expect("accepted");
    }
}

/// Adds a second thread to the folder of `fixture`; the returned closure takes it away again.
fn add_second_thread(fixture: &Fixture, source: Source) -> impl Fn() + 'static {
    let root = PathBuf::from(&fixture.path);
    let cwd = pstr(&fixture.folder);
    let file = match source {
        Source::Claude => {
            let file = root.join("projects/p/second.jsonl");
            write_claude_session(&file, "second", &cwd, "Second");
            file
        }
        Source::Codex => {
            let file = root.join("sessions/2026/04/01/second.jsonl");
            write_codex_rollout(&file, "second", &cwd, "Second");
            file
        }
        _ => {
            let db = root.join("statev2.sqlite");
            let sql = "INSERT INTO projection_threads VALUES ('second', 'p', 'Second', NULL, '1', '1');
                       INSERT INTO projection_thread_messages VALUES ('m2', 'second', 'user', 'hi', '1');";
            let conn = rusqlite::Connection::open(&db).expect("open");
            conn.execute_batch(sql).expect("second thread");
            db
        }
    };
    move || {
        if file.extension().is_some_and(|ext| ext == "sqlite") {
            let conn = rusqlite::Connection::open(&file).expect("open");
            let sql = "DELETE FROM projection_threads WHERE thread_id = 'second'";
            assert_eq!(conn.execute(sql, []).expect("delete"), 1);
        } else {
            fs::remove_file(&file).expect("remove thread file");
        }
    }
}

#[test]
fn a_selected_thread_that_vanished_refuses_the_whole_import() {
    for source in [Source::Claude, Source::Codex, Source::T3] {
        for after_stage in [false, true] {
            let case = format!("{source:?} after_stage={after_stage}");
            let fixture = Fixture::new(source);
            let remove = add_second_thread(&fixture, source);
            let mut state = DaemonState::default();
            run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
                let manifest = fixture.preview(tx);
                if after_stage {
                    let staged = fixture.commit_ready(tx, manifest)?;
                    remove();
                    let result = fixture.commit(tx, staged.clone());
                    assert_refused(tx, result, &staged, State::Staged, &case);
                } else {
                    remove();
                    let request = stage_req(manifest.clone(), Vec::new());
                    let result = stage_import(tx, &request, fixture.admit());
                    assert_refused(tx, result, &manifest, State::Previewed, &case);
                }
                let manifest = fixture.preview(tx);
                let staged = fixture.commit_ready(tx, manifest)?;
                fixture.commit(tx, staged)?;
                assert_eq!(tx.rows::<v1::Mission>().len(), 1, "{case}");
                Ok(())
            })
            .expect("run")
            .expect("accepted");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_thread_file_that_vanishes_between_the_two_reads_of_a_commit_refuses_it() {
    for source in [Source::Claude, Source::Codex] {
        let case = format!("{source:?}");
        let fixture = Fixture::new(source);
        let remove = add_second_thread(&fixture, source);
        let mut state = DaemonState::default();
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let manifest = fixture.preview(tx);
            let staged = fixture.commit_ready(tx, manifest)?;
            let items = list_manifest_items(tx, &staged.id);
            let threads = items_of_kind(&items, "thread").into_iter();
            let paths: Vec<String> = threads.map(|item| item.source_path.clone()).collect();
            source::hooks::on_before_open(remove);
            let (scan, thread_turns) = source::scan_and_load_snapshot(
                fixture.kind,
                &fixture.path,
                &fixture.tmp.state_dir(),
                &paths,
                MAX_MIGRATED_THREAD_MESSAGES,
            )?;
            let listed = scan.migration.as_ref().expect("plan").threads.len();
            assert_eq!((listed, thread_turns.len()), (2, 1), "{case}");
            let admitted = Admitted {
                thread_turns,
                ..Admitted::from_scan(Ok(scan))
            };
            let result = commit_import(tx, &commit_req(staged.clone()), admitted);
            assert_refused(tx, result, &staged, State::Staged, &case);
            Ok(())
        })
        .expect("run")
        .expect("accepted");
    }
}
