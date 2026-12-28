use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use akort_proto::onboarding::normalize_workspace_key;

use super::detect::{DetectedLocalRepo, detect_local_git_repos_in_roots};
use super::workspace_data::discover_workspaces_from_parts_with_aliases;
use crate::v1;

static SEQ: AtomicU64 = AtomicU64::new(0);
const NOW_MS: i64 = 1_800_000_000_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "akort-onboarding-wt-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn canon_str(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_workspace_key(&resolved.to_string_lossy())
        .unwrap_or_else(|| resolved.to_string_lossy().into_owned())
}

fn mk_live_worktree(main: &Path, wt: &Path, name: &str) {
    let wt_git = main.join(".git/worktrees").join(name);
    fs::create_dir_all(&wt_git).unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();
    fs::create_dir_all(wt).unwrap();
    fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
}

fn make_manifest(id: &str, source_kind: &str) -> v1::ImportManifest {
    v1::ImportManifest {
        r#ref: Some(v1::Ref {
            kind: "imports".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        source_ref: Some(v1::Ref {
            kind: source_kind.to_owned(),
            id: format!("/src/{id}"),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        status: Some(v1::ImportStatus::Previewed as i32),
        ..Default::default()
    }
}

fn make_item(
    manifest_id: &str,
    id: &str,
    item_kind: &str,
    workspace_root: Option<&str>,
    title: Option<&str>,
    project_key: Option<&str>,
) -> v1::ImportItem {
    v1::ImportItem {
        r#ref: Some(v1::Ref {
            kind: "import_items".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-local".to_owned(),
        }),
        manifest_id: manifest_id.to_owned(),
        source_path: format!("/src/{id}"),
        disposition: Some(v1::ImportItemDisposition::New as i32),
        item_kind: Some(item_kind.to_owned()),
        workspace_root: workspace_root.map(str::to_owned),
        title: title.map(str::to_owned),
        project_key: project_key.map(str::to_owned),
        updated_at: Some(akort_proto::utc_to_timestamp(
            chrono::DateTime::from_timestamp_millis(NOW_MS).unwrap(),
        )),
        ..Default::default()
    }
}

#[test]
fn detect_local_git_repos_skips_live_and_dangling_linked_worktrees() {
    let tmp = TempDir::new("detect");
    let main = tmp.0.join("horizonmc");
    let live_wt = tmp.0.join("t3-6c328c1a");
    let dangling_wt = tmp.0.join("dangling-wt");
    mk_live_worktree(&main, &live_wt, "t3-6c328c1a");
    fs::create_dir_all(&dangling_wt).unwrap();
    fs::write(
        dangling_wt.join(".git"),
        "gitdir: /nonexistent-akort-root/.git/worktrees/w1\n",
    )
    .unwrap();

    let repos = detect_local_git_repos_in_roots(std::slice::from_ref(&tmp.0));
    let names: Vec<&str> = repos.iter().map(|r| r.display_name.as_str()).collect();
    assert_eq!(names, vec!["horizonmc"]);
}

#[test]
fn live_linked_worktrees_collapse_into_parent_without_overriding_title() {
    let tmp = TempDir::new("collapse");
    let main = tmp.0.join("horizonmc");
    let wt = tmp.0.join("t3-6c328c1a");
    mk_live_worktree(&main, &wt, "t3-6c328c1a");
    let main_canon = canon_str(&main);
    let wt_canon = canon_str(&wt);

    let manifest = make_manifest("m-t3", "t3_code");
    let wt_proj = make_item(
        "m-t3",
        "p-wt",
        "project",
        Some(&wt_canon),
        Some("t3-6c328c1a"),
        Some("t3-6c328c1a"),
    );
    let main_proj = make_item(
        "m-t3",
        "p-main",
        "project",
        Some(&main_canon),
        Some("horizonmc"),
        Some("e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1"),
    );
    let main_thread = make_item("m-t3", "t-main", "thread", Some(&main_canon), None, None);
    let wt_thread = make_item("m-t3", "t-wt", "thread", Some(&wt_canon), None, None);
    let stale_repo = DetectedLocalRepo {
        canonical_path: wt_canon.clone(),
        display_name: "t3-6c328c1a".to_owned(),
        modified_at_ms: Some(NOW_MS),
    };

    let items = vec![&wt_proj, &main_proj, &main_thread, &wt_thread];
    let out = discover_workspaces_from_parts_with_aliases(
        &[&manifest],
        |_| items.clone(),
        &[stale_repo],
        std::slice::from_ref(&wt_canon),
        &[],
        NOW_MS,
    );
    assert_eq!(out.len(), 1);
    let ws = &out[0];
    assert_eq!(ws.canonical_path, main_canon);
    assert_eq!(ws.display_name, "horizonmc");
    assert_eq!(ws.thread_count, 2);
    let bound_ids: Vec<&str> = ws
        .manifest_bindings
        .iter()
        .flat_map(|b| b.item_ids.iter().map(String::as_str))
        .collect();
    for expected in ["p-wt", "p-main", "t-main", "t-wt"] {
        assert!(bound_ids.contains(&expected), "missing {expected} in {bound_ids:?}");
    }

    let wt_only = vec![&wt_proj, &wt_thread];
    let out_wt_only = discover_workspaces_from_parts_with_aliases(
        &[&manifest],
        |_| wt_only.clone(),
        &[],
        &[],
        &[],
        NOW_MS,
    );
    assert_eq!(out_wt_only.len(), 1);
    assert_eq!(out_wt_only[0].canonical_path, main_canon);
    assert_eq!(out_wt_only[0].display_name, "horizonmc");
    assert_eq!(out_wt_only[0].thread_count, 1);
}

#[test]
fn deleted_ephemeral_worktrees_fold_when_matched_and_hide_when_unresolved() {
    let parent = "/fake/projects/horizonmc";
    let parent_repo = DetectedLocalRepo {
        canonical_path: parent.to_owned(),
        display_name: "horizonmc".to_owned(),
        modified_at_ms: Some(NOW_MS),
    };
    let manifest = make_manifest("m-eph", "t3_code");
    let matched_t3 = make_item(
        "m-eph",
        "t-eph-t3",
        "thread",
        Some("/fake/.t3/worktrees/horizonmc/t3-deleted"),
        None,
        None,
    );
    let matched_claude = make_item(
        "m-eph",
        "t-eph-cl",
        "thread",
        Some("/fake/projects/horizonmc/.claude/worktrees/agent-1"),
        None,
        None,
    );
    let matched_dotwt = make_item(
        "m-eph",
        "t-eph-dw",
        "thread",
        Some("/fake/projects/horizonmc/.worktrees/feat-x"),
        None,
        None,
    );
    let orphan_t3 = make_item(
        "m-eph",
        "t-ghost-t3",
        "thread",
        Some("/nowhere-akort/.t3/worktrees/ghost-repo-999/t3-abc"),
        None,
        None,
    );
    let orphan_claude = make_item(
        "m-eph",
        "t-ghost-cl",
        "thread",
        Some("/nowhere-akort/.claude/worktrees/orphan"),
        None,
        None,
    );
    let orphan_dotwt = make_item(
        "m-eph",
        "t-ghost-dw",
        "thread",
        Some("/nowhere-akort/.worktrees/orphan"),
        None,
        None,
    );
    let items = vec![
        &matched_t3,
        &matched_claude,
        &matched_dotwt,
        &orphan_t3,
        &orphan_claude,
        &orphan_dotwt,
    ];

    let out = discover_workspaces_from_parts_with_aliases(
        &[&manifest],
        |_| items.clone(),
        &[parent_repo],
        &[],
        &[],
        NOW_MS,
    );
    assert_eq!(out.len(), 1);
    let ws = &out[0];
    assert_eq!(ws.canonical_path, parent);
    assert_eq!(ws.display_name, "horizonmc");
    assert_eq!(ws.thread_count, 3);
    let bound_ids: Vec<&str> = ws
        .manifest_bindings
        .iter()
        .flat_map(|b| b.item_ids.iter().map(String::as_str))
        .collect();
    assert_eq!(bound_ids, vec!["t-eph-cl", "t-eph-dw", "t-eph-t3"]);
}

#[test]
fn t3_uuid_and_agent_slug_hash_project_keys_never_become_display_names() {
    let t3_manifest = make_manifest("m-t3", "t3_code");
    let t3_proj = make_item(
        "m-t3",
        "p-t3",
        "project",
        Some("/fake/projects/horizonmc"),
        Some("horizonmc"),
        Some("e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1"),
    );
    let t3_thread_joined = make_item(
        "m-t3",
        "t-t3-join",
        "thread",
        None,
        None,
        Some("e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1"),
    );
    let t3_thread_solo = make_item(
        "m-t3",
        "t-t3-solo",
        "thread",
        Some("/fake/projects/other"),
        None,
        Some("11111111-2222-3333-4444-555555555555"),
    );

    let cl_manifest = make_manifest("m-cl", "claude_code");
    let cl_thread = make_item(
        "m-cl",
        "t-cl",
        "thread",
        Some("/fake/projects/horizonmc"),
        None,
        Some("horizonmc-8604f0f7"),
    );
    let cx_manifest = make_manifest("m-cx", "codex");
    let cx_thread = make_item(
        "m-cx",
        "t-cx",
        "thread",
        Some("/fake/projects/codexrepo"),
        None,
        Some("codexrepo-deadbeef"),
    );

    let out = discover_workspaces_from_parts_with_aliases(
        &[&t3_manifest, &cl_manifest, &cx_manifest],
        |id| match id {
            "m-t3" => vec![&t3_proj, &t3_thread_joined, &t3_thread_solo],
            "m-cl" => vec![&cl_thread],
            "m-cx" => vec![&cx_thread],
            _ => Vec::new(),
        },
        &[],
        &[],
        &[],
        NOW_MS,
    );
    let by_path: std::collections::HashMap<&str, _> = out
        .iter()
        .map(|w| (w.canonical_path.as_str(), w))
        .collect();
    assert_eq!(by_path["/fake/projects/horizonmc"].display_name, "horizonmc");
    assert_eq!(by_path["/fake/projects/horizonmc"].thread_count, 2);
    assert_eq!(by_path["/fake/projects/other"].display_name, "other");
    assert_eq!(by_path["/fake/projects/codexrepo"].display_name, "codexrepo");
}

#[test]
fn project_item_raw_or_empty_titles_fall_back_to_directory_basename() {
    let manifest = make_manifest("m-proj", "claude_code");
    let cases = [
        (None, Some("horizonmc-8604f0f7"), "horizonmc"),
        (Some("   "), Some("horizonmc-8604f0f7"), "horizonmc"),
        (
            Some("e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1"),
            Some("e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1"),
            "horizonmc",
        ),
        (
            Some("horizonmc-8604f0f7"),
            Some("horizonmc-8604f0f7"),
            "horizonmc",
        ),
        (
            Some("Horizon MC"),
            Some("horizonmc-8604f0f7"),
            "Horizon MC",
        ),
    ];

    for (idx, (title, key, want)) in cases.into_iter().enumerate() {
        let proj = make_item(
            "m-proj",
            &format!("p-{idx}"),
            "project",
            Some("/fake/projects/horizonmc"),
            title,
            key,
        );
        let out = discover_workspaces_from_parts_with_aliases(
            &[&manifest],
            |_| vec![&proj],
            &[],
            &[],
            &[],
            NOW_MS,
        );
        assert_eq!(out.len(), 1, "case {idx}");
        assert_eq!(out[0].display_name, want, "case {idx}");
    }
}
