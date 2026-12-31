// SPDX-License-Identifier: AGPL-3.0-only
//! Attaches whose transaction or final rename fails, and what the next start makes of their files.

use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::artifacts::read_artifact_blob;
use akort_proto::v1::{self, IssueCode};

use super::super::adopt_gate::ui_lane;
use super::support::{FILES, PATH, Workspace, attach_request};
use crate::common::*;

const LANE: &str = "attach";

async fn workspace(name: &str) -> (Workspace, v1::AttachDesignRequest) {
    let workspace = Workspace::new(name, &FILES);
    ui_lane(&workspace.daemon, LANE).await;
    let digest = workspace.capture(PATH).bundle.digest();
    (workspace, attach_request(LANE, PATH, &digest))
}

fn change_schema(workspace: &Workspace, sql: &str) {
    rusqlite::Connection::open(workspace.daemon.database_path())
        .and_then(|conn| conn.execute_batch(sql))
        .expect("change the schema");
}

/// Submits `request` while each receipt breaks a foreign key that SQLite checks only at `COMMIT`.
async fn fail_at_commit(workspace: &Workspace, request: &v1::AttachDesignRequest) {
    change_schema(
        workspace,
        "CREATE TABLE commit_parent (id INTEGER PRIMARY KEY);
         CREATE TABLE commit_child (parent INTEGER REFERENCES commit_parent (id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER break_commit AFTER INSERT ON receipts
         BEGIN INSERT INTO commit_child VALUES (1); END;",
    );
    let submitted = workspace.daemon.submit(&owner(), request.clone()).await;
    submitted.expect_err("the commit fails");
    assert_eq!((workspace.attached(), workspace.receipts()), (0, 0));
    let artifact = format!("{LANE}@1");
    let has_row = workspace
        .daemon
        .read(|state| state.get::<v1::Artifact>(&artifact).is_some());
    assert!(!has_row);
    assert_eq!(workspace.stored(), ["blob", "claim"]);
    change_schema(
        workspace,
        "DROP TRIGGER break_commit; DROP TABLE commit_child; DROP TABLE commit_parent;",
    );
}

fn restart(workspace: &mut Workspace) {
    let root = workspace.root.clone();
    workspace.restart(Some(&root));
}

#[tokio::test]
async fn after_a_failed_commit_the_same_request_attaches_and_the_blob_stays() {
    let (mut workspace, request) = workspace("attach-commit-retry").await;
    fail_at_commit(&workspace, &request).await;
    let retried = workspace.daemon.submit(&owner(), request.clone()).await;
    assert_accepted(&retried.expect("a receipt"));
    assert_eq!((workspace.attached(), workspace.receipts()), (1, 1));
    assert_eq!(workspace.stored(), ["blob", "claim"], "the first claim");

    restart(&mut workspace);
    assert_eq!(workspace.stored(), ["blob"]);
    read_artifact_blob(&workspace.state_dir(), &request.content_digest).expect("the design");
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn after_a_failed_commit_a_start_deletes_the_blob() {
    let (mut workspace, request) = workspace("attach-commit-lost").await;
    fail_at_commit(&workspace, &request).await;
    restart(&mut workspace);
    assert!(workspace.stored().is_empty());
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn after_a_failed_commit_a_preview_of_the_same_design_keeps_the_blob() {
    let (mut workspace, request) = workspace("attach-commit-preview").await;
    fail_at_commit(&workspace, &request).await;
    let preview = v1::RenderDesignPreviewRequest {
        target: Some(local()),
        project_id: ids::PROJECT_ATLAS.to_owned(),
        source: Some(v1::render_design_preview_request::Source::WorkspacePath(
            PATH.to_owned(),
        )),
        ..Default::default()
    };
    let actor = owner();
    let rendered = workspace.daemon.render_design_preview(&actor, preview);
    let rendered = rendered.await.expect("preview");
    assert_eq!(rendered.content_sha256, request.content_digest);

    restart(&mut workspace);
    assert!(!workspace.stored().contains(&"claim"));
    let named = workspace.daemon.read(|state| {
        let row = state.get::<v1::Artifact>(&rendered.bundle_artifact_id);
        row.map(|row| row.digest.clone())
    });
    let digest = &request.content_digest;
    assert_eq!(named, Some(format!("sha256:{digest}")));
    read_artifact_blob(&workspace.state_dir(), digest).expect("the preview opens");
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn an_attach_whose_blob_gets_no_final_name_is_refused() {
    let (mut workspace, request) = workspace("attach-rename").await;
    let folder = workspace.state_dir().join("artifacts").join("sha256");
    let in_the_way = folder.join(&request.content_digest);
    std::fs::create_dir_all(in_the_way.join("full")).expect("plant a folder");

    let refused = workspace.daemon.submit(&owner(), request).await;
    let refused = refused.expect("a receipt");
    assert_rejected(&refused, IssueCode::GateBlocked);
    let blockers = refused.issue.and_then(|issue| issue.blockers);
    assert_eq!(blockers.expect("blockers").kind, "design_capture");
    assert_eq!(workspace.attached(), 0);
    let artifact = format!("{LANE}@1");
    let has_row = workspace
        .daemon
        .read(|state| state.get::<v1::Artifact>(&artifact).is_some());
    assert!(!has_row);

    restart(&mut workspace);
    assert_eq!(workspace.stored(), ["blob"], "only the folder is left");
    assert!(in_the_way.is_dir());
    workspace.daemon.shutdown();
}
