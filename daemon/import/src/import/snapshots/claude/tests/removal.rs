// SPDX-License-Identifier: AGPL-3.0-only
//! A nested import that is committed to a store, found again, and removed.

use std::path::Path;
use std::sync::Arc;

use akort_daemon_kernel::session::MIGRATED_THREAD_META_PREFIX;
use akort_proto::v1;

use super::*;
use crate::import::worktree_tests::{
    admit_with_turns, cmd_meta, commit_req, list_manifest_items, preview_req, stage_req,
};
use crate::import::{
    Admitted, MANIFESTS, commit_import, preview_import, remove_import, source, stage_import,
};
use crate::storage::{OpenOptions, Store, Tx};

const KIND: SourceKind = SourceKind::ClaudeCode;

/// Runs one step as one committed transaction.
type Commit<'a> = &'a mut dyn FnMut(&mut dyn FnMut(&mut Tx));

fn on_store(state_dir: &Path, test: impl FnOnce(Commit<'_>)) {
    let options = OpenOptions {
        state_dir,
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

fn migrated(tx: &Tx) -> Vec<(String, serde_json::Value)> {
    let query = "SELECT key, value FROM meta WHERE substr(key, 1, length(?1)) = ?1";
    let mut found = tx.sql().prepare(query).expect("prepare");
    let found = found.query_map([MIGRATED_THREAD_META_PREFIX], |row| {
        let (key, value): (String, String) = (row.get(0)?, row.get(1)?);
        Ok((key, serde_json::from_str(&value).expect("json")))
    });
    let found: Result<_, _> = found.expect("query").collect();
    found.expect("rows")
}

fn transcripts(tx: &Tx) -> i64 {
    let count = "SELECT COUNT(*) FROM transcript_items";
    tx.sql()
        .query_row(count, [], |row| row.get(0))
        .expect("count")
}

fn agent_titled(tx: &Tx, title: &str) -> v1::Agent {
    let mut agents = tx.rows::<v1::Agent>().values();
    agents
        .find(|agent| agent.title == title)
        .expect(title)
        .clone()
}

fn id_of(agent: &v1::Agent) -> &str {
    &agent.r#ref.as_ref().expect("ref").id
}

#[test]
fn a_nested_import_is_removed_with_all_its_agents() {
    let source = Source::new("claude-removal");
    let launch = |id: &str, agent: &str| {
        let result = tool_result("s", id, "Finished");
        let result = with(result, "toolUseResult", json!({"agentId": agent}));
        [tool_use("s", id, "Agent"), result]
    };
    let folder = "projects/p/s/subagents";
    source.write("projects/p/s.jsonl", &session("s", &launch("t1", "a")));
    let a = agent("s", "a", &launch("t2", "b"));
    source.write(&format!("{folder}/agent-a.jsonl"), &a);
    source.write(&format!("{folder}/agent-b.jsonl"), &agent("s", "b", &[]));
    let path = source.root.to_str().unwrap().to_owned();
    let state = fs::canonicalize(&source.state.0).unwrap();
    let scan = || Admitted::from_scan(source::scan(KIND, &path, &state));

    on_store(&state.join("store"), |commit| {
        let mut manifest = None;
        commit(&mut |tx| {
            let previewed = preview_import(tx, &preview_req(KIND, &path), scan());
            let previewed = previewed.expect("preview").result.expect("manifest");
            let staged = stage_import(tx, &stage_req(previewed, Vec::new()), scan());
            let request = commit_req(staged.expect("stage").result.expect("staged"));
            commit_import(tx, &request, admit_with_turns(KIND, &path, &state)).expect("import");
            manifest = request.manifest_ref;
        });
        let manifest = manifest.expect("manifest").id;

        commit(&mut |tx| {
            assert_eq!(tx.rows::<v1::Mission>().len(), 1);
            assert_eq!(tx.rows::<v1::Agent>().len(), 3);
            let root = agent_titled(tx, "Coordinator");
            let (a, b) = (agent_titled(tx, "Task of a"), agent_titled(tx, "Task of b"));
            assert_eq!(a.parent_id.as_deref(), Some(id_of(&root)));
            assert_eq!(b.parent_id.as_deref(), Some(id_of(&a)));
            let children = [&root, &a, &b].map(|agent| agent.child_count);
            assert_eq!(children, [1, 1, 0]);
            for agent in [&root, &a, &b] {
                let items = tx.transcripts().thread_item_ids(&agent.thread_id);
                assert!(items.expect("ids").len() > 1, "{}", agent.title);
            }
            let origins = migrated(tx);
            assert_eq!(origins.len(), 3);
            for (key, origin) in &origins {
                assert_eq!(origin["source_flavor"], "claude_code", "{key}");
            }
            assert_eq!(tx.rows::<v1::ActivityEvent>().len(), 1);
        });

        commit(&mut |tx| {
            let again = preview_import(tx, &preview_req(KIND, &path), scan());
            let again = again.expect("preview").result.expect("manifest");
            let items = list_manifest_items(tx, &again.id);
            let thread = items
                .iter()
                .find(|item| item.source_path.starts_with("thread:"));
            let duplicate = Some(v1::ImportItemDisposition::Duplicate as i32);
            assert_eq!(thread.expect("the session").disposition, duplicate);
        });

        commit(&mut |tx| {
            let request = v1::RemoveImportRequest {
                meta: cmd_meta(3),
                copy_ref: Some(tx.make_ref(MANIFESTS, &manifest, 0)),
            };
            remove_import(tx, &request).expect("removed");
        });
        commit(&mut |tx| {
            assert!(tx.rows::<v1::Mission>().is_empty());
            assert!(tx.rows::<v1::Agent>().is_empty());
            assert!(tx.internal_ref().agents.is_empty());
            assert!(tx.rows::<v1::ActivityEvent>().is_empty());
            assert_eq!(transcripts(tx), 0);
            assert!(migrated(tx).is_empty());
        });
    });
}
