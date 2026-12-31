// SPDX-License-Identifier: AGPL-3.0-only
//! A session that Umcode ran is never imported on its own, and owning it never proves a copy of it.

use akort_proto::v1::TranscriptSpeakerRole::{TranscriptSpeakerOwner, TranscriptSpeakerSystem};

use super::*;
use crate::import::t3::tests::logs::logged;

const NEW: Option<i32> = Some(v1::ImportItemDisposition::New as i32);
const SKIPPED: Option<i32> = Some(v1::ImportItemDisposition::Skipped as i32);
const IMPORTED: Option<i32> = Some(v1::ImportItemDisposition::Imported as i32);
const OWNED: &str = "import_umcode_owned_skipped";
const ALREADY: &str = "import_umcode_session_already_imported";
const T3: SourceKind = SourceKind::T3Code;
const NATIVE: [(SourceKind, &str); 2] = [
    (SourceKind::ClaudeCode, "claudeAgent"),
    (SourceKind::Codex, "codex"),
];

fn preview(tx: &mut Tx, kind: SourceKind, path: &str, state: &Path) -> Result<v1::Ref, Rejection> {
    let admitted = admit_with_turns(kind, path, state);
    let accepted = preview_import(tx, &preview_req(kind, path), admitted)?;
    Ok(accepted.result.expect("manifest"))
}

/// Stages everything with `KeepBoth`.
fn stage(
    tx: &mut Tx,
    kind: SourceKind,
    path: &str,
    state: &Path,
    manifest: v1::Ref,
) -> Result<v1::Ref, Rejection> {
    let mut request = stage_req(manifest, Vec::new());
    request.duplicate_policy = Some(v1::DuplicatePolicy::KeepBoth as i32);
    let accepted = stage_import(tx, &request, admit_with_turns(kind, path, state))?;
    Ok(accepted.result.expect("staged"))
}

type Dispositions = BTreeMap<String, (Option<i32>, Option<bool>)>;

fn commit(
    tx: &mut Tx,
    kind: SourceKind,
    path: &str,
    state: &Path,
    staged: &v1::Ref,
) -> Result<Dispositions, Rejection> {
    let admitted = admit_with_turns(kind, path, state);
    commit_import(tx, &commit_req(staged.clone()), admitted)?;
    Ok(thread_dispositions(tx, &staged.id))
}

/// Writes session `a` of [`session_source`] again, now with the folder `cwd`.
fn move_first(kind: SourceKind, source: &str, cwd: &Path) {
    std::fs::create_dir_all(cwd).expect("folder");
    let root = Path::new(source);
    if kind == SourceKind::Codex {
        let file = root.join("sessions/2026/04/01/a.jsonl");
        write_codex_session(&file, "native-a", &pstr(cwd), A);
    } else {
        write_claude_session(&root.join("a.jsonl"), "native-a", &pstr(cwd), A);
    }
}

fn indexed(tx: &Tx, native: &str) -> Option<OwnedSession> {
    store::owned_session(tx.sql(), native).expect("index")
}

fn owned_by(native: &str, families: &[ProviderFamily]) -> Option<OwnedSession> {
    Some(OwnedSession {
        native_id: native.into(),
        families: families.iter().copied().collect(),
        is_unknown: families.is_empty(),
    })
}

#[test]
fn the_index_is_written_at_preview_and_at_commit() {
    let tmp = TempDir::new("own-index");
    let state = tmp.state_dir();
    let path = t3_source(&tmp, "native-a", "native-b");
    detached(|tx| {
        let codex = [ProviderFamily::Codex];
        let manifest = preview(tx, T3, &path, &state)?;
        assert_eq!(indexed(tx, "native-a"), owned_by("native-a", &codex));
        let staged = stage(tx, T3, &path, &state, manifest)?;
        let clear = "DELETE FROM meta WHERE key GLOB 'import.umcode_session:*'";
        assert_eq!(tx.sql().execute(clear, []).expect("clear"), 2);
        commit(tx, T3, &path, &state, &staged)?;
        for native in ["native-a", "native-b"] {
            assert_eq!(indexed(tx, native), owned_by(native, &codex));
        }
        Ok(())
    });
}

#[test]
fn an_owned_session_that_was_not_imported_is_skipped_and_not_verified() {
    for (kind, provider) in NATIVE {
        let tmp = TempDir::new("own-only");
        let state = tmp.state_dir();
        let t3 = t3_source_with_provider(&tmp, "t3", provider, "native-a", "unused");
        let path = session_source(&tmp, kind, "native-a", "unrelated");
        detached(|tx| {
            preview(tx, T3, &t3, &state)?;
            let (done, log) = logged(|| {
                let manifest = preview(tx, kind, &path, &state)?;
                let shown = thread_dispositions(tx, &manifest.id);
                assert_eq!((shown[A].0, shown[B].0), (SKIPPED, NEW), "{kind:?}");
                let staged = stage(tx, kind, &path, &state, manifest)?;
                commit(tx, kind, &path, &state, &staged)
            });
            let done = done?;
            assert_eq!(done[A], (SKIPPED, None), "{kind:?}");
            assert_eq!(done[B], (IMPORTED, None), "{kind:?}");
            assert_eq!(tx.rows::<v1::Mission>().len(), 1);
            let lines = log.lines().filter(|line| line.contains(OWNED));
            let counted: Vec<_> = lines.map(|line| line.contains("count=1")).collect();
            assert_eq!(counted, [true; 3], "preview, stage and commit: {log}");
            Ok(())
        });
    }
}

#[test]
fn only_a_turn_that_the_umcode_import_wrote_verifies_a_copy() {
    let kind = SourceKind::Codex;
    let redacted = UNSCRUBBED_MIGRATION_REDACTED;
    for (ordinal, role, text, verified) in [
        (1, TranscriptSpeakerSystem, "note", None),
        (1, TranscriptSpeakerOwner, " ", None),
        (1, TranscriptSpeakerOwner, redacted, None),
        // The child was imported through ordinal 1, so this turn was written in Akort.
        (2, TranscriptSpeakerOwner, "go on", None),
        (1, TranscriptSpeakerOwner, "do it", Some(true)),
    ] {
        let tmp = TempDir::new("own-turns");
        let state = tmp.state_dir();
        let t3 = t3_source(&tmp, "native-root", "unused");
        let path = session_source(&tmp, kind, "native-child", "unrelated");
        detached(|tx| {
            import(tx, T3, &t3, &state, &[A])?;
            let root = agent_of_thread(tx, "t-a");
            let child = put_child(tx, T3, &root, "t-child", Some("codex"), "native-child");
            if ordinal == 2 {
                put_turn(tx, &child, 1, TranscriptSpeakerSystem, "note");
            }
            put_turn(tx, &child, ordinal, role, text);
            let out = import(tx, kind, &path, &state, &[A])?;
            assert_eq!(out[A], (false, verified), "{role:?} {ordinal} {text:?}");
            Ok(())
        });
    }
}

#[test]
fn a_custom_provider_owns_the_session_of_either_tool_and_verifies_none() {
    for (kind, _) in NATIVE {
        let tmp = TempDir::new("own-custom");
        let state = tmp.state_dir();
        let t3 = t3_source_with_provider(&tmp, "t3", "my-work-login", "native-a", "unused");
        let path = session_source(&tmp, kind, "native-a", "unrelated");
        detached(|tx| {
            import(tx, T3, &t3, &state, &[A])?;
            assert_eq!(indexed(tx, "native-a"), owned_by("native-a", &[]));
            let out = import(tx, kind, &path, &state, &[A, B])?;
            assert_eq!(out[A], (false, None), "{kind:?}");
            assert_eq!(out[B], (true, None), "{kind:?}");
            Ok(())
        });
    }
}

#[test]
fn a_session_of_another_known_provider_is_not_owned() {
    for (kind, provider) in [
        (SourceKind::ClaudeCode, "codex"),
        (SourceKind::Codex, "claudeAgent"),
        (SourceKind::Codex, "gemini"),
    ] {
        let tmp = TempDir::new("own-other");
        let state = tmp.state_dir();
        let t3 = t3_source_with_provider(&tmp, "t3", provider, "native-a", "unused");
        let path = session_source(&tmp, kind, "native-a", "unrelated");
        detached(|tx| {
            import(tx, T3, &t3, &state, &[A])?;
            let out = import(tx, kind, &path, &state, &[A])?;
            assert_eq!(out[A], (true, None), "{kind:?} beside {provider}");
            Ok(())
        });
    }
}

#[test]
fn one_id_of_both_providers_is_owned_in_both_whatever_scan_came_first() {
    for order in [["codex", "claudeAgent"], ["claudeAgent", "codex"]] {
        let tmp = TempDir::new("own-both");
        let state = tmp.state_dir();
        let t3 = order.map(|provider| {
            let folder = format!("t3-{provider}");
            t3_source_with_provider(&tmp, &folder, provider, "native-a", "unused")
        });
        let native =
            NATIVE.map(|(kind, _)| (kind, session_source(&tmp, kind, "native-a", "unrelated")));
        detached(|tx| {
            import(tx, T3, &t3[0], &state, &[A])?;
            preview(tx, T3, &t3[1], &state)?;
            let both = [ProviderFamily::Claude, ProviderFamily::Codex];
            assert_eq!(indexed(tx, "native-a"), owned_by("native-a", &both));
            for (kind, path) in &native {
                let out = import(tx, *kind, path, &state, &[A])?;
                let is_copied = (*kind == SourceKind::Codex) == (order[0] == "codex");
                let verified = is_copied.then_some(true);
                assert_eq!(out[A], (false, verified), "{kind:?} {order:?}");
            }
            Ok(())
        });
    }
}

#[test]
fn a_preview_or_stage_older_than_the_index_does_not_import_an_owned_session() {
    for (kind, provider) in NATIVE {
        for staged_first in [false, true] {
            let tmp = TempDir::new("own-stale");
            let state = tmp.state_dir();
            let t3 = t3_source_with_provider(&tmp, "t3", provider, "native-a", "unused");
            let path = session_source(&tmp, kind, "native-a", "unrelated");
            detached(|tx| {
                let mut manifest = preview(tx, kind, &path, &state)?;
                assert_eq!(thread_dispositions(tx, &manifest.id)[A].0, NEW);
                if staged_first {
                    manifest = stage(tx, kind, &path, &state, manifest)?;
                }
                preview(tx, T3, &t3, &state)?;
                // A drift of the owned session must not stop the others.
                move_first(kind, &path, &tmp.path().join("moved"));
                if !staged_first {
                    manifest = stage(tx, kind, &path, &state, manifest)?;
                    assert_eq!(thread_dispositions(tx, &manifest.id)[A].0, SKIPPED);
                }
                let done = commit(tx, kind, &path, &state, &manifest)?;
                assert_eq!(done[A], (SKIPPED, None), "{kind:?} {staged_first}");
                assert_eq!(done[B], (IMPORTED, None), "{kind:?} {staged_first}");
                Ok(())
            });
        }
    }
}

#[test]
fn a_session_in_a_folder_of_umcode_is_not_imported_before_any_umcode_scan() {
    for (kind, _) in NATIVE {
        let tmp = TempDir::new("own-folder");
        let state = tmp.state_dir();
        let path = session_source(&tmp, kind, "native-a", "native-b");
        move_first(kind, &path, &tmp.path().join(".t3/worktrees/app/one"));
        detached(|tx| {
            let manifest = preview(tx, kind, &path, &state)?;
            let shown: Vec<_> = thread_dispositions(tx, &manifest.id).into_keys().collect();
            assert_eq!(shown, [B], "{kind:?}");
            Ok(())
        });
    }
}

#[test]
fn a_session_imported_before_any_evidence_is_kept_and_reported() {
    for (kind, provider) in NATIVE {
        let tmp = TempDir::new("own-late");
        let state = tmp.state_dir();
        let t3 = t3_source_with_provider(&tmp, "t3", provider, "native-a", "unused");
        let path = session_source(&tmp, kind, "native-a", "unrelated");
        detached(|tx| {
            let first = import(tx, kind, &path, &state, &[A, B])?;
            assert_eq!((first[A], first[B]), ((true, None), (true, None)));
            let before = tx.rows::<v1::Mission>().clone();
            let assert_reported = |log: &str| {
                let lines = log.lines().filter(|line| line.contains(ALREADY));
                let counted: Vec<_> = lines.map(|line| line.contains("count=1")).collect();
                assert_eq!(counted, [true], "{kind:?}: {log}");
            };

            let (manifest, log) = logged(|| preview(tx, T3, &t3, &state));
            assert_reported(&log);
            let staged = stage(tx, T3, &t3, &state, manifest?)?;
            let (done, log) = logged(|| commit(tx, T3, &t3, &state, &staged));
            assert_reported(&log);
            assert_eq!(done?[A].0, IMPORTED, "Umcode's own thread still imports");

            let after = tx.rows::<v1::Mission>();
            assert!(before.iter().all(|(id, old)| after.get(id) == Some(old)));
            assert_eq!(after.len(), before.len() + 2);
            let again = import(tx, kind, &path, &state, &[A])?;
            assert_eq!(again[A], (false, Some(true)), "{kind:?}");
            Ok(())
        });
    }
}
