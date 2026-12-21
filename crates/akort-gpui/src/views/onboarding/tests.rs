use std::path::PathBuf;

use akort_client::StoreSnapshot;

use super::catalog::build_shadow_catalog;
use super::catalog_ops::validate_selected_accounts;
use super::chrome::ONBOARDING_STEPS;
use super::projects_cache::workspace_kind_short_label;
use super::*;
use crate::layout::{LayoutMode, LayoutRects, Rect};

fn test_layout(w: f32, h: f32, rail_w: Option<f32>) -> LayoutRects {
    LayoutRects {
        mode: LayoutMode::Laptop,
        window: Rect::new(0.0, 0.0, w, h),
        chrome: Rect::new(0.0, 0.0, w, 40.0),
        rail: rail_w.map(|rw| Rect::new(0.0, 40.0, rw, h - 74.0)),
        folded: false,
        coordinator: Rect::default(),
        jump_strip: Rect::default(),
        reading_column: Rect::default(),
        composer: Rect::default(),
        panel: Rect::default(),
        panel_toolbar: Rect::default(),
        panel_body: Rect::default(),
        status: Rect::new(0.0, h - 34.0, w, 34.0),
        splitter: None,
        splitter_grip: None,
        management_list: None,
        management_detail: None,
        type_bump: 0.0,
        composer_radius: 10.0,
    }
}

#[test]
fn onboarding_steps_copy_is_clean_and_jargon_free() {
    assert_eq!(ONBOARDING_STEPS.len(), 4);
    assert_eq!(ONBOARDING_STEPS[0].label, "Providers");
    assert_eq!(ONBOARDING_STEPS[1].label, "Workspaces");
    assert_eq!(ONBOARDING_STEPS[2].label, "Workflow");
    assert_eq!(ONBOARDING_STEPS[3].label, "Start");

    let banned = [
        "demo seed",
        "fresh state",
        "stage track",
        "guided",
        "dense",
        "launch 4",
        "mission",
        "shift+enter",
        "snooze",
        "settled",
        "schedules",
        "unsettle",
        "barrier armed",
        "hand-up",
        "origin wal",
    ];
    let joined = all_onboarding_user_facing_copy()
        .join(" ")
        .to_ascii_lowercase();
    for term in banned {
        assert!(!joined.contains(term), "banned term `{term}` found in copy");
    }
}

#[test]
fn onboarding_stage_geometry_centers_wide_and_fits_laptop_and_portrait() {
    let wide = onboarding_stage_geometry(&test_layout(2560.0, 1440.0, Some(270.0)));
    assert_eq!(wide.container_w, 780.0);
    assert!(!wide.compact);
    assert!(wide.top_pad >= 32.0 && wide.top_pad <= 180.0);

    let laptop = onboarding_stage_geometry(&test_layout(1440.0, 900.0, Some(236.0)));
    assert_eq!(laptop.container_w, 780.0);
    assert!(!laptop.compact);
    assert!(laptop.top_pad >= 18.0 && laptop.top_pad <= 44.0);

    let compact_laptop = onboarding_stage_geometry(&test_layout(1280.0, 800.0, Some(236.0)));
    assert_eq!(compact_laptop.container_w, 780.0);
    assert!(compact_laptop.compact);
    assert!(compact_laptop.top_pad >= 12.0 && compact_laptop.top_pad <= 20.0);

    let portrait = onboarding_stage_geometry(&test_layout(640.0, 720.0, None));
    assert_eq!(portrait.container_w, 584.0);
    assert!(portrait.compact);
    assert!(portrait.top_pad >= 12.0 && portrait.top_pad <= 20.0);
}

#[test]
fn workspace_kind_labels_are_human_readable() {
    assert_eq!(workspace_kind_label("local_repo"), "Local repository");
    assert_eq!(workspace_kind_label("workspace"), "Workspace folder");
    assert_eq!(
        workspace_kind_label(RESERVED_WORKSPACE_KIND),
        "Imported repository"
    );
    assert_eq!(workspace_kind_label("other"), "Workspace");
    assert_eq!(workspace_kind_short_label("local_repo"), "Local repo");
    assert_eq!(workspace_kind_short_label("workspace"), "Workspace");
    assert_eq!(
        workspace_kind_short_label(RESERVED_WORKSPACE_KIND),
        "Imported"
    );
}

#[test]
fn discover_local_git_repos_and_import_sources_are_bounded_and_read_only() {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let unique = format!(
        "akort-onboarding-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let root = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&root).expect("create temp root");
    let _guard = TempDirGuard(root.clone());

    let projects_dir = root.join("projects");
    std::fs::create_dir_all(&projects_dir).expect("create projects dir");
    for name in ["zeta", "alpha", "beta", "gamma", "delta", ".hidden-repo"] {
        std::fs::create_dir_all(projects_dir.join(name).join(".git")).expect("create .git");
    }
    std::fs::create_dir_all(projects_dir.join("not-a-repo")).expect("create non-repo dir");

    let repos = discover_local_git_repos_in(std::slice::from_ref(&projects_dir), Some(&root), 4);
    assert_eq!(repos.len(), 4);
    let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta", "delta", "gamma"]);
    assert_eq!(repos[0].display_path, "~/projects/alpha");

    #[cfg(unix)]
    {
        let linked_dir = root.join("projects-link");
        std::os::unix::fs::symlink(&projects_dir, &linked_dir).expect("create symlink");
        let deduped =
            discover_local_git_repos_in(&[projects_dir.clone(), linked_dir], Some(&root), 4);
        assert_eq!(deduped.len(), 4);
        assert_eq!(
            deduped.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "beta", "delta", "gamma"]
        );
        assert!(
            deduped
                .iter()
                .all(|r| r.display_path.starts_with("~/projects/")),
            "first-seen ~/projects paths should win over symlinked duplicates: {deduped:?}"
        );
    }

    std::fs::create_dir_all(root.join(".t3/userdata")).expect("create .t3/userdata");
    std::fs::write(root.join(".t3/userdata/statev2.sqlite"), b"").expect("create statev2 marker");
    std::fs::create_dir_all(root.join(".claude")).expect("create .claude");
    std::fs::create_dir_all(root.join(".codex")).expect("create .codex");
    let sources = discover_local_import_sources_in(&root);
    assert_eq!(sources.len(), 3);
    assert_eq!(sources[0].label, "T3 Code");
    assert_eq!(sources[1].label, "Claude Code");
    assert_eq!(sources[2].label, "Codex CLI");
}

#[test]
fn probe_local_providers_is_read_only_and_never_fakes_detections() {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let root =
        std::env::temp_dir().join(format!("akort-onboarding-probe-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(root.join(".claude")).expect("create .claude");
    std::fs::create_dir_all(root.join(".cursor")).expect("create .cursor");
    let _guard = TempDirGuard(root.clone());

    let snapshot = StoreSnapshot::default();
    let mut uid = 1;
    let probed = probe_local_providers_in(Some(&root), &snapshot, &mut uid);
    assert_eq!(probed.len(), 14);
    let claude = probed.iter().find(|p| p.id == "claude").expect("claude");
    assert!(claude.detected && claude.checked);
    assert_eq!(claude.subs.len(), 1);
    assert_eq!(claude.subs[0].slug, "personal");
    let codex = probed.iter().find(|p| p.id == "codex").expect("codex");
    assert!(!codex.detected && !codex.checked);
    let cursor = probed.iter().find(|p| p.id == "cursor").expect("cursor");
    assert!(cursor.detected && !cursor.checked);
}

#[test]
fn shadow_catalog_matches_design_fixture_and_validation_rejects_bad_slugs() {
    let mut uid = 1;
    let mut catalog = build_shadow_catalog(&mut uid);
    assert_eq!(catalog.len(), 14);
    assert_eq!(catalog.iter().filter(|p| p.detected).count(), 6);
    assert_eq!(catalog.iter().filter(|p| !p.detected).count(), 8);
    assert_eq!(validate_selected_accounts(&catalog).expect("valid"), 6);

    catalog[0].subs[1].slug = "../etc".to_owned();
    assert!(validate_selected_accounts(&catalog).is_err());
    catalog[0].subs[1].slug = "personal".to_owned();
    assert!(validate_selected_accounts(&catalog).is_err());
}
