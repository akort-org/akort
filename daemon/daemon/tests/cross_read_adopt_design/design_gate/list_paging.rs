// SPDX-License-Identifier: AGPL-3.0-only
//! A page token holds only while no verdict of the mission can have changed.

use akort_daemon_runtime::fixture::ids;
use akort_daemon_runtime::internal;
use akort_proto::v1::{self, DesignGateBlock, DesignGateState};

use super::super::adopt_gate::host;
use super::list_support::*;
use super::support::Workspace;

const PAGE: &str = "design/screens/home.akd";
const FILES: [(&str, &str); 2] = [
    ("design/akdesign.toml", "name = \"demo\"\n"),
    (PAGE, "artboard \"Home\" id=\"home\" w=100 h=100 {\n}\n"),
];

async fn first_token(workspace: &Workspace) -> String {
    let first = page(workspace, "paged-", 1, "").await.expect("first page");
    let token = next_token(&first).to_owned();
    assert!(!token.is_empty(), "another page follows");
    token
}

async fn assert_refused(workspace: &Workspace, token: &str, why: &str) {
    let refused = page(workspace, "paged-", 1, token).await.expect_err(why);
    assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{why}");
    assert_eq!(
        refused.message(),
        "page_token belongs to another query",
        "{why}"
    );
}

#[tokio::test]
async fn a_changed_step_ends_the_page_token_and_an_unrelated_event_does_not() {
    let workspace = Workspace::new("gate-list-paging", &FILES);
    let captured = workspace.capture(PAGE);
    for id in ["paged-a", "paged-b", "paged-c", "paged-d"] {
        add_step(&workspace, id, Files::UiLock).await;
    }
    workspace
        .commit_attach("paged-a", PAGE, &captured)
        .await
        .expect("attach");

    let token = first_token(&workspace).await;
    let head = internal::cut(&workspace.daemon).head;
    let elsewhere = v1::PlanNode {
        id: "unrelated".into(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        ..Default::default()
    };
    workspace
        .daemon
        .plan_add_node(ids::MISSION_SEARCH, "atlas-app", elsewhere)
        .await
        .expect("step of another mission");
    assert!(internal::cut(&workspace.daemon).head > head);
    let second = page(&workspace, "paged-", 1, &token).await.expect("second");
    assert_eq!(row_id(&second.rows[0]), "paged-b");

    workspace
        .approve("paged-a", &captured)
        .await
        .expect("approve");
    assert_refused(&workspace, &token, "approval").await;

    let token = first_token(&workspace).await;
    host(&workspace.daemon, |tx| {
        let mut locks = tx.rows::<v1::FileLock>().iter();
        let held = locks.find(|(_, lock)| lock.holder_lane_id == "paged-b");
        let key = held.expect("lock").0.clone();
        tx.remove::<v1::FileLock>(&key);
        Ok(())
    })
    .await
    .expect("release");
    assert_refused(&workspace, &token, "released lock").await;

    let token = first_token(&workspace).await;
    edit_step(&workspace, "paged-c", |node| {
        node.owner = ids::AGENT_QUALITY.into();
    })
    .await;
    assert_refused(&workspace, &token, "new owner").await;

    let token = first_token(&workspace).await;
    edit_step(&workspace, "paged-a", |node| node.structural_revision += 1).await;
    assert_refused(&workspace, &token, "changed step").await;
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn an_untracked_target_folder_ends_the_page_token_and_closes_its_designs() {
    let mut workspace = Workspace::new("gate-list-tracked", &[]);
    let target = workspace.root.with_file_name("target");
    std::fs::create_dir(&target).expect("folder");
    workspace.root = target;
    for (path, content) in FILES {
        workspace.write(path, content);
    }
    let folder = workspace.root.to_str().expect("utf-8").to_owned();
    host(&workspace.daemon, move |tx| {
        tx.sql
            .execute(
                "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name)
                 VALUES (?1, 0, ?2, 'target')",
                rusqlite::params![ids::PROJECT_ATLAS, folder],
            )
            .expect("track");
        let missions = &mut tx.internal().missions;
        missions
            .get_mut(ids::MISSION_LIVE)
            .expect("mission")
            .target_folders = vec![folder];
        Ok(())
    })
    .await
    .expect("target");
    let captured = workspace.capture(PAGE);
    for id in ["paged-a", "paged-b"] {
        workspace.approved_lane(id, PAGE, &captured).await;
    }
    for row in all_rows(&workspace, "paged-").await {
        assert_eq!(block_of(&row), None);
        assert_eq!(state_of(&row), DesignGateState::Approved);
    }

    let token = first_token(&workspace).await;
    host(&workspace.daemon, |tx| {
        let sql = "DELETE FROM project_tracked_folders WHERE project_id = ?1";
        let removed = tx.sql.execute(sql, [ids::PROJECT_ATLAS]).expect("untrack");
        assert_eq!(removed, 1);
        Ok(())
    })
    .await
    .expect("untrack");
    assert_refused(&workspace, &token, "untracked folder").await;

    let rows = all_rows(&workspace, "paged-").await;
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(block_of(&row), Some(DesignGateBlock::FilesChanged));
        assert_eq!(state_of(&row), DesignGateState::Pending);
    }
    workspace.daemon.shutdown();
}
