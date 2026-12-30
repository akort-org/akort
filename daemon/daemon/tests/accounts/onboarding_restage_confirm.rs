// SPDX-License-Identifier: AGPL-3.0-only
//! Pinning tests for `ImportItem.verified_existing_copy` source/session identity matching.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::server::AkortService;
use akort_proto::v1;
use akort_rpc::v1::mission_service_server::MissionService;

use crate::common::*;

fn canon(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn seed_codex_history(dir: &Path, session_id: &str, cwd: &str, text: &str) {
    fs::create_dir_all(dir).unwrap();
    let line1 = serde_json::json!({
        "timestamp": "2026-12-20T10:00:00Z",
        "type": "session_meta",
        "payload": { "id": session_id, "cwd": cwd }
    });
    let line2 = serde_json::json!({
        "timestamp": "2026-12-20T10:01:00Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": text }]
        }
    });
    let line3 = serde_json::json!({
        "timestamp": "2026-12-20T10:02:00Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": "done" }]
        }
    });
    fs::write(
        dir.join("history.jsonl"),
        format!("{line1}\n{line2}\n{line3}\n"),
    )
    .unwrap();
}

async fn list_items(daemon: &Arc<AkortDaemon>, manifest_ref: v1::Ref) -> Vec<v1::ImportItem> {
    AkortService::new(daemon.clone())
        .list_import_items(owner_request(
            daemon,
            v1::ListImportItemsRequest {
                manifest_ref: Some(manifest_ref),
                ..Default::default()
            },
        ))
        .await
        .expect("list items")
        .into_inner()
        .rows
}

async fn preview_stage_commit(
    daemon: &Arc<AkortDaemon>,
    kind: &str,
    path: &str,
) -> (v1::Ref, Vec<v1::ImportItem>) {
    let preview = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: meta(local(), 0),
                source_ref: Some(v1::Ref {
                    kind: kind.into(),
                    id: path.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("preview");
    assert_accepted(&preview);
    let mref = preview.result.expect("manifest ref");
    let stage = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: meta(local(), mref.revision),
                manifest_ref: Some(mref.clone()),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: Vec::new(),
            },
        )
        .await
        .expect("stage");
    assert_accepted(&stage);
    let staged_ref = stage.result.expect("staged ref");
    let commit = daemon
        .submit(
            &owner(),
            v1::CommitImportRequest {
                meta: meta(local(), staged_ref.revision),
                manifest_ref: Some(staged_ref.clone()),
            },
        )
        .await
        .expect("commit");
    assert_accepted(&commit);
    let committed_ref = v1::Ref {
        revision: commit.revision,
        ..staged_ref
    };
    let items = list_items(daemon, committed_ref.clone()).await;
    (committed_ref, items)
}

#[tokio::test]
async fn verified_existing_copy_requires_matching_source_or_session_identity() {
    let state_dir = TestDir::new("restage-confirm-state");
    let src_root = TestDir::new("restage-confirm-sources");
    let repo_a = src_root.path().join("repo-a");
    let repo_b = src_root.path().join("repo-b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    let dir_a = src_root.path().join("codex-a");
    let dir_b = src_root.path().join("codex-b");
    seed_codex_history(&dir_a, "sess-alpha-001", &canon(&repo_a), "alpha prompt");
    seed_codex_history(&dir_b, "sess-beta-002", &canon(&repo_b), "beta prompt");

    let daemon = open_plain(&state_dir, "env-local", clock());
    let path_a = canon(&dir_a);
    let path_b = canon(&dir_b);

    // 1. Import codex-b's history.jsonl (sess-beta-002).
    let (_, items_b1) = preview_stage_commit(&daemon, "codex", &path_b).await;
    let thread_b1 = items_b1
        .iter()
        .find(|i| i.item_kind.as_deref() == Some("thread"))
        .expect("thread b1");
    assert_eq!(
        thread_b1.disposition,
        Some(v1::ImportItemDisposition::Imported as i32)
    );

    // 2. Genuine duplicate: re-importing codex-b under Skip sets verified_existing_copy = Some(true).
    let (_, items_b2) = preview_stage_commit(&daemon, "codex", &path_b).await;
    let thread_b2 = items_b2
        .iter()
        .find(|i| i.item_kind.as_deref() == Some("thread"))
        .expect("thread b2");
    assert_eq!(
        thread_b2.disposition,
        Some(v1::ImportItemDisposition::Skipped as i32)
    );
    assert_eq!(
        thread_b2.verified_existing_copy,
        Some(true),
        "genuine duplicate from same source & session must set verified_existing_copy"
    );

    // 3. Different directory sharing relative path `history.jsonl` with a DIFFERENT session ID:
    //    must NOT set verified_existing_copy = Some(true) when skipped under DuplicatePolicy::Skip.
    let (_, items_a) = preview_stage_commit(&daemon, "codex", &path_a).await;
    let thread_a = items_a
        .iter()
        .find(|i| i.item_kind.as_deref() == Some("thread"))
        .expect("thread a");
    assert_eq!(
        thread_a.disposition,
        Some(v1::ImportItemDisposition::Skipped as i32)
    );
    assert_eq!(
        thread_a.verified_existing_copy, None,
        "different directory + different session sharing relative path must NOT verify as existing copy"
    );

    daemon.shutdown();
}
