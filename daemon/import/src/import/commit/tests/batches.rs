// SPDX-License-Identifier: AGPL-3.0-only
//! Commits written batch by batch: resume, cancel, refusals and copies of another run.

use akort_daemon_kernel::test_support::TempDir;

use super::support::*;
use super::*;
use crate::import::snapshots::{LoadedBatch, MigrationItemMeta, MigrationProject, T3_DB};
use crate::import::source::Fingerprint;
use crate::import::store::ImportRecord;
use crate::import::worktree_tests::{cmd_meta, commit_req};
use crate::import::{Admitted, BatchedCommit, MANIFESTS, cancel_import, commit_import};

/// A source whose root passes the fence; its threads are hand-built.
struct Source {
    kind: SourceKind,
    _dir: TempDir,
    path: String,
}

impl Source {
    fn new(label: &str) -> Self {
        Self::of(SourceKind::T3Code, label)
    }

    fn of(kind: SourceKind, label: &str) -> Self {
        let dir = TempDir::new(label);
        std::fs::write(dir.0.join(T3_DB), "").expect("database file");
        let path = std::fs::canonicalize(&dir.0).expect("canonical");
        let path = akort_daemon_kernel::fsutil::strip_windows_verbatim(&path);
        Self {
            kind,
            path: path.to_str().expect("utf-8").to_owned(),
            _dir: dir,
        }
    }

    fn scan(&self, ids: &[&str]) -> Scan {
        let project = MigrationProject {
            source_path: "project:p".into(),
            project_key: "p".into(),
            title: "App".into(),
            workspace_root: None,
            default_model: None,
            updated_at: None,
            folders: Vec::new(),
        };
        let item_meta = kinds(ids).into_iter().map(|(path, kind)| {
            let meta = MigrationItemMeta {
                item_kind: kind.into(),
                title: String::new(),
                detail: String::new(),
                project_key: Some("p".into()),
                message_count: None,
                workspace_root: None,
                updated_at_ms: None,
            };
            (path, meta)
        });
        let items = kinds(ids).into_iter().map(|(source_path, _)| ScannedItem {
            source_path,
            skipped: false,
        });
        Scan {
            path: self.path.clone(),
            resolved_workspace_root: None,
            resolved_fingerprint: None,
            fingerprint: Fingerprint::default(),
            turns: Vec::new(),
            items: items.collect(),
            migration: Some(MigrationPlan {
                flavor: self.kind,
                projects: vec![project],
                threads: ids.iter().map(|id| thread(id)).collect(),
                mcp_servers: Vec::new(),
                preferences: None,
                item_meta: item_meta.collect(),
                markers: Vec::new(),
                folders: Vec::new(),
                owned_sessions: Vec::new(),
                managed_paths: Vec::new(),
            }),
        }
    }

    /// Stores a staged import of `ids` and returns its manifest.
    fn stage(&self, tx: &mut Tx, id: &str, ids: &[&str], policy: v1::DuplicatePolicy) -> v1::Ref {
        let manifest = tx.make_ref(MANIFESTS, id, 2);
        let items = kinds(ids)
            .into_iter()
            .map(|(source_path, kind)| v1::ImportItem {
                source_path,
                item_kind: Some(kind.into()),
                project_key: Some("p".into()),
                disposition: Some(v1::ImportItemDisposition::New as i32),
                selected: Some(true),
                ..Default::default()
            });
        let mut row = ImportRow {
            id: id.to_owned(),
            actor: tx.actor.to_owned(),
            kind: self.kind,
            path: self.path.clone(),
            state: State::Previewed,
            record: ImportRecord {
                manifest: Some(v1::ImportManifest {
                    r#ref: Some(manifest.clone()),
                    ..Default::default()
                }),
                items: items.collect(),
                duplicate_policy: Some(policy as i32),
                fingerprint: Some(Fingerprint::default()),
                ..Default::default()
            },
        };
        store::insert(tx.sql(), &row, 1).expect("insert");
        row.state = State::Staged;
        store::update(tx.sql(), &row, State::Previewed, 1).expect("stage");
        manifest
    }

    fn run(&self, tx: &Tx, manifest: &v1::Ref, ids: &[&str]) -> BatchedCommit {
        let request = commit_req(manifest.clone());
        let actor = tx.actor.to_owned();
        BatchedCommit::new(request, actor, self.scan(ids), BTreeMap::new())
    }
}

/// Every item with its kind, the project first.
fn kinds(ids: &[&str]) -> Vec<(String, &'static str)> {
    let threads = ids.iter().map(|id| (format!("thread:{id}"), "thread"));
    std::iter::once(("project:p".to_owned(), "project"))
        .chain(threads)
        .collect()
}

fn batch<const N: usize>(threads: [(&str, LoadedThreadTurns); N]) -> LoadedBatch {
    let threads = threads.map(|(id, turns)| (format!("thread:{id}"), turns));
    LoadedBatch {
        paths: threads.iter().map(|(path, _)| path.clone()).collect(),
        turns: threads.into_iter().collect(),
    }
}

fn talk() -> LoadedThreadTurns {
    loaded(&["hi"], 0, None)
}

fn with_agents(count: u32) -> LoadedThreadTurns {
    let agents = (0..count).map(|at| agent(&format!("a{at}"), AgentSlot::Root, false));
    let tree = LoadedTree {
        outline: TreeOutline {
            agents: tally(count, count),
            ..Default::default()
        },
        agents: agents.collect(),
        ..Default::default()
    };
    loaded(&["hi"], 0, Some(tree))
}

fn broken() -> LoadedThreadTurns {
    let mut broken = with_agents(1);
    broken.tree.as_mut().expect("tree").agents[0].turns.clear();
    broken
}

fn row(tx: &Tx, manifest: &v1::Ref) -> ImportRow {
    store::load(tx.sql(), &manifest.id, tx.actor).expect("row")
}

fn finish(tx: &mut Tx, manifest: &v1::Ref, run: BatchedCommit) -> v1::Ref {
    let request = commit_req(manifest.clone());
    let done = commit_import(tx, &request, run.into_admitted()).expect("commit");
    done.result.expect("primary ref")
}

fn missions(tx: &Tx) -> usize {
    tx.rows::<v1::Mission>().len()
}

fn projects(tx: &Tx) -> usize {
    tx.rows::<v1::Project>().len()
}

/// Sorted kinds of what the import created.
fn created_kinds(row: &ImportRow) -> Vec<String> {
    let created = row.record.created.iter();
    let mut kinds: Vec<String> = created.map(|made| made.kind.clone()).collect();
    kinds.sort_unstable();
    kinds
}

fn outcome(row: &ImportRow) -> Vec<(String, Option<i32>, bool, Option<String>)> {
    let items = row.record.items.iter();
    items
        .map(|item| {
            let has_copy = item.copy_ref.is_some();
            let path = item.source_path.clone();
            (path, item.disposition, has_copy, item.detail.clone())
        })
        .collect()
}

#[test]
fn batches_show_while_staged_and_end_as_one_commit_would() {
    let source = Source::new("batches-same");
    let ids = ["a", "b", "c", "empty"];
    let empty = LoadedThreadTurns::default;
    let batched = with_tx(|tx| {
        let manifest = source.stage(tx, "import-1", &ids, v1::DuplicatePolicy::Skip);
        let mut run = source.run(tx, &manifest, &ids);
        run.write(tx, batch([("a", talk())])).expect("first");
        let staged = row(tx, &manifest);
        assert_eq!(staged.state, State::Staged);
        assert_eq!(staged.record.revision(), 2, "a retry stays valid");
        let status = staged.record.manifest.as_ref().expect("manifest").status;
        assert_eq!(status, None, "the stored manifest is not touched");
        assert_eq!((missions(tx), projects(tx)), (1, 1));
        let mission = staged.record.items[1].copy_ref.clone().expect("copy");
        let key = crate::import_scope::import_origin_key(MISSIONS, &mission.id);
        let origin = crate::storage::read_meta(tx.sql(), &key).expect("read");
        assert!(origin.is_some(), "its events already have an audience");

        let rest = batch([("b", with_agents(2)), ("c", talk()), ("empty", empty())]);
        run.write(tx, rest).expect("second");
        assert_eq!(missions(tx), 3);
        let primary = finish(tx, &manifest, run);
        assert_eq!(primary.id, mission.id, "the newest mission");
        assert_eq!((missions(tx), projects(tx)), (3, 1));
        row(tx, &manifest)
    });
    let single = with_tx(|tx| {
        let manifest = source.stage(tx, "import-1", &ids, v1::DuplicatePolicy::Skip);
        let all = batch([
            ("a", talk()),
            ("b", with_agents(2)),
            ("c", talk()),
            ("empty", empty()),
        ]);
        let admitted = Admitted {
            scan: Ok(source.scan(&ids)),
            thread_turns: all.turns,
            workspace_kinds: BTreeMap::new(),
        };
        commit_import(tx, &commit_req(manifest.clone()), admitted).expect("commit");
        row(tx, &manifest)
    });
    assert_eq!(batched.state, State::Committed);
    assert_eq!(batched.record.revision(), single.record.revision());
    assert_eq!(outcome(&batched), outcome(&single));
    assert_eq!(created_kinds(&batched), created_kinds(&single));
}

#[test]
fn a_commit_resumes_after_a_refused_batch_without_copying_twice() {
    for policy in [v1::DuplicatePolicy::Skip, v1::DuplicatePolicy::KeepBoth] {
        let source = Source::new("batches-resume");
        let ids = ["a", "b", "c"];
        with_tx(|tx| {
            let manifest = source.stage(tx, "import-1", &ids, policy);
            let mut run = source.run(tx, &manifest, &ids);
            run.write(tx, batch([("a", talk())])).expect("first");
            let refused = run.write(tx, batch([("b", broken()), ("c", talk())]));
            assert!(refused.is_err());
            assert_eq!(row(tx, &manifest).state, State::Staged);
            assert_eq!(missions(tx), 1, "the refused batch wrote nothing");

            let mut run = source.run(tx, &manifest, &ids);
            // A reader that began before the first batch was stored may hand it over again.
            run.write(tx, batch([("a", talk())])).expect("again");
            assert_eq!(missions(tx), 1);
            let rest = batch([("b", talk()), ("c", talk())]);
            run.write(tx, rest).expect("rest");
            finish(tx, &manifest, run);
            assert_eq!((missions(tx), projects(tx)), (3, 1), "{policy:?}");
            let done = row(tx, &manifest);
            assert_eq!(done.state, State::Committed);
            assert!(done.record.items.iter().all(|item| item.copy_ref.is_some()));
        });
    }
}

#[test]
fn the_state_budget_counts_one_run_so_a_resume_still_completes() {
    let source = Source::new("batches-budget");
    let ids = ["a", "b"];
    let many = (MAX_STATE_ENTITIES / 2 + 1) as u32;
    with_tx(|tx| {
        let manifest = source.stage(tx, "import-1", &ids, v1::DuplicatePolicy::Skip);
        let mut run = source.run(tx, &manifest, &ids);
        run.write(tx, batch([("a", with_agents(many))]))
            .expect("first");
        assert!(run.write(tx, batch([("b", with_agents(many))])).is_err());
        assert_eq!(row(tx, &manifest).state, State::Staged);

        let mut run = source.run(tx, &manifest, &ids);
        run.write(tx, batch([("b", with_agents(many))]))
            .expect("resumed");
        finish(tx, &manifest, run);
        assert_eq!(missions(tx), 2);
    });
}

#[test]
fn cancel_settles_what_landed_and_leaves_an_unwritten_import_cancelled() {
    let source = Source::new("batches-cancel");
    let ids = ["a", "b"];
    let cancel = |tx: &mut Tx, manifest: &v1::Ref| {
        let request = v1::CancelImportRequest {
            meta: cmd_meta(2),
            manifest_ref: Some(manifest.clone()),
        };
        cancel_import(tx, &request).expect("cancel");
        row(tx, manifest)
    };
    with_tx(|tx| {
        let manifest = source.stage(tx, "import-1", &ids, v1::DuplicatePolicy::Skip);
        assert_eq!(cancel(tx, &manifest).state, State::Cancelled);

        let manifest = source.stage(tx, "import-2", &ids, v1::DuplicatePolicy::Skip);
        let mut run = source.run(tx, &manifest, &ids);
        run.write(tx, batch([("a", talk())])).expect("first");
        assert!(run.write(tx, batch([("b", broken())])).is_err());
        let (settled, log) = warnings(|| cancel(tx, &manifest));
        assert_eq!(settled.state, State::Committed);
        assert_eq!(settled.record.revision(), 3);
        let dispositions: Vec<_> = settled
            .record
            .items
            .iter()
            .map(|i| i.disposition())
            .collect();
        use v1::ImportItemDisposition::{Imported, Skipped};
        assert_eq!(dispositions, [Imported, Imported, Skipped]);
        assert!(
            log.iter()
                .any(|line| line.contains("import_cancel_kept_written"))
        );
        assert!(run.write(tx, batch([("b", talk())])).is_err(), "too late");
        assert_eq!(missions(tx), 1);
    });
}

#[test]
fn drift_anywhere_refuses_the_first_batch_and_leaves_nothing() {
    let source = Source::new("batches-drift");
    let ids = ["a", "b"];
    with_tx(|tx| {
        let manifest = source.stage(tx, "import-1", &ids, v1::DuplicatePolicy::Skip);
        let mut scan = source.scan(&ids);
        let plan = scan.migration.as_mut().expect("plan");
        plan.item_meta.get_mut("thread:b").expect("b").project_key = Some("moved".into());
        let request = commit_req(manifest.clone());
        let mut run = BatchedCommit::new(request, tx.actor.to_owned(), scan, BTreeMap::new());
        assert!(run.write(tx, batch([("a", talk())])).is_err());

        let gone = LoadedBatch {
            paths: vec!["thread:a".into()],
            turns: BTreeMap::new(),
        };
        let mut run = source.run(tx, &manifest, &ids);
        assert!(run.write(tx, gone).is_err(), "gone between scan and load");
        assert_eq!((missions(tx), projects(tx)), (0, 0));
        assert!(row(tx, &manifest).record.created.is_empty());
    });
}

#[test]
fn a_second_commit_adds_nothing_for_the_same_or_another_manifest() {
    let source = Source::new("batches-twice");
    let ids = ["a", "b"];
    with_tx(|tx| {
        let manifest = source.stage(tx, "import-1", &ids, v1::DuplicatePolicy::Skip);
        let other = source.stage(tx, "import-2", &ids, v1::DuplicatePolicy::Skip);
        let mut first = source.run(tx, &manifest, &ids);
        let mut second = source.run(tx, &manifest, &ids);
        let mut third = source.run(tx, &other, &ids);
        for run in [&mut first, &mut second, &mut third] {
            run.write(tx, batch([("a", talk())])).expect("a");
        }
        assert_eq!(missions(tx), 1, "a staged copy counts as a copy");
        second.write(tx, batch([("b", talk())])).expect("b");
        first.write(tx, batch([("b", talk())])).expect("b again");
        finish(tx, &manifest, first);
        let request = commit_req(manifest.clone());
        assert!(commit_import(tx, &request, second.into_admitted()).is_err());
        third
            .write(tx, batch([("b", talk())]))
            .expect("b elsewhere");
        finish(tx, &other, third);
        assert_eq!((missions(tx), projects(tx)), (2, 1));
        assert!(row(tx, &other).record.created.is_empty());
    });
}

#[test]
fn an_emptied_session_file_refuses_its_batch_before_anything_of_it_is_written() {
    for kind in [SourceKind::ClaudeCode, SourceKind::Codex] {
        let source = Source::of(kind, "batches-emptied");
        let ids = ["a", "b", "c"];
        let session = |id: &str| LoadedThreadTurns {
            session: Some(thread(id).into()),
            ..talk()
        };
        with_tx(|tx| {
            let manifest = source.stage(tx, "import-1", &ids, v1::DuplicatePolicy::Skip);
            let mut run = source.run(tx, &manifest, &ids);
            run.write(tx, batch([("a", session("a"))])).expect("first");
            let emptied = LoadedThreadTurns::default();
            let refused = run.write(tx, batch([("b", session("b")), ("c", emptied)]));
            assert!(refused.is_err(), "{kind:?}");
            assert_eq!(missions(tx), 1, "{kind:?}");
            assert_eq!(row(tx, &manifest).state, State::Staged);
        });
    }
}
