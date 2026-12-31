// SPDX-License-Identifier: AGPL-3.0-only
//! What an import says to the activity journal and what its removal takes back, on a store that commits.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use akort_daemon_kernel::event_scope::ACTIVITY_FLOOR_KEY;
use akort_daemon_kernel::import_scope::read_import_origin;
use akort_proto::v1::ActivityAudience;

use super::snapshots::{
    LoadedThreadTurns, MigrationItemMeta, MigrationPlan, MigrationProject, MigrationThread,
    MigrationTurn,
};
use super::source::Fingerprint;
use super::worktree_tests::{
    TempDir, admit_with_turns, cmd_meta, commit_req, preview_req, pstr, stage_req, write_t3_db,
};
use super::*;
use crate::storage::{OpenOptions, Store, read_meta, set_meta};

const CREATOR: &str = "alice";
const THREADS_IN_BULK: usize = 5_000;

/// Runs one step as one committed transaction of [`CREATOR`].
type Commit<'a> = &'a mut dyn FnMut(&mut dyn FnMut(&mut Tx));

fn on_store(dir: &TempDir, test: impl FnOnce(Commit<'_>)) {
    let state_dir = dir.path().join("store");
    let options = OpenOptions {
        state_dir: &state_dir,
        environment_id: Some("env"),
        clock: Arc::new(crate::clock::SystemClock),
        outbox_notify: Default::default(),
        mesh: Default::default(),
    };
    let store = Store::open(options, |writer| {
        test(&mut |step| {
            let done = writer.internal(|tx| {
                tx.actor = CREATOR;
                step(tx);
                Ok(())
            });
            done.expect("commit").expect("accepted");
        });
        Ok(())
    });
    store.expect("open store").shutdown();
}

/// Imports `path` and returns the manifest id that its commit request named.
fn import(commit: Commit<'_>, kind: SourceKind, path: &Path, dir: &TempDir) -> String {
    let (path, state_dir) = (pstr(path), dir.state_dir());
    let scan = || Admitted::from_scan(source::scan(kind, &path, &state_dir));
    let mut manifest_id = String::new();
    commit(&mut |tx| {
        let previewed = preview_import(tx, &preview_req(kind, &path), scan()).expect("preview");
        let request = stage_req(previewed.result.expect("manifest"), Vec::new());
        let staged = stage_import(tx, &request, scan()).expect("stage");
        let request = commit_req(staged.result.expect("staged"));
        let admitted = if kind.is_snapshot() {
            admit_with_turns(kind, &path, &state_dir)
        } else {
            scan()
        };
        commit_import(tx, &request, admitted).expect("import");
        manifest_id = request.manifest_ref.expect("manifest").id;
    });
    manifest_id
}

fn rows(commit: Commit<'_>) -> Vec<v1::ActivityEvent> {
    let mut rows = Vec::new();
    commit(&mut |tx| rows = tx.rows::<v1::ActivityEvent>().values().cloned().collect());
    rows
}

/// The one thread `t`, in the one project of `workspace`.
fn write_snapshot(source: &Path, workspace: &Path) {
    let body = format!(
        "INSERT INTO projection_projects VALUES ('p', 'App', '{}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES ('t', 'p', 'Thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES ('m', 't', 'user', 'hi', '2026-04-01T01:00:00Z');",
        pstr(workspace),
    );
    write_t3_db(source, "title", &body);
}

fn git_folder(dir: &TempDir, name: &str) -> std::path::PathBuf {
    let path = dir.path().join(name);
    fs::create_dir_all(path.join(".git")).expect("git folder");
    path
}

fn assert_committed_row(row: &v1::ActivityEvent, manifest_id: &str, title: &str) {
    assert_eq!(row.kind, Some(ActivityKind::ImportCommitted as i32));
    assert_eq!(row.severity, Some(ActivitySeverity::Success as i32));
    assert_eq!(row.audience, Some(ActivityAudience::Principal as i32));
    assert_eq!(row.principal_id, CREATOR);
    assert_eq!(row.owning_manifest_id.as_deref(), Some(manifest_id));
    let subject = row.subject.as_ref().expect("subject");
    assert_eq!(
        (subject.kind.as_str(), subject.id.as_str()),
        (MANIFESTS, manifest_id)
    );
    assert_eq!((row.subject_title.as_str(), row.count), (title, 1));
    let place = (&row.mission_id, &row.agent_id, &row.project_id);
    assert_eq!(place, (&None, &None, &None), "an import has no thread");
}

#[test]
fn a_folder_is_named_by_its_own_last_part_or_else_by_its_source() {
    let mut row = ImportRow {
        id: "import-1".into(),
        actor: CREATOR.into(),
        kind: SourceKind::Dir,
        path: String::new(),
        state: State::Committed,
        record: ImportRecord::default(),
    };
    for (path, title) in [
        ("/home/parent/some-folder", "some-folder"),
        ("/home/parent/some-folder/", "some-folder"),
        ("/home/parent/ spaced out ", "spaced out"),
        ("/home/parent/   ", "Folder"),
        ("/home/parent/\u{7}\t", "Folder"),
        ("/home/parent/\u{200b}", "Folder"),
        ("/home/parent/\u{feff}", "Folder"),
        ("/home/parent/\u{180b}\u{1bca0}\u{1d173}", "Folder"),
        ("/home/parent/my\u{200b}app", "my\u{200b}app"),
        ("/home/parent/\u{feff}app", "\u{feff}app"),
        ("/home/parent/プロジェクト", "プロジェクト"),
        ("/", "Folder"),
    ] {
        row.path = path.into();
        assert_eq!(source_title(&row), title, "{path:?}");
    }
    row.kind = SourceKind::Repo;
    row.record.resolved_workspace_root = Some("/home/parent/main".into());
    assert_eq!(source_title(&row), "main", "the folder it resolved to");
}

#[test]
fn each_import_adds_one_row_that_names_the_manifest_of_its_request() {
    let dir = TempDir::new("activity-kinds");
    let workspace = git_folder(&dir, "workspace");
    let repo = git_folder(&dir, "some-repo");
    let folder = dir.path().join("some-folder");
    fs::create_dir_all(&folder).expect("folder");
    let snapshot = dir.path().join("snapshot");
    write_snapshot(&snapshot, &workspace);
    on_store(&dir, |commit| {
        for (at, (kind, path, title)) in [
            (SourceKind::T3Code, &snapshot, "T3 Code"),
            (SourceKind::Dir, &folder, "some-folder"),
            (SourceKind::Repo, &repo, "some-repo"),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest_id = import(commit, kind, path, &dir);
            let rows = rows(commit);
            assert_eq!(rows.len(), at + 1, "{title}: one more row");
            assert_committed_row(&rows[at], &manifest_id, title);
        }
    });
}

fn bulk_thread(n: usize) -> MigrationThread {
    MigrationThread {
        source_path: format!("thread:{n}"),
        thread_id: n.to_string(),
        title: format!("Thread {n}"),
        project_key: Some("p".into()),
        workspace_root: None,
        provider: None,
        model: None,
        native_session_id: None,
        message_count: 1,
        created_at: None,
        updated_at: None,
        detail: String::new(),
        outline: Default::default(),
        folder: None,
    }
}

/// Commits one staged import of [`THREADS_IN_BULK`] threads, which no source scan would list at once.
fn commit_in_bulk(tx: &mut Tx) {
    let threads: Vec<_> = (0..THREADS_IN_BULK).map(bulk_thread).collect();
    let turns: BTreeMap<String, LoadedThreadTurns> = threads
        .iter()
        .map(|thread| {
            let turn = MigrationTurn {
                role: "user".into(),
                text: "hi".into(),
                fully_scrubbed: true,
                created_at: None,
            };
            let loaded = LoadedThreadTurns {
                turns: vec![turn],
                ..Default::default()
            };
            (thread.source_path.clone(), loaded)
        })
        .collect();
    let kinds = threads
        .iter()
        .map(|thread| (thread.source_path.clone(), "thread"));
    let kinds: Vec<_> = std::iter::once(("project:p".to_owned(), "project"))
        .chain(kinds)
        .collect();
    let items = kinds.iter().map(|(path, _)| v1::ImportItem {
        source_path: path.clone(),
        project_key: Some("p".into()),
        ..Default::default()
    });
    let mut row = ImportRow {
        id: "import-bulk".into(),
        actor: CREATOR.into(),
        kind: SourceKind::T3Code,
        path: "/src".into(),
        state: State::Previewed,
        record: ImportRecord {
            items: items.collect(),
            ..Default::default()
        },
    };
    store::insert(tx.sql(), &row, 1).expect("insert");
    row.state = State::Staged;
    store::update(tx.sql(), &row, State::Previewed, 1).expect("stage");
    row.state = State::Committed;
    let item_meta = kinds.iter().map(|(path, kind)| {
        let meta = MigrationItemMeta {
            item_kind: (*kind).into(),
            title: String::new(),
            detail: String::new(),
            project_key: Some("p".into()),
            message_count: None,
            workspace_root: None,
            updated_at_ms: None,
        };
        (path.clone(), meta)
    });
    let scan = Scan {
        path: "/src".into(),
        resolved_workspace_root: None,
        resolved_fingerprint: None,
        fingerprint: Fingerprint::default(),
        turns: Vec::new(),
        items: kinds
            .iter()
            .map(|(path, _)| ScannedItem {
                source_path: path.clone(),
                skipped: false,
            })
            .collect(),
        migration: Some(MigrationPlan {
            flavor: SourceKind::T3Code,
            projects: vec![MigrationProject {
                source_path: "project:p".into(),
                project_key: "p".into(),
                title: "App".into(),
                workspace_root: None,
                default_model: None,
                updated_at: None,
                folders: Vec::new(),
            }],
            threads,
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: item_meta.collect(),
            markers: Vec::new(),
            folders: Vec::new(),
            owned_sessions: Vec::new(),
            managed_paths: Vec::new(),
        }),
    };
    let kinds = BTreeMap::new();
    commit_snapshot(tx, row, State::Staged, &scan, &turns, &kinds, true).expect("import");
}

#[test]
fn importing_five_thousand_finished_threads_adds_one_row() {
    let dir = TempDir::new("activity-bulk");
    on_store(&dir, |commit| {
        commit(&mut |tx| commit_in_bulk(tx));
        let rows = rows(commit);
        assert_eq!(rows.len(), 1);
        assert_committed_row(&rows[0], "import-bulk", "T3 Code");
        commit(&mut |tx| {
            let missions = tx.rows::<v1::Mission>();
            assert_eq!(missions.len(), THREADS_IN_BULK);
            let settled = tx.internal_ref().agents.values();
            assert_eq!(
                settled.filter(|agent| agent.turn_settled).count(),
                THREADS_IN_BULK
            );
            let expected = ImportOrigin {
                import_id: "import-bulk".into(),
                creator: CREATOR.into(),
            };
            for id in missions.keys() {
                let origin = read_import_origin(tx.sql(), MISSIONS, id).expect("origin");
                assert_eq!(origin.as_ref(), Some(&expected), "{id}");
            }
        });
    });
}

fn origins(commit: Commit<'_>) -> Vec<String> {
    let mut found = Vec::new();
    commit(&mut |tx| {
        let query = "SELECT key FROM meta WHERE key LIKE 'import!_origin:%' ESCAPE '!'";
        let mut keys = tx.sql().prepare(query).expect("prepare");
        let keys = keys.query_map([], |row| row.get(0)).expect("query");
        found = keys.collect::<Result<_, _>>().expect("keys");
    });
    found
}

#[test]
fn a_removal_deletes_the_rows_of_its_import_and_nothing_else() {
    let dir = TempDir::new("activity-removal");
    let (workspace, repo) = (git_folder(&dir, "workspace"), git_folder(&dir, "repo"));
    let snapshot = dir.path().join("snapshot");
    write_snapshot(&snapshot, &workspace);
    on_store(&dir, |commit| {
        let kept_import = import(commit, SourceKind::Repo, &repo, &dir);
        let kept_origins = origins(commit);
        assert_eq!(kept_origins.len(), 1, "the project of the repository");
        let removed = import(commit, SourceKind::T3Code, &snapshot, &dir);
        assert_eq!(origins(commit).len(), 3, "and a thread and its project");

        commit(&mut |tx| {
            let mission = tx.rows::<v1::Mission>().values().next().cloned();
            let mission = mission.expect("the imported thread");
            let failed =
                || ActivityDraft::new(ActivityKind::AgentFailed, ActivitySeverity::Warning);
            let mut elsewhere = failed();
            elsewhere.project_id = Some("project-elsewhere".into());
            tx.record_activity(elsewhere);
            let mut in_project = failed();
            in_project.project_id = Some(mission.project_id.clone());
            tx.record_activity(in_project);
            let mut in_thread = failed();
            in_thread.mission_id = mission.r#ref.map(|mission| mission.id);
            tx.record_activity(in_thread);
            set_meta(tx.sql(), ACTIVITY_FLOOR_KEY, "41").expect("floor");
        });
        let before = rows(commit);
        let owner = |row: &v1::ActivityEvent| row.owning_manifest_id.clone();
        let (own, other) = (Some(removed.clone()), Some(kept_import));
        assert_eq!(
            before.iter().map(owner).collect::<Vec<_>>(),
            [other, own.clone(), None, own.clone(), own.clone()]
        );

        commit(&mut |tx| {
            let request = v1::RemoveImportRequest {
                meta: cmd_meta(3),
                copy_ref: Some(tx.make_ref(MANIFESTS, &removed, 0)),
            };
            remove_import(tx, &request).expect("removed");
        });
        let kept: Vec<_> = before.into_iter().filter(|row| owner(row) != own).collect();
        assert_eq!(rows(commit), kept, "no row is added or changed");
        assert_eq!(origins(commit), kept_origins);
        commit(&mut |tx| {
            let floor = read_meta(tx.sql(), ACTIVITY_FLOOR_KEY).expect("floor");
            assert_eq!(floor.as_deref(), Some("41"), "a removal is no eviction");
        });
    });
}
