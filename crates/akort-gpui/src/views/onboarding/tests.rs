use std::path::{Path, PathBuf};

use akort_client::StoreSnapshot;

use super::catalog::build_shadow_catalog;
use super::catalog_ops::validate_selected_accounts;
use super::catalog_probe::probe_local_providers_with_env;
use super::chrome::ONBOARDING_STEPS;
use super::projects_cache::workspace_kind_short_label;
use super::*;
use crate::layout::{LayoutMode, LayoutRects, Rect};
use akort_client::v1;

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
fn probe_local_providers_requires_usable_auth_files_and_honors_ollama_and_existing() {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let root =
        std::env::temp_dir().join(format!("akort-onboarding-probe-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(root.join(".claude")).expect("create .claude");
    std::fs::create_dir_all(root.join(".codex")).expect("create .codex");
    std::fs::create_dir_all(root.join(".cursor")).expect("create .cursor");
    let _guard = TempDirGuard(root.clone());

    let snapshot = StoreSnapshot::default();
    let mut uid = 1;
    let empty_dirs = probe_local_providers_with_env(Some(&root), None, &snapshot, &mut uid);
    assert_eq!(empty_dirs.len(), 14);
    let claude = empty_dirs.iter().find(|p| p.id == "claude").unwrap();
    assert!(!claude.detected && !claude.checked);
    assert!(claude.import_source_path.is_none());
    let codex = empty_dirs.iter().find(|p| p.id == "codex").unwrap();
    assert!(!codex.detected && !codex.checked);
    let cursor = empty_dirs.iter().find(|p| p.id == "cursor").unwrap();
    assert!(cursor.detected && !cursor.checked && !cursor.is_supported());

    // Empty, dummy, whitespace-only, or symlinked JSON auth files must be rejected.
    for bad in [
        &b"{}"[..],
        br#"{"hello":"world"}"#,
        br#"{"claudeAiOauth":{}}"#,
        br#"{"claudeAiOauth":{"accessToken":"   "}}"#,
    ] {
        std::fs::write(root.join(".claude/.credentials.json"), bad).unwrap();
        let res = probe_local_providers_with_env(Some(&root), None, &snapshot, &mut uid);
        assert!(!res.iter().find(|p| p.id == "claude").unwrap().detected);
    }
    for bad in [
        &b"{}"[..],
        br#"{"hello":"world"}"#,
        br#"{"tokens":{"access_token":"   "}}"#,
        br#"{"tokens":{"id_token":"only-id"}}"#,
        br#"{"tokens":{"id_token":"id-1","access_token":"at-1"}}"#,
        br#"{"tokens":{"id_token":"id-1","access_token":"at-1","refresh_token":"rt-1","access_token":""}}"#,
    ] {
        std::fs::write(root.join(".codex/auth.json"), bad).unwrap();
        let res = probe_local_providers_with_env(Some(&root), None, &snapshot, &mut uid);
        assert!(!res.iter().find(|p| p.id == "codex").unwrap().detected);
    }
    #[cfg(unix)]
    {
        let target = root.join("real-creds.json");
        std::fs::write(
            &target,
            br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-test"}}"#,
        )
        .unwrap();
        let _ = std::fs::remove_file(root.join(".claude/.credentials.json"));
        std::os::unix::fs::symlink(&target, root.join(".claude/.credentials.json")).unwrap();
        let res = probe_local_providers_with_env(Some(&root), None, &snapshot, &mut uid);
        assert!(!res.iter().find(|p| p.id == "claude").unwrap().detected);
        let _ = std::fs::remove_file(root.join(".claude/.credentials.json"));
    }

    // Real provider-specific auth files are detected; opencode never carries import_source_path.
    std::fs::write(
        root.join(".claude/.credentials.json"),
        br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-test"}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join(".codex/auth.json"),
        br#"{"tokens":{"id_token":"id-test","access_token":"eyJ-test","refresh_token":"rt-test"}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".config/opencode")).unwrap();
    std::fs::write(root.join(".config/opencode/auth.json"), br#"{"key":"ok"}"#).unwrap();

    let mut snap_with_existing = StoreSnapshot::default();
    std::sync::Arc::make_mut(&mut snap_with_existing.account_sources).insert(
        "claude-existing_work".to_owned(),
        v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".to_owned(),
                id: "claude-existing_work".to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            }),
            harness_key: "claude".to_owned(),
            label: "existing_work".to_owned(),
            home_path: Some("/tmp/accounts/claude/existing_work".to_owned()),
            ..Default::default()
        },
    );

    let probed = probe_local_providers_with_env(
        Some(&root),
        Some("10.0.0.5:11434"),
        &snap_with_existing,
        &mut uid,
    );
    let claude = probed.iter().find(|p| p.id == "claude").unwrap();
    assert!(claude.detected && claude.checked);
    assert!(claude.import_source_path.is_some());
    assert_eq!(claude.subs.len(), 2);
    let existing = claude
        .subs
        .iter()
        .find(|s| s.slug == "existing_work")
        .unwrap();
    assert_eq!(
        existing.existing_account_id.as_deref(),
        Some("claude-existing_work")
    );
    assert_eq!(
        existing.home_path.as_deref(),
        Some("/tmp/accounts/claude/existing_work")
    );

    let opencode = probed.iter().find(|p| p.id == "opencode").unwrap();
    assert!(opencode.detected && opencode.checked);
    assert!(opencode.import_source_path.is_none());
    assert!(!opencode.subs[0].import_from_detected);
    assert_eq!(
        opencode.subs[0].origin_tag,
        "Isolated home · CLI login required"
    );

    let ollama = probed.iter().find(|p| p.id == "local_v1").unwrap();
    assert!(ollama.detected && ollama.checked);
    assert_eq!(ollama.base_url.as_deref(), Some("http://10.0.0.5:11434/v1"));
    assert_eq!(ollama.endpoint_label.as_deref(), Some("10.0.0.5:11434"));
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

#[test]
fn probe_preserves_distinct_legacy_account_ids_normalizing_to_same_slug() {
    let mut snapshot = StoreSnapshot::default();
    let sources = std::sync::Arc::make_mut(&mut snapshot.account_sources);
    for (id, label, priority) in [
        ("claude-Personal", "Personal", 1),
        ("claude_personal", "personal", 2),
    ] {
        sources.insert(
            id.to_owned(),
            v1::AccountSource {
                r#ref: Some(v1::Ref {
                    kind: "account_sources".to_owned(),
                    id: id.to_owned(),
                    revision: 1,
                    environment_id: "env-local".to_owned(),
                }),
                harness_key: "claude".to_owned(),
                label: label.to_owned(),
                priority,
                ..Default::default()
            },
        );
    }
    let mut uid = 1;
    let probed = probe_local_providers_with_env(None, None, &snapshot, &mut uid);
    let claude = probed.iter().find(|p| p.id == "claude").unwrap();
    assert_eq!(claude.subs.len(), 2);
    let ids: Vec<_> = claude
        .subs
        .iter()
        .filter_map(|s| s.existing_account_id.as_deref())
        .collect();
    assert_eq!(ids, vec!["claude-Personal", "claude_personal"]);
    assert_eq!(validate_selected_accounts(&probed).expect("valid"), 2);
}

#[test]
fn probe_detects_antigravity_in_t3_and_gemini_paths_and_rejects_dummy_or_symlink() {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let root = std::env::temp_dir().join(format!(
        "akort-onboarding-antigravity-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let _guard = TempDirGuard(root.clone());

    let snapshot = StoreSnapshot::default();
    let mut uid = 1;
    let detected = |home: &Path, uid: &mut u64| {
        let probed = probe_local_providers_with_env(Some(home), None, &snapshot, uid);
        let ag = probed.into_iter().find(|p| p.id == "antigravity").unwrap();
        assert!(ag.import_source_path.is_none());
        ag.detected
    };

    // Empty .gemini/antigravity-cli and tokenless T3 profile must not trigger detection.
    std::fs::create_dir_all(root.join(".gemini/antigravity-cli")).unwrap();
    let empty_profile = root.join(".t3/userdata/providers/antigravity/1111empty/antigravity-acp");
    std::fs::create_dir_all(&empty_profile).unwrap();
    assert!(!detected(&root, &mut uid));

    // Invalid/empty JSON in acp_token.json and antigravity-oauth-token must be rejected.
    let active_profile = root.join(".t3/userdata/providers/antigravity/2222active/antigravity-acp");
    std::fs::create_dir_all(&active_profile).unwrap();
    for (file, body) in [
        ("acp_token.json", &b"{}"[..]),
        ("acp_token.json", br#"{"refresh_token":"   "}"#),
        ("antigravity-oauth-token", br#"{"token":{}}"#),
        (
            "antigravity-oauth-token",
            br#"{"token":{"access_token":"  "}}"#,
        ),
    ] {
        std::fs::write(active_profile.join(file), body).unwrap();
        assert!(!detected(&root, &mut uid), "{file} should be rejected");
        let _ = std::fs::remove_file(active_profile.join(file));
    }

    // Valid T3 antigravity-oauth-token is detected even with an empty sibling profile.
    std::fs::write(
        active_profile.join("antigravity-oauth-token"),
        br#"{"auth_method":"oauth","token":{"access_token":"ya29.test","refresh_token":"1//test"}}"#,
    )
    .unwrap();
    let probed = probe_local_providers_with_env(Some(&root), None, &snapshot, &mut uid);
    let ag = probed.iter().find(|p| p.id == "antigravity").unwrap();
    assert!(ag.detected && ag.checked);
    assert!(ag.import_source_path.is_none());
    assert_eq!(ag.subs[0].origin_tag, "Isolated home · CLI login required");
    let _ = std::fs::remove_file(active_profile.join("antigravity-oauth-token"));

    // Valid T3 acp_token.json is detected.
    std::fs::write(
        active_profile.join("acp_token.json"),
        br#"{"client_id":"cid","refresh_token":"1//test-refresh"}"#,
    )
    .unwrap();
    assert!(detected(&root, &mut uid));
    let _ = std::fs::remove_dir_all(root.join(".t3"));
    assert!(!detected(&root, &mut uid));

    // Standalone ~/.gemini/antigravity-cli/acp_token.json is detected.
    std::fs::write(
        root.join(".gemini/antigravity-cli/acp_token.json"),
        br#"{"refresh_token":"1//standalone"}"#,
    )
    .unwrap();
    assert!(detected(&root, &mut uid));
    let _ = std::fs::remove_file(root.join(".gemini/antigravity-cli/acp_token.json"));

    #[cfg(unix)]
    {
        // Symlinked T3 profile dir or auth file must be refused.
        let outside = root.join("outside-ag");
        std::fs::create_dir_all(outside.join("antigravity-acp")).unwrap();
        std::fs::write(
            outside.join("antigravity-acp/acp_token.json"),
            br#"{"refresh_token":"1//outside"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".t3/userdata/providers/antigravity")).unwrap();
        std::os::unix::fs::symlink(
            &outside,
            root.join(".t3/userdata/providers/antigravity/linked"),
        )
        .unwrap();
        assert!(!detected(&root, &mut uid));
    }
}
