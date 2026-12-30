// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use akort_host_fs::discovery::normalize_workspace_key;

use super::detect::DetectedLocalRepo;
use super::workspace_data::{discover_workspaces_from_parts_with_aliases, try_add_folder_path};
use crate::v1;

static SEQ: AtomicU64 = AtomicU64::new(0);
const NOW_MS: i64 = 1_800_000_000_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "akort-onboarding-scratch-{tag}-{}-{}",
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

struct TempClaudeDir(PathBuf);

impl TempClaudeDir {
    fn new() -> Self {
        let uid = u64::from(std::process::id()) * 1000 + SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("claude-{uid}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for TempClaudeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn canon_str(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_workspace_key(&resolved.to_string_lossy())
        .unwrap_or_else(|| resolved.to_string_lossy().into_owned())
}

fn raw_str(path: &Path) -> String {
    normalize_workspace_key(&path.to_string_lossy())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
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

fn make_item(manifest_id: &str, id: &str, item_kind: &str, workspace_root: &str) -> v1::ImportItem {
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
        workspace_root: Some(workspace_root.to_owned()),
        updated_at: Some(akort_proto::utc_to_timestamp(
            chrono::DateTime::from_timestamp_millis(NOW_MS).unwrap(),
        )),
        ..Default::default()
    }
}

#[test]
fn onboarding_discovery_hides_scratch_manifest_local_and_manual_while_keeping_real_repo() {
    let tmp = TempDir::new("discover");
    let home = tmp.0.join("home");
    let real_repo = home.join("projects/akort");
    let plain_scratch = home.join(".t3/scratch/2026-12-28-plain");
    let git_scratch = home.join(".t3/scratch/2026-12-28-git");
    let claude_tmp = TempClaudeDir::new();
    let claude_pad = claude_tmp.0.join("-home-dev-proj/sess-1/scratchpad");
    fs::create_dir_all(real_repo.join(".git")).unwrap();
    fs::create_dir_all(&plain_scratch).unwrap();
    fs::create_dir_all(git_scratch.join(".git")).unwrap();
    fs::create_dir_all(&claude_pad).unwrap();

    let (real_c, plain_c, git_c, claude_c) = (
        canon_str(&real_repo),
        canon_str(&plain_scratch),
        canon_str(&git_scratch),
        canon_str(&claude_pad),
    );

    let manifest = make_manifest("m-old-daemon", "t3_code");
    let items = [
        make_item("m-old-daemon", "p-real", "project", &real_c),
        make_item("m-old-daemon", "p-plain", "project", &plain_c),
        make_item("m-old-daemon", "p-git", "project", &git_c),
        make_item("m-old-daemon", "t-claude", "thread", &claude_c),
    ];
    let local_repos = vec![
        DetectedLocalRepo {
            canonical_path: git_c.clone(),
            display_name: "2026-12-28-git".to_owned(),
            modified_at_ms: Some(NOW_MS),
        },
        DetectedLocalRepo {
            canonical_path: real_c.clone(),
            display_name: "akort".to_owned(),
            modified_at_ms: Some(NOW_MS),
        },
    ];
    let manual_folders = vec![plain_c.clone(), git_c.clone(), claude_c.clone()];
    let aliases = vec![(
        plain_c.clone(),
        format!("{}/projects/aliased", canon_str(&home)),
    )];

    let cards = discover_workspaces_from_parts_with_aliases(
        &[&manifest],
        |_| items.iter().collect(),
        &local_repos,
        &manual_folders,
        &aliases,
        NOW_MS,
    );
    let paths: Vec<&str> = cards.iter().map(|c| c.canonical_path.as_str()).collect();
    assert_eq!(paths, vec![real_c.as_str()]);
}

#[cfg(unix)]
#[test]
fn onboarding_hides_process_temp_claude_scratchpad_symlink_even_with_root_alias() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("temp-claude-alias");
    let home = tmp.0.join("home");
    let real_repo = home.join("projects/akort");
    let other_real = home.join("projects/other-real");
    fs::create_dir_all(real_repo.join(".git")).unwrap();
    fs::create_dir_all(other_real.join(".git")).unwrap();

    let claude_tmp = TempClaudeDir::new();
    let pad_parent = claude_tmp.0.join("project/session");
    fs::create_dir_all(&pad_parent).unwrap();
    let pad_link = pad_parent.join("scratchpad");
    symlink(&other_real, &pad_link).unwrap();

    let real_c = canon_str(&real_repo);
    let pad_raw = raw_str(&pad_link);
    let aliased_target = format!("{}/projects/aliased-from-pad", canon_str(&home));

    let manifest = make_manifest("m-temp-pad", "claude_code");
    let items = [
        make_item("m-temp-pad", "p-real", "project", &real_c),
        make_item("m-temp-pad", "t-pad", "thread", &pad_raw),
    ];
    let local_repos = vec![
        DetectedLocalRepo {
            canonical_path: pad_raw.clone(),
            display_name: "scratchpad".to_owned(),
            modified_at_ms: Some(NOW_MS),
        },
        DetectedLocalRepo {
            canonical_path: real_c.clone(),
            display_name: "akort".to_owned(),
            modified_at_ms: Some(NOW_MS),
        },
    ];
    let manual_folders = vec![pad_raw.clone()];
    let aliases = vec![(pad_raw, aliased_target)];

    let cards = discover_workspaces_from_parts_with_aliases(
        &[&manifest],
        |_| items.iter().collect(),
        &local_repos,
        &manual_folders,
        &aliases,
        NOW_MS,
    );
    let paths: Vec<&str> = cards.iter().map(|c| c.canonical_path.as_str()).collect();
    assert_eq!(paths, vec![real_c.as_str()]);
}

#[gpui::test]
fn try_add_folder_path_rejects_agent_scratch_with_clear_error(cx: &mut gpui::TestAppContext) {
    let tmp = TempDir::new("manual-reject");
    let home = tmp.0.join("home");
    let plain_scratch = home.join(".t3/scratch/2026-12-28-plain");
    let git_scratch = home.join(".t3/scratch/2026-12-28-git");
    let claude_tmp = TempClaudeDir::new();
    let claude_pad = claude_tmp.0.join("-home-dev-proj/sess-1/scratchpad");
    fs::create_dir_all(&plain_scratch).unwrap();
    fs::create_dir_all(git_scratch.join(".git")).unwrap();
    fs::create_dir_all(&claude_pad).unwrap();

    let mut paths = vec![
        canon_str(&plain_scratch),
        canon_str(&git_scratch),
        canon_str(&claude_pad),
    ];

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_repo = home.join("projects/real-repo");
        let work_dir = tmp.0.join("work");
        fs::create_dir_all(real_repo.join(".git")).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        let alias_to_scratch = work_dir.join("alias");
        symlink(home.join(".t3/scratch"), &alias_to_scratch).unwrap();
        let scratch_link_to_real = home.join(".t3/scratch/link-to-real");
        symlink(&real_repo, &scratch_link_to_real).unwrap();
        paths.push(raw_str(&alias_to_scratch.join("2026-12-28-git")));
        paths.push(raw_str(&alias_to_scratch.join("missing-leaf")));
        paths.push(raw_str(&scratch_link_to_real));
    }

    let session = akort_ui_session::test_support::test_session(cx, false);
    for path in paths {
        let res = session.update(cx, |s, cx| {
            (try_add_folder_path(s, &path, cx), s.last_error.clone())
        });
        assert_eq!(
            res,
            (
                false,
                Some("That folder is an agent scratch directory, not a workspace.".to_owned())
            ),
            "expected scratch rejection for {path}"
        );
        cx.update(|cx| {
            let st = super::state::ui_state(cx);
            assert!(
                !st.manual_folders.contains(&path) && !st.selected_paths.contains(&path),
                "kept scratch path {path}"
            );
        });
    }
}
