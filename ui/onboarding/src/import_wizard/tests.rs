use std::collections::HashSet;
use std::path::PathBuf;

use akort_host_fs::discovery::{RecencyBucket, WorkspaceSourceKind};

use super::detect::{
    DetectedLocalRepo, detect_local_git_repos_in_roots, detect_local_sources_under,
    shorten_home_path,
};
use super::model::removable_copy;
use super::state::{ensure_selection_initialized, ensure_session_selection, ui_state};
use super::workspace_data::{
    apply_root_aliases, canonical_source_path, discover_workspaces_from_parts,
    discover_workspaces_from_parts_with_aliases,
};
use super::workspace_ops::unpreviewed_local_sources_from_parts;
use super::*;
use crate::v1;

fn make_item(
    id: &str,
    kind: Option<&str>,
    disposition: v1::ImportItemDisposition,
) -> v1::ImportItem {
    v1::ImportItem {
        r#ref: Some(v1::Ref {
            kind: "import_items".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        manifest_id: "import-1".to_owned(),
        source_path: format!("/src/{id}"),
        disposition: Some(disposition as i32),
        item_kind: kind.map(str::to_owned),
        ..Default::default()
    }
}

#[test]
fn classify_groups_and_selected_item_ids_behave_consistently() {
    let proj = make_item("i-1", Some("project"), v1::ImportItemDisposition::New);
    let thread = make_item("i-2", Some("thread"), v1::ImportItemDisposition::New);
    let mcp = make_item("i-3", Some("mcp_server"), v1::ImportItemDisposition::New);
    let skipped = make_item("i-4", Some("thread"), v1::ImportItemDisposition::Skipped);

    assert_eq!(classify_import_item_group(&proj), ImportItemGroup::Projects);
    assert_eq!(
        classify_import_item_group(&thread),
        ImportItemGroup::Threads
    );
    assert_eq!(
        classify_import_item_group(&mcp),
        ImportItemGroup::McpServers
    );
    assert!(is_mcp_definition_item(&mcp));

    let all = [&proj, &thread, &mcp, &skipped];
    assert_eq!(
        compute_selected_item_ids(&all, None).unwrap(),
        Vec::<String>::new()
    );

    let mut deselected = HashSet::new();
    deselected.insert("i-2".to_owned());
    assert_eq!(
        compute_selected_item_ids(&all, Some(&deselected)).unwrap(),
        vec!["i-1".to_owned(), "i-3".to_owned()]
    );

    deselected.insert("i-1".to_owned());
    deselected.insert("i-3".to_owned());
    assert!(compute_selected_item_ids(&all, Some(&deselected)).is_err());
}

#[test]
fn removable_copy_accepts_all_migrated_entity_kinds() {
    for kind in ["projects", "missions", "threads", "mcp_servers", "imports"] {
        let r = v1::Ref {
            kind: kind.to_owned(),
            id: "x-1".to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        };
        assert!(removable_copy(&r), "expected {kind} to be removable");
    }
    let empty = v1::Ref {
        kind: "missions".to_owned(),
        id: String::new(),
        revision: 1,
        environment_id: "env-local".to_owned(),
    };
    assert!(!removable_copy(&empty));
}

#[test]
fn detect_local_sources_under_finds_present_installations() {
    let dir = std::env::temp_dir().join(format!("akort-detect-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".t3/userdata")).unwrap();
    std::fs::write(dir.join(".t3/userdata/statev2.sqlite"), b"").unwrap();
    std::fs::create_dir_all(dir.join(".claude")).unwrap();

    let detected = detect_local_sources_under(&dir);
    assert_eq!(detected.len(), 2);
    assert_eq!(detected[0].kind, ImportSourceKind::T3Code);
    assert_eq!(detected[0].display_path, "~/.t3/userdata");
    assert_eq!(detected[1].kind, ImportSourceKind::ClaudeCode);
    assert_eq!(detected[1].display_path, "~/.claude");
    for source in &detected {
        assert!(source.kind.is_snapshot());
        assert_eq!(source.display_path, source.kind.placeholder());
        assert!(PathBuf::from(&source.full_path).exists());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn detect_local_git_repos_in_roots_finds_repos_and_skips_hidden() {
    let root = std::env::temp_dir().join(format!("akort-git-scan-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("alpha/.git")).unwrap();
    std::fs::create_dir_all(root.join(".hidden/.git")).unwrap();
    std::fs::create_dir_all(root.join("not-a-repo")).unwrap();

    let found = detect_local_git_repos_in_roots(&[PathBuf::from(&root)]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].display_name, "alpha");
    assert!(found[0].modified_at_ms.is_some());

    let _ = std::fs::remove_dir_all(&root);
}

#[gpui::test]
fn workspace_dedup_and_active_default_selection_work(cx: &mut gpui::TestAppContext) {
    let now_ms: i64 = 1_800_000_000_000;
    let day_ms: i64 = 86_400_000;
    let mk_ts = |ms: i64| {
        akort_proto::utc_to_timestamp(chrono::DateTime::from_timestamp_millis(ms).unwrap())
    };
    let m_t3 = v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "imp-t3".to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: "t3_code".to_owned(),
            id: "/src/t3".to_owned(),
            revision: 0,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 2,
        ..Default::default()
    };
    let m_cl = v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "imp-cl".to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: "claude_code".to_owned(),
            id: "/src/cl".to_owned(),
            revision: 0,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 1,
        ..Default::default()
    };
    let mut t3_proj = make_item("p1", Some("project"), v1::ImportItemDisposition::New);
    t3_proj.manifest_id = "imp-t3".to_owned();
    t3_proj.title = Some("akort".to_owned());
    t3_proj.workspace_root = Some("/projects/akort".to_owned());
    t3_proj.updated_at = Some(mk_ts(now_ms - 120_000));

    let mut t3_thread = make_item("t1", Some("thread"), v1::ImportItemDisposition::New);
    t3_thread.manifest_id = "imp-t3".to_owned();
    t3_thread.workspace_root = Some("/projects/akort".to_owned());
    t3_thread.updated_at = Some(mk_ts(now_ms - 120_000));

    let mut cl_thread = make_item("c1", Some("thread"), v1::ImportItemDisposition::New);
    cl_thread.manifest_id = "imp-cl".to_owned();
    cl_thread.workspace_root = Some("/projects/akort/".to_owned());
    cl_thread.updated_at = Some(mk_ts(now_ms - 300_000));

    let older_local = DetectedLocalRepo {
        canonical_path: "/projects/legacy".to_owned(),
        display_name: "legacy".to_owned(),
        modified_at_ms: Some(now_ms - 30 * day_ms),
    };

    let workspaces = discover_workspaces_from_parts(
        &[&m_t3, &m_cl],
        |id| match id {
            "imp-t3" => vec![&t3_proj, &t3_thread],
            "imp-cl" => vec![&cl_thread],
            _ => vec![],
        },
        &[older_local],
        &[],
        now_ms,
    );

    assert_eq!(workspaces.len(), 2);
    assert_eq!(workspaces[0].display_name, "akort");
    assert_eq!(workspaces[0].thread_count, 2);
    assert_eq!(workspaces[0].bucket, RecencyBucket::Active14d);
    assert_eq!(
        workspaces[0].sources,
        vec![WorkspaceSourceKind::T3Code, WorkspaceSourceKind::ClaudeCode]
    );
    assert_eq!(workspaces[1].bucket, RecencyBucket::Older15To90d);

    let selected = cx.update(|cx| {
        ensure_selection_initialized(&workspaces, cx);
        ui_state(cx).selected_paths.clone()
    });
    assert!(selected.contains("/projects/akort"));
    assert!(!selected.contains("/projects/legacy"));
    assert_eq!(shorten_home_path("/non-home/akort"), "/non-home/akort");
}

#[test]
fn a_thread_without_a_workspace_root_joins_no_workspace() {
    let now_ms: i64 = 1_800_000_000_000;
    let mk_ts = |ms: i64| {
        akort_proto::utc_to_timestamp(chrono::DateTime::from_timestamp_millis(ms).unwrap())
    };
    let manifest = v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "imp-1".to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: "claude_code".to_owned(),
            id: "/home/dev/.claude".to_owned(),
            revision: 0,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 2,
        ..Default::default()
    };
    let mut project = make_item("proj-1", Some("project"), v1::ImportItemDisposition::New);
    project.manifest_id = "imp-1".to_owned();
    project.project_key = Some("key-app".to_owned());
    project.title = Some("app".to_owned());
    project.workspace_root = Some("/projects/app".to_owned());
    project.updated_at = Some(mk_ts(now_ms - 60_000));

    let mut thread = make_item("thr-1", Some("thread"), v1::ImportItemDisposition::New);
    thread.manifest_id = "imp-1".to_owned();
    thread.project_key = Some("key-app".to_owned());
    thread.workspace_root = None;
    thread.updated_at = Some(mk_ts(now_ms - 30_000));

    let workspaces =
        discover_workspaces_from_parts(&[&manifest], |_| vec![&project, &thread], &[], &[], now_ms);
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].canonical_path, "/projects/app");
    assert_eq!(workspaces[0].thread_count, 0);
    assert_eq!(
        workspaces[0].manifest_bindings[0].item_ids,
        vec!["proj-1".to_owned()]
    );
}

#[test]
fn unpreviewed_local_sources_checks_active_status_kind_and_canonical_path() {
    let mk_manifest =
        |id: &str, kind: &str, path: &str, status: v1::ImportStatus| v1::ImportManifest {
            r#ref: Some(v1::Ref {
                kind: "imports".to_owned(),
                id: id.to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            }),
            source_ref: Some(v1::Ref {
                kind: kind.to_owned(),
                id: path.to_owned(),
                revision: 0,
                environment_id: "env-local".to_owned(),
            }),
            status: Some(status as i32),
            ..Default::default()
        };
    let cancelled = mk_manifest(
        "m-cancel",
        "claude_code",
        "/home/dev/.claude",
        v1::ImportStatus::Cancelled,
    );
    let other_path = mk_manifest(
        "m-other",
        "claude_code",
        "/tmp/other/.claude",
        v1::ImportStatus::Previewed,
    );
    let active_codex = mk_manifest(
        "m-codex",
        "codex",
        "/home/dev/.codex/",
        v1::ImportStatus::Committed,
    );
    let partial_t3 = mk_manifest(
        "m-t3-partial",
        "t3_code",
        "/home/dev/.t3/userdata",
        v1::ImportStatus::Committed,
    );
    let imported_codex = make_item("cx-1", Some("thread"), v1::ImportItemDisposition::Imported);
    let mut cap_codex = make_item("cx-cap", None, v1::ImportItemDisposition::Skipped);
    cap_codex.source_path = "/home/dev/.codex#skipped:over_limit:2".to_owned();
    let imported_t3 = make_item("t3-1", Some("thread"), v1::ImportItemDisposition::Imported);
    let skipped_t3 = make_item("t3-2", Some("thread"), v1::ImportItemDisposition::Skipped);

    let detected = vec![
        DetectedImportSource {
            kind: ImportSourceKind::ClaudeCode,
            full_path: "/home/dev/.claude".to_owned(),
            display_path: "~/.claude".to_owned(),
        },
        DetectedImportSource {
            kind: ImportSourceKind::Codex,
            full_path: "/home/dev/.codex".to_owned(),
            display_path: "~/.codex".to_owned(),
        },
        DetectedImportSource {
            kind: ImportSourceKind::T3Code,
            full_path: "/home/dev/.t3/userdata".to_owned(),
            display_path: "~/.t3/userdata".to_owned(),
        },
    ];
    let unpreviewed = unpreviewed_local_sources_from_parts(
        &[&cancelled, &other_path, &active_codex, &partial_t3],
        |id| match id {
            "m-codex" => vec![&imported_codex, &cap_codex],
            "m-t3-partial" => vec![&imported_t3, &skipped_t3],
            _ => vec![],
        },
        detected,
    );
    let kinds: Vec<_> = unpreviewed.into_iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds,
        vec![ImportSourceKind::ClaudeCode, ImportSourceKind::T3Code]
    );
}

#[test]
fn detect_local_git_repos_scans_past_old_128_cap_and_picks_recent_logs_head() {
    let root = std::env::temp_dir().join(format!("akort-git-scan-many-{}", uuid::Uuid::now_v7()));
    let _ = std::fs::remove_dir_all(&root);
    for i in 0..270 {
        std::fs::create_dir_all(root.join(format!("repo-{i:03}/.git"))).unwrap();
    }
    let newest = root.join("zzz-newest");
    std::fs::create_dir_all(newest.join(".git/logs")).unwrap();
    std::fs::write(newest.join(".git/logs/HEAD"), b"commit\n").unwrap();

    let found = detect_local_git_repos_in_roots(std::slice::from_ref(&root));
    assert_eq!(found.len(), 271);
    assert!(found.iter().any(|r| r.display_name == "zzz-newest"));

    let _ = std::fs::remove_dir_all(&root);
}

#[gpui::test]
fn recent_repos_without_threads_are_offered_but_not_selected(cx: &mut gpui::TestAppContext) {
    let now_ms: i64 = 1_800_000_000_000;
    let manifest = v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "imp-t3".to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: "t3_code".to_owned(),
            id: "/src/t3".to_owned(),
            revision: 0,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 2,
        ..Default::default()
    };
    let mut thread = make_item("t1", Some("thread"), v1::ImportItemDisposition::New);
    thread.manifest_id = "imp-t3".to_owned();
    thread.workspace_root = Some("/projects/busy".to_owned());
    let at = chrono::DateTime::from_timestamp_millis(now_ms - 120_000).unwrap();
    thread.updated_at = Some(akort_proto::utc_to_timestamp(at));
    let empty = DetectedLocalRepo {
        canonical_path: "/projects/empty".to_owned(),
        display_name: "empty".to_owned(),
        modified_at_ms: Some(now_ms - 60_000),
    };
    let workspaces =
        discover_workspaces_from_parts(&[&manifest], |_| vec![&thread], &[empty], &[], now_ms);
    assert_eq!(workspaces.len(), 2);
    assert!(
        workspaces
            .iter()
            .all(|ws| ws.bucket == RecencyBucket::Active14d)
    );

    let selected = cx.update(|cx| {
        ensure_selection_initialized(&workspaces, cx);
        ui_state(cx).selected_paths.clone()
    });
    assert_eq!(selected.into_iter().collect::<Vec<_>>(), ["/projects/busy"]);
}

#[gpui::test]
fn shadow_workspaces_auto_select_as_they_arrive_until_the_user_edits(
    cx: &mut gpui::TestAppContext,
) {
    let now_ms: i64 = 1_800_000_000_000;
    let first = discover_workspaces_from_parts(
        &[],
        |_| vec![],
        &[DetectedLocalRepo {
            canonical_path: "/projects/first".to_owned(),
            display_name: "first".to_owned(),
            modified_at_ms: Some(now_ms - 60_000),
        }],
        &[],
        now_ms,
    );
    let both = discover_workspaces_from_parts(
        &[],
        |_| vec![],
        &[
            DetectedLocalRepo {
                canonical_path: "/projects/first".to_owned(),
                display_name: "first".to_owned(),
                modified_at_ms: Some(now_ms - 60_000),
            },
            DetectedLocalRepo {
                canonical_path: "/projects/from-t3".to_owned(),
                display_name: "from-t3".to_owned(),
                modified_at_ms: Some(now_ms - 30_000),
            },
        ],
        &[],
        now_ms,
    );
    let third = discover_workspaces_from_parts(
        &[],
        |_| vec![],
        &[DetectedLocalRepo {
            canonical_path: "/projects/after-edit".to_owned(),
            display_name: "after-edit".to_owned(),
            modified_at_ms: Some(now_ms - 10_000),
        }],
        &[],
        now_ms,
    );

    let session = akort_ui_session::test_support::test_session(cx, false);
    session.update(cx, |session, cx| {
        ensure_session_selection(session, &first, cx);
        assert!(ui_state(cx).selected_paths.contains("/projects/first"));
        ensure_session_selection(session, &both, cx);
        assert!(ui_state(cx).selected_paths.contains("/projects/from-t3"));
        ui_state(cx).user_edited_selection = true;
        ensure_session_selection(session, &third, cx);
        assert!(!ui_state(cx).selected_paths.contains("/projects/after-edit"));
    });
}

#[gpui::test]
fn root_aliases_merge_manifests_and_preserve_user_edited_selection(cx: &mut gpui::TestAppContext) {
    let now_ms: i64 = 1_800_000_000_000;
    let mk_ts = |ms: i64| {
        akort_proto::utc_to_timestamp(chrono::DateTime::from_timestamp_millis(ms).unwrap())
    };
    let aliases = vec![("/projects".to_owned(), "/home/dev/projects".to_owned())];
    assert_eq!(
        apply_root_aliases("/projects/akort", &aliases),
        "/home/dev/projects/akort"
    );
    assert_eq!(
        apply_root_aliases("/projects-other/akort", &aliases),
        "/projects-other/akort"
    );
    let drive = vec![("D:\\code\\".to_owned(), r"C:\Users\dev\code".to_owned())];
    for (path, resolved) in [
        (r"D:\code\akort", r"C:\Users\dev\code\akort"),
        (r"D:\code", r"C:\Users\dev\code"),
        (r"D:\code-other\akort", r"D:\code-other\akort"),
    ] {
        assert_eq!(apply_root_aliases(path, &drive), resolved);
    }

    let local_repos = vec![DetectedLocalRepo {
        canonical_path: "/home/dev/projects/akort".to_owned(),
        display_name: "akort".to_owned(),
        modified_at_ms: Some(now_ms - 60_000),
    }];
    let initial = discover_workspaces_from_parts_with_aliases(
        &[],
        |_| vec![],
        &local_repos,
        &[],
        &aliases,
        now_ms,
    );
    cx.update(|cx| {
        ensure_selection_initialized(&initial, cx);
        ui_state(cx).user_edited_selection = true;
        assert!(
            ui_state(cx)
                .selected_paths
                .contains("/home/dev/projects/akort")
        );
    });

    // Two manifests spelling the same repo via `/projects` and `/home/dev/projects` arrive later.
    let m_t3 = v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "imp-t3".to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: "t3_code".to_owned(),
            id: "/home/dev/.t3/userdata".to_owned(),
            revision: 0,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 1,
        ..Default::default()
    };
    let m_cl = v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: "imp-cl".to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: "claude_code".to_owned(),
            id: "/home/dev/.claude".to_owned(),
            revision: 0,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 1,
        ..Default::default()
    };
    let mut t3_thread = make_item("t1", Some("thread"), v1::ImportItemDisposition::New);
    t3_thread.manifest_id = "imp-t3".to_owned();
    t3_thread.workspace_root = Some("/projects/akort".to_owned());
    t3_thread.updated_at = Some(mk_ts(now_ms - 30_000));

    let mut cl_thread = make_item("c1", Some("thread"), v1::ImportItemDisposition::New);
    cl_thread.manifest_id = "imp-cl".to_owned();
    cl_thread.workspace_root = Some("/home/dev/projects/akort".to_owned());
    cl_thread.updated_at = Some(mk_ts(now_ms - 10_000));

    let merged = discover_workspaces_from_parts_with_aliases(
        &[&m_t3, &m_cl],
        |id| match id {
            "imp-t3" => vec![&t3_thread],
            "imp-cl" => vec![&cl_thread],
            _ => vec![],
        },
        &local_repos,
        &[],
        &aliases,
        now_ms,
    );
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].canonical_path, "/home/dev/projects/akort");
    assert_eq!(merged[0].thread_count, 2);
    assert_eq!(merged[0].manifest_bindings.len(), 2);
    // Selection made before the manifests arrived still matches the merged workspace key.
    cx.update(|cx| {
        assert!(
            ui_state(cx)
                .selected_paths
                .contains(&merged[0].canonical_path)
        );
    });
}

#[test]
fn windows_folder_paths_are_recognised_and_normalized() {
    for (raw, key) in [
        (r"C:\Users\dev\akort\", r"C:\Users\dev\akort"),
        ("c:/work/app", "c:/work/app"),
        (r"\\?\C:\work", r"C:\work"),
    ] {
        assert!(super::detect::looks_like_folder_path(raw), "{raw}");
        assert_eq!(canonical_source_path(raw).as_deref(), Some(key));
    }
    for raw in ["C:work", "work/app", r"\\server\share"] {
        assert!(!super::detect::looks_like_folder_path(raw), "{raw}");
        assert_eq!(canonical_source_path(raw), None, "{raw}");
    }
}

#[gpui::test]
fn build_workspace_import_plan_splits_open_and_history_with_has_history(
    cx: &mut gpui::TestAppContext,
) {
    use akort_ui_session::session::WorkspaceImportOp;
    use std::sync::Arc;

    let session = akort_ui_session::test_support::test_session(cx, false);
    let mk_manifest =
        |id: &str, kind: &str, path: &str, status: v1::ImportStatus| v1::ImportManifest {
            r#ref: Some(v1::Ref {
                kind: "imports".to_owned(),
                id: id.to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            }),
            source_ref: Some(v1::Ref {
                kind: kind.to_owned(),
                id: path.to_owned(),
                revision: 0,
                environment_id: "env-local".to_owned(),
            }),
            status: Some(status as i32),
            item_count: 1,
            ..Default::default()
        };
    let mk_ws_item = |id: &str, manifest_id: &str, root: &str, selected: bool| {
        let mut item = make_item(id, Some("thread"), v1::ImportItemDisposition::New);
        item.manifest_id = manifest_id.to_owned();
        item.workspace_root = Some(root.to_owned());
        item.selected = Some(selected);
        item
    };

    session.update(cx, |s, cx| {
        let snap = Arc::make_mut(&mut s.snapshot);
        let manifests = Arc::make_mut(&mut snap.import_manifests);
        manifests.clear();
        manifests.insert(
            "m-prev".to_owned(),
            mk_manifest("m-prev", "t3_code", "/src/t3", v1::ImportStatus::Previewed),
        );
        manifests.insert(
            "m-staged".to_owned(),
            mk_manifest("m-staged", "claude_code", "/src/cl", v1::ImportStatus::Staged),
        );
        manifests.insert(
            "m-codex".to_owned(),
            mk_manifest("m-codex", "codex", "/src/codex-live", v1::ImportStatus::Previewed),
        );
        manifests.insert(
            "m-comm".to_owned(),
            mk_manifest("m-comm", "codex", "/src/cx", v1::ImportStatus::Committed),
        );
        manifests.insert(
            "m-unused".to_owned(),
            mk_manifest("m-unused", "codex", "/src/old", v1::ImportStatus::Previewed),
        );

        for item in [
            mk_ws_item("i-prev", "m-prev", "/repos/with-history", false),
            mk_ws_item("i-staged", "m-staged", "/repos/staged", true),
            mk_ws_item("i-codex", "m-codex", "/repos/codex-ws", false),
            mk_ws_item("i-comm", "m-comm", "/repos/committed-only", false),
            mk_ws_item("i-existing", "m-prev", "/repos/already-open", false),
        ] {
            snap.apply_import_item(item).unwrap();
        }

        let projects = Arc::make_mut(&mut snap.projects);
        projects.clear();
        projects.insert(
            "proj-existing".to_owned(),
            v1::Project {
                r#ref: Some(v1::Ref {
                    kind: "projects".to_owned(),
                    id: "proj-existing".to_owned(),
                    revision: 1,
                    environment_id: "env-local".to_owned(),
                }),
                name: "already-open".to_owned(),
                workspace_ref: Some(v1::Ref {
                    kind: "dir_binding".to_owned(),
                    id: "/repos/already-open".to_owned(),
                    revision: 0,
                    environment_id: "env-local".to_owned(),
                }),
                ..Default::default()
            },
        );

        assert!(add_manual_folder_path(s, "/repos/plain", cx));
        set_keep_older_history_background(false, cx);
        set_selected_workspace_paths(
            [
                "/repos/plain".to_owned(),
                "/repos/with-history".to_owned(),
                "/repos/staged".to_owned(),
                "/repos/codex-ws".to_owned(),
                "/repos/committed-only".to_owned(),
                "/repos/already-open".to_owned(),
            ],
            cx,
        );

        let (plan, selected) = build_workspace_import_plan(s, cx);
        assert_eq!(selected, 6);
        assert!(plan.open.iter().any(|op| matches!(
            op,
            WorkspaceImportOp::ImportLocalRepo { canonical_path, has_history: false, .. }
            if canonical_path == "/repos/plain"
        )));
        assert!(plan.open.iter().any(|op| matches!(
            op,
            WorkspaceImportOp::ImportLocalRepo { canonical_path, has_history: true, .. }
            if canonical_path == "/repos/with-history"
        )));
        assert!(plan.open.iter().any(|op| matches!(
            op,
            WorkspaceImportOp::ImportLocalRepo { canonical_path, has_history: true, .. }
            if canonical_path == "/repos/staged"
        )));
        assert!(plan.open.iter().any(|op| matches!(
            op,
            WorkspaceImportOp::ImportLocalRepo { canonical_path, has_history: true, .. }
            if canonical_path == "/repos/codex-ws"
        )));
        assert!(
            !plan.open.iter().any(|op| matches!(
                op,
                WorkspaceImportOp::ImportLocalRepo { canonical_path, .. }
                if canonical_path == "/repos/committed-only" || canonical_path == "/repos/already-open"
            )),
            "committed-only and existing projects get no open op: {:?}",
            plan.open
        );
        assert_eq!(plan.open.len(), 4);
        assert!(matches!(
            plan.history.last(),
            Some(WorkspaceImportOp::CancelUnselectedManifest { label, manifest_ref })
            if manifest_ref.id == "m-unused" && label == "Codex"
        ));
        assert!(plan.history.iter().any(|op| matches!(
            op,
            WorkspaceImportOp::StageAndCommit { label, manifest_ref, .. }
            if manifest_ref.id == "m-prev" && label == "T3 Code"
        )));
        assert!(plan.history.iter().any(|op| matches!(
            op,
            WorkspaceImportOp::CommitStaged { label, manifest_ref }
            if manifest_ref.id == "m-staged" && label == "Claude Code"
        )));
        assert!(plan.history.iter().any(|op| matches!(
            op,
            WorkspaceImportOp::StageAndCommit { label, manifest_ref, .. }
            if manifest_ref.id == "m-codex" && label == "Codex"
        )));
    });
}

#[gpui::test]
fn history_is_planned_by_source_and_cleanups_come_last(cx: &mut gpui::TestAppContext) {
    use akort_ui_session::session::WorkspaceImportOp;
    use std::sync::Arc;

    let reference = |kind: &str, id: &str| v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        ..Default::default()
    };
    let rows = [
        ("m-0", "codex", v1::ImportStatus::Previewed, false),
        ("m-1", "t3_code", v1::ImportStatus::Previewed, false),
        ("m-2", "repo", v1::ImportStatus::Previewed, true),
        ("m-3", "codex", v1::ImportStatus::Previewed, true),
        ("m-4", "codex", v1::ImportStatus::Staged, true),
        ("m-5", "claude_code", v1::ImportStatus::Previewed, true),
        ("m-6", "t3_code", v1::ImportStatus::Staged, true),
        ("m-7", "t3_code", v1::ImportStatus::Previewed, true),
    ];
    let session = akort_ui_session::test_support::test_session(cx, false);
    session.update(cx, |s, cx| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.import_manifests).clear();
        for (id, kind, status, is_selected) in rows {
            let manifest = v1::ImportManifest {
                r#ref: Some(reference("imports", id)),
                source_ref: Some(reference(kind, &format!("/src/{id}"))),
                status: Some(status as i32),
                item_count: 1,
                ..Default::default()
            };
            Arc::make_mut(&mut snap.import_manifests).insert(id.to_owned(), manifest);
            let mut item = make_item(
                &format!("i-{id}"),
                Some("thread"),
                v1::ImportItemDisposition::New,
            );
            item.manifest_id = id.to_owned();
            let root = if is_selected { "/repos/a" } else { "/repos/b" };
            item.workspace_root = Some(root.to_owned());
            item.selected = Some(true);
            snap.apply_import_item(item).unwrap();
        }
        set_keep_older_history_background(false, cx);
        set_selected_workspace_paths(["/repos/a".to_owned()], cx);
        let (plan, _) = build_workspace_import_plan(s, cx);
        let planned: Vec<_> = plan
            .history
            .iter()
            .map(|op| match op {
                WorkspaceImportOp::StageAndCommit { manifest_ref, .. }
                | WorkspaceImportOp::CommitStaged { manifest_ref, .. }
                | WorkspaceImportOp::RestageAndCommit { manifest_ref, .. } => {
                    (manifest_ref.id.as_str(), false)
                }
                WorkspaceImportOp::CancelUnselectedManifest { manifest_ref, .. } => {
                    (manifest_ref.id.as_str(), true)
                }
                WorkspaceImportOp::ImportLocalRepo { .. } => panic!("a folder is no history"),
            })
            .collect();
        let imports = ["m-6", "m-7", "m-5", "m-3", "m-4", "m-2"].map(|id| (id, false));
        let cleanups = ["m-0", "m-1"].map(|id| (id, true));
        assert_eq!(planned, [&imports[..], &cleanups[..]].concat());
    });
}

#[gpui::test]
fn a_second_workspace_is_planned_although_the_journal_has_the_commit(
    cx: &mut gpui::TestAppContext,
) {
    use akort_client::shadow::atlas::IMPORT_SHADOW_CODEX as MANIFEST;
    use akort_ui_session::session::WorkspaceImportOp;
    use std::sync::Arc;

    let reference = |kind: &str, id: &str| v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        ..Default::default()
    };
    let row_id = format!("{:020}-{:032x}", 1, 1);
    let row = v1::ActivityEvent {
        r#ref: Some(reference("activity", &row_id)),
        kind: Some(v1::ActivityKind::ImportCommitted as i32),
        severity: Some(v1::ActivitySeverity::Success as i32),
        subject: Some(reference("imports", MANIFEST)),
        ..Default::default()
    };
    let session = akort_ui_session::test_support::test_session(cx, false);
    session.update(cx, |s, cx| {
        s.apply_initial_view("imports").expect("a known view");
        s.detach_store_feed();
        s.publish_edit_for_test(
            |next| {
                let manifests = Arc::make_mut(&mut next.import_manifests);
                let manifest = manifests.get_mut(MANIFEST).expect("listed");
                manifest.status = Some(v1::ImportStatus::Staged as i32);
                let items = Arc::make_mut(&mut next.import_items).values_mut();
                let own = items.filter(|item| item.manifest_id == MANIFEST);
                for (at, item) in own.enumerate() {
                    item.disposition = Some(v1::ImportItemDisposition::New as i32);
                    item.selected = Some(at == 0);
                    let root = if at == 0 { "/repos/a" } else { "/repos/b" };
                    item.workspace_root = Some(root.to_owned());
                }
                Arc::make_mut(&mut next.activity).rows = [(row_id, row)].into();
            },
            cx,
        );
        set_selected_workspace_paths(["/repos/b".to_owned()], cx);
        let (plan, selected) = build_workspace_import_plan(s, cx);
        assert_eq!(selected, 1);
        let is_planned = plan.history.iter().any(|op| {
            matches!(op, WorkspaceImportOp::RestageAndCommit { manifest_ref, .. } if manifest_ref.id == MANIFEST)
        });
        assert!(is_planned, "{:?}", plan.history);
    });
}
