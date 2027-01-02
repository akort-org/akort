// SPDX-License-Identifier: AGPL-3.0-only
//! The gate list says about each step what admission and `run_ready` do with it.

use std::collections::BTreeMap;

use akort_daemon_workspace::design::gate;
use akort_design_host::CapturedDesign;
use akort_proto::v1::{self, DesignGateBlock, DesignGateState};

use super::super::adopt_gate::host;
use super::list_support::*;
use super::support::Workspace;
use crate::common::*;

const KEPT: &str = "design/screens/kept.akd";
const EDITED: &str = "design/screens/edited.akd";
const DESIGNS: [(&str, &str); 3] = [
    ("design/akdesign.toml", "name = \"demo\"\n"),
    (KEPT, "artboard \"Kept\" id=\"home\" w=100 h=100 {\n}\n"),
    (EDITED, "artboard \"Before\" id=\"home\" w=100 h=100 {\n}\n"),
];
const AFTER: &str = "artboard \"After!\" id=\"home\" w=100 h=100 {\n}\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Review {
    None,
    Pending,
    PendingThenEdited,
    SentBack,
    Approved,
    Skipped,
    SkipUndone,
    SkipUndoneAfterDesign,
    EarlierRevision,
    RecordAltered,
    ApprovedThenEdited,
}

const REVIEWS: [Review; 11] = [
    Review::None,
    Review::Pending,
    Review::PendingThenEdited,
    Review::SentBack,
    Review::Approved,
    Review::Skipped,
    Review::SkipUndone,
    Review::SkipUndoneAfterDesign,
    Review::EarlierRevision,
    Review::RecordAltered,
    Review::ApprovedThenEdited,
];

const FILES: [Files; 5] = [
    Files::Nothing,
    Files::PlainLock,
    Files::UiLock,
    Files::Declared,
    Files::HotfixUiLock,
];

struct Designs {
    kept: CapturedDesign,
    edited: CapturedDesign,
}

async fn attach(workspace: &Workspace, id: &str, path: &str, captured: &CapturedDesign) {
    workspace
        .commit_attach(id, path, captured)
        .await
        .expect("attach");
}

async fn attach_approved(workspace: &Workspace, id: &str, path: &str, captured: &CapturedDesign) {
    attach(workspace, id, path, captured).await;
    workspace.approve(id, captured).await.expect("approve");
}

async fn review(workspace: &Workspace, id: &str, review: Review, designs: &Designs) {
    let Designs { kept, edited } = designs;
    match review {
        Review::None => {}
        Review::Pending => attach(workspace, id, KEPT, kept).await,
        Review::PendingThenEdited => attach(workspace, id, EDITED, edited).await,
        Review::SentBack => {
            attach(workspace, id, KEPT, kept).await;
            send_back(workspace, id, 1).await;
        }
        Review::Approved => attach_approved(workspace, id, KEPT, kept).await,
        Review::Skipped => {
            skip(workspace, id).await;
        }
        Review::SkipUndone => {
            let skipped = skip(workspace, id).await;
            send_back(workspace, id, skipped).await;
        }
        Review::SkipUndoneAfterDesign => {
            attach(workspace, id, KEPT, kept).await;
            let skipped = skip(workspace, id).await;
            send_back(workspace, id, skipped).await;
        }
        Review::EarlierRevision => {
            attach_approved(workspace, id, KEPT, kept).await;
            edit_step(workspace, id, |node| node.structural_revision += 1).await;
        }
        Review::RecordAltered => {
            attach_approved(workspace, id, KEPT, kept).await;
            let id = id.to_owned();
            host(&workspace.daemon, move |tx| {
                let adoptions = &mut tx.internal().node_design_adoption;
                let adoption = adoptions.get_mut(&id).expect("adoption");
                adoption.design_bound.as_mut().expect("binding").revision += 1;
                Ok(())
            })
            .await
            .expect("alter");
        }
        Review::ApprovedThenEdited => attach_approved(workspace, id, EDITED, edited).await,
    }
}

fn expected_block(review: Review, files: Files) -> Option<DesignGateBlock> {
    let is_required = match files {
        Files::HotfixUiLock => return None,
        Files::UiLock | Files::Declared => true,
        Files::Nothing | Files::PlainLock => false,
    };
    match review {
        Review::SkipUndone => Some(DesignGateBlock::NoDesign),
        Review::RecordAltered => Some(DesignGateBlock::RecordMismatch),
        Review::ApprovedThenEdited => Some(DesignGateBlock::FilesChanged),
        Review::Approved | Review::Skipped => None,
        Review::PendingThenEdited if !is_required => Some(DesignGateBlock::FilesChanged),
        _ if !is_required => None,
        Review::None => Some(DesignGateBlock::NoDesign),
        Review::Pending | Review::PendingThenEdited => Some(DesignGateBlock::AwaitingReview),
        Review::SentBack | Review::SkipUndoneAfterDesign => Some(DesignGateBlock::ChangesRequested),
        Review::EarlierRevision => Some(DesignGateBlock::StepChanged),
    }
}

#[tokio::test]
async fn a_step_has_a_block_exactly_when_admission_refuses_it() {
    let workspace = Workspace::new("gate-list-matrix", &DESIGNS);
    let designs = Designs {
        kept: workspace.capture(KEPT),
        edited: workspace.capture(EDITED),
    };
    let mut steps = Vec::new();
    for round in 0..4 {
        for kind in REVIEWS {
            for files in FILES {
                let id = format!("gen-{round}-{kind:?}-{files:?}");
                add_step(&workspace, &id, files).await;
                review(&workspace, &id, kind, &designs).await;
                steps.push((id, kind, files));
            }
        }
    }
    assert!(steps.len() >= 200);
    workspace.write(EDITED, AFTER);

    let rows = all_rows(&workspace, "gen-").await;
    assert!(rows.is_sorted_by_key(row_id), "step ID order");
    let rows: BTreeMap<&str, &v1::DesignGateRow> =
        rows.iter().map(|row| (row_id(row), row)).collect();

    let ids: Vec<String> = steps.iter().map(|(id, ..)| id.clone()).collect();
    let admitted = host(&workspace.daemon, move |tx| {
        let check = |id: &String| {
            let node = tx.get::<v1::PlanNode>(id).expect("step");
            gate::check_design_gate(tx, node, &[]).is_ok()
        };
        Ok(ids.iter().map(check).collect::<Vec<bool>>())
    })
    .await
    .expect("admission");

    for ((id, kind, files), admitted) in steps.iter().zip(&admitted) {
        let is_ui = !matches!(files, Files::Nothing | Files::PlainLock);
        let Some(row) = rows.get(id.as_str()) else {
            assert!(!is_ui && *kind == Review::None, "{id} is missing");
            assert!(admitted, "{id}");
            continue;
        };
        assert_eq!(block_of(row), expected_block(*kind, *files), "{id}");
        assert_eq!(row.block.is_none(), *admitted, "{id}");
        assert_eq!(row.required, is_ui, "{id}");
        assert_eq!(row.ui_scopes.is_empty(), !is_ui, "{id}");
        assert!(!row.unverified, "{id}");
        assert_eq!(row.step_changed, *kind == Review::EarlierRevision, "{id}");
        assert_eq!(state_of(row), workspace.gate_state(id).await, "{id}");
    }

    assert!(workspace.launch(None).await.is_empty());
    for ((id, ..), admitted) in steps.iter().zip(admitted) {
        assert_eq!(workspace.is_running(id), admitted, "{id}");
    }
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_pending_design_blocks_a_step_only_once_it_has_ui_files() {
    let workspace = Workspace::new("gate-list-optional", &DESIGNS);
    let captured = workspace.capture(KEPT);
    for id in ["optional", "optional-ui"] {
        add_step(&workspace, id, Files::PlainLock).await;
        attach(&workspace, id, KEPT, &captured).await;
    }
    add_lock(&workspace, "optional-ui", "web/optional/Map.tsx".into()).await;

    let rows = all_rows(&workspace, "optional").await;
    let [plain, ui] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    assert_eq!((block_of(plain), plain.required), (None, false));
    assert_eq!(state_of(plain), DesignGateState::Pending);
    assert_eq!(block_of(ui), Some(DesignGateBlock::AwaitingReview));
    assert!(ui.required);

    for id in ["optional", "optional-ui"] {
        assert!(workspace.launch(Some(id)).await.is_empty());
    }
    assert!(workspace.is_running("optional"));
    assert!(!workspace.is_running("optional-ui"));
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn declared_ui_files_need_a_design_without_any_lock() {
    let workspace = Workspace::new("gate-list-declared", &[]);
    add_step(&workspace, "declared", Files::Declared).await;
    let rows = all_rows(&workspace, "declared").await;
    let [row] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    assert_eq!(block_of(row), Some(DesignGateBlock::NoDesign));
    assert!(row.required);
    assert_eq!(row.ui_scopes, [declared_file("declared")]);
    assert!(workspace.launch(Some("declared")).await.is_empty());
    assert!(!workspace.is_running("declared"));
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_design_over_the_page_budget_is_unverified_and_not_blocked() {
    let workspace = Workspace::new("gate-list-budget", &[]);
    workspace.write("assets/logo.png", "");
    std::fs::File::options()
        .write(true)
        .open(workspace.root.join("assets/logo.png"))
        .and_then(|file| file.set_len(9 * 1024 * 1024))
        .expect("sparse image");
    for index in 0..4 {
        let path = format!("design-{index}.akd");
        let source = format!(
            "frame \"Page {index}\" id=\"home\" w=100 h=100 {{\n  image \"logo\" id=\"i0\" w=10 h=10\n}}\n"
        );
        workspace.write(&path, &source);
        let captured = workspace.capture(&path);
        let id = format!("large-{index}");
        add_step(&workspace, &id, Files::UiLock).await;
        attach_approved(&workspace, &id, &path, &captured).await;
    }
    let rows = all_rows(&workspace, "large-").await;
    assert_eq!(rows.len(), 4);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.unverified, index == 3, "{index}");
        assert_eq!(block_of(row), None, "{index}");
    }
    let alone = page(&workspace, "large-3", 1, "").await.expect("page");
    assert!(!alone.rows[0].unverified, "each page has its own budget");
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn each_decision_announces_the_gate_once() {
    let workspace = Workspace::new("gate-list-events", &DESIGNS);
    let captured = workspace.capture(KEPT);
    add_step(&workspace, "decided", Files::UiLock).await;
    let announced = || {
        count(
            &workspace.daemon,
            "SELECT COUNT(*) FROM event_log WHERE aggregate_kind = 'design_gates' AND aggregate_id = 'decided'",
        )
    };
    assert_eq!(announced(), 0);
    attach(&workspace, "decided", KEPT, &captured).await;
    assert_eq!(announced(), 1, "attach");
    workspace
        .approve("decided", &captured)
        .await
        .expect("approve");
    assert_eq!(announced(), 2, "approve");
    send_back(&workspace, "decided", 1).await;
    assert_eq!(announced(), 3, "ask for changes");
    let skipped = skip(&workspace, "decided").await;
    assert_eq!(announced(), 4, "skip");
    send_back(&workspace, "decided", skipped).await;
    assert_eq!(announced(), 5, "undo the skip");
    workspace.daemon.shutdown();
}
