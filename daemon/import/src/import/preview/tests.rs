// SPDX-License-Identifier: AGPL-3.0-only
//! Which source threads count as already copied, and which rejections the fence lets through.

use std::collections::BTreeMap;
use std::path::Path;

use akort_daemon_kernel::session::read_migrated_thread_meta;
use akort_proto::v1::IssueCode;

use super::*;
use crate::error::{not_found, revision_conflict};
use crate::harness::session_store::write_migrated_thread_meta;
use crate::import::worktree_tests::{
    TempDir, admit_with_turns, commit_req, items_of_kind, list_manifest_items, preview_req, pstr,
    stage_req, write_claude_session, write_t3_db,
};
use crate::import::{
    AGENTS, Admitted, SOURCE_CHANGED, commit_import, preview_import, stage_import,
};
use crate::state::DaemonState;
use crate::storage::run_detached;

const A: &str = "Alpha task";
const B: &str = "Beta task";
const REASON: &str = "Start Umcode once, quit it, then import again.";

fn detached(body: impl FnOnce(&mut Tx) -> Result<(), Rejection>) {
    run_detached(&mut DaemonState::default(), "env", chrono::Utc::now(), body)
        .expect("run")
        .expect("accepted");
}

/// Two top-level Umcode threads, `t-a` and `t-b`, with the given native session ids.
fn t3_source(tmp: &TempDir, native_a: &str, native_b: &str) -> String {
    let dir = tmp.path().join("t3");
    write_t3_db(
        &dir,
        "title",
        &format!(
            "CREATE TABLE projection_thread_sessions (
                 thread_id TEXT PRIMARY KEY, provider_name TEXT, provider_session_id TEXT
             );
             INSERT INTO projection_threads VALUES
                 ('t-a', NULL, '{A}', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z'),
                 ('t-b', NULL, '{B}', NULL, '2026-04-02T01:00:00Z', '2026-04-02T01:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                 ('m-a', 't-a', 'user', 'a', '2026-04-01T01:00:00Z'),
                 ('m-b', 't-b', 'user', 'b', '2026-04-02T01:00:00Z');
             INSERT INTO projection_thread_sessions VALUES
                 ('t-a', 'codex', '{native_a}'), ('t-b', 'codex', '{native_b}');"
        ),
    );
    pstr(&dir)
}

fn write_codex_session(path: &Path, session_id: &str, cwd: &str, prompt: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("rollout dir");
    let body = [
        serde_json::json!({"type":"session_meta","timestamp":"2026-04-01T10:00:00Z","payload":{"id":session_id,"cwd":cwd}}),
        serde_json::json!({"type":"response_item","timestamp":"2026-04-01T10:00:05Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":prompt}]}}),
    ]
    .map(|line| line.to_string())
    .join("\n");
    std::fs::write(path, format!("{body}\n")).expect("rollout");
}

/// Two Claude or Codex sessions with the given session ids.
fn session_source(tmp: &TempDir, kind: SourceKind, native_a: &str, native_b: &str) -> String {
    let cwd = pstr(tmp.path());
    let root = tmp.path().join(kind.as_str());
    for (file, native, prompt) in [("a.jsonl", native_a, A), ("b.jsonl", native_b, B)] {
        if kind == SourceKind::Codex {
            let path = root.join("sessions/2026/04/01").join(file);
            write_codex_session(&path, native, &cwd, prompt);
        } else {
            write_claude_session(&root.join(file), native, &cwd, prompt);
        }
    }
    pstr(&root)
}

/// Imports the threads with `titles`; each thread's title, whether it was imported now, and its copy mark.
fn import(
    tx: &mut Tx,
    kind: SourceKind,
    path: &str,
    state_dir: &Path,
    titles: &[&str],
) -> Result<BTreeMap<String, (bool, Option<bool>)>, Rejection> {
    let admit = || admit_with_turns(kind, path, state_dir);
    let manifest = preview_import(tx, &preview_req(kind, path), admit())?
        .result
        .expect("manifest");
    let selected: Vec<String> = list_manifest_items(tx, &manifest.id)
        .into_iter()
        .filter(|item| titles.contains(&item.title.as_deref().unwrap_or_default()))
        .map(|item| item.source_path)
        .collect();
    assert_eq!(selected.len(), titles.len(), "every title names one thread");
    let staged = stage_import(tx, &stage_req(manifest, selected), admit())?
        .result
        .expect("staged");
    commit_import(tx, &commit_req(staged.clone()), admit())?;
    let items = list_manifest_items(tx, &staged.id);
    Ok(items_of_kind(&items, "thread")
        .into_iter()
        .map(|item| {
            let imported = item.disposition == Some(v1::ImportItemDisposition::Imported as i32);
            let title = item.title.clone().expect("title");
            (title, (imported, item.verified_existing_copy))
        })
        .collect())
}

fn agent_of_thread(tx: &Tx, thread_id: &str) -> String {
    tx.rows::<v1::Agent>()
        .keys()
        .find(|id| {
            read_migrated_thread_meta(tx.sql(), id)
                .is_some_and(|meta| meta.source_thread_id == thread_id)
        })
        .cloned()
        .expect("imported agent")
}

fn put_child(tx: &mut Tx, kind: SourceKind, parent: &str, thread_id: &str, native: &str) {
    let id = tx.next_id("agent");
    let meta = MigratedThreadMeta {
        source_flavor: kind.as_str().to_owned(),
        source_thread_id: thread_id.to_owned(),
        source_provider: None,
        source_model: None,
        native_session_id: Some(native.to_owned()),
        imported_through_ordinal: 1,
    };
    write_migrated_thread_meta(tx.sql(), &id, &meta).expect("child meta");
    let agent = v1::Agent {
        r#ref: Some(tx.make_ref(AGENTS, &id, 1)),
        parent_id: Some(parent.to_owned()),
        thread_id: format!("thread-{id}"),
        ..Default::default()
    };
    tx.put(agent);
}

#[test]
fn umcode_roots_sharing_a_native_session_are_confirmed_one_by_one() {
    for (first, second) in [(A, B), (B, A)] {
        let tmp = TempDir::new("shared-native");
        let state_dir = tmp.state_dir();
        let path = t3_source(&tmp, "native-1", "native-1");
        detached(|tx| {
            let kind = SourceKind::T3Code;
            let (_, natives) = {
                let out = import(tx, kind, &path, &state_dir, &[first])?;
                assert_eq!((out[first], out[second]), ((true, None), (false, None)));
                committed_thread_identities(tx, kind.as_str())?
            };
            assert!(natives.contains("native-1"), "the fixture must collide");

            let out = import(tx, kind, &path, &state_dir, &[first])?;
            assert_eq!(out[first], (false, Some(true)));
            assert_eq!(out[second], (false, None), "never copied");

            let out = import(tx, kind, &path, &state_dir, &[second])?;
            assert_eq!(out[second], (true, None));

            let out = import(tx, kind, &path, &state_dir, &[first, second])?;
            assert_eq!(out[first], (false, Some(true)));
            assert_eq!(out[second], (false, Some(true)));
            Ok(())
        });
    }
}

#[test]
fn an_umcode_child_with_the_ids_of_a_root_does_not_confirm_that_root() {
    let tmp = TempDir::new("t3-child-ids");
    let state_dir = tmp.state_dir();
    let path = t3_source(&tmp, "native-a", "native-b");
    detached(|tx| {
        let kind = SourceKind::T3Code;
        import(tx, kind, &path, &state_dir, &[A, B])?;
        let (root_a, root_b) = (agent_of_thread(tx, "t-a"), agent_of_thread(tx, "t-b"));
        tx.remove::<v1::Agent>(&root_b).expect("root b");
        put_child(tx, kind, &root_a, "t-b", "native-b");

        let (threads, natives) = committed_thread_identities(tx, kind.as_str())?;
        assert_eq!(threads, HashSet::from(["t-a".to_owned()]));
        assert_eq!(natives, HashSet::from(["native-a".to_owned()]));
        let out = import(tx, kind, &path, &state_dir, &[A, B])?;
        assert_eq!(out[A], (false, Some(true)));
        assert_eq!(out[B], (false, None), "only a child holds these ids");
        Ok(())
    });
}

#[test]
fn a_child_with_the_native_session_of_a_root_does_not_confirm_that_root() {
    for kind in [SourceKind::ClaudeCode, SourceKind::Codex] {
        let tmp = TempDir::new("native-child");
        let state_dir = tmp.state_dir();
        let path = session_source(&tmp, kind, "native-a", "native-b");
        detached(|tx| {
            import(tx, kind, &path, &state_dir, &[A])?;
            let root = tx.rows::<v1::Agent>().keys().next().cloned().expect("root");
            put_child(tx, kind, &root, "child", "native-b");
            let out = import(tx, kind, &path, &state_dir, &[A])?;
            assert_eq!(out[A], (false, Some(true)), "{kind:?}");
            assert_eq!(out[B], (false, None), "{kind:?}");
            Ok(())
        });
    }
}

#[test]
fn claude_and_codex_still_confirm_a_copy_by_native_session() {
    for kind in [SourceKind::ClaudeCode, SourceKind::Codex] {
        let tmp = TempDir::new("native-match");
        let state_dir = tmp.state_dir();
        let path = session_source(&tmp, kind, "native-1", "native-1");
        detached(|tx| {
            import(tx, kind, &path, &state_dir, &[A])?;
            let out = import(tx, kind, &path, &state_dir, &[A])?;
            assert_eq!(out[A], (false, Some(true)), "{kind:?}");
            assert_eq!(out[B], (false, Some(true)), "{kind:?}");
            Ok(())
        });
    }
}

#[test]
fn stage_and_commit_keep_a_scan_reason_and_hide_every_other_rejection() {
    let tmp = TempDir::new("fence-reason");
    let state_dir = tmp.state_dir();
    let path = t3_source(&tmp, "native-a", "native-b");
    detached(|tx| {
        let kind = SourceKind::T3Code;
        let admit = || admit_with_turns(kind, &path, &state_dir);
        let explained = || Admitted::err(unsupported().with_reason(REASON));
        let assert_reason = |rejected: Rejection| {
            assert_eq!(rejected, unsupported().with_reason(REASON));
        };
        let assert_conflict = |rejected: Rejection, revision: u64| {
            assert_eq!(rejected.code(), Some(IssueCode::RevisionConflict));
            assert_eq!(rejected.issue().current_revision, Some(revision));
            let shown = revision_conflict(revision).with_reason(SOURCE_CHANGED);
            assert_eq!(rejected, shown);
        };

        let manifest = preview_import(tx, &preview_req(kind, &path), admit())?
            .result
            .expect("manifest");
        let stage = stage_req(manifest, Vec::new());
        assert_reason(stage_import(tx, &stage, explained()).expect_err("stage"));
        for plain in [unsupported(), invalid(), not_found()] {
            let refused = stage_import(tx, &stage, Admitted::err(plain));
            assert_conflict(refused.expect_err("stage"), 1);
        }

        let staged = stage_import(tx, &stage, admit())?.result.expect("staged");
        let commit = commit_req(staged);
        assert_reason(commit_import(tx, &commit, explained()).expect_err("commit"));
        for plain in [unsupported(), invalid(), not_found()] {
            let refused = commit_import(tx, &commit, Admitted::err(plain));
            assert_conflict(refused.expect_err("commit"), 2);
        }
        commit_import(tx, &commit, admit())?;
        Ok(())
    });
}
