// SPDX-License-Identifier: AGPL-3.0-only
//! Which source threads count as already copied, and which rejections the fence lets through.

mod ownership;

use std::collections::BTreeMap;
use std::path::Path;

use akort_daemon_kernel::session::{read_migrated_thread_meta, write_migrated_thread_meta};
use akort_proto::v1::IssueCode;

use super::*;
use crate::error::{not_found, revision_conflict};
use crate::import::worktree_tests::{
    TempDir, admit_with_turns, commit_req, items_of_kind, list_manifest_items, preview_req, pstr,
    stage_req, write_claude_session, write_t3_db,
};
use crate::import::{
    AGENTS, Admitted, SOURCE_CHANGED, TRANSCRIPT, commit_import, preview_import, stage_import,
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

/// Two top-level Umcode threads, `t-a` and `t-b`, with the given provider and native session ids.
fn t3_source_with_provider(
    tmp: &TempDir,
    dir_name: &str,
    provider: &str,
    native_a: &str,
    native_b: &str,
) -> String {
    let dir = tmp.path().join(dir_name);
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
                 ('t-a', '{provider}', '{native_a}'), ('t-b', '{provider}', '{native_b}');"
        ),
    );
    pstr(&dir)
}

fn t3_source(tmp: &TempDir, native_a: &str, native_b: &str) -> String {
    t3_source_with_provider(tmp, "t3", "codex", native_a, native_b)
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

fn session_source_many(
    tmp: &TempDir,
    dir_name: &str,
    kind: SourceKind,
    entries: &[(&str, &str, &str)],
) -> String {
    let cwd = pstr(tmp.path());
    let root = tmp.path().join(dir_name);
    for (file, native, prompt) in entries {
        if kind == SourceKind::Codex {
            let path = root.join("sessions/2026/04/01").join(file);
            write_codex_session(&path, native, &cwd, prompt);
        } else {
            write_claude_session(&root.join(file), native, &cwd, prompt);
        }
    }
    pstr(&root)
}

/// Two Claude or Codex sessions with the given session ids.
fn session_source(tmp: &TempDir, kind: SourceKind, native_a: &str, native_b: &str) -> String {
    session_source_many(
        tmp,
        kind.as_str(),
        kind,
        &[("a.jsonl", native_a, A), ("b.jsonl", native_b, B)],
    )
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

fn put_child(
    tx: &mut Tx,
    kind: SourceKind,
    parent: &str,
    thread_id: &str,
    provider: Option<&str>,
    native: &str,
) -> String {
    let id = tx.next_id("agent");
    let meta = MigratedThreadMeta {
        source_flavor: kind.as_str().to_owned(),
        source_thread_id: thread_id.to_owned(),
        source_provider: provider.map(str::to_owned),
        source_model: None,
        native_session_id: Some(native.to_owned()),
        imported_through_ordinal: 1,
    };
    write_migrated_thread_meta(tx.sql(), &id, &meta).expect("child meta");
    let thread = format!("thread-{id}");
    let agent = v1::Agent {
        r#ref: Some(tx.make_ref(AGENTS, &id, 1)),
        parent_id: Some(parent.to_owned()),
        thread_id: thread.clone(),
        ..Default::default()
    };
    tx.put(agent);
    thread
}

fn put_turn(tx: &mut Tx, thread: &str, ordinal: u64, role: v1::TranscriptSpeakerRole, text: &str) {
    let id = tx.next_id(TRANSCRIPT);
    let item = v1::TranscriptItem {
        r#ref: Some(tx.make_ref(TRANSCRIPT, &id, 1)),
        thread_id: thread.to_owned(),
        turn_id: format!("turn-{thread}-{ordinal}"),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "owner".into(),
            text: text.into(),
            continuation_ref: None,
            author_role: Some(role as i32),
            author_label: None,
        })),
        ..Default::default()
    };
    tx.put(item);
}

#[test]
fn umcode_roots_sharing_a_native_session_are_confirmed_one_by_one() {
    for (first, second) in [(A, B), (B, A)] {
        let tmp = TempDir::new("shared-native");
        let state_dir = tmp.state_dir();
        let path = t3_source(&tmp, "native-1", "native-1");
        detached(|tx| {
            let kind = SourceKind::T3Code;
            let identities = {
                let out = import(tx, kind, &path, &state_dir, &[first])?;
                assert_eq!((out[first], out[second]), ((true, None), (false, None)));
                committed_thread_identities(tx, kind)?
            };
            assert!(
                identities.native_ids.contains("native-1"),
                "the fixture must collide"
            );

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
        put_child(tx, kind, &root_a, "t-b", None, "native-b");

        let identities = committed_thread_identities(tx, kind)?;
        assert_eq!(identities.thread_ids, HashSet::from(["t-a".to_owned()]));
        assert_eq!(
            identities.native_ids,
            HashSet::from(["native-a".to_owned()])
        );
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
            put_child(tx, kind, &root, "child", None, "native-b");
            let manifest = preview_import(
                tx,
                &preview_req(kind, &path),
                admit_with_turns(kind, &path, &state_dir),
            )?
            .result
            .expect("manifest");
            let items = list_manifest_items(tx, &manifest.id);
            let b_item = items_of_kind(&items, "thread")
                .into_iter()
                .find(|item| item.title.as_deref() == Some(B))
                .expect("B");
            assert_eq!(
                b_item.disposition,
                Some(v1::ImportItemDisposition::New as i32),
                "{kind:?}"
            );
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
        let path = session_source(&tmp, kind, "native-1", "native-other");
        let second = session_source_many(
            &tmp,
            "second",
            kind,
            &[("c.jsonl", "native-2", A), ("d.jsonl", "native-1", B)],
        );
        detached(|tx| {
            import(tx, kind, &path, &state_dir, &[A])?;
            let again = import(tx, kind, &path, &state_dir, &[A])?;
            assert_eq!(again[A], (false, Some(true)), "{kind:?}");
            let out = import(tx, kind, &second, &state_dir, &[A])?;
            assert_eq!(out[A], (true, None), "{kind:?}");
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

fn thread_dispositions(
    tx: &Tx,
    manifest_id: &str,
) -> BTreeMap<String, (Option<i32>, Option<bool>)> {
    let items = list_manifest_items(tx, manifest_id);
    items_of_kind(&items, "thread")
        .into_iter()
        .map(|item| {
            (
                item.title.clone().expect("title"),
                (item.disposition, item.verified_existing_copy),
            )
        })
        .collect()
}

#[test]
fn t3_root_and_child_native_ids_match_same_provider_even_under_keep_both() {
    const FRESH: &str = "Fresh task";
    for (kind, provider) in [
        (SourceKind::ClaudeCode, "claudeAgent"),
        (SourceKind::Codex, "codex"),
    ] {
        let tmp = TempDir::new("t3-provider-dup");
        let state_dir = tmp.state_dir();
        let t3_path = t3_source_with_provider(&tmp, "t3", provider, "native-root", "native-unused");
        let src_path = session_source_many(
            &tmp,
            kind.as_str(),
            kind,
            &[
                ("a.jsonl", "native-root", A),
                ("b.jsonl", "native-child", B),
                ("c.jsonl", "native-fresh", FRESH),
            ],
        );
        detached(|tx| {
            let t3_out = import(tx, SourceKind::T3Code, &t3_path, &state_dir, &[A])?;
            assert_eq!(t3_out[A], (true, None));
            let root_a = agent_of_thread(tx, "t-a");
            let child = put_child(
                tx,
                SourceKind::T3Code,
                &root_a,
                "t-child",
                Some(provider),
                "native-child",
            );
            let owner = v1::TranscriptSpeakerRole::TranscriptSpeakerOwner;
            put_turn(tx, &child, 1, owner, "do it");

            let admit = || admit_with_turns(kind, &src_path, &state_dir);
            let manifest = preview_import(tx, &preview_req(kind, &src_path), admit())?
                .result
                .expect("manifest");
            let preview_disps = thread_dispositions(tx, &manifest.id);
            let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
            let new = Some(v1::ImportItemDisposition::New as i32);
            assert_eq!(preview_disps[A].0, skipped, "{kind:?} root");
            assert_eq!(preview_disps[B].0, skipped, "{kind:?} child");
            assert_eq!(preview_disps[FRESH].0, new, "{kind:?} fresh");

            let mut stage = stage_req(manifest, Vec::new());
            stage.duplicate_policy = Some(v1::DuplicatePolicy::KeepBoth as i32);
            let staged = stage_import(tx, &stage, admit())?.result.expect("staged");
            let stage_disps = thread_dispositions(tx, &staged.id);
            assert_eq!(stage_disps[A].0, skipped, "{kind:?} staged root");
            assert_eq!(stage_disps[B].0, skipped, "{kind:?} staged child");
            assert_eq!(stage_disps[FRESH].0, new, "{kind:?} staged fresh");

            commit_import(tx, &commit_req(staged.clone()), admit())?;
            let commit_disps = thread_dispositions(tx, &staged.id);
            let imported = Some(v1::ImportItemDisposition::Imported as i32);
            assert_eq!(commit_disps[A], (skipped, Some(true)), "{kind:?} root");
            assert_eq!(commit_disps[B], (skipped, Some(true)), "{kind:?} child");
            assert_eq!(commit_disps[FRESH], (imported, None), "{kind:?} fresh");
            Ok(())
        });
    }
}

#[test]
fn t3_native_id_under_other_or_unknown_provider_is_imported() {
    let tmp = TempDir::new("t3-other-provider");
    let state_dir = tmp.state_dir();
    let t3_codex = t3_source_with_provider(&tmp, "t3-codex", "codex", "shared-id", "unused-1");
    let t3_claude =
        t3_source_with_provider(&tmp, "t3-claude", "claudeAgent", "unused-2", "claude-only");
    let claude_src = session_source(&tmp, SourceKind::ClaudeCode, "shared-id", "unknown-prov-id");
    let codex_src = session_source(&tmp, SourceKind::Codex, "claude-only", "fresh-codex");
    detached(|tx| {
        let t3_codex_out = import(tx, SourceKind::T3Code, &t3_codex, &state_dir, &[A])?;
        assert_eq!(t3_codex_out[A], (true, None));
        let root_a = agent_of_thread(tx, "t-a");
        put_child(
            tx,
            SourceKind::T3Code,
            &root_a,
            "t-unknown",
            Some("gemini"),
            "unknown-prov-id",
        );

        let claude_out = import(tx, SourceKind::ClaudeCode, &claude_src, &state_dir, &[A, B])?;
        assert_eq!(claude_out[A], (true, None), "codex id imported by claude");
        assert_eq!(
            claude_out[B],
            (true, None),
            "unknown provider id imported by claude"
        );

        let t3_claude_out = import(tx, SourceKind::T3Code, &t3_claude, &state_dir, &[B])?;
        assert_eq!(t3_claude_out[B], (true, None));
        let codex_out = import(tx, SourceKind::Codex, &codex_src, &state_dir, &[A])?;
        assert_eq!(codex_out[A], (true, None), "claude id imported by codex");
        Ok(())
    });
}

#[test]
fn t3_import_committed_after_stage_excludes_thread_at_commit() {
    let tmp = TempDir::new("t3-after-stage");
    let state_dir = tmp.state_dir();
    let claude_src = session_source(&tmp, SourceKind::ClaudeCode, "native-race", "native-other");
    let t3_path = t3_source_with_provider(&tmp, "t3", "claude", "native-race", "native-unused");
    detached(|tx| {
        let admit = || admit_with_turns(SourceKind::ClaudeCode, &claude_src, &state_dir);
        let manifest = preview_import(
            tx,
            &preview_req(SourceKind::ClaudeCode, &claude_src),
            admit(),
        )?
        .result
        .expect("manifest");
        let mut stage = stage_req(manifest, Vec::new());
        stage.duplicate_policy = Some(v1::DuplicatePolicy::KeepBoth as i32);
        let staged = stage_import(tx, &stage, admit())?.result.expect("staged");
        let staged_disps = thread_dispositions(tx, &staged.id);
        let new = Some(v1::ImportItemDisposition::New as i32);
        assert_eq!(staged_disps[A].0, new);
        assert_eq!(staged_disps[B].0, new);

        let t3_out = import(tx, SourceKind::T3Code, &t3_path, &state_dir, &[A])?;
        assert_eq!(t3_out[A], (true, None));

        commit_import(tx, &commit_req(staged.clone()), admit())?;
        let commit_disps = thread_dispositions(tx, &staged.id);
        let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
        let imported = Some(v1::ImportItemDisposition::Imported as i32);
        assert_eq!(commit_disps[A], (skipped, Some(true)));
        assert_eq!(commit_disps[B], (imported, None));
        Ok(())
    });
}
