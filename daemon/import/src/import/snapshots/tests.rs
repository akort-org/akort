// SPDX-License-Identifier: AGPL-3.0-only
//! Unit tests for snapshot denylisting, bounded walks, turn streaming, and redaction.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use akort_daemon_kernel::test_support::TempDir;

use super::super::source::SourceKind;
use super::super::t3::tests::t3_db;
use super::super::umcode::{SkippedMarker, TreeOutline};
use super::plan::{bounded, finalize_plan};
use super::*;

#[test]
fn the_denylist_matches_every_credential_shape_case_insensitively() {
    for name in [
        "secrets",
        "SECRETS",
        ".credentials.json",
        "Auth.JSON",
        ".env",
        ".env.local",
        ".ENV.production",
        "private.key",
        "cert.PEM",
    ] {
        assert!(is_denylisted_name(name), "{name}");
    }
    for name in [
        "session.jsonl",
        "env",
        ".envrc",
        "keys.json",
        "pem",
        "settings.json",
    ] {
        assert!(!is_denylisted_name(name), "{name}");
    }
    assert!(is_denylisted_path(Path::new("/a/Secrets/b.jsonl")));
    assert!(!is_denylisted_path(Path::new("/a/secret/b.jsonl")));
}

#[cfg(unix)]
#[test]
fn a_snapshot_walk_never_opens_a_denylisted_file_or_directory() {
    let state = TempDir::new("snap-deny-state");
    let source = TempDir::new("snap-deny-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let project = root.join("projects/p");
    fs::create_dir_all(project.join("secrets")).unwrap();
    fs::create_dir_all(root.join("sessions/secrets")).unwrap();
    let line = "{\"role\":\"user\",\"content\":\"hello\"}\n";
    fs::write(project.join("ok.jsonl"), line).unwrap();
    fs::write(root.join("sessions/ok.jsonl"), line).unwrap();
    let mut denied = vec![project.join("secrets"), root.join("sessions/secrets")];
    for name in [
        ".credentials.json",
        "auth.json",
        "a.key",
        "a.pem",
        ".env",
        ".env.local",
        ".env.x.jsonl",
    ] {
        for dir in [&root, &project, &root.join("sessions")] {
            fs::write(dir.join(name), line).unwrap();
            denied.push(dir.join(name));
        }
    }
    for kind in [SourceKind::ClaudeCode, SourceKind::Codex] {
        let scanned = scan(kind, root.to_str().unwrap(), &state.0).expect("scan");
        assert!(scanned.items.iter().any(|item| !item.skipped));
    }
    let opened = super::super::source::hooks::opened_paths();
    assert!(
        opened.iter().any(|path| path.starts_with(&root)),
        "the hook sees opens"
    );
    for path in &denied {
        assert!(!opened.contains(path), "{} was opened", path.display());
    }
    for path in [root.join("auth.json"), project.join("secrets/x.jsonl")] {
        assert!(scan(SourceKind::Codex, path.to_str().unwrap(), &state.0).is_err());
        assert!(!super::super::source::hooks::opened_paths().contains(&path));
    }
}

#[test]
fn codex_toml_keeps_only_allowlisted_mcp_fields() {
    let servers = codex::toml_mcp_servers(concat!(
        "[mcp_servers.a]\n",
        "command = \"run\" # comment\n",
        "args = [\n  \"--x\",\n  \"y # not a comment\",\n]\n",
        "env = { T = \"secret\" }\n",
        "bearer_token_env_var = \"T\"\n",
        "[mcp_servers.a.env]\n",
        "T = \"secret\"\n",
        "[mcp_servers.'b']\n",
        "url = 'https://b'\n",
    ));
    assert_eq!(
        servers.get("a"),
        Some(&serde_json::json!({"command": "run", "args": ["--x", "y # not a comment"]}))
    );
    assert_eq!(
        servers.get("b"),
        Some(&serde_json::json!({"url": "https://b"}))
    );
    assert_eq!(servers.len(), 2);
}

fn claude_line(text: &str) -> String {
    format!("{}\n", serde_json::json!({"role": "user", "content": text}))
}

#[cfg(unix)]
#[test]
fn preview_reads_bounded_headers_and_caps_claude_sessions() {
    let state = TempDir::new("snap-cap-state");
    let source = TempDir::new("snap-cap-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let proj = root.join("projects/p");
    fs::create_dir_all(&proj).unwrap();
    for n in 0..(MAX_PREVIEW_CLAUDE_SESSIONS + 5) {
        fs::write(proj.join(format!("s{n:03}.jsonl")), claude_line("hello")).unwrap();
    }
    let scanned = scan(SourceKind::ClaudeCode, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.expect("migration plan");
    assert_eq!(plan.threads.len(), MAX_PREVIEW_CLAUDE_SESSIONS);
    assert!(
        plan.threads
            .iter()
            .all(|t| t.source_path.starts_with("thread:projects/p/"))
    );
}

#[test]
fn the_walk_entry_budget_is_cumulative_across_directories() {
    let state = TempDir::new("snap-entries-state");
    let source = TempDir::new("snap-entries-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let dir_a = root.join("sessions/a");
    let dir_b = root.join("sessions/b");
    let dir_c = root.join("sessions/c");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::create_dir_all(&dir_c).unwrap();
    fs::write(dir_a.join("ok.jsonl"), claude_line("before budget")).unwrap();
    fs::write(dir_c.join("late.jsonl"), claude_line("past budget")).unwrap();
    for dir in [&dir_a, &dir_b] {
        for n in 0..(MAX_ENTRIES / 2 + 1) {
            fs::write(dir.join(format!("f{n}")), "").unwrap();
        }
    }
    let mut budget = MAX_ENTRIES;
    let plan = codex::scan(&root, true, &mut budget)
        .expect("soft-cap scan succeeds")
        .plan;
    assert_eq!(budget, 0, "cumulative budget stops once exhausted");
    assert!(
        plan.threads
            .iter()
            .any(|t| t.source_path == "thread:sessions/a/ok.jsonl"),
        "entries before the budget cutoff are preserved"
    );
    assert!(
        !plan
            .threads
            .iter()
            .any(|t| t.source_path.contains("sessions/c/")),
        "walk must stop without descending into directories past the budget"
    );
    let scanned = scan(SourceKind::Codex, root.to_str().unwrap(), &state.0)
        .expect("top-level preview succeeds under soft-cap walk");
    assert!(scanned.items.iter().any(|i| !i.skipped));
}

#[test]
fn commit_turn_loader_bounds_and_scrubs_messages_per_thread() {
    let state = TempDir::new("snap-turns-state");
    let source = TempDir::new("snap-turns-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let mut content = String::new();
    for n in 0..20 {
        content.push_str(&claude_line(&format!(
            "msg-{n} token=sk-ant-api03-secretvalue1234567890"
        )));
    }
    content.push_str("{\"role\":\"user\",\"content\":\"half-written live line");
    fs::write(root.join("a.jsonl"), content).unwrap();
    let scanned = scan(SourceKind::ClaudeCode, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.unwrap();
    assert_eq!(plan.threads.len(), 1);
    let loaded = load_snapshot_threads_turns(
        SourceKind::ClaudeCode,
        &root,
        &state.0,
        std::slice::from_ref(&plan.threads[0].source_path),
        &ChildMap::default(),
        5,
    )
    .unwrap();
    let turns = &loaded[&plan.threads[0].source_path];
    assert_eq!(turns.truncated_earlier, 15);
    assert_eq!(turns.turns.len(), 5);
    assert!(turns.turns[0].text.contains("msg-15"));
    assert!(turns.turns[4].text.contains("msg-19"));
    assert!(
        turns
            .turns
            .iter()
            .all(|t| !t.text.contains("secretvalue") && t.text.contains(REDACTED))
    );
}

#[test]
fn a_selected_path_without_the_thread_prefix_is_refused() {
    let state = TempDir::new("snap-prefix-state");
    let source = TempDir::new("snap-prefix-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let file = root.join("s.jsonl");
    fs::write(&file, claude_line("hello")).unwrap();
    t3_db(
        &root.join(T3_DB),
        "CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT);
         INSERT INTO projection_thread_messages VALUES ('m', 's', 'user', 'hello', '1');",
    );
    for (kind, path, id) in [
        (SourceKind::ClaudeCode, &root, "s.jsonl"),
        (SourceKind::ClaudeCode, &file, "s.jsonl"),
        (SourceKind::Codex, &root, "s.jsonl"),
        (SourceKind::Codex, &file, "s.jsonl"),
        (SourceKind::T3Code, &root, "s"),
    ] {
        let load = |selected: String| {
            let raw = path.to_str().unwrap();
            scan_and_load_snapshot(kind, raw, &state.0, &[selected], 5)
        };
        let good = format!("thread:{id}");
        let (_, loaded) = load(good.clone()).expect("the current form loads");
        assert_eq!(loaded[&good].turns[0].text, "hello", "{kind:?}");
        for old in ["s".to_owned(), id.to_owned(), format!("/db#thread:{id}")] {
            assert!(load(old.clone()).is_err(), "{kind:?} {old}");
        }
    }
    let (_, loaded) = scan_and_load_snapshot(
        SourceKind::ClaudeCode,
        file.to_str().unwrap(),
        &state.0,
        &["thread:s".into()],
        5,
    )
    .unwrap();
    assert!(loaded.is_empty(), "a bare stem names no file");
}

#[test]
fn source_paths_past_the_row_budget_become_bounded_skipped_markers() {
    let long = format!("thread:/x/{}", "é".repeat(1_000));
    let clipped = bounded(&long, "#skipped:path_too_long");
    assert!(clipped.len() <= MAX_ITEM_SOURCE_PATH_BYTES);
    assert!(clipped.ends_with("#skipped:path_too_long"));
    let plan = MigrationPlan {
        flavor: SourceKind::Codex,
        projects: Vec::new(),
        threads: vec![MigrationThread {
            source_path: long,
            thread_id: "t".into(),
            title: "t".into(),
            project_key: None,
            workspace_root: None,
            provider: None,
            model: None,
            native_session_id: None,
            message_count: 1,
            created_at: None,
            updated_at: None,
            detail: String::new(),
            outline: TreeOutline::default(),
            folder: None,
        }],
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: Vec::new(),
        folders: Vec::new(),
        owned_sessions: Vec::new(),
        managed_paths: Vec::new(),
    };
    let (_, items, _) = finalize_plan("/root", plan, "v");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].source_path, clipped);
    assert!(items[0].skipped);
}

#[test]
fn markers_become_titled_skipped_items_after_the_item_limit() {
    let mcp_servers = (0..=MAX_IMPORT_ITEMS)
        .map(|n| MigrationMcpServer {
            source_path: format!("mcp:s{n}"),
            server_key: format!("s{n}"),
            transport: MigrationMcpTransport::Http { url: "x".into() },
            enabled_in_source: true,
            detail: String::new(),
        })
        .collect();
    let plan = MigrationPlan {
        flavor: SourceKind::T3Code,
        projects: Vec::new(),
        threads: Vec::new(),
        mcp_servers,
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: vec![SkippedMarker {
            source_path: "notice:fork".into(),
            item_kind: "notice",
            title: "Plan could not be read".into(),
        }],
        folders: Vec::new(),
        owned_sessions: Vec::new(),
        managed_paths: Vec::new(),
    };
    let (plan, items, _) = finalize_plan("/root", plan, "v");
    assert_eq!(items.len(), MAX_IMPORT_ITEMS + 2);
    let last = items.last().unwrap();
    assert_eq!(
        (last.source_path.as_str(), last.skipped),
        ("notice:fork", true)
    );
    let meta = &plan.item_meta["notice:fork"];
    assert_eq!(meta.item_kind, "notice");
    assert_eq!(meta.title, "Plan could not be read");
}

#[test]
fn owned_sessions_alone_keep_a_plan_and_managed_paths_stay_out_of_the_digest() {
    let plan = |owned_sessions: Vec<OwnedSession>, managed_paths: Vec<String>| MigrationPlan {
        flavor: SourceKind::T3Code,
        projects: Vec::new(),
        threads: Vec::new(),
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: Vec::new(),
        folders: Vec::new(),
        owned_sessions,
        managed_paths,
    };
    let (_, items, digest) = finalize_plan("/root", plan(Vec::new(), Vec::new()), "v");
    assert!(items.is_empty());
    let managed = plan(Vec::new(), vec!["thread:m.jsonl".into()]);
    let (managed, items, same) = finalize_plan("/root", managed, "v");
    assert!(items.is_empty() && managed.managed_paths.len() == 1);
    assert_eq!(same, digest);

    let owned = OwnedSession {
        native_id: "n".into(),
        families: [ProviderFamily::Codex].into(),
        is_unknown: false,
    };
    let (owned, items, _) = finalize_plan("/root", plan(vec![owned], Vec::new()), "v");
    assert_eq!(items.len(), 1);
    assert!(items[0].skipped);
    let meta = &owned.item_meta[&items[0].source_path];
    assert_eq!(meta.item_kind, "notice");
    assert!(
        meta.title.ends_with("sessions"),
        "not clipped: {}",
        meta.title
    );
}

#[cfg(unix)]
#[test]
fn claude_reads_sibling_dot_claude_json_skips_symlinks_and_streams_large_jsonl() {
    let state = TempDir::new("snap-claude-state");
    let home = TempDir::new("snap-claude-home");
    let home_canon = fs::canonicalize(&home.0).unwrap();
    let claude_dir = home_canon.join(".claude");
    fs::create_dir_all(claude_dir.join("projects/p1/subagents")).unwrap();
    // Symlinks inside ~/.claude must be skipped cleanly rather than failing the scan.
    std::os::unix::fs::symlink("/nonexistent/target", claude_dir.join("CLAUDE.md")).unwrap();
    std::os::unix::fs::symlink("/nonexistent/mcp", claude_dir.join("mcp")).unwrap();
    fs::write(
        home_canon.join(".claude.json"),
        serde_json::json!({
            "mcpServers": {
                "global-mcp": { "command": "node", "args": ["server.js"], "env": { "SECRET_KEY": "nope", "LANG": "en_US.UTF-8" } }
            },
            "projects": {
                "/projects/demo": {
                    "mcpServers": {
                        "proj-mcp": { "url": "https://proj.example.com/mcp" }
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        claude_dir.join("projects/p1/subagents/child.jsonl"),
        claude_line("subagent should be ignored"),
    )
    .unwrap();
    // Build a >4 MiB session file to prove preview + streaming commit handle large JSONL files.
    let mut big = String::new();
    big.push_str(&format!(
        "{}\n",
        serde_json::json!({
            "sessionId": "sess-1",
            "cwd": "/projects/demo",
            "timestamp": "2026-05-01T10:00:00Z",
            "message": { "role": "user", "content": "First user prompt" }
        })
    ));
    let pad = "x".repeat(40_000);
    for i in 0..120 {
        big.push_str(&format!(
            "{}\n",
            serde_json::json!({
                "sessionId": "sess-1",
                "message": { "role": "assistant", "content": format!("reply-{i} {pad}") }
            })
        ));
    }
    big.push_str("{\"truncated\": true");
    let session_file = claude_dir.join("projects/p1/sess-1.jsonl");
    fs::write(&session_file, &big).unwrap();
    assert!(session_file.metadata().unwrap().len() > MAX_RECORD_BYTES as u64);

    let scanned = scan(
        SourceKind::ClaudeCode,
        claude_dir.to_str().unwrap(),
        &state.0,
    )
    .unwrap();
    let plan = scanned.migration.expect("plan");
    assert_eq!(plan.projects.len(), 1);
    assert_eq!(
        plan.projects[0].workspace_root.as_deref(),
        Some("/projects/demo")
    );
    assert_eq!(plan.threads.len(), 1);
    assert_eq!(plan.threads[0].title, "First user prompt");
    assert_eq!(plan.threads[0].native_session_id.as_deref(), Some("sess-1"));
    assert_eq!(plan.mcp_servers.len(), 2);

    let loaded = load_snapshot_threads_turns(
        SourceKind::ClaudeCode,
        &claude_dir,
        &state.0,
        std::slice::from_ref(&plan.threads[0].source_path),
        &ChildMap::default(),
        3,
    )
    .unwrap();
    let turns = &loaded[&plan.threads[0].source_path];
    assert_eq!(turns.turns.len(), 3);
    assert_eq!(turns.truncated_earlier, 118);
    assert!(turns.turns[2].text.starts_with("reply-119"));
}

#[cfg(unix)]
#[test]
fn codex_parses_quoted_toml_keys_session_index_and_streams_large_rollout() {
    let state = TempDir::new("snap-codex-state");
    let source = TempDir::new("snap-codex-src");
    let root = fs::canonicalize(&source.0).unwrap();
    fs::create_dir_all(root.join("sessions/2026/05")).unwrap();
    fs::write(root.join("app.lock"), "busy").unwrap();
    std::os::unix::fs::symlink("/nonexistent/link", root.join("sessions/dangling")).unwrap();
    fs::write(
        root.join("config.toml"),
        concat!(
            "model = \"gpt-5.4\"\n",
            "model_reasoning_effort = \"xhigh\"\n",
            "[mcp_servers.\"stripe\"]\n",
            "url = \"https://mcp.stripe.com\"\n",
            "bearer_token_env_var = \"STRIPE_KEY\"\n",
            "[mcp_servers.\"hypr-computer\"]\n",
            "command = \"hypr-mcp\"\n",
            "args = [\"--serve\"]\n",
            "[mcp_servers.figma]\n",
            "url = \"https://mcp.figma.com\"\n",
            "enabled = false\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("session_index.jsonl"),
        "{\"id\":\"codex-sess-1\",\"thread_name\":\"Refactor parser\",\"updated_at\":\"2026-05-02T12:00:00Z\"}\n",
    )
    .unwrap();

    let mut rollout = String::new();
    rollout.push_str(&format!(
        "{}\n",
        serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-05-01T00:00:00Z",
            "payload": { "id": "codex-sess-1", "cwd": "/projects/akort" }
        })
    ));
    let pad = "y".repeat(40_000);
    for i in 0..120 {
        rollout.push_str(&format!(
            "{}\n",
            serde_json::json!({
                "type": "response_item",
                "timestamp": "2026-05-01T00:01:00Z",
                "payload": {
                    "type": "message",
                    "role": if i % 2 == 0 { "user" } else { "assistant" },
                    "content": [{ "type": "input_text", "text": format!("turn-{i} {pad}") }]
                }
            })
        ));
        rollout.push_str(&format!(
            "{}\n",
            serde_json::json!({
                "type": "event_msg",
                "payload": { "type": "user_message", "message": format!("dup-{i}") }
            })
        ));
    }
    rollout.push_str("{\"type\":\"response_item\",\"payload\":{");
    let rollout_path = root.join("sessions/2026/05/rollout-1.jsonl");
    fs::write(&rollout_path, &rollout).unwrap();
    assert!(rollout_path.metadata().unwrap().len() > MAX_RECORD_BYTES as u64);

    let scanned = scan(SourceKind::Codex, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.expect("plan");
    let prefs = plan.preferences.expect("prefs");
    assert_eq!(prefs.default_provider.as_deref(), Some("codex"));
    assert_eq!(prefs.default_model.as_deref(), Some("gpt-5.4"));
    assert_eq!(prefs.default_effort.as_deref(), Some("xhigh"));

    let mcp_names: Vec<&str> = plan
        .mcp_servers
        .iter()
        .map(|s| s.server_key.as_str())
        .collect();
    assert!(mcp_names.contains(&"stripe"));
    assert!(mcp_names.contains(&"hypr-computer"));
    assert!(mcp_names.contains(&"figma"));
    let figma = plan
        .mcp_servers
        .iter()
        .find(|s| s.server_key == "figma")
        .unwrap();
    assert!(!figma.enabled_in_source);

    assert_eq!(plan.projects.len(), 1);
    assert_eq!(plan.threads.len(), 1);
    assert_eq!(plan.threads[0].title, "Refactor parser");
    assert_eq!(
        plan.threads[0].native_session_id.as_deref(),
        Some("codex-sess-1")
    );

    let loaded = load_snapshot_threads_turns(
        SourceKind::Codex,
        &root,
        &state.0,
        std::slice::from_ref(&plan.threads[0].source_path),
        &ChildMap::default(),
        4,
    )
    .unwrap();
    let turns = &loaded[&plan.threads[0].source_path];
    assert_eq!(turns.turns.len(), 4);
    assert_eq!(turns.truncated_earlier, 116);
    assert!(turns.turns[0].text.starts_with("turn-116"));
    assert!(turns.turns[3].text.starts_with("turn-119"));
}

#[test]
fn unparseable_yaml_secret_in_title_redacts_fail_closed_and_http_mcp_detail_strips_query_and_fragment()
 {
    let state = TempDir::new("snap-p1-2-state");
    let source = TempDir::new("snap-p1-2-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let yaml_title = "Deploy config:\npassword: |\n  yaml-block-secret-999";

    let claude_root = root.join("claude");
    fs::create_dir_all(&claude_root).unwrap();
    fs::write(claude_root.join("s1.jsonl"), claude_line(yaml_title)).unwrap();
    fs::write(
        claude_root.join("settings.json"),
        serde_json::json!({
            "mcpServers": {
                "leaky": {
                    "url": "https://alice:pw123@mcp.example.com/rpc?api_key=opaque123#frag"
                },
                "opaque": {
                    "url": "https://mcp.example.com/v2?k=opaque456#sec"
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let claude_scan = scan(
        SourceKind::ClaudeCode,
        claude_root.to_str().unwrap(),
        &state.0,
    )
    .unwrap();
    let claude_plan = claude_scan.migration.expect("claude plan");
    assert_eq!(claude_plan.threads[0].title, "[Redacted title]");
    assert!(
        !claude_plan.threads[0]
            .title
            .contains("yaml-block-secret-999"),
        "YAML block scalar secret must never leak into preview title"
    );
    for (key, expected_detail, forbidden_list) in [
        (
            "leaky",
            "http · https://mcp.example.com/rpc",
            &["alice", "pw123", "opaque123", "api_key", "#frag", "?"][..],
        ),
        (
            "opaque",
            "http · https://mcp.example.com/v2",
            &["opaque456", "#sec", "?"][..],
        ),
    ] {
        let srv = claude_plan
            .mcp_servers
            .iter()
            .find(|s| s.server_key == key)
            .unwrap();
        assert_eq!(srv.detail, expected_detail);
        for forbidden in forbidden_list {
            assert!(
                !srv.detail.contains(forbidden),
                "{forbidden:?} leaked into MCP detail: {}",
                srv.detail
            );
        }
        let meta = &claude_plan.item_meta[&format!("mcp:{key}")];
        assert_eq!(meta.detail, expected_detail);
        match &srv.transport {
            MigrationMcpTransport::Http { url } => {
                assert!(
                    akort_daemon_authz::mcp_config::validate_transport(
                        &akort_daemon_authz::mcp_config::ExternalMcpTransport::StreamableHttp {
                            url: url.clone(),
                            headers: BTreeMap::new(),
                        },
                    )
                    .is_err(),
                    "validate_transport must still reject unsafe URL at commit: {url}"
                );
            }
            other => panic!("expected http transport, got {other:?}"),
        }
    }

    let codex_root = root.join("codex");
    fs::create_dir_all(&codex_root).unwrap();
    fs::write(
        codex_root.join("session_index.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({"id": "c1", "thread_name": yaml_title})
        ),
    )
    .unwrap();
    fs::write(
        codex_root.join("c1.jsonl"),
        format!(
            "{}\n{}\n",
            serde_json::json!({"type": "session_meta", "payload": {"id": "c1"}}),
            serde_json::json!({"type": "event_msg", "payload": {"type": "user_message", "message": yaml_title}})
        ),
    )
    .unwrap();
    let codex_scan = scan(SourceKind::Codex, codex_root.to_str().unwrap(), &state.0).unwrap();
    assert_eq!(
        codex_scan.migration.unwrap().threads[0].title,
        "[Redacted title]"
    );

    let t3_root = root.join("t3");
    fs::create_dir_all(&t3_root).unwrap();
    t3_db(
        &t3_root.join(T3_DB),
        &format!(
            "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, title TEXT);
             CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT);
             INSERT INTO projection_threads VALUES ('t1', '{}');
             INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hello', '1');",
            yaml_title.replace('\'', "''")
        ),
    );
    let t3_scan = scan(SourceKind::T3Code, t3_root.to_str().unwrap(), &state.0).unwrap();
    assert_eq!(
        t3_scan.migration.unwrap().threads[0].title,
        "[Redacted title]"
    );
}

#[test]
fn jsonl_stream_turns_seeks_last_16_mib_and_marks_truncated() {
    let state = TempDir::new("snap-tail-state");
    let source = TempDir::new("snap-tail-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let claude_path = root.join("huge-claude.jsonl");
    {
        let mut f = fs::File::create(&claude_path).unwrap();
        let filler = claude_line(&"a".repeat(64 * 1024));
        let mut written = 0u64;
        while written <= MAX_JSONL_TAIL_BYTES + 128 * 1024 {
            f.write_all(filler.as_bytes()).unwrap();
            written += filler.len() as u64;
        }
        f.write_all(claude_line("final-claude-turn").as_bytes())
            .unwrap();
    }
    assert!(claude_path.metadata().unwrap().len() > MAX_JSONL_TAIL_BYTES);
    let loaded = load_snapshot_threads_turns(
        SourceKind::ClaudeCode,
        &claude_path,
        &state.0,
        &["thread:huge-claude.jsonl".into()],
        &ChildMap::default(),
        2,
    )
    .unwrap();
    let turns = &loaded["thread:huge-claude.jsonl"];
    assert!(turns.truncated_earlier > 0);
    assert_eq!(
        turns.turns.last().map(|t| t.text.as_str()),
        Some("final-claude-turn")
    );

    let codex_path = root.join("huge-codex.jsonl");
    {
        let mut f = fs::File::create(&codex_path).unwrap();
        let filler = format!(
            "{}\n",
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "b".repeat(64 * 1024) }]
                }
            })
        );
        let mut written = 0u64;
        while written <= MAX_JSONL_TAIL_BYTES + 128 * 1024 {
            f.write_all(filler.as_bytes()).unwrap();
            written += filler.len() as u64;
        }
        let last = format!(
            "{}\n",
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "final-codex-turn" }]
                }
            })
        );
        f.write_all(last.as_bytes()).unwrap();
    }
    let loaded = load_snapshot_threads_turns(
        SourceKind::Codex,
        &codex_path,
        &state.0,
        &["thread:huge-codex.jsonl".into()],
        &ChildMap::default(),
        2,
    )
    .unwrap();
    let turns = &loaded["thread:huge-codex.jsonl"];
    assert!(turns.truncated_earlier > 0);
    assert_eq!(
        turns.turns.last().map(|t| t.text.as_str()),
        Some("final-codex-turn")
    );
}
