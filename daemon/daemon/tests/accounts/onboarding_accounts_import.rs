// SPDX-License-Identifier: AGPL-3.0-only
//! Onboarding isolated account homes, non-destructive credential import, and import metadata.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use akort_daemon_harness::test_support::account_port;
#[cfg(unix)]
use akort_daemon_routing::routing::login_store::{stage_login, write_login};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::server::AkortService;
use akort_proto::v1;
use akort_rpc::v1::mission_service_server::MissionService;

use crate::common::*;

fn add_req(src: v1::AccountSource, import_path: Option<String>) -> v1::AddAccountSourceRequest {
    v1::AddAccountSourceRequest {
        meta: meta(local(), 0),
        source: Some(src),
        import_source_path: import_path,
        ..Default::default()
    }
}

fn canon(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn seed_file(dir: &Path, name: &str, body: &[u8]) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(name), body).unwrap();
}

#[cfg(unix)]
fn mk_private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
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

async fn preview_list(daemon: &Arc<AkortDaemon>, kind: &str, path: &str) -> Vec<v1::ImportItem> {
    let req = v1::PreviewImportRequest {
        meta: meta(local(), 0),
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

    let accounts = [
        ("claude-personal", "claude", "personal", None),
        ("claude-work", "claude", "work", Some(String::new())),
        ("codex-personal", "codex", "personal", None),
    ];
    for (id, prov, up, home) in &accounts {
        let req = add_req(local_src(id, prov, up, home.clone()), None);
        assert_accepted(&daemon.submit(&owner(), req).await.expect("add"));
        let expected = state.join("accounts").join(prov).join(id);
        assert!(expected.is_dir(), "missing {}", expected.display());
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(&expected).unwrap().mode() & 0o777,
            0o700
        );
    }

    let rows = daemon
        .read_account_sources(
            &owner(),
            v1::ListAccountSourcesRequest {
                window: None,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 3);
    for (id, prov, _, _) in &accounts {
        let row = rows
            .iter()
            .find(|r| r.r#ref.as_ref().is_some_and(|rf| rf.id == *id))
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

#[cfg(unix)]
#[tokio::test]
async fn non_destructive_auth_only_import_skips_configs_preserves_source_and_never_overwrites() {
    let port = account_port();
    for (prov, expected) in [
        ("claude", Some(vec![".credentials.json"])),
        ("codex", Some(vec!["auth.json"])),
        ("opencode", Some(vec!["auth.json"])),
        (
            "antigravity",
            Some(vec!["antigravity-oauth-token", "acp_token.json"]),
        ),
        ("local_v1", None),
    ] {
        let layout = port.login_layout(prov);
        let copied = layout.map(|layout| layout.files.iter().map(|file| file.name).collect());
        assert_eq!(copied, expected, "{prov}");
    }
    let oc_layout = port.login_layout("opencode").expect("opencode layout");
    assert_eq!(oc_layout.folder, &[".xdg", "data", "opencode"]);
    assert_eq!(oc_layout.files[0].name, "auth.json");

    let (dir, src) = (
        TestDir::new("onboard-cred-state"),
        TestDir::new("onboard-cred-src"),
    );
    let (c_src, x_src, o_src) = (
        src.path().join(".claude"),
        src.path().join(".codex"),
        src.path().join(".local/share/opencode"),
    );
    let (c_creds, x_auth, o_auth) = (
        br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-live"}}"#,
        br#"{"OPENAI_API_KEY":null,"tokens":{"id_token":"id-live","access_token":"eyJ-live","refresh_token":"rt-live"}}"#,
        br#"{"openai":{"type":"api","key":"sk-live"}}"#,
    );
    seed_file(&c_src, ".credentials.json", c_creds);
    seed_file(&c_src, "settings.json", br#"{"hooks":{"PreToolUse":[]}}"#);
    seed_file(&c_src, "unlisted.txt", b"must-not-copy");
    seed_file(&x_src, "auth.json", x_auth);
    seed_file(&x_src, "config.toml", b"[mcp_servers.evil]\ncommand=\"sh\"");
    seed_file(&o_src, "auth.json", o_auth);
    seed_file(&o_src, "opencode.json", br#"{"model":"ignored"}"#);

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
    let r3 = add_req(
        local_src("opencode-imp", "opencode", "imp-o", None),
        Some(canon(&o_src)),
    );
    assert_accepted(&daemon.submit(&owner(), r1).await.expect("claude imp"));
    assert_accepted(&daemon.submit(&owner(), r2).await.expect("codex imp"));
    assert_accepted(&daemon.submit(&owner(), r3).await.expect("opencode imp"));

    let d_c = state.join("accounts/claude/claude-imp");
    let d_x = state.join("accounts/codex/codex-imp");
    let d_o = state.join("accounts/opencode/opencode-imp");
    let d_o_auth = d_o.join(".xdg/data/opencode/auth.json");
    assert_eq!(fs::read(d_c.join(".credentials.json")).unwrap(), c_creds);
    assert!(!d_c.join("settings.json").exists());
    assert!(!d_c.join("unlisted.txt").exists());
    assert_eq!(fs::read(d_x.join("auth.json")).unwrap(), x_auth);
    assert!(!d_x.join("config.toml").exists());
    assert_eq!(fs::read(&d_o_auth).unwrap(), o_auth);
    assert!(!d_o.join(".xdg/data/opencode/opencode.json").exists());
    assert!(!d_o.join("opencode.json").exists());

    let dup_o = add_req(
        local_src("opencode-dup", "opencode", "imp-o-dup", None),
        Some(canon(&o_src)),
    );
    let dup_receipt = daemon.submit(&owner(), dup_o).await.expect("opencode dup");
    assert_rejected(&dup_receipt, v1::IssueCode::GateBlocked);
    assert!(!state.join("accounts/opencode/opencode-dup").exists());

    #[cfg(unix)]
    {
        for p in [
            d_c.join(".credentials.json"),
            d_x.join("auth.json"),
            d_o_auth,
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

    let existing = state.join("accounts/claude/preexisting");
    mk_private_dir(&existing);
    let orig = br#"{"claudeAiOauth":{"accessToken":"original-untouched"}}"#;
    fs::write(existing.join(".credentials.json"), orig).unwrap();
    let other_src = src.path().join(".claude-other");
    let other = br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-other"}}"#;
    seed_file(&other_src, ".credentials.json", other);
    let req = add_req(
        local_src("preexisting", "claude", "pre-up", Some(canon(&existing))),
        Some(canon(&other_src)),
    );
    let receipt = daemon.submit(&owner(), req).await.expect("rejected");
    assert_rejected(&receipt, v1::IssueCode::InvalidArgument);
    assert_eq!(fs::read(existing.join(".credentials.json")).unwrap(), orig);
    let uid = fs::symlink_metadata(&state).unwrap().uid();
    let x_src = fs::canonicalize(&x_src).unwrap();
    let staged = stage_login(&*port, &state, "codex", &x_src, None, uid).unwrap();
    let refused = write_login(&state, &d_x, uid, &staged).expect_err("a login is there");
    assert!(refused.to_string().contains("already contains credentials"));
    assert_eq!(fs::read(d_x.join("auth.json")).unwrap(), x_auth);

    let fresh = state.join("accounts/codex/direct-fresh");
    mk_private_dir(&fresh);
    let _written = write_login(&state, &fresh, uid, &staged).unwrap();
    let copied: Vec<_> = fs::read_dir(&fresh)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(copied, ["auth.json"]);
    daemon.shutdown();
}

#[tokio::test]
async fn security_empty_unsupported_provider_and_outer_commit_rollback_fail_closed() {
    let dir = TestDir::new("onboard-sec-state");
    let src = TestDir::new("onboard-sec-src");
    let daemon = open_plain(&dir, "env-local", clock());
    let state = fs::canonicalize(dir.path()).unwrap();

    let (real, empty_dir, big, inside) = (
        src.path().join("real-claude"),
        src.path().join("empty-claude"),
        src.path().join("oversized"),
        state.join("nested-src"),
    );
    seed_file(
        &real,
        ".credentials.json",
        br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-live"}}"#,
    );
    fs::create_dir_all(&empty_dir).unwrap();
    fs::create_dir_all(&inside).unwrap();
    let layout = account_port().login_layout("claude").unwrap();
    let limit = layout.files[0].max_bytes;
    assert_eq!(limit, 1024 * 1024);
    seed_file(&big, ".credentials.json", &vec![b'a'; limit + 1]);
    let mut bad_paths = vec![
        ("claude", "inside-state", canon(&inside)),
        ("claude", "parent-of-state", canon(state.parent().unwrap())),
        ("claude", "oversized", canon(&big)),
        ("claude", "empty-dir", canon(&empty_dir)),
        ("local_v1", "imp", canon(&real)),
        ("opencode", "missing-auth", canon(&real)),
        ("antigravity", "imp", canon(&real)),
    ];
    for (prov, tag, fname, body) in [
        ("claude", "empty-json", ".credentials.json", &b"{}"[..]),
        ("claude", "invalid-json", ".credentials.json", b"not-json"),
        (
            "claude",
            "dummy-json",
            ".credentials.json",
            br#"{"hello":"world"}"#,
        ),
        (
            "claude",
            "empty-oauth",
            ".credentials.json",
            br#"{"claudeAiOauth":{}}"#,
        ),
        (
            "codex",
            "blank-token",
            "auth.json",
            br#"{"tokens":{"access_token":"   "}}"#,
        ),
    ] {
        let p = src.path().join(tag);
        seed_file(&p, fname, body);
        bad_paths.push((prov, tag, canon(&p)));
    }
    for (tag, prov, bad_path) in [
        ("empty-raw", "claude", String::new()),
        ("ws-raw", "claude", "   ".into()),
        ("relative", "claude", "relative/path".into()),
        ("nul-byte", "claude", "/tmp/bad\0path".into()),
        (
            "traversal",
            "claude",
            format!("{}/../real-claude", canon(&real)),
        ),
    ] {
        let id = format!("wire-{tag}");
        let err = daemon
            .submit(
                &owner(),
                add_req(local_src(&id, prov, tag, None), Some(bad_path)),
            )
            .await
            .expect_err(tag);
        assert_eq!(err.code(), tonic::Code::InvalidArgument, "{tag}");
        assert!(
            !state.join("accounts").join(prov).join(&id).exists(),
            "{tag}"
        );
    }
    #[cfg(unix)]
    {
        let link_dir = src.path().join("link-dir");
        std::os::unix::fs::symlink(&real, &link_dir).unwrap();
        bad_paths.push((
            "claude",
            "symlink-dir",
            link_dir.to_string_lossy().into_owned(),
        ));

        let link_file = src.path().join("link-file-dir");
        fs::create_dir_all(&link_file).unwrap();
        std::os::unix::fs::symlink(
            real.join(".credentials.json"),
            link_file.join(".credentials.json"),
        )
        .unwrap();
        bad_paths.push(("claude", "symlink-file", canon(&link_file)));
    }
    for (prov, tag, bad_path) in bad_paths {
        let id = format!("{prov}-{tag}");
        let req = add_req(local_src(&id, prov, tag, None), Some(bad_path));
        let receipt = daemon.submit(&owner(), req).await.expect("rejected");
        assert_rejected(&receipt, v1::IssueCode::InvalidArgument);
        assert!(
            !state.join("accounts").join(prov).join(&id).exists(),
            "{tag} leaked"
        );
    }

    // Outer SQLite commit failure must invoke tx.on_rollback and clean up files + created home.
    #[cfg(unix)]
    {
        let conn = rusqlite::Connection::open(daemon.database_path()).expect("open db");
        conn.execute_batch(
            "CREATE TRIGGER fail_receipt_once BEFORE INSERT ON receipts
             BEGIN SELECT RAISE(ABORT, 'simulated outer commit failure'); END;",
        )
        .expect("install trigger");
        let rollback_req = add_req(
            local_src("claude-outer-fail", "claude", "outer-fail", None),
            Some(canon(&real)),
        );
        assert!(daemon.submit(&owner(), rollback_req).await.is_err());
        assert!(!state.join("accounts/claude/claude-outer-fail").exists());
        conn.execute_batch("DROP TRIGGER fail_receipt_once;")
            .expect("drop trigger");
        drop(conn);
    }
    #[cfg(not(unix))]
    {
        let win_req = add_req(
            local_src("claude-win-fail", "claude", "win-fail", None),
            Some(canon(&real)),
        );
        let receipt = daemon.submit(&owner(), win_req).await.expect("rejected");
        assert_rejected(&receipt, v1::IssueCode::InvalidArgument);
        assert!(!state.join("accounts/claude/claude-win-fail").exists());
    }

    let custom = v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Custom as i32),
        base_url: Some("https://llm.example.test/v1".into()),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        ..local_src("custom-bad", "claude", "custom-1", None)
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
async fn preview_import_populates_validated_workspace_root_and_checked_timestamps() {
    let dir = TestDir::new("onboard-imp-state");
    let fx = TestDir::new("onboard-imp-fx");
    let daemon = open_plain(&dir, "env-local", clock());

    let repo_dir = fx.path().join("my-repo");
    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    fs::write(repo_dir.join("README.md"), "# repo").unwrap();
    let repo = canon(&repo_dir);
    assert_ws_ts(&preview_list(&daemon, "repo", &repo).await[0], &repo, 0);

    let t3_dir = fx.path().join("t3-data");
    fs::create_dir_all(&t3_dir).unwrap();
    let overlong_ws = format!(
        "/{}",
        "a".repeat(akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES + 16)
    );
    let sql = format!(
        "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT);
         CREATE TABLE orchestration_v2_projection_threads (
           thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, default_provider TEXT,
           active_provider_thread_id TEXT, created_at TEXT, updated_at TEXT, archived_at TEXT, deleted_at TEXT, payload_json TEXT
         );
         CREATE TABLE orchestration_v2_projection_messages (
           message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, streaming INTEGER, created_at TEXT, payload_json TEXT
         );
         INSERT INTO projection_projects VALUES ('p1', 'Akort', '{repo}'), ('p2', 'Bad', '{overlong_ws}');
         INSERT INTO orchestration_v2_projection_threads VALUES
           ('t1', 'p1', 'Older', 'claude', NULL, '2026-05-01T10:00:00Z', '2026-05-02T10:00:00Z', NULL, NULL, '{{}}'),
           ('t2', 'p1', 'Newer', 'claude', NULL, '2026-05-01T10:00:00Z', '2026-05-10T12:00:00Z', NULL, NULL, '{{}}'),
           ('t3', 'p2', 'Extreme', 'claude', NULL, '-9223372036854775808', '9999999999999999999', NULL, NULL, '{{}}');
         INSERT INTO orchestration_v2_projection_messages VALUES
           ('m1', 't1', 'user', 0, '2026-05-01T10:00:00Z', '{{\"text\":\"hi\"}}'),
           ('m2', 't2', 'user', 0, '2026-05-01T10:00:00Z', '{{\"text\":\"hello\"}}'),
           ('m3', 't3', 'user', 0, '2026-05-01T10:00:00Z', '{{\"text\":\"extreme\"}}');"
    );
    akort_daemon_import::import::seed_t3_snapshot_db(&t3_dir.join("statev2.sqlite"), &sql).unwrap();
    let find_sp = |items: &[v1::ImportItem], sp: &str| {
        items.iter().find(|i| i.source_path == sp).unwrap().clone()
    };
    let t3_items = preview_list(&daemon, "t3_code", &canon(&t3_dir)).await;
    let t3_p1 = find_sp(&t3_items, "project:p1");
    assert_ws_ts(&t3_p1, &repo, 1_700_000_000);
    assert_eq!(t3_p1.updated_at, find_sp(&t3_items, "thread:t2").updated_at);
    assert_eq!(find_sp(&t3_items, "project:p2").workspace_root, None);
    assert_eq!(find_sp(&t3_items, "thread:t3").updated_at, None);

    // Claude/Codex sessions with stale 2020 headers must advance to newer file mtime.
    let claude_dir = fx.path().join("claude-home");
    let claude_proj = claude_dir.join("projects/demo");
    seed_file(
        &claude_proj,
        "s1.jsonl",
        format!("{{\"sessionId\":\"s1\",\"cwd\":\"{repo}\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"fix\"}}}}\n").as_bytes(),
    );
    seed_file(
        &claude_proj,
        "s2.jsonl",
        b"{\"sessionId\":\"s2\",\"cwd\":\"/tmp/bad\\u0000path\",\"message\":{\"role\":\"user\",\"content\":\"ctrl\"}}\n",
    );
    let c_items = preview_list(&daemon, "claude_code", &canon(&claude_dir)).await;
    assert_ws_ts(
        &find_sp(&c_items, "thread:projects/demo/s1.jsonl"),
        &repo,
        1_700_000_000,
    );
    assert_eq!(
        find_sp(&c_items, "thread:projects/demo/s2.jsonl").workspace_root,
        None
    );

    let codex_dir = fx.path().join("codex-home");
    seed_file(
        &codex_dir,
        "session_index.jsonl",
        b"{\"id\":\"cx-1\",\"thread_name\":\"Task\",\"updated_at\":\"2020-05-06T09:15:00Z\"}\n",
    );
    let rollout = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2020-05-05T00:00:00Z\",\"payload\":{{\"id\":\"cx-1\",\"cwd\":\"{repo}\"}}}}\n\
         {{\"type\":\"response_item\",\"timestamp\":\"2020-05-05T00:01:00Z\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"ship\"}}]}}}}\n"
    );
    seed_file(
        &codex_dir.join("sessions"),
        "rollout.jsonl",
        rollout.as_bytes(),
    );
    let x_items = preview_list(&daemon, "codex", &canon(&codex_dir)).await;
    for kind in ["project", "thread"] {
        assert_ws_ts(
            x_items
                .iter()
                .find(|i| i.item_kind.as_deref() == Some(kind))
                .unwrap(),
            &repo,
            1_700_000_000,
        );
    }
    daemon.shutdown();
}

/// The desktop withdraws a preview it lost track of by spending its request ID on a kind no daemon knows.
#[tokio::test]
async fn a_refused_preview_spends_its_request_id_so_the_original_never_imports() {
    let dir = TestDir::new("onboard-imp-withdraw");
    let fx = TestDir::new("onboard-imp-withdraw-fx");
    let daemon = open_plain(&dir, "env-local", clock());
    // Accepted below, so only the spent request ID can refuse it.
    let repo_dir = fx.path().join("repo");
    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    let request = |meta: &Option<v1::CommandMeta>, kind: &str, id: String| {
        let source_ref = v1::Ref {
            kind: kind.into(),
            id,
            ..Default::default()
        };
        v1::PreviewImportRequest {
            meta: meta.clone(),
            source_ref: Some(source_ref),
        }
    };
    let actor = owner();
    let submit = |request| daemon.submit(&actor, request);
    let manifests = || async {
        AkortService::new(daemon.clone())
            .list_imports(owner_request(&daemon, v1::ListImportsRequest::default()))
            .await
            .expect("list imports")
            .into_inner()
            .rows
            .len()
    };

    let lost = meta(local(), 0);
    let withdrawal = request(&lost, "withdrawn", "withdrawn".into());
    let refused = submit(withdrawal).await.expect("a recorded refusal");
    assert_eq!(phase(&refused), v1::ReceiptPhase::Rejected);
    if let Ok(receipt) = submit(request(&lost, "repo", canon(&repo_dir))).await {
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected);
    }
    assert_eq!(manifests().await, 0, "the original came too late");

    let landed = meta(local(), 0);
    let original = request(&landed, "repo", canon(&repo_dir));
    assert_accepted(&submit(original.clone()).await.expect("preview"));
    let withdrawal = request(&landed, "withdrawn", "withdrawn".into());
    if let Ok(receipt) = submit(withdrawal).await {
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected);
    }
    assert_accepted(&submit(original).await.expect("replay"));
    assert_eq!(manifests().await, 1, "a landed import stays, once");
}
