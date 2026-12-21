// SPDX-License-Identifier: AGPL-3.0-only
//! Onboarding isolated account homes, non-destructive credential import, and import metadata.

mod common;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use akort_daemon::routing::local_import::{
    MAX_CREDENTIAL_FILE_BYTES, copy_detected_credentials_non_destructively,
};
use akort_daemon::server::AkortService;
use akort_daemon::v1::mission_service_server::MissionService;
use akort_daemon::{AkortDaemon, v1};

use crate::common::*;

fn meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(local()),
        expected_revision: 0,
        device_id: owner().device,
    })
}

fn local_src(id: &str, prov: &str, up: &str, home: Option<String>) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: prov.into(),
        enabled: true,
        upstream_identity: up.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        home_path: home,
        generation: 1,
        label: id.into(),
        ..Default::default()
    }
}

fn add_req(src: v1::AccountSource, import_path: Option<String>) -> v1::AddAccountSourceRequest {
    v1::AddAccountSourceRequest {
        meta: meta(),
        source: Some(src),
        import_source_path: import_path,
    }
}

fn canon(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

async fn preview_list(daemon: &Arc<AkortDaemon>, kind: &str, path: &str) -> Vec<v1::ImportItem> {
    let req = v1::PreviewImportRequest {
        meta: meta(),
        source_ref: Some(v1::Ref {
            kind: kind.into(),
            id: path.into(),
            ..Default::default()
        }),
    };
    let receipt = daemon.submit(&owner(), req).await.expect("preview");
    assert_accepted(&receipt);
    let list_req = v1::ListImportItemsRequest {
        manifest_ref: Some(receipt.result.expect("manifest ref")),
        ..Default::default()
    };
    AkortService::new(daemon.clone())
        .list_import_items(owner_request(daemon, list_req))
        .await
        .expect("list items")
        .into_inner()
        .rows
}

#[tokio::test]
async fn multi_subscription_derived_isolated_homes_and_invalid_component_guards() {
    let dir = TestDir::new("onboard-multi-home");
    let daemon = open_plain(&dir, "env-local", clock());
    let state = fs::canonicalize(dir.path()).unwrap();

    for (id, prov, up, home) in [
        ("claude-personal", "claude", "personal", None),
        ("claude-work", "claude", "work", Some(String::new())),
        ("codex-personal", "codex", "personal", None),
    ] {
        let req = add_req(local_src(id, prov, up, home), None);
        assert_accepted(&daemon.submit(&owner(), req).await.expect("add"));
        let expected = state.join("accounts").join(prov).join(id);
        assert!(expected.is_dir(), "missing {}", expected.display());
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&expected).unwrap().mode() & 0o777,
            0o700
        );
    }

    let req = v1::ListAccountSourcesRequest { window: None };
    let rows = daemon
        .read_account_sources(&owner(), req)
        .await
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 3);
    for (id, prov) in [
        ("claude-personal", "claude"),
        ("claude-work", "claude"),
        ("codex-personal", "codex"),
    ] {
        let row = rows
            .iter()
            .find(|r| r.r#ref.as_ref().is_some_and(|rf| rf.id == id))
            .unwrap();
        let exp = state.join("accounts").join(prov).join(id);
        assert_eq!(
            row.home_path.as_deref(),
            Some(exp.to_string_lossy().as_ref())
        );
    }

    for bad in ["../escape", "a/b", "a\\b", "."] {
        let req = add_req(local_src(bad, "claude", "bad", None), None);
        let err = daemon.submit(&owner(), req).await.expect_err("bad id");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }
    daemon.shutdown();
}

#[tokio::test]
async fn non_destructive_credential_import_preserves_readonly_source_and_enforces_0600() {
    let dir = TestDir::new("onboard-cred-state");
    let src = TestDir::new("onboard-cred-src");
    let (c_src, x_src) = (src.path().join(".claude"), src.path().join(".codex"));
    fs::create_dir_all(&c_src).unwrap();
    fs::create_dir_all(&x_src).unwrap();

    let c_creds = b"{\"claudeAiOauth\":{\"accessToken\":\"tok-test\"}}";
    let c_cfg = b"{\"model\":\"claude-sonnet-4-6\"}";
    let x_auth = b"{\"OPENAI_API_KEY\":\"sk-test\"}";
    fs::write(c_src.join(".credentials.json"), c_creds).unwrap();
    fs::write(c_src.join("settings.json"), c_cfg).unwrap();
    fs::write(c_src.join("unlisted.txt"), b"must-not-copy").unwrap();
    fs::write(x_src.join("auth.json"), x_auth).unwrap();

    #[cfg(unix)]
    {
        fs::set_permissions(
            c_src.join(".credentials.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::set_permissions(&c_src, fs::Permissions::from_mode(0o500)).unwrap();
    }
    let dir_before = fs::symlink_metadata(&c_src).unwrap();
    let file_before = fs::symlink_metadata(c_src.join(".credentials.json")).unwrap();

    let daemon = open_plain(&dir, "env-local", clock());
    let state = fs::canonicalize(dir.path()).unwrap();
    let r1 = add_req(
        local_src("claude-imp", "claude", "imp-c", None),
        Some(canon(&c_src)),
    );
    let r2 = add_req(
        local_src("codex-imp", "codex", "imp-x", None),
        Some(canon(&x_src)),
    );
    assert_accepted(&daemon.submit(&owner(), r1).await.expect("claude imp"));
    assert_accepted(&daemon.submit(&owner(), r2).await.expect("codex imp"));

    let d_c = state.join("accounts/claude/claude-imp");
    let d_x = state.join("accounts/codex/codex-imp");
    assert_eq!(fs::read(d_c.join(".credentials.json")).unwrap(), c_creds);
    assert_eq!(fs::read(d_c.join("settings.json")).unwrap(), c_cfg);
    assert!(!d_c.join("unlisted.txt").exists());
    assert_eq!(fs::read(d_x.join("auth.json")).unwrap(), x_auth);

    #[cfg(unix)]
    {
        for p in [
            d_c.join(".credentials.json"),
            d_c.join("settings.json"),
            d_x.join("auth.json"),
        ] {
            assert_eq!(fs::symlink_metadata(&p).unwrap().mode() & 0o777, 0o600);
        }
        let d_after = fs::symlink_metadata(&c_src).unwrap();
        let f_after = fs::symlink_metadata(c_src.join(".credentials.json")).unwrap();
        assert_eq!(
            (d_after.mode(), d_after.modified().unwrap()),
            (dir_before.mode(), dir_before.modified().unwrap())
        );
        assert_eq!(
            (f_after.mode(), f_after.modified().unwrap()),
            (file_before.mode(), file_before.modified().unwrap())
        );
        fs::set_permissions(&c_src, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let n = copy_detected_credentials_non_destructively(&state, "codex", &d_x, &x_src).unwrap();
    assert_eq!(n, 1);
    daemon.shutdown();
}

#[tokio::test]
async fn security_rejections_fail_closed_with_zero_orphaned_rows_or_homes() {
    let dir = TestDir::new("onboard-sec-state");
    let src = TestDir::new("onboard-sec-src");
    let daemon = open_plain(&dir, "env-local", clock());
    let state = fs::canonicalize(dir.path()).unwrap();

    let real = src.path().join("real-claude");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join(".credentials.json"), b"{}").unwrap();

    let big = src.path().join("oversized");
    fs::create_dir_all(&big).unwrap();
    fs::write(
        big.join(".credentials.json"),
        vec![b'a'; MAX_CREDENTIAL_FILE_BYTES + 1],
    )
    .unwrap();

    let inside = state.join("nested-src");
    fs::create_dir_all(&inside).unwrap();
    let mut bad_paths = vec![
        ("traversal", format!("{}/../real-claude", canon(&real))),
        ("inside-state", canon(&inside)),
        ("parent-of-state", canon(state.parent().unwrap())),
        ("oversized", canon(&big)),
    ];

    #[cfg(unix)]
    {
        let link_dir = src.path().join("link-dir");
        std::os::unix::fs::symlink(&real, &link_dir).unwrap();
        bad_paths.push(("symlink-dir", link_dir.to_string_lossy().into_owned()));

        let link_file = src.path().join("link-file-dir");
        fs::create_dir_all(&link_file).unwrap();
        std::os::unix::fs::symlink(
            real.join(".credentials.json"),
            link_file.join(".credentials.json"),
        )
        .unwrap();
        bad_paths.push(("symlink-file", canon(&link_file)));
    }

    for (tag, bad_path) in bad_paths {
        let id = format!("claude-{tag}");
        let req = add_req(local_src(&id, "claude", tag, None), Some(bad_path));
        let receipt = daemon.submit(&owner(), req).await.expect("rejected");
        assert_rejected(&receipt, v1::IssueCode::InvalidArgument);
        assert!(
            !state.join("accounts/claude").join(&id).exists(),
            "{tag} leaked"
        );
    }

    let custom = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: "custom-bad".into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: "claude".into(),
        enabled: true,
        base_url: Some("https://llm.example.test/v1".into()),
        upstream_identity: "custom-1".into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        generation: 1,
        ..Default::default()
    };
    let err = daemon
        .submit(&owner(), add_req(custom, Some(canon(&real))))
        .await
        .expect_err("Custom import must fail");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM account_sources"), 0);
    daemon.shutdown();
}

fn assert_ws_ts(item: &v1::ImportItem, repo: &str, min_secs: i64) {
    assert_eq!(item.workspace_root.as_deref(), Some(repo));
    assert!(
        item.updated_at
            .as_ref()
            .is_some_and(|t| t.seconds > min_secs)
    );
}

#[tokio::test]
async fn preview_import_populates_workspace_root_and_updated_at_for_all_sources() {
    let dir = TestDir::new("onboard-imp-state");
    let fx = TestDir::new("onboard-imp-fx");
    let daemon = open_plain(&dir, "env-local", clock());

    let repo_dir = fx.path().join("my-repo");
    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    fs::write(repo_dir.join("README.md"), "# repo").unwrap();
    let repo = canon(&repo_dir);

    let repo_items = preview_list(&daemon, "repo", &repo).await;
    assert_eq!(repo_items.len(), 1);
    assert_ws_ts(&repo_items[0], &repo, 0);

    let t3_dir = fx.path().join("t3-data");
    fs::create_dir_all(&t3_dir).unwrap();
    let sql = format!(
        "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT);
         CREATE TABLE orchestration_v2_projection_threads (
           thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, default_provider TEXT,
           active_provider_thread_id TEXT, created_at TEXT, updated_at TEXT, archived_at TEXT, deleted_at TEXT, payload_json TEXT
         );
         CREATE TABLE orchestration_v2_projection_messages (
           message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, streaming INTEGER, created_at TEXT, payload_json TEXT
         );
         INSERT INTO projection_projects VALUES ('p1', 'Akort', '{repo}');
         INSERT INTO orchestration_v2_projection_threads VALUES
           ('t1', 'p1', 'Older', 'claude', NULL, '2026-05-01T10:00:00Z', '2026-05-02T10:00:00Z', NULL, NULL, '{{}}'),
           ('t2', 'p1', 'Newer', 'claude', NULL, '2026-05-01T10:00:00Z', '2026-05-10T12:00:00Z', NULL, NULL, '{{}}');
         INSERT INTO orchestration_v2_projection_messages VALUES
           ('m1', 't1', 'user', 0, '2026-05-01T10:00:00Z', '{{\"text\":\"hi\"}}'),
           ('m2', 't2', 'user', 0, '2026-05-01T10:00:00Z', '{{\"text\":\"hello\"}}');"
    );
    akort_daemon::import::seed_t3_snapshot_db(&t3_dir.join("statev2.sqlite"), &sql).unwrap();
    fn find_kind<'a>(items: &'a [v1::ImportItem], k: &str) -> &'a v1::ImportItem {
        items
            .iter()
            .find(|i| i.item_kind.as_deref() == Some(k))
            .unwrap()
    }
    let t3_items = preview_list(&daemon, "t3_code", &canon(&t3_dir)).await;
    let t3_proj = find_kind(&t3_items, "project");
    let t3_t2 = t3_items
        .iter()
        .find(|i| i.source_path == "thread:t2")
        .unwrap();
    assert_ws_ts(t3_proj, &repo, 1_700_000_000);
    assert_ws_ts(t3_t2, &repo, 1_700_000_000);
    assert_eq!(t3_proj.updated_at, t3_t2.updated_at);

    let claude_dir = fx.path().join("claude-home");
    let claude_proj = claude_dir.join("projects/demo");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::write(
        claude_proj.join("s1.jsonl"),
        format!("{{\"sessionId\":\"s1\",\"cwd\":\"{repo}\",\"timestamp\":\"2026-05-04T08:30:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"fix\"}}}}\n"),
    )
    .unwrap();
    fs::write(
        claude_proj.join("s2.jsonl"),
        format!("{{\"sessionId\":\"s2\",\"cwd\":\"{repo}\",\"message\":{{\"role\":\"user\",\"content\":\"mtime\"}}}}\n"),
    )
    .unwrap();
    let c_items = preview_list(&daemon, "claude_code", &canon(&claude_dir)).await;
    for sp in [
        "thread:projects/demo/s1.jsonl",
        "thread:projects/demo/s2.jsonl",
    ] {
        assert_ws_ts(
            c_items.iter().find(|i| i.source_path == sp).unwrap(),
            &repo,
            1_700_000_000,
        );
    }
    assert_ws_ts(find_kind(&c_items, "project"), &repo, 1_700_000_000);

    let codex_dir = fx.path().join("codex-home");
    fs::create_dir_all(codex_dir.join("sessions")).unwrap();
    fs::write(
        codex_dir.join("session_index.jsonl"),
        "{\"id\":\"cx-1\",\"thread_name\":\"Task\",\"updated_at\":\"2026-05-06T09:15:00Z\"}\n",
    )
    .unwrap();
    let rollout = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-05-05T00:00:00Z\",\"payload\":{{\"id\":\"cx-1\",\"cwd\":\"{repo}\"}}}}\n\
         {{\"type\":\"response_item\",\"timestamp\":\"2026-05-05T00:01:00Z\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"ship\"}}]}}}}\n"
    );
    fs::write(codex_dir.join("sessions/rollout.jsonl"), rollout).unwrap();
    let x_items = preview_list(&daemon, "codex", &canon(&codex_dir)).await;
    for kind in ["project", "thread"] {
        assert_ws_ts(find_kind(&x_items, kind), &repo, 1_700_000_000);
    }
    daemon.shutdown();
}
