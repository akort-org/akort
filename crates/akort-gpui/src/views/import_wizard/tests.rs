use std::collections::HashSet;
use std::path::PathBuf;

use akort_proto::onboarding::{RecencyBucket, WorkspaceSourceKind};

use super::detect::{
    DetectedLocalRepo, detect_local_git_repos_in_roots, detect_local_sources_under,
    shorten_home_path,
};
use super::model::removable_copy;
use super::state::{ensure_selection_initialized, ui_state};
use super::workspace_data::discover_workspaces_from_parts;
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

#[test]
fn workspace_dedup_and_active_default_selection_work() {
    reset_import_wizard_ui_state();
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

    ensure_selection_initialized(&workspaces);
    let selected = ui_state().lock().selected_paths.clone();
    assert!(selected.contains("/projects/akort"));
    assert!(!selected.contains("/projects/legacy"));
    assert_eq!(shorten_home_path("/non-home/akort"), "/non-home/akort");
    reset_import_wizard_ui_state();
}
