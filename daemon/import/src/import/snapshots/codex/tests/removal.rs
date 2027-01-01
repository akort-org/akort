// SPDX-License-Identifier: AGPL-3.0-only
//! A nested import that is committed to a store, and then removed.

use std::sync::Arc;

use akort_daemon_kernel::session::read_migrated_thread_meta;
use akort_proto::v1;

use super::{Home, write_chain};
use crate::import::remove_import;
use crate::import::source::SourceKind;
use crate::import::worktree_tests::{
    TempDir, cmd_meta, items_of_kind, preview_req, pstr, run_snapshot_wave,
};
use crate::import::{Admitted, preview_import, source, store};
use crate::storage::{OpenOptions, Store, Tx};

/// Runs one step as one committed transaction.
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
                tx.actor = "alice";
                step(tx);
                Ok(())
            });
            done.expect("commit").expect("accepted");
        });
        Ok(())
    });
    store.expect("open store").shutdown();
}

fn count(tx: &Tx, query: &str, value: &str) -> i64 {
    let found = tx.sql().query_row(query, [value], |row| row.get(0));
    found.expect("count")
}

/// Rows of `meta` and of the origin tables that name `id`.
fn origins_naming(tx: &Tx, id: &str) -> i64 {
    let query = "SELECT (SELECT COUNT(*) FROM meta WHERE instr(key, ?1) OR instr(value, ?1))
         + (SELECT COUNT(*) FROM imported_threads WHERE agent_id = ?1)
         + (SELECT COUNT(*) FROM imported_sessions WHERE agent_id = ?1)";
    count(tx, query, id)
}

fn transcript_rows(tx: &Tx) -> i64 {
    count(
        tx,
        "SELECT COUNT(*) FROM transcript_items WHERE id <> ?1",
        "",
    )
}

#[test]
fn a_nested_import_is_written_as_a_tree_and_removed_without_a_trace() {
    let home = Home::new("codex-removal");
    write_chain(&home);
    let dir = TempDir::new("codex-removal");
    let (path, state_dir) = (pstr(&home.root), dir.state_dir());
    on_store(&dir, |commit| {
        let mut mission = None;
        commit(&mut |tx| {
            let wave = run_snapshot_wave(tx, SourceKind::Codex, &path, &state_dir);
            let (_, items) = wave.expect("imported");
            let threads = items_of_kind(&items, "thread");
            assert_eq!(threads.len(), 1);
            mission = threads[0].copy_ref.clone();
        });

        let mut ids = Vec::new();
        commit(&mut |tx| {
            let agents = tx.rows::<v1::Agent>();
            assert_eq!(agents.len(), 4);
            let titled = |title: &str| {
                let mut agents = agents.iter();
                agents.find(|(_, agent)| agent.title == title).expect(title)
            };
            let mut above = titled("Coordinator").0;
            for (source_id, title, role, children) in [
                ("a", "Kepler: Map the parser", "implementer", 1),
                ("b", "Euler: Read the lexer", "researcher", 1),
                ("c", "Check it", "researcher", 0),
            ] {
                let (id, agent) = titled(title);
                assert_eq!(agent.parent_id.as_ref(), Some(above), "{title}");
                assert_eq!(agent.role_key, role);
                assert_eq!(agent.child_count, children);
                assert_eq!(agent.state, Some(v1::AgentState::Done as i32));
                let items = tx.transcripts().thread_item_ids(&agent.thread_id);
                assert_eq!(items.expect("transcript").len(), 3, "{title}");
                let origin = read_migrated_thread_meta(tx.sql(), id).expect("origin");
                assert_eq!(origin.source_flavor, "codex");
                assert_eq!(origin.source_thread_id, source_id);
                assert_eq!(origin.native_session_id.as_deref(), Some(source_id));
                above = id;
            }
            ids = agents.keys().cloned().collect();
            for id in &ids {
                assert!(origins_naming(tx, id) > 0, "the search finds {id}");
            }
            assert!(transcript_rows(tx) > 0);
            assert_eq!(tx.rows::<v1::ActivityEvent>().len(), 1);
        });

        commit(&mut |tx| {
            let scan = Admitted::from_scan(source::scan(SourceKind::Codex, &path, &state_dir));
            let request = preview_req(SourceKind::Codex, &path);
            let previewed = preview_import(tx, &request, scan).expect("preview");
            let manifest = previewed.result.expect("manifest");
            let row = store::load(tx.sql(), &manifest.id, tx.actor).expect("row");
            let duplicate = Some(v1::ImportItemDisposition::Duplicate as i32);
            let threads = items_of_kind(&row.record.items, "thread");
            assert_eq!(threads[0].disposition, duplicate, "a second import");
        });

        commit(&mut |tx| {
            let request = v1::RemoveImportRequest {
                meta: cmd_meta(3),
                copy_ref: mission.clone(),
            };
            remove_import(tx, &request).expect("removed");
        });
        commit(&mut |tx| {
            assert!(tx.rows::<v1::Agent>().is_empty());
            assert!(tx.rows::<v1::Mission>().is_empty());
            assert!(tx.rows::<v1::ActivityEvent>().is_empty());
            assert!(tx.internal_ref().agents.is_empty());
            assert_eq!(transcript_rows(tx), 0);
            for id in &ids {
                assert_eq!(origins_naming(tx, id), 0, "{id}");
            }
        });
    });
}
