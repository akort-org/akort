// SPDX-License-Identifier: AGPL-3.0-only
//! A snapshot commit through the daemon: several short transactions, newest thread first.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use akort_daemon_import::import::{list_items_with_cut, seed_t3_snapshot_db};
use akort_daemon_kernel::storage::CommitBatch;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_proto::v1::{self, IssueCode};
use tokio::sync::broadcast::Receiver;

use crate::common::*;

const THREADS: usize = 12;
const KINDS: [&str; 3] = ["t3_code", "claude_code", "codex"];

/// The text of the thread that was changed `age` steps after the oldest.
fn question(age: usize) -> String {
    format!("question number {age}")
}

/// A name whose order is not the order of the ages.
fn name(age: usize) -> String {
    format!("s{:02}", age * 7 % THREADS)
}

fn write_source(kind: &str, root: &Path) {
    if kind == "t3_code" {
        let mut sql = String::from(
            "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT, deleted_at TEXT);
             CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
             CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, is_streaming INTEGER, created_at TEXT);
             CREATE INDEX messages_by_thread ON projection_thread_messages(thread_id, created_at, message_id);
             INSERT INTO projection_projects VALUES ('p', 'Proj', '/work/p', NULL);",
        );
        for age in 0..THREADS {
            let (id, text) = (name(age), question(age));
            let at = format!("2026-01-{:02}T00:00:00Z", age + 1);
            sql += &format!(
                "INSERT INTO projection_threads VALUES ('{id}', 'p', '{text}', '{at}', '{at}', NULL);
                 INSERT INTO projection_thread_messages VALUES ('m-{id}', '{id}', 'user', '{text}', 0, '{at}');"
            );
        }
        seed_t3_snapshot_db(&root.join("statev2.sqlite"), &sql).expect("t3 database");
        return;
    }
    let dir = match kind {
        "claude_code" => root.join("projects/-work-app"),
        _ => root.join("sessions/2026/12/01"),
    };
    std::fs::create_dir_all(&dir).expect("folder");
    for age in 0..THREADS {
        let (id, text) = (name(age), question(age));
        let (file, lines) = if kind == "claude_code" {
            let message =
                serde_json::json!({"role": "user", "content": [{"type": "text", "text": text}]});
            let line = serde_json::json!({"type": "user", "message": message});
            (format!("{id}.jsonl"), format!("{line}\n"))
        } else {
            let meta =
                serde_json::json!({"type": "session_meta", "payload": {"id": id, "cwd": "/work"}});
            let content = serde_json::json!([{"type": "input_text", "text": text}]);
            let payload =
                serde_json::json!({"type": "message", "role": "user", "content": content});
            let line = serde_json::json!({"type": "response_item", "payload": payload});
            (format!("rollout-{id}.jsonl"), format!("{meta}\n{line}\n"))
        };
        let path = dir.join(file);
        std::fs::write(&path, lines).expect("session");
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000 + age as u64 * 60);
        let file = std::fs::File::options().write(true).open(&path);
        file.expect("open").set_modified(at).expect("mtime");
    }
}

fn meta(expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(local()),
        expected_revision,
        device_id: owner().device,
    })
}

fn manifest(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "imports".into(),
        id: id.into(),
        ..Default::default()
    })
}

fn commit_request(id: &str) -> v1::CommitImportRequest {
    v1::CommitImportRequest {
        meta: meta(2),
        manifest_ref: manifest(id),
    }
}

async fn stage(daemon: &AkortDaemon, kind: &str, root: &Path) -> String {
    let root = std::fs::canonicalize(root).expect("canonical");
    let root = akort_daemon_kernel::fsutil::strip_windows_verbatim(&root);
    let preview = v1::PreviewImportRequest {
        meta: meta(0),
        source_ref: Some(v1::Ref {
            kind: kind.into(),
            id: root.to_string_lossy().into_owned(),
            ..Default::default()
        }),
    };
    let previewed = daemon.submit(&owner(), preview).await.expect("preview");
    assert_accepted(&previewed);
    let id = previewed.result.expect("manifest").id;
    let stage = v1::StageImportRequest {
        meta: meta(1),
        manifest_ref: manifest(&id),
        duplicate_policy: None,
        selected_item_ids: Vec::new(),
    };
    let staged = daemon.submit(&owner(), stage).await.expect("stage");
    assert_accepted(&staged);
    id
}

/// Renames every thread; a commit that reuses the scan of the preview still writes the old titles.
fn rename_threads(root: &Path) {
    let database = rusqlite::Connection::open(root.join("statev2.sqlite")).expect("source");
    let renamed = database.execute("UPDATE projection_threads SET title = 'Renamed'", []);
    assert_eq!(renamed.expect("rename"), THREADS);
}

fn has_renamed(daemon: &AkortDaemon) -> bool {
    daemon.read(|state| {
        let mut missions = state.rows::<v1::Mission>().values();
        missions.any(|mission| mission.title == "Renamed")
    })
}

fn missions(daemon: &AkortDaemon) -> usize {
    daemon.read(|state| state.rows::<v1::Mission>().len())
}

fn import_rows(daemon: &AkortDaemon, id: &str) -> usize {
    daemon.read(|state| {
        let rows = state.rows::<v1::ActivityEvent>().values();
        rows.filter(|row| row.owning_manifest_id.as_deref() == Some(id))
            .count()
    })
}

/// The missions of the import in the order they were written, each by its first message.
fn written(daemon: &AkortDaemon, id: &str) -> Vec<String> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let ledger = rusqlite::Connection::open_with_flags(daemon.database_path(), flags);
    let (items, _) = list_items_with_cut(&ledger.expect("ledger"), id, None).expect("items");
    let copies = items.into_iter().filter_map(|(_, item)| item.copy_ref);
    let mut ids: Vec<String> = copies
        .filter(|copy| copy.kind == "missions")
        .map(|copy| copy.id)
        .collect();
    ids.sort_unstable();
    let first_text = |mission: &String| {
        let root = daemon.read(|state| {
            let mission = state.get::<v1::Mission>(mission).expect("mission");
            mission.root_id.clone()
        });
        let rows = daemon.transcript_rows(&format!("thread-{root}"));
        match rows.expect("rows").remove(0).body {
            Some(v1::transcript_item::Body::Text(text)) => text.text,
            other => panic!("{other:?}"),
        }
    };
    ids.iter().map(first_text).collect()
}

/// How many missions each transaction since the subscription wrote, without those that wrote none.
fn missions_per_commit(commits: &mut Receiver<Arc<CommitBatch>>) -> Vec<usize> {
    let mut counts = Vec::new();
    while let Ok(batch) = commits.try_recv() {
        let is_mission =
            |event: &v1::Event| matches!(event.change, Some(v1::event::Change::Mission(_)));
        let events = batch.events.iter();
        counts.push(events.filter(|(_, event, _)| is_mission(event)).count());
    }
    counts.retain(|count| *count > 0);
    counts
}

#[tokio::test]
async fn every_source_lands_newest_first_in_several_commits_and_is_removed_as_one() {
    for kind in KINDS {
        let (dir, source) = (TestDir::new("batches"), TestDir::new("batches-src"));
        let daemon = open_seeded(&dir, clock());
        write_source(kind, source.path());
        let before = missions(&daemon);
        let id = stage(&daemon, kind, source.path()).await;
        if kind == "t3_code" {
            rename_threads(source.path());
        }

        let mut commits = akort_daemon_runtime::internal::commits(&daemon);
        let committed = daemon.submit(&owner(), commit_request(&id)).await;
        let committed = committed.expect("commit");
        assert_accepted(&committed);
        assert_eq!(missions_per_commit(&mut commits), [1, 5, 5, 1], "{kind}");
        let newest_first: Vec<String> = (0..THREADS).rev().map(question).collect();
        assert_eq!(written(&daemon, &id), newest_first, "{kind}");
        assert_eq!(committed.result.expect("mission").kind, "missions");
        assert_eq!(import_rows(&daemon, &id), 1, "{kind}: one activity row");
        assert!(!has_renamed(&daemon), "the scan of the preview is reused");

        let remove = v1::RemoveImportRequest {
            meta: meta(3),
            copy_ref: manifest(&id),
        };
        let removed = daemon.submit(&owner(), remove).await.expect("remove");
        assert_accepted(&removed);
        assert_eq!(missions(&daemon), before, "{kind}");
        shutdown(daemon);
    }
}

#[tokio::test]
async fn concurrent_and_repeated_commits_add_nothing() {
    let (dir, source) = (
        TestDir::new("batches-race"),
        TestDir::new("batches-race-src"),
    );
    let daemon = open_seeded(&dir, clock());
    write_source("codex", source.path());
    let before = missions(&daemon);
    let id = stage(&daemon, "codex", source.path()).await;

    let (one, two) = (commit_request(&id), commit_request(&id));
    let who = owner();
    let (first, second) = tokio::join!(
        daemon.submit(&who, one.clone()),
        daemon.submit(&who, two.clone())
    );
    let (first, second) = (first.expect("first"), second.expect("second"));
    let rejected = Some(v1::ReceiptPhase::Rejected as i32);
    let (won, lost) = if first.phase == rejected {
        ((two, second), (one, first))
    } else {
        ((one, first), (two, second))
    };
    assert_accepted(&won.1);
    assert_rejected(&lost.1, IssueCode::RevisionConflict);
    assert_eq!(missions(&daemon), before + THREADS);

    for (request, receipt) in [won, lost] {
        let again = daemon.submit(&who, request).await.expect("repeat");
        assert_eq!(again, receipt, "a repeated request gets its receipt");
    }
    assert_eq!(missions(&daemon), before + THREADS);
    assert_eq!(import_rows(&daemon, &id), 1);
    shutdown(daemon);
}

#[tokio::test]
async fn one_request_id_writes_only_one_of_two_imports() {
    let dir = TestDir::new("batches-shared-id");
    let daemon = open_seeded(&dir, clock());
    let sources = [TestDir::new("batches-id-a"), TestDir::new("batches-id-b")];
    let mut ids = Vec::new();
    for (kind, source) in ["claude_code", "codex"].into_iter().zip(&sources) {
        write_source(kind, source.path());
        ids.push(stage(&daemon, kind, source.path()).await);
    }
    let before = missions(&daemon);

    let one = commit_request(&ids[0]);
    let two = v1::CommitImportRequest {
        meta: one.meta.clone(),
        ..commit_request(&ids[1])
    };
    let who = owner();
    let (first, second) = tokio::join!(daemon.submit(&who, one), daemon.submit(&who, two));
    let receipts = [first.expect("first"), second.expect("second")];
    let won = receipts.iter().position(|receipt| receipt.issue.is_none());
    let won = won.unwrap_or_else(|| panic!("no import is accepted: {receipts:?}"));
    assert_rejected(&receipts[1 - won], IssueCode::IdempotencyConflict);
    assert_eq!(missions(&daemon), before + THREADS);
    assert_eq!(written(&daemon, &ids[won]).len(), THREADS);
    assert!(written(&daemon, &ids[1 - won]).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_device_grant_revoked_between_two_batches_stops_the_commit() {
    let (dir, source) = (
        TestDir::new("batches-revoked"),
        TestDir::new("batches-revoked-src"),
    );
    let daemon = open_seeded(&dir, clock());
    write_source("codex", source.path());
    let before = missions(&daemon);
    let id = stage(&daemon, "codex", source.path()).await;
    let device = owner().device;
    let prepared = daemon.host(move |tx| {
        let grant = "INSERT INTO device_keys (device_id, principal_id, ed25519_pub, x25519_pub, cert, scopes_json, issued_at, revoked)
                     VALUES (?1, 'owner', zeroblob(32), zeroblob(32), x'00', '[]', 1, 0)";
        tx.sql().execute(grant, [device]).expect("grant");
        // The first batch stores the staged row, so the revocation lands right behind it.
        let revoke = "CREATE TRIGGER revoke_after_a_batch AFTER UPDATE ON import_sessions
                      BEGIN UPDATE device_keys SET revoked = 1; END";
        tx.sql().execute_batch(revoke).expect("trigger");
        Ok(())
    });
    prepared.await.expect("host").expect("prepared");

    let refused = daemon.submit(&owner(), commit_request(&id)).await;
    let refused = refused.expect_err("the device has no grant");
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    assert_eq!(missions(&daemon), before + 1, "the first batch stays");
    let newest = question(THREADS - 1);
    assert_eq!(written(&daemon, &id), [newest]);
    shutdown(daemon);
}

#[tokio::test]
async fn cancelling_an_old_import_keeps_the_scan_of_a_newer_preview() {
    let (dir, source) = (
        TestDir::new("batches-freed"),
        TestDir::new("batches-freed-src"),
    );
    let daemon = open_seeded(&dir, clock());
    write_source("t3_code", source.path());
    let cancel = async |id: &str| {
        let request = v1::CancelImportRequest {
            meta: meta(2),
            manifest_ref: manifest(id),
        };
        let cancelled = daemon.submit(&owner(), request).await.expect("cancel");
        assert_accepted(&cancelled);
    };
    let commit = async |id: &str| {
        let committed = daemon.submit(&owner(), commit_request(id)).await;
        assert_accepted(&committed.expect("commit"));
    };

    let old = stage(&daemon, "t3_code", source.path()).await;
    let new = stage(&daemon, "t3_code", source.path()).await;
    rename_threads(source.path());
    cancel(&old).await;
    commit(&new).await;
    assert!(!has_renamed(&daemon), "the newer scan is still there");
    shutdown(daemon);
}
