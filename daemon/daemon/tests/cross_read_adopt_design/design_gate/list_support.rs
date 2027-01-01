// SPDX-License-Identifier: AGPL-3.0-only
//! Steps in every state of review, and pages of the gate list.

use akort_daemon_kernel::state::AgentMeta;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_runtime::internal;
use akort_daemon_workspace::design::gate::{self, UncheckedGateList};
use akort_proto::v1;

use super::super::adopt_gate::host;
use super::support::Workspace;
use crate::common::*;

const REPO: &str = "atlas-app";

/// What makes a step a UI step, or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Files {
    Nothing,
    PlainLock,
    UiLock,
    /// The owner declares a UI file and holds no lock.
    Declared,
    HotfixUiLock,
}

pub(super) fn declared_file(id: &str) -> String {
    format!("src/{id}/App.tsx")
}

pub(super) async fn add_lock(workspace: &Workspace, id: &str, path: String) {
    let id = id.to_owned();
    host(&workspace.daemon, move |tx| {
        let key = format!("{REPO}:{path}");
        let lock_ref = tx.make_ref("file_locks", &key, 1);
        tx.put(v1::FileLock {
            r#ref: Some(lock_ref),
            repo_id: REPO.into(),
            canonical_path: path,
            holder_lane_id: id,
            ..Default::default()
        });
        Ok(())
    })
    .await
    .expect("lock");
}

pub(super) async fn edit_step(
    workspace: &Workspace,
    id: &str,
    edit: impl FnOnce(&mut v1::PlanNode) + Send + 'static,
) {
    let id = id.to_owned();
    host(&workspace.daemon, move |tx| {
        let mut node = tx.get::<v1::PlanNode>(&id).cloned().expect("step");
        edit(&mut node);
        tx.put(node);
        Ok(())
    })
    .await
    .expect("edit step");
}

pub(super) async fn add_step(workspace: &Workspace, id: &str, files: Files) {
    let kind = match files {
        Files::HotfixUiLock => v1::PlanNodeKind::Hotfix,
        _ => v1::PlanNodeKind::Lane,
    };
    let node = v1::PlanNode {
        id: id.into(),
        kind: Some(kind as i32),
        requires_pr: Some(false),
        ..Default::default()
    };
    workspace
        .daemon
        .plan_add_node(ids::MISSION_LIVE, REPO, node)
        .await
        .expect("add step");
    match files {
        Files::Nothing => {}
        Files::PlainLock => add_lock(workspace, id, format!("server/{id}/map.rs")).await,
        Files::UiLock | Files::HotfixUiLock => {
            add_lock(workspace, id, format!("web/{id}/Map.tsx")).await;
        }
        Files::Declared => {
            let owner = format!("owner-{id}");
            let meta = AgentMeta {
                mission_id: ids::MISSION_LIVE.into(),
                owned_files: vec![declared_file(id)],
                turn_settled: true,
                ..Default::default()
            };
            let agent_id = owner.clone();
            // An idle agent with a pin: a launch skips a step whose owner cannot take it.
            host(&workspace.daemon, move |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", &agent_id, 1)),
                    role_key: "implementer".into(),
                    thread_id: format!("thread-{agent_id}"),
                    state: Some(v1::AgentState::Waiting as i32),
                    ..Default::default()
                });
                tx.put(v1::Pin {
                    r#ref: Some(tx.make_ref("pins", &agent_id, 1)),
                    agent_id: agent_id.clone(),
                    generation: 1,
                    ..Default::default()
                });
                tx.internal().agents.insert(agent_id, meta);
                Ok(())
            })
            .await
            .expect("declare");
            edit_step(workspace, id, move |node| node.owner = owner).await;
        }
    }
}

pub(super) async fn send_back(workspace: &Workspace, id: &str, revision: u64) {
    let id = id.to_owned();
    host(&workspace.daemon, move |tx| {
        gate::revise_design(tx, &owner(), &id, revision)
    })
    .await
    .expect("send back");
}

pub(super) async fn skip(workspace: &Workspace, id: &str) -> u64 {
    let id = id.to_owned();
    host(&workspace.daemon, move |tx| {
        let node = tx.get::<v1::PlanNode>(&id).expect("step");
        let reviewed = node.structural_revision;
        gate::waive_design_gate(tx, &owner(), &id, reviewed, "no review")
    })
    .await
    .expect("skip")
}

/// One page of the steps whose ID contains `filter`, judged and checked as the RPC does.
pub(super) async fn page(
    workspace: &Workspace,
    filter: &str,
    page_size: u32,
    page_token: &str,
) -> Result<v1::ListDesignGatesResponse, tonic::Status> {
    let cut = internal::cut(&workspace.daemon);
    let window = v1::Window {
        target: Some(mission(ids::MISSION_LIVE)),
        page: Some(v1::PageRequest {
            page_size,
            page_token: page_token.into(),
        }),
        filter: filter.into(),
        ..Default::default()
    };
    host(&workspace.daemon, move |tx| {
        let (state, sql) = (tx.state(), tx.sql());
        let list = gate::list_design_gates(state, sql, &cut, ids::MISSION_LIVE, Some(&window));
        Ok(list.map(UncheckedGateList::verify))
    })
    .await
    .expect("host")
}

pub(super) fn next_token(page: &v1::ListDesignGatesResponse) -> &str {
    let info = page.page.as_ref().expect("page info");
    &info.next_page_token
}

/// Every matching row, in pages of up to 100.
pub(super) async fn all_rows(workspace: &Workspace, filter: &str) -> Vec<v1::DesignGateRow> {
    let mut rows = Vec::new();
    let mut token = String::new();
    loop {
        let page = page(workspace, filter, 100, &token).await.expect("page");
        assert!(page.rows.len() <= 100);
        token = next_token(&page).to_owned();
        rows.extend(page.rows);
        if token.is_empty() {
            return rows;
        }
    }
}

pub(super) fn row_id(row: &v1::DesignGateRow) -> &str {
    let gate = row.gate.as_ref().expect("gate");
    gate.target.as_ref().expect("target").node_id()
}

pub(super) fn state_of(row: &v1::DesignGateRow) -> v1::DesignGateState {
    row.gate.as_ref().expect("gate").state()
}

pub(super) fn block_of(row: &v1::DesignGateRow) -> Option<v1::DesignGateBlock> {
    let block = row.block?;
    Some(v1::DesignGateBlock::try_from(block).expect("known block"))
}
