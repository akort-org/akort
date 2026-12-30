use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use akort_host_fs::discovery::{DiscoveredWorkspace, normalize_workspace_key};

use super::detect::{DetectedLocalRepo, detect_local_git_repos_in_roots};
use super::workspace_data::discover_workspaces_from_parts_with_aliases as discover_raw;
use crate::v1;

fn discover<'a>(
    manifests: &[&'a v1::ImportManifest],
    items_for: impl Fn(&str) -> Vec<&'a v1::ImportItem>,
    repos: &[DetectedLocalRepo],
    manual: &[String],
) -> Vec<DiscoveredWorkspace> {
    discover_raw(manifests, items_for, repos, manual, &[], NOW_MS)
}

fn bound_ids(ws: &DiscoveredWorkspace) -> Vec<&str> {
    ws.manifest_bindings
        .iter()
        .flat_map(|b| b.item_ids.iter().map(String::as_str))
        .collect()
}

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
    fs::create_dir_all(wt).unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();
    fs::write(
        wt_git.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
    fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
}

fn mk_registered_wt(common_git: &Path, wt: &Path, name: &str, commondir: &str) {
    let wt_git = common_git.join("worktrees").join(name);
    fs::create_dir_all(&wt_git).unwrap();
    fs::create_dir_all(wt).unwrap();
    fs::write(wt_git.join("commondir"), format!("{commondir}\n")).unwrap();
    fs::write(
        wt_git.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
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
    let (main, wt) = (tmp.0.join("horizonmc"), tmp.0.join("t3-6c328c1a"));
    mk_live_worktree(&main, &wt, "t3-6c328c1a");
    let (main_c, wt_c) = (canon_str(&main), canon_str(&wt));
    let manifest = make_manifest("m-t3", "t3_code");
    let (wp, mp) = (
        make_item(
            "m-t3",
            "p-wt",
            "project",
            Some(&wt_c),
            Some("t3-6c328c1a"),
            Some("t3-6c328c1a"),
        ),
        make_item(
            "m-t3",
            "p-main",
            "project",
            Some(&main_c),
            Some("horizonmc"),
            Some("e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1"),
        ),
    );
    let (mt, wt_t) = (
        make_item("m-t3", "t-main", "thread", Some(&main_c), None, None),
        make_item("m-t3", "t-wt", "thread", Some(&wt_c), None, None),
    );
    let stale = DetectedLocalRepo {
        canonical_path: wt_c.clone(),
        display_name: "t3-6c328c1a".to_owned(),
        modified_at_ms: Some(NOW_MS),
    };
    let all = vec![&wp, &mp, &mt, &wt_t];
    let out = discover(
        &[&manifest],
        |_| all.clone(),
        &[stale],
        std::slice::from_ref(&wt_c),
    );
    assert_eq!(out.len(), 1);
    let w = &out[0];
    assert_eq!(
        (
            w.canonical_path.as_str(),
            w.display_name.as_str(),
            w.thread_count
        ),
        (main_c.as_str(), "horizonmc", 2)
    );
    let ids = bound_ids(w);
    for exp in ["p-wt", "p-main", "t-main", "t-wt"] {
        assert!(ids.contains(&exp), "missing {exp} in {ids:?}");
    }
    let wt_only = vec![&wp, &wt_t];
    let out2 = discover(&[&manifest], |_| wt_only.clone(), &[], &[]);
    assert_eq!(out2.len(), 1);
    let w2 = &out2[0];
    assert_eq!(
        (
            w2.canonical_path.as_str(),
            w2.display_name.as_str(),
            w2.thread_count
        ),
        (main_c.as_str(), "horizonmc", 1)
    );
}

#[test]
fn deleted_ephemeral_worktrees_fold_when_matched_and_hide_when_unresolved() {
    let home = TempDir::new("eph-home");
    let repo = "eph-sample-repo";
    let main = home.0.join("projects").join(repo);
    fs::create_dir_all(main.join(".git")).unwrap();
    let main_c = canon_str(&main);
    let t3 = canon_str(&home.0.join(".t3/worktrees").join(repo).join("t3-deleted"));
    let cl = canon_str(&main.join(".claude/worktrees/agent-1"));
    let dw = canon_str(&main.join(".worktrees/feat-x"));
    let manifest = make_manifest("m-eph", "t3_code");
    let owned: Vec<_> = [
        ("t-eph-t3", t3.as_str()),
        ("t-eph-cl", cl.as_str()),
        ("t-eph-dw", dw.as_str()),
        (
            "t-ghost-t3",
            "/nowhere-akort/.t3/worktrees/ghost-repo-999/t3-abc",
        ),
        ("t-ghost-cl", "/nowhere-akort/.claude/worktrees/orphan"),
        ("t-ghost-dw", "/nowhere-akort/.worktrees/orphan"),
    ]
    .into_iter()
    .map(|(id, p)| make_item("m-eph", id, "thread", Some(p), None, None))
    .collect();
    let items: Vec<&v1::ImportItem> = owned.iter().collect();
    let out = discover(&[&manifest], |_| items.clone(), &[], &[]);
    assert_eq!(out.len(), 1);
    let w = &out[0];
    assert_eq!(
        (
            w.canonical_path.as_str(),
            w.display_name.as_str(),
            w.thread_count
        ),
        (main_c.as_str(), repo, 3)
    );
    assert_eq!(bound_ids(w), vec!["t-eph-cl", "t-eph-dw", "t-eph-t3"]);
}

#[test]
fn ephemeral_worktree_does_not_fold_into_other_sources_or_manifests() {
    let custom = "/non-standard/custom";
    let local = DetectedLocalRepo {
        canonical_path: custom.to_owned(),
        display_name: "custom".to_owned(),
        modified_at_ms: Some(NOW_MS),
    };
    let (m_t3, m_o) = (
        make_manifest("m-t3", "t3_code"),
        make_manifest("m-other", "claude_code"),
    );
    let eph = make_item(
        "m-t3",
        "t-eph",
        "thread",
        Some("/fake/.t3/worktrees/custom/t3-abc"),
        None,
        None,
    );
    let op = make_item(
        "m-other",
        "p-other",
        "project",
        Some(custom),
        Some("custom"),
        None,
    );
    let out = discover(
        &[&m_t3, &m_o],
        |id| if id == "m-t3" { vec![&eph] } else { vec![&op] },
        &[local],
        &[custom.to_owned()],
    );
    assert_eq!(
        (
            out.len(),
            out[0].canonical_path.as_str(),
            out[0].thread_count
        ),
        (1, custom, 0)
    );
    assert!(
        out[0]
            .manifest_bindings
            .iter()
            .all(|b| b.manifest_id != "m-t3")
    );
}

#[test]
fn bare_and_separate_git_dir_worktrees_skipped_while_submodule_kept() {
    let tmp = TempDir::new("layouts");
    let bare_git = tmp.0.join("bare.git");
    let bare_wt = tmp.0.join("bare-wt");
    mk_registered_wt(&bare_git, &bare_wt, "bare-wt", "../..");

    let sep_git = tmp.0.join("sep-git");
    let sep_main = tmp.0.join("sep-main");
    let sep_wt = tmp.0.join("sep-wt");
    fs::create_dir_all(&sep_git).unwrap();
    fs::create_dir_all(&sep_main).unwrap();
    fs::write(
        sep_main.join(".git"),
        format!("gitdir: {}\n", sep_git.display()),
    )
    .unwrap();
    mk_registered_wt(&sep_git, &sep_wt, "sep-wt", "../..");

    let host_wt_dir = tmp.0.join("host/worktrees");
    let sub = host_wt_dir.join("separated");
    let sub_git = tmp.0.join("host/.git/modules/separated");
    fs::create_dir_all(&sub_git).unwrap();
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join(".git"), format!("gitdir: {}\n", sub_git.display())).unwrap();

    let repos = detect_local_git_repos_in_roots(&[tmp.0.clone(), host_wt_dir]);
    let mut names: Vec<&str> = repos.iter().map(|r| r.display_name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["host", "sep-main", "separated"]);

    let (bare_wt_c, sep_wt_c, sub_c) = (canon_str(&bare_wt), canon_str(&sep_wt), canon_str(&sub));
    let manifest = make_manifest("m-lay", "t3_code");
    let items_owned = [
        make_item("m-lay", "t-bare", "thread", Some(&bare_wt_c), None, None),
        make_item("m-lay", "t-sep", "thread", Some(&sep_wt_c), None, None),
        make_item("m-lay", "t-sub", "thread", Some(&sub_c), None, None),
    ];
    let items: Vec<&v1::ImportItem> = items_owned.iter().collect();
    let out = discover(
        &[&manifest],
        |_| items.clone(),
        &[DetectedLocalRepo {
            canonical_path: bare_wt_c,
            display_name: "bare-wt".to_owned(),
            modified_at_ms: Some(NOW_MS),
        }],
        &[],
    );
    let paths: Vec<&str> = out.iter().map(|w| w.canonical_path.as_str()).collect();
    assert_eq!(paths, vec![sub_c.as_str()]);
}

#[gpui::test]
fn try_add_folder_path_selects_resolved_parent_of_live_linked_worktree(
    cx: &mut gpui::TestAppContext,
) {
    let tmp = TempDir::new("add-folder-wt");
    let main = tmp.0.join("horizonmc");
    let wt = tmp.0.join("t3-live");
    mk_live_worktree(&main, &wt, "t3-live");
    let (main_canon, wt_canon) = (canon_str(&main), canon_str(&wt));
    let session = akort_ui_session::test_support::test_session(cx, false);

    let added = session.update(cx, |s, cx| {
        super::workspace_data::try_add_folder_path(s, &wt_canon, cx)
    });
    assert!(added);
    cx.update(|cx| {
        let st = super::state::ui_state(cx);
        assert!(st.manual_folders.contains(&main_canon));
        assert!(!st.manual_folders.contains(&wt_canon));
        assert!(st.selected_paths.contains(&main_canon));
        assert!(!st.selected_paths.contains(&wt_canon));
        let out = discover(&[], |_| Vec::new(), &[], &st.manual_folders);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].canonical_path, main_canon);
    });
}

#[test]
fn t3_uuid_and_agent_slug_hash_project_keys_never_become_display_names() {
    let (h, o, c) = (
        "/fake/projects/horizonmc",
        "/fake/projects/other",
        "/fake/projects/codexrepo",
    );
    let u = "e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1";
    let (m_t3, m_cl, m_cx) = (
        make_manifest("m-t3", "t3_code"),
        make_manifest("m-cl", "claude_code"),
        make_manifest("m-cx", "codex"),
    );
    let t3_p = make_item(
        "m-t3",
        "p-t3",
        "project",
        Some(h),
        Some("horizonmc"),
        Some(u),
    );
    let t3_j = make_item("m-t3", "t-t3-join", "thread", Some(h), None, Some(u));
    let t3_s = make_item(
        "m-t3",
        "t-t3-solo",
        "thread",
        Some(o),
        None,
        Some("11111111-2222-3333-4444-555555555555"),
    );
    let cl_t = make_item(
        "m-cl",
        "t-cl",
        "thread",
        Some(h),
        None,
        Some("horizonmc-8604f0f7"),
    );
    let cx_t = make_item(
        "m-cx",
        "t-cx",
        "thread",
        Some(c),
        None,
        Some("codexrepo-deadbeef"),
    );
    let out = discover(
        &[&m_t3, &m_cl, &m_cx],
        |id| match id {
            "m-t3" => vec![&t3_p, &t3_j, &t3_s],
            "m-cl" => vec![&cl_t],
            "m-cx" => vec![&cx_t],
            _ => Vec::new(),
        },
        &[],
        &[],
    );
    let by: std::collections::HashMap<&str, _> =
        out.iter().map(|w| (w.canonical_path.as_str(), w)).collect();
    assert_eq!(
        (by[h].display_name.as_str(), by[h].thread_count),
        ("horizonmc", 2)
    );
    assert_eq!(
        (by[o].display_name.as_str(), by[c].display_name.as_str()),
        ("other", "codexrepo")
    );
}

#[test]
fn project_item_raw_or_empty_titles_fall_back_to_directory_basename() {
    let manifest = make_manifest("m-proj", "claude_code");
    let (h, u, k) = (
        "/fake/projects/horizonmc",
        "e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1",
        "horizonmc-8604f0f7",
    );
    let cases = [
        (None, Some(k), "horizonmc"),
        (Some("   "), Some(k), "horizonmc"),
        (Some(u), Some(u), "horizonmc"),
        (Some(k), Some(k), "horizonmc"),
        (Some("Horizon MC"), Some(k), "Horizon MC"),
    ];
    for (idx, (title, key, want)) in cases.into_iter().enumerate() {
        let proj = make_item(
            "m-proj",
            &format!("p-{idx}"),
            "project",
            Some(h),
            title,
            key,
        );
        let out = discover(&[&manifest], |_| vec![&proj], &[], &[]);
        assert_eq!(
            (out.len(), out[0].display_name.as_str()),
            (1, want),
            "case {idx}"
        );
    }
}

#[test]
fn deleted_t3_worktree_folds_to_manifest_archive_repo_over_disk_projects_repo() {
    let home = TempDir::new("p1-3");
    let disk_repo = home.0.join("projects/widget");
    let archive_repo = home.0.join("archive/widget");
    fs::create_dir_all(disk_repo.join(".git")).unwrap();
    fs::create_dir_all(archive_repo.join(".git")).unwrap();
    let disk_canon = canon_str(&disk_repo);
    let archive_canon = canon_str(&archive_repo);
    let deleted_wt = canon_str(&home.0.join(".t3/worktrees/widget/t3-abc"));

    let manifest = make_manifest("m-p1-3", "t3_code");
    let wt_thread = make_item("m-p1-3", "t-wt", "thread", Some(&deleted_wt), None, None);
    let archive_proj = make_item(
        "m-p1-3",
        "p-arch",
        "project",
        Some(&archive_canon),
        Some("widget"),
        None,
    );
    let items = vec![&wt_thread, &archive_proj];

    let out = discover(&[&manifest], |_| items.clone(), &[], &[]);
    assert_eq!(
        (
            out.len(),
            out[0].canonical_path.as_str(),
            out[0].thread_count
        ),
        (1, archive_canon.as_str(), 1)
    );
    assert_ne!(out[0].canonical_path, disk_canon);
    let ids = bound_ids(&out[0]);
    assert!(
        ids.contains(&"t-wt") && ids.contains(&"p-arch"),
        "got {ids:?}"
    );
}

#[cfg(unix)]
#[test]
fn manifest_item_with_symlinked_dot_git_is_skipped() {
    let tmp = TempDir::new("symlink-git");
    let (target_git, unsafe_repo) = (tmp.0.join("real-git"), tmp.0.join("unsafe-repo"));
    fs::create_dir_all(&target_git).unwrap();
    fs::create_dir_all(&unsafe_repo).unwrap();
    std::os::unix::fs::symlink(&target_git, unsafe_repo.join(".git")).unwrap();
    let unsafe_c = canon_str(&unsafe_repo);
    let manifest = make_manifest("m-sym", "t3_code");
    let p = make_item(
        "m-sym",
        "p-unsafe",
        "project",
        Some(&unsafe_c),
        Some("unsafe-repo"),
        None,
    );
    let local = DetectedLocalRepo {
        canonical_path: unsafe_c,
        display_name: "unsafe-repo".to_owned(),
        modified_at_ms: Some(NOW_MS),
    };
    let out = discover(&[&manifest], |_| vec![&p], &[local], &[]);
    assert!(
        out.is_empty(),
        "expected symlinked .git workspace to be skipped, got {out:?}"
    );
}

#[test]
fn dir_and_repo_manifests_inside_live_worktree_subdir_resolve_to_main_repo() {
    let tmp = TempDir::new("dir-wt-subdir");
    let main = tmp.0.join("horizonmc");
    let wt = tmp.0.join("t3-live");
    let subdir = wt.join("subdir");
    mk_live_worktree(&main, &wt, "t3-live");
    fs::create_dir_all(&subdir).unwrap();
    let main_canon = canon_str(&main);
    let subdir_canon = canon_str(&subdir);

    for (idx, kind) in ["dir", "repo"].into_iter().enumerate() {
        for (case, ws_root, title) in [
            ("admitted", Some(main_canon.as_str()), Some("horizonmc")),
            ("cached", Some(subdir_canon.as_str()), Some("subdir")),
        ] {
            let mut manifest = make_manifest(&format!("m-{kind}-{case}-{idx}"), kind);
            manifest.source_ref.as_mut().unwrap().id = subdir_canon.clone();
            let item = make_item(
                &format!("m-{kind}-{case}-{idx}"),
                &format!("p-{kind}-{case}"),
                "project",
                ws_root,
                title,
                None,
            );
            let out = discover(&[&manifest], |_| vec![&item], &[], &[]);
            assert_eq!(out.len(), 1, "{kind}/{case}");
            assert_eq!(out[0].canonical_path, main_canon, "{kind}/{case}");
            assert_eq!(out[0].display_name, "horizonmc", "{kind}/{case}");
        }
    }
}

#[gpui::test]
fn a_dir_or_repo_row_without_a_root_is_refused_and_reported(cx: &mut gpui::TestAppContext) {
    let tmp = TempDir::new("rootless-direct");
    let folder = canon_str(&tmp.0);
    for (kind, root) in [("dir", None), ("repo", None), ("repo", Some(" "))] {
        let id = format!("m-rootless-{kind}");
        let mut manifest = make_manifest(&id, kind);
        manifest.source_ref.as_mut().unwrap().id = folder.clone();
        let item = make_item(&id, "p-rootless", "project", root, Some("app"), None);
        let out = discover(&[&manifest], |_| vec![&item], &[], &[]);
        assert!(out.is_empty(), "{kind}: {out:?}");

        let session = akort_ui_session::test_support::test_session(cx, false);
        let failed = |cx: &mut gpui::TestAppContext| {
            session.update(cx, |s, cx| {
                let summary = super::workspace_data::workspace_picker_summary(s, cx);
                summary.discovery.failed_labels()
            })
        };
        assert!(failed(cx).is_empty());
        let mut rooted = item.clone();
        rooted.workspace_root = Some(folder.clone());
        for (row, labels) in [(item, vec!["Saved imports"]), (rooted, Vec::new())] {
            session.update(cx, |s, _| {
                let snapshot = std::sync::Arc::make_mut(&mut s.snapshot);
                snapshot.apply_import_manifest(manifest.clone()).unwrap();
                snapshot.apply_import_item(row).unwrap();
            });
            assert_eq!(failed(cx), labels, "{kind}");
        }
    }
}

fn unresolved_manual_paths(tmp: &Path) -> Vec<String> {
    let eph = tmp.join(".t3/worktrees/no-such-repo/t3-abc");
    let bare_git = tmp.join("bare.git");
    let bare_wt = tmp.join("bare-wt");
    mk_registered_wt(&bare_git, &bare_wt, "bare-wt", "../..");
    let mut paths = vec![canon_str(&eph), canon_str(&bare_wt)];
    #[cfg(unix)]
    {
        let target_git = tmp.join("real-git");
        let sym_repo = tmp.join("sym-repo");
        fs::create_dir_all(&target_git).unwrap();
        fs::create_dir_all(&sym_repo).unwrap();
        std::os::unix::fs::symlink(&target_git, sym_repo.join(".git")).unwrap();
        paths.push(canon_str(&sym_repo));
    }
    paths
}

#[gpui::test]
fn try_add_folder_path_rejects_unresolved_ephemeral_parentless_and_symlink_error(
    cx: &mut gpui::TestAppContext,
) {
    let tmp = TempDir::new("reject-manual");
    let session = akort_ui_session::test_support::test_session(cx, false);
    for path in unresolved_manual_paths(&tmp.0) {
        let res = session.update(cx, |s, cx| {
            (
                super::workspace_data::try_add_folder_path(s, &path, cx),
                s.last_error.is_some(),
            )
        });
        assert_eq!(res, (false, true), "expected rejection + error for {path}");
        cx.update(|cx| {
            let st = super::state::ui_state(cx);
            assert!(
                !st.manual_folders.contains(&path) && !st.selected_paths.contains(&path),
                "kept {path}"
            );
        });
    }
}

#[test]
fn discover_workspaces_hides_unresolved_manual_folders() {
    let tmp = TempDir::new("hide-manual");
    let out = discover(&[], |_| Vec::new(), &[], &unresolved_manual_paths(&tmp.0));
    assert!(out.is_empty(), "expected no cards, got {out:?}");
}

#[test]
fn history_detail_label_hides_raw_uuid_and_slug_hash_project_identifiers() {
    use super::items::ImportItemGroup::{Projects as P, Threads as T};
    let (u, k, ws) = (
        "e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1",
        "horizonmc-8604f0f7",
        Some("/projects/horizonmc"),
    );
    let (usp, ksp) = (format!("project:{u}"), format!("project:{k}"));
    for (g, sp, w, t, pk, want) in [
        (P, usp.as_str(), ws, Some(u), Some(u), "horizonmc"),
        (P, usp.as_str(), None, None, Some(u), "Untitled project"),
        (P, ksp.as_str(), ws, Some(k), Some(k), "horizonmc"),
        (
            P,
            ksp.as_str(),
            ws,
            Some("Horizon MC"),
            Some(k),
            "Horizon MC",
        ),
        (T, "thread:abc", None, None, None, "thread:abc"),
    ] {
        let item = v1::ImportItem {
            source_path: sp.to_owned(),
            ..make_item("m-h", "i-1", "project", w, t, pk)
        };
        assert_eq!(
            super::workspace_data::display_item_label(&item, g),
            want,
            "{sp}"
        );
    }
}
