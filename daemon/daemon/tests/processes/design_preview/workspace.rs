use std::path::Path;

use akort_daemon_runtime::fixture::ids;

use super::support::*;

const HOME: &str = "screens/home.akd";

#[tokio::test]
async fn an_inline_design_renders_with_its_title_and_check_result() {
    let env = Env::new("preview-inline");
    let mut request = inline(board("#3b82f6"));
    request.title = "Hero Card".to_owned();
    let titled = env.picture(request).await;
    assert_eq!(titled.title, "Hero Card");
    assert_eq!((titled.width, titled.height), (64, 48));
    assert!(titled.check_passed && !titled.cache_hit);
    assert_eq!((titled.error_count, titled.warning_count), (0, 0));
    env.fetch_png(&titled).await;
    let bundle = env.fetch_bundle(&titled).await;
    assert_eq!(bundle.entry, "inline.akd");
    assert_eq!(bundle_paths(&bundle), ["inline.akd"]);

    let source = "artboard \"Home\" id=\"home\" w=64 h=48 layout=none fill=#ffffff {\n  \
                  frame \"Empty\" id=\"home.empty\" x=4 y=4 w=10 h=10\n}\n";
    let warned = env.picture(inline(source)).await;
    assert_eq!(warned.title, "Inline Design");
    assert!(warned.check_passed);
    assert_eq!((warned.error_count, warned.warning_count), (0, 1));
    let found = warned.diagnostics.iter().any(|item| {
        (
            item.rule.as_str(),
            item.severity.as_str(),
            item.node_id.as_str(),
        ) == ("no-empty-frames", "warning", "home.empty")
    });
    assert!(found, "{:?}", warned.diagnostics);
}

#[tokio::test]
async fn node_and_scale_choose_the_picture_and_its_cache_entry() {
    let env = Env::new("preview-options");
    for (node, scale, size) in [
        ("", 0.0, (64, 48)),
        ("home.card", 0.0, (20, 20)),
        ("", 2.0, (128, 96)),
        // Clamped to a scale of 2.
        ("home", 100.0, (128, 96)),
    ] {
        let mut request = inline(board("#3b82f6"));
        request.node_id = node.to_owned();
        request.scale = scale;
        let first = env.picture(request.clone()).await;
        assert_eq!((first.width, first.height), size, "{node:?} at {scale}");
        assert!(!first.cache_hit, "{node:?} at {scale}");
        assert!(env.picture(request).await.cache_hit, "{node:?} at {scale}");
    }
}

#[tokio::test]
async fn a_second_preview_of_the_same_files_comes_from_the_cache() {
    let env = Env::new("preview-cache");
    let workspace = Workspace::new("preview-cache-ws");
    workspace.write("screens/home.akdesign", board("#3b82f6"));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;

    let titled = |title: &str| {
        let mut request = at_path(ids::PROJECT_ATLAS, "screens/home.akdesign");
        request.title = title.to_owned();
        request
    };
    let first = env.picture(titled("Custom A")).await;
    let second = env.picture(titled("")).await;
    let third = env.picture(titled("Custom B")).await;
    assert!(!first.cache_hit && second.cache_hit && third.cache_hit);
    assert_eq!(
        [&first.title, &second.title, &third.title],
        ["Custom A", "home", "Custom B"]
    );

    let mut expected = first.clone();
    expected.cache_hit = true;
    expected.title = second.title.clone();
    assert_eq!(second, expected);
    env.fetch_png(&second).await;
    env.fetch_bundle(&second).await;
}

#[tokio::test]
async fn a_fig_and_its_akd_source_render_the_same_picture() {
    let env = Env::new("preview-fig");
    let workspace = Workspace::new("preview-fig-ws");
    workspace.write("import/board.fig", BOARD_FIG);
    workspace.write("screens/board.akd", board("#3b82f6"));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;

    let fig = env
        .picture(at_path(ids::PROJECT_ATLAS, "import/board.fig"))
        .await;
    let akd = env
        .picture(at_path(ids::PROJECT_ATLAS, "screens/board.akd"))
        .await;
    for response in [&fig, &akd] {
        assert_eq!(response.title, "board");
        assert_eq!((response.width, response.height), (64, 48));
        assert!(response.check_passed, "{response:?}");
    }
    assert_eq!(env.fetch_png(&fig).await, env.fetch_png(&akd).await);

    let bundle = env.fetch_bundle(&fig).await;
    assert_eq!(bundle.entry, "board.fig");
    assert_eq!(bundle_paths(&bundle), ["board.fig"]);
    assert!(bundle.files[0].data == BOARD_FIG, "the .fig was changed");
}

#[tokio::test]
async fn only_a_change_to_a_used_file_makes_a_new_preview() {
    let env = Env::new("preview-change");
    let workspace = Workspace::new("preview-change-ws");
    let (red, blue) = (asset_path(RED_PNG), asset_path(BLUE_PNG));
    let design = |image: &str| {
        let themed = image_board(image).replace("fill=#ffffff", "fill=$tok.bg");
        format!("use \"tokens/theme.akd\" as tok\n{themed}")
    };
    workspace.write("akdesign.toml", "name = \"demo\"\n");
    workspace.write("tokens/theme.akd", THEME);
    workspace.write(&red, RED_PNG);
    workspace.write(HOME, design(&red));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;

    let request = || at_path(ids::PROJECT_ATLAS, HOME);
    let first = env.picture(request()).await;
    assert!(!first.cache_hit && first.check_passed, "{first:?}");
    let mut used = vec!["akdesign.toml", &red, HOME, "tokens/theme.akd"];
    used.sort_unstable();
    assert_eq!(bundle_paths(&env.fetch_bundle(&first).await), used);

    workspace.write(&blue, BLUE_PNG);
    workspace.write("assets/notes.txt", "unused");
    workspace.write("fonts/inter.woff2", "unused");
    workspace.write("screens/other.akd", "not a design");
    let unchanged = env.picture(request()).await;
    assert!(unchanged.cache_hit);
    assert_eq!(unchanged.content_sha256, first.content_sha256);

    workspace.write("tokens/theme.akd", THEME.replace("#ffffff", "#111111"));
    let darker = env.picture(request()).await;
    assert!(!darker.cache_hit);
    assert_ne!(darker.content_sha256, first.content_sha256);
    assert_ne!(darker.png_sha256, first.png_sha256);

    workspace.write(HOME, design(&blue));
    let other_image = env.picture(request()).await;
    assert!(!other_image.cache_hit);
    assert_ne!(other_image.png_sha256, darker.png_sha256);

    workspace.write(&blue, RED_PNG);
    let mismatched = env.preview(request()).await.expect("preview");
    assert_no_picture(&mismatched);
    let reason = &mismatched.unavailable_reason;
    assert!(reason.contains("SHA-256 mismatch"), "{reason}");

    workspace.write(&blue, BLUE_PNG);
    let restored = env.picture(request()).await;
    assert!(restored.cache_hit);
    assert_eq!(restored.png_artifact_id, other_image.png_artifact_id);
}

#[tokio::test]
async fn equal_files_in_two_projects_share_the_picture_until_one_changes() {
    let env = Env::new("preview-projects");
    let workspaces = [ids::PROJECT_ATLAS, ids::PROJECT_BEACON].map(|project| {
        let workspace = Workspace::new("preview-projects-ws");
        workspace.write(HOME, themed_board());
        workspace.write("tokens/theme.akd", THEME);
        (project, workspace)
    });
    for (project, workspace) in &workspaces {
        env.bind(project, workspace.root()).await;
    }

    let atlas = env.picture(at_path(ids::PROJECT_ATLAS, HOME)).await;
    let beacon = env.picture(at_path(ids::PROJECT_BEACON, HOME)).await;
    assert!(!atlas.cache_hit && beacon.cache_hit);
    assert_eq!(atlas.content_sha256, beacon.content_sha256);
    assert_ne!(atlas.png_artifact_id, beacon.png_artifact_id);
    assert_ne!(atlas.bundle_artifact_id, beacon.bundle_artifact_id);

    let darker = THEME.replace("#ffffff", "#111111");
    workspaces[0].1.write("tokens/theme.akd", darker);
    let changed = env.picture(at_path(ids::PROJECT_ATLAS, HOME)).await;
    let kept = env.picture(at_path(ids::PROJECT_BEACON, HOME)).await;
    assert!(!changed.cache_hit && kept.cache_hit);
    assert_ne!(changed.content_sha256, kept.content_sha256);
}

#[tokio::test]
async fn a_source_with_two_spellings_is_refused() {
    let env = Env::new("preview-twin");
    let workspace = Workspace::new("preview-twin-ws");
    workspace.write("screens/home.akd", board("#3b82f6"));
    workspace.write("screens/home.akdesign", board("#ef4444"));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;
    let refused = env.preview(at_path(ids::PROJECT_ATLAS, HOME)).await;
    assert_not_captured(&refused.expect("preview"), "name the same source");
}

#[tokio::test]
async fn previews_leave_the_workspace_byte_identical() {
    let env = Env::new("preview-readonly");
    let workspace = Workspace::new("preview-readonly-ws");
    let red = asset_path(RED_PNG);
    workspace.write("akdesign.toml", "name = \"demo\"\n");
    workspace.write("tokens/theme.akd", THEME);
    workspace.write(&red, RED_PNG);
    workspace.write(HOME, themed_board());
    workspace.write("screens/logo.akd", image_board(&red));
    workspace.write("screens/broken.akd", "artboard \"Home\" {\n");
    workspace.write("board.fig", BOARD_FIG);
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;

    let before = snapshot(workspace.root());
    for path in [HOME, "screens/logo.akd", "board.fig", HOME] {
        env.picture(at_path(ids::PROJECT_ATLAS, path)).await;
    }
    let broken = env.preview(at_path(ids::PROJECT_ATLAS, "screens/broken.akd"));
    assert_no_picture(&broken.await.expect("preview"));
    assert!(
        before == snapshot(workspace.root()),
        "the workspace changed"
    );
    assert!(!workspace.root().join(".akort").exists());
}

#[tokio::test]
async fn a_screen_of_this_repository_renders_from_the_repository_root() {
    let env = Env::new("preview-repo");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root.canonicalize().expect("repository root");
    env.bind(ids::PROJECT_ATLAS, &root).await;

    let had_cache = root.join(".akort").exists();
    let screens = snapshot(&root.join("design/screens"));
    let plan = env
        .picture(at_path(ids::PROJECT_ATLAS, "design/screens/plan.akdesign"))
        .await;
    assert_eq!((plan.width, plan.height), (1200, 762));
    assert!(plan.check_passed, "{plan:?}");
    env.fetch_png(&plan).await;
    let bundle = env.fetch_bundle(&plan).await;
    assert_eq!(bundle.entry, "screens/plan.akdesign");
    let paths = bundle_paths(&bundle);
    for used in ["akdesign.toml", "tokens/akort.akdesign"] {
        assert!(paths.contains(&used), "{used} is missing: {paths:?}");
    }
    assert!(screens == snapshot(&root.join("design/screens")));
    assert_eq!(root.join(".akort").exists(), had_cache);
}
