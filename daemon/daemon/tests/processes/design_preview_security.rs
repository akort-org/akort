// SPDX-License-Identifier: AGPL-3.0-only
//! What a design preview must refuse: links, special files, moved roots and foreign paths.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::RenderDesignPreviewResponse;
use tokio::time::timeout;
use tonic::{Code, Status};

use super::design_preview::support::*;

const HOME: &str = "screens/home.akd";

/// Makes a locked folder deletable again.
struct Unlock(PathBuf);

impl Drop for Unlock {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

async fn preview(env: &Env, path: &str) -> Result<RenderDesignPreviewResponse, Status> {
    env.preview(at_path(ids::PROJECT_ATLAS, path)).await
}

fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().expect("mkfifo");
    assert!(status.success(), "mkfifo {path:?}: {status}");
}

#[tokio::test]
async fn paths_that_are_not_clean_and_relative_are_refused() {
    let env = Env::new("preview-paths");
    let workspace = Workspace::new("preview-paths-ws");
    workspace.write(HOME, board("#3b82f6"));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;
    let absolute = workspace.root().join(HOME);
    let too_long = format!("{}.akd", "a".repeat(1_024));
    for bad in [
        "",
        "../secret.akd",
        "screens/../../secret.akd",
        "screens/../screens/home.akd",
        "./screens/home.akd",
        "screens//home.akd",
        "/etc/passwd.akd",
        absolute.to_str().expect("UTF-8"),
        "screens\\home.akd",
        "screens/home\0.akd",
        "c:home.akd",
        "screens/home.akd:stream",
        "-flag.akd",
        ".akd",
        "screens/.akd",
        "screens/home.AKD",
        "screens/home.png",
        "screens/home",
        &too_long,
    ] {
        let refused = preview(&env, bad).await.expect_err(bad);
        assert_eq!(refused.code(), Code::InvalidArgument, "{bad:?}: {refused}");
    }
    let missing = preview(&env, "screens/none.akd").await;
    let missing = missing.expect_err("a missing file");
    assert_eq!(missing.code(), Code::NotFound, "{missing}");
    assert_drawn(&preview(&env, HOME).await.expect("the clean path"));
}

#[tokio::test]
async fn bad_options_and_sources_are_refused() {
    let env = Env::new("preview-requests");
    let good = || inline(board("#3b82f6"));
    let mut flag = good();
    flag.node_id = "--evil".to_owned();
    let mut control = good();
    control.node_id = "home\n".to_owned();
    let mut endless = good();
    endless.scale = f32::INFINITY;
    let mut sourceless = good();
    sourceless.source = None;
    let too_large = inline(" ".repeat(512 * 1_024 + 1));
    for (what, request) in [
        ("a flag as node", flag),
        ("a control character in the node", control),
        ("an infinite scale", endless),
        ("no source", sourceless),
        ("an empty source", inline("")),
        ("NUL in the source", inline("a\0b")),
        ("an oversized source", too_large),
    ] {
        let refused = env.preview(request).await.expect_err(what);
        assert_eq!(refused.code(), Code::InvalidArgument, "{what}: {refused}");
    }
}

#[tokio::test]
async fn a_link_or_folder_in_place_of_the_design_is_refused() {
    let env = Env::new("preview-entry-link");
    let workspace = Workspace::new("preview-entry-link-ws");
    let outside = Workspace::new("preview-entry-link-out");
    outside.write("secret.akd", board("#ef4444"));
    workspace.write(HOME, board("#3b82f6"));
    let root = workspace.root();
    symlink(outside.root().join("secret.akd"), root.join("link.akd")).expect("file link");
    symlink(outside.root(), root.join("linked")).expect("folder link");
    symlink(root.join("screens"), root.join("inner")).expect("inner link");
    fs::create_dir(root.join("folder.akd")).expect("folder");
    env.bind(ids::PROJECT_ATLAS, root).await;
    for bad in [
        "link.akd",
        "linked/secret.akd",
        "inner/home.akd",
        "folder.akd",
    ] {
        let refused = preview(&env, bad).await.expect_err(bad);
        assert_eq!(refused.code(), Code::InvalidArgument, "{bad}: {refused}");
    }
}

#[tokio::test]
async fn links_and_locked_folders_the_design_does_not_use_do_not_matter() {
    let env = Env::new("preview-unused-link");
    let workspace = Workspace::new("preview-unused-link-ws");
    let outside = Workspace::new("preview-unused-link-out");
    outside.write("secret.akd", board("#ef4444"));
    workspace.write(HOME, themed_board());
    workspace.write("tokens/theme.akd", THEME);
    let root = workspace.root();
    symlink(outside.root(), root.join("linked")).expect("folder link");
    symlink(root.join("nowhere"), root.join("dangling")).expect("dangling link");
    let beside = root.join("screens/secret.akd");
    symlink(outside.root().join("secret.akd"), beside).expect("file link");
    make_fifo(&root.join("screens/pipe"));
    let locked = root.join("locked");
    fs::create_dir(&locked).expect("folder");
    let _unlock = Unlock(locked.clone());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock");
    env.bind(ids::PROJECT_ATLAS, root).await;

    let drawn = env.picture(at_path(ids::PROJECT_ATLAS, HOME)).await;
    let bundle = env.fetch_bundle(&drawn).await;
    assert_eq!(bundle_paths(&bundle), [HOME, "tokens/theme.akd"]);
}

#[tokio::test]
async fn a_link_the_design_uses_is_refused() {
    let env = Env::new("preview-used-link");
    let outside = Workspace::new("preview-used-link-out");
    let red = asset_path(RED_PNG);
    outside.write("akdesign.toml", "name = \"demo\"\n");
    outside.write("tokens/theme.akd", THEME);
    outside.write(&red, RED_PNG);
    for (link, design) in [
        ("tokens/theme.akd", themed_board()),
        ("tokens", themed_board()),
        (red.as_str(), image_board(&red)),
        ("assets", image_board(&red)),
        ("akdesign.toml", board("#3b82f6")),
    ] {
        let workspace = Workspace::new("preview-used-link-ws");
        workspace.write(HOME, design);
        let at = workspace.root().join(link);
        fs::create_dir_all(at.parent().expect("parent")).expect("folder");
        symlink(outside.root().join(link), &at).expect("link");
        env.bind(ids::PROJECT_ATLAS, workspace.root()).await;
        let refused = preview(&env, HOME).await.expect(link);
        assert_not_captured(&refused, "symlink");

        // The same content as a real file or folder is fine.
        fs::remove_file(&at).expect("remove link");
        for (path, data) in [
            ("akdesign.toml", b"name = \"demo\"\n".as_slice()),
            ("tokens/theme.akd", THEME.as_bytes()),
            (red.as_str(), RED_PNG),
        ] {
            workspace.write(path, data);
        }
        assert_drawn(&preview(&env, HOME).await.expect(link));
    }
}

#[tokio::test]
async fn an_unused_link_among_the_assets_of_an_image_design_has_a_reason() {
    let env = Env::new("preview-asset-link");
    let workspace = Workspace::new("preview-asset-link-ws");
    let outside = Workspace::new("preview-asset-link-out");
    outside.write("secret.png", BLUE_PNG);
    let red = asset_path(RED_PNG);
    workspace.write("akdesign.toml", "name = \"demo\"\n");
    workspace.write(&red, RED_PNG);
    workspace.write(HOME, image_board(&red));
    let unused = workspace.root().join("assets/unused.png");
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;
    for target in [
        outside.root().join("secret.png"),
        workspace.root().join("nowhere"),
    ] {
        symlink(&target, &unused).expect("link");
        let refused = preview(&env, HOME).await.expect("an answer, not a status");
        assert_not_captured(&refused, "symlink");
        let reason = &refused.unavailable_reason;
        assert!(reason.contains("assets"), "{reason}");
        fs::remove_file(&unused).expect("remove link");
    }
    assert_drawn(&preview(&env, HOME).await.expect("without the link"));
}

#[tokio::test]
async fn a_design_cannot_use_files_outside_the_workspace() {
    let env = Env::new("preview-escape");
    let outer = Workspace::new("preview-escape-ws");
    outer.write("secret.akd", THEME);
    let source = format!("use \"../secret.akd\" as tok\n{}", board("#3b82f6"));
    outer.write("project/home.akd", &source);
    env.bind(ids::PROJECT_ATLAS, &outer.root().join("project"))
        .await;
    let refused = preview(&env, "home.akd").await.expect("an answer");
    assert_not_captured(&refused, "../secret.akd");
    let inline = env.preview(inline(source)).await.expect("an answer");
    assert_no_picture(&inline);
}

#[tokio::test]
async fn a_fifo_is_refused_without_waiting_for_a_writer() {
    let env = Env::new("preview-fifo");
    let workspace = Workspace::new("preview-fifo-ws");
    workspace.write(HOME, themed_board());
    fs::create_dir(workspace.root().join("tokens")).expect("folder");
    for name in ["trap.akd", "trap.akdesign", "trap.fig", "tokens/theme.akd"] {
        make_fifo(&workspace.root().join(name));
    }
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;
    // Far below the deadline of the job, so a hanging open cannot pass as a refusal.
    let promptly = Duration::from_secs(20);
    for name in ["trap.akd", "trap.akdesign", "trap.fig"] {
        let answer = timeout(promptly, preview(&env, name)).await;
        let refused = answer.expect("the open hangs").expect_err(name);
        assert_eq!(refused.code(), Code::InvalidArgument, "{name}: {refused}");
    }
    let answer = timeout(promptly, preview(&env, HOME)).await;
    let refused = answer.expect("the open hangs").expect("an answer");
    assert_not_captured(&refused, "theme.akd");
}

#[tokio::test]
async fn a_workspace_root_that_moved_or_is_not_normalized_is_refused() {
    let env = Env::new("preview-drift");
    let parent = Workspace::new("preview-drift-ws");
    parent.write("project/screens/home.akd", board("#3b82f6"));
    parent.write("other/screens/home.akd", board("#ef4444"));
    let (project, other) = (parent.root().join("project"), parent.root().join("other"));
    env.bind(ids::PROJECT_ATLAS, &project).await;
    assert_drawn(&preview(&env, HOME).await.expect("before the move"));

    fs::remove_dir_all(&project).expect("remove root");
    symlink(&other, &project).expect("replace root");
    let moved = preview(&env, HOME).await.expect_err("a linked root");
    assert_eq!(moved.code(), Code::FailedPrecondition, "{moved}");
    assert!(moved.message().contains("symlink"), "{moved}");

    let dotted = parent.root().join("project/../other");
    env.bind(ids::PROJECT_BEACON, &dotted).await;
    let request = at_path(ids::PROJECT_BEACON, HOME);
    let dotted = env.preview(request).await.expect_err("a dotted root");
    assert_eq!(dotted.code(), Code::FailedPrecondition, "{dotted}");
}

#[tokio::test]
async fn only_files_the_design_uses_count_against_its_budget() {
    let env = Env::new("preview-budget");
    let workspace = Workspace::new("preview-budget-ws");
    let root = workspace.root();
    let sparse = |path: &str, bytes: u64| {
        let file = fs::File::create(root.join(path)).expect("create file");
        file.set_len(bytes).expect("grow file");
    };
    for index in 0..300 {
        workspace.write(&format!("notes/{index}.txt"), "unused");
    }
    sparse("unused.bin", 64 * 1_024 * 1_024);
    sparse("large.fig", 16 * 1_024 * 1_024 + 1);
    let deep = image_board(&format!("assets{}", "/a".repeat(16)));
    workspace.write("deep.akd", deep);
    workspace.write(HOME, board("#3b82f6"));
    env.bind(ids::PROJECT_ATLAS, root).await;

    let drawn = env.picture(at_path(ids::PROJECT_ATLAS, HOME)).await;
    assert_eq!(bundle_paths(&env.fetch_bundle(&drawn).await), [HOME]);
    for (path, limit) in [
        ("large.fig", "MAX_CAPTURE_BYTES"),
        ("deep.akd", "MAX_CAPTURE_PATH_SEGMENTS"),
    ] {
        let refused = preview(&env, path).await.expect("an answer");
        assert_not_captured(&refused, limit);
        let reason = &refused.unavailable_reason;
        assert!(reason.starts_with("LIMIT_EXCEEDED: "), "{reason}");
    }
}
