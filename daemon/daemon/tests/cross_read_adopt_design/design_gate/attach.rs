// SPDX-License-Identifier: AGPL-3.0-only
//! The whole attach command: what it refuses and what it stores.

use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::artifacts::read_artifact_blob;
use akort_design_host::DesignBundle;
use akort_proto::v1::{self, IssueCode};

use super::super::adopt_gate::{host, ui_lane};
use super::support::{Workspace, attach_request};
use crate::common::*;

const PATH: &str = "design/screens/map.akd";
const LANE: &str = "attach";
const FILES: [(&str, &str); 2] = [
    ("design/akdesign.toml", "name = \"demo\"\n"),
    (PATH, "artboard \"Map\" id=\"home\" w=100 h=100 {\n}\n"),
];
const EDITED: &str = "artboard \"Mop\" id=\"home\" w=100 h=100 {\n}\n";

async fn attach(workspace: &Workspace, digest: &str) -> v1::Receipt {
    workspace
        .daemon
        .submit(&owner(), attach_request(LANE, PATH, digest))
        .await
        .expect("attach")
}

async fn rename_table(workspace: &Workspace, from: &str, to: &str) {
    let sql = format!("ALTER TABLE {from} RENAME TO {to}");
    host(&workspace.daemon, move |tx| {
        tx.sql.execute_batch(&sql).expect("rename table");
        Ok(())
    })
    .await
    .expect("rename");
}

fn assert_nothing_attached(workspace: &Workspace) {
    let rows = count(&workspace.daemon, "SELECT COUNT(*) FROM design_approvals");
    assert_eq!(rows, 0);
    let artifact = format!("{LANE}@1");
    let is_stored = workspace
        .daemon
        .read(|state| state.get::<v1::Artifact>(&artifact).is_some());
    assert!(!is_stored);
}

#[tokio::test]
async fn attach_refuses_the_digest_of_files_that_have_changed() {
    let workspace = Workspace::new("gate-attach-digest", &FILES);
    ui_lane(&workspace.daemon, LANE).await;
    let reviewed = workspace.capture(PATH).bundle.digest();
    workspace.write(PATH, EDITED);
    let refused = attach(&workspace, &reviewed).await;
    assert_rejected(&refused, IssueCode::RevisionConflict);
    assert_nothing_attached(&workspace);

    let current = workspace.capture(PATH).bundle.digest();
    assert_accepted(&attach(&workspace, &current).await);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn attach_stores_the_bundle_with_its_media_type() {
    let workspace = Workspace::new("gate-attach-bundle", &FILES);
    ui_lane(&workspace.daemon, LANE).await;
    let bundle = workspace.capture(PATH).bundle;
    let digest = bundle.digest();
    assert_accepted(&attach(&workspace, &digest).await);

    let state_dir = workspace.dir.path().join("state");
    let stored = read_artifact_blob(&state_dir, &digest).expect("blob");
    let decoded = DesignBundle::decode_expecting(&stored, &digest).expect("bundle");
    assert_eq!(decoded, bundle);
    assert_eq!(decoded.entry(), "screens/map.akd");
    assert!(
        decoded
            .files()
            .keys()
            .eq(["akdesign.toml", "screens/map.akd"])
    );

    let artifact = format!("{LANE}@1");
    let artifact = workspace
        .daemon
        .read(|state| state.get::<v1::Artifact>(&artifact).cloned())
        .expect("artifact row");
    assert_eq!(artifact.media_type, "application/vnd.akort.design-bundle");
    assert_eq!(artifact.digest, format!("sha256:{digest}"));
    assert_eq!(artifact.size_bytes, stored.len() as u64);
    assert_eq!(artifact.author_id, format!("mission:{}", ids::MISSION_LIVE));
    workspace.daemon.shutdown();
}

/// Reading it as "no binding" would attach from the project workspace, which holds a valid design here.
#[tokio::test]
async fn attach_is_refused_while_the_repo_binding_cannot_be_read() {
    let workspace = Workspace::new("gate-attach-binding", &FILES);
    ui_lane(&workspace.daemon, LANE).await;
    let digest = workspace.capture(PATH).bundle.digest();

    rename_table(&workspace, "project_repo_bindings", "hidden_bindings").await;
    let refused = attach(&workspace, &digest).await;
    assert_rejected(&refused, IssueCode::GateBlocked);
    let blockers = refused.issue.and_then(|issue| issue.blockers);
    let blockers = blockers.expect("blockers");
    assert_eq!(
        (blockers.kind.as_str(), blockers.id.as_str()),
        ("design_capture", "IO_ERROR")
    );
    assert_nothing_attached(&workspace);

    rename_table(&workspace, "hidden_bindings", "project_repo_bindings").await;
    assert_accepted(&attach(&workspace, &digest).await);
    workspace.daemon.shutdown();
}
