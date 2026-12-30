// SPDX-License-Identifier: AGPL-3.0-only
//! Which changes in a workspace close the gate, at each step that opens it.

use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::design::gate::record_workspace_roots;
use akort_proto::v1::{self, DesignGateState, IssueCode};

use super::super::adopt_gate::{code, gate_check, host, ui_lane};
use super::support::Workspace;

const PAGE: &str = "design/pages/home.akd";
const TOKENS: &str = "tokens \"Base\" modes=[light] {\n  color bg = #ffffff\n}\n";
const FILES: [(&str, &str); 6] = [
    ("design/akdesign.toml", "name = \"demo\"\n"),
    (
        PAGE,
        "use \"tokens/base.akd\" as tok\nframe \"Home\" id=\"home\" w=100 h=100 {\n  image \"logo\" id=\"i0\" w=10 h=10\n}\n",
    ),
    ("design/tokens/base.akd", TOKENS),
    ("design/assets/logo.png", "logo"),
    ("design/assets/unused.png", "unused"),
    ("design/pages/other.akd", "not even a design"),
];

/// What a file holds from now on; `None` removes it.
type Change = (&'static str, Option<&'static str>);

const CLOSING: [Change; 8] = [
    (
        "design/tokens/base.akd",
        Some("tokens \"Base\" modes=[light] {\n  color bg = #000000\n}\n"),
    ),
    ("design/assets/logo.png", None),
    ("design/assets/unused.png", None),
    ("design/pages/akdesign.toml", Some("name = \"nearer\"\n")),
    ("design/pages/home.akdesign", Some("twin of the page")),
    ("design/tokens/base.akdesign", Some("twin of the component")),
    ("design/preservation/fig-envelope.json", Some("{}")),
    ("design/assets/logo.webp", Some("same stem")),
];

const UNRELATED: [Change; 5] = [
    ("README.md", Some("new")),
    ("design/pages/other.akd", Some("edited")),
    ("design/pages/new.akd", Some("new")),
    ("design/assets/unused.png", Some("edited")),
    ("akdesign.toml", Some("name = \"outer\"\n")),
];

/// Makes the change and returns what takes it back.
fn apply(workspace: &Workspace, (path, content): Change) -> impl FnOnce() + use<> {
    let path = workspace.root.join(path);
    let folder = path.parent().expect("parent").to_owned();
    let is_new_folder = !folder.exists();
    let before = path
        .exists()
        .then(|| std::fs::read(&path).expect("read before"));
    match content {
        Some(content) => {
            std::fs::create_dir_all(&folder).expect("folder");
            std::fs::write(&path, content).expect("change");
        }
        None => std::fs::remove_file(&path).expect("remove"),
    }
    move || {
        match before {
            Some(before) => std::fs::write(&path, before).expect("restore"),
            None => std::fs::remove_file(&path).expect("remove again"),
        }
        if is_new_folder {
            std::fs::remove_dir(&folder).expect("remove folder");
        }
    }
}

#[tokio::test]
async fn a_change_that_affects_the_design_closes_every_step() {
    let workspace = Workspace::new("gate-changes", &FILES);
    let captured = workspace.capture(PAGE);
    ui_lane(&workspace.daemon, "admitted").await;
    ui_lane(&workspace.daemon, "attached").await;
    workspace
        .commit_attach("attached", PAGE, &captured)
        .await
        .expect("attach");
    workspace.approved_lane("approved", PAGE, &captured).await;

    for change in CLOSING {
        let name = change.0;
        assert_eq!(
            workspace.gate_state("approved").await,
            DesignGateState::Approved,
            "before {name}"
        );
        let undo = apply(&workspace, change);
        assert_every_step_is_closed(&workspace, &captured, name).await;
        undo();
    }
    assert_every_step_opens(&workspace, &captured).await;
}

#[tokio::test]
async fn an_unrelated_change_closes_nothing() {
    let workspace = Workspace::new("gate-unrelated", &FILES);
    let captured = workspace.capture(PAGE);
    ui_lane(&workspace.daemon, "admitted").await;
    ui_lane(&workspace.daemon, "attached").await;
    workspace
        .commit_attach("attached", PAGE, &captured)
        .await
        .expect("attach");
    workspace.approved_lane("approved", PAGE, &captured).await;
    for change in UNRELATED {
        let _undo = apply(&workspace, change);
        gate_check(&workspace.daemon, "approved")
            .await
            .expect(change.0);
    }
    assert_every_step_opens(&workspace, &captured).await;
}

async fn assert_every_step_is_closed(
    workspace: &Workspace,
    captured: &akort_design_host::CapturedDesign,
    why: &str,
) {
    let attach = workspace
        .commit_attach("admitted", PAGE, captured)
        .await
        .expect_err(why);
    assert_eq!(code(&attach), Some(IssueCode::RevisionConflict), "{why}");
    let approval = workspace
        .approve("attached", captured)
        .await
        .expect_err(why);
    assert_eq!(code(&approval), Some(IssueCode::RevisionConflict), "{why}");
    assert!(workspace.launch(Some("approved")).await.is_empty(), "{why}");
    assert!(!workspace.is_running("approved"), "{why}");
    let admission = gate_check(&workspace.daemon, "approved")
        .await
        .expect_err(why);
    assert_eq!(code(&admission), Some(IssueCode::GateBlocked), "{why}");
    let state = workspace.gate_state("approved").await;
    assert_eq!(state, DesignGateState::Pending, "{why}");
}

#[tokio::test]
async fn a_workspace_configured_elsewhere_closes_every_step_until_it_is_back() {
    let workspace = Workspace::new("gate-moved", &FILES);
    assert_a_move_closes_every_step(workspace, "moved").await;
}

/// Launch prefers the configured folder, so an unchanged repo binding to the old one must not keep the gate open.
#[tokio::test]
async fn a_repo_binding_does_not_hide_that_the_workspace_moved() {
    let workspace = Workspace::new("gate-moved-bound", &FILES);
    workspace.bind_repo(&workspace.root).await;
    assert_a_move_closes_every_step(workspace, "moved beside a repo binding").await;
}

async fn assert_a_move_closes_every_step(mut workspace: Workspace, why: &str) {
    let captured = workspace.capture(PAGE);
    ui_lane(&workspace.daemon, "admitted").await;
    ui_lane(&workspace.daemon, "attached").await;
    workspace
        .commit_attach("attached", PAGE, &captured)
        .await
        .expect("attach");
    workspace.approved_lane("approved", PAGE, &captured).await;

    let old = workspace.root.clone();
    let new = workspace.dir.path().join("moved");
    for (path, content) in FILES {
        let path = new.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, content).expect("copy");
    }
    workspace.restart(Some(&new));
    assert!(old.join(PAGE).exists());
    assert_every_step_is_closed(&workspace, &captured, why).await;

    workspace.restart(Some(&old));
    assert_every_step_opens(&workspace, &captured).await;
}

#[tokio::test]
async fn a_workspace_that_is_no_longer_configured_closes_every_step() {
    let mut workspace = Workspace::new("gate-removed", &FILES);
    let captured = workspace.capture(PAGE);
    ui_lane(&workspace.daemon, "admitted").await;
    ui_lane(&workspace.daemon, "attached").await;
    workspace
        .commit_attach("attached", PAGE, &captured)
        .await
        .expect("attach");
    workspace.approved_lane("approved", PAGE, &captured).await;
    workspace.restart(None);
    assert_every_step_is_closed(&workspace, &captured, "removed").await;
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_missing_or_unreadable_record_of_the_workspaces_closes_every_step() {
    let workspace = Workspace::new("gate-roots-row", &FILES);
    let captured = workspace.capture(PAGE);
    ui_lane(&workspace.daemon, "admitted").await;
    ui_lane(&workspace.daemon, "attached").await;
    workspace
        .commit_attach("attached", PAGE, &captured)
        .await
        .expect("attach");
    workspace.approved_lane("approved", PAGE, &captured).await;

    for (why, change) in [
        (
            "unreadable",
            "UPDATE meta SET value = '{' WHERE key = 'design.workspace_roots'",
        ),
        (
            "missing",
            "DELETE FROM meta WHERE key = 'design.workspace_roots'",
        ),
    ] {
        let changed = host(&workspace.daemon, move |tx| {
            Ok(tx.sql.execute(change, []).expect("change row"))
        })
        .await;
        assert_eq!(changed.expect("host"), 1, "{why}");
        assert_every_step_is_closed(&workspace, &captured, why).await;
    }
    let workspaces = workspace.daemon.workspaces().cloned();
    host(&workspace.daemon, move |tx| {
        record_workspace_roots(tx.sql, workspaces.as_deref())
    })
    .await
    .expect("record again");
    assert_every_step_opens(&workspace, &captured).await;
}

async fn assert_every_step_opens(
    workspace: &Workspace,
    captured: &akort_design_host::CapturedDesign,
) {
    workspace
        .commit_attach("admitted", PAGE, captured)
        .await
        .expect("attach");
    workspace
        .approve("attached", captured)
        .await
        .expect("approve");
    assert_eq!(
        workspace.gate_state("approved").await,
        DesignGateState::Approved
    );
    assert!(workspace.launch(Some("approved")).await.is_empty());
    assert!(workspace.is_running("approved"));
    workspace.daemon.shutdown();
}

/// Assigns `lanes` to an agent of another mission, whose own target folders are `targets`.
async fn run_from_another_mission(workspace: &Workspace, lanes: &[&str], targets: Vec<String>) {
    let lanes: Vec<String> = lanes.iter().map(|lane| (*lane).to_owned()).collect();
    host(&workspace.daemon, move |tx| {
        let agents = tx.internal_ref().agents.iter();
        let (agent_id, _) = agents
            .filter(|(_, meta)| meta.mission_id == ids::MISSION_SEARCH)
            .find(|(id, _)| {
                tx.get::<v1::Agent>(id)
                    .is_some_and(|agent| agent.state != Some(v1::AgentState::Running as i32))
            })
            .expect("idle agent of another mission");
        let agent_id = agent_id.clone();
        for lane in lanes {
            let mut node = tx.get::<v1::PlanNode>(&lane).cloned().expect("lane");
            node.owner.clone_from(&agent_id);
            tx.put(node);
        }
        for (ordinal, folder) in targets.iter().enumerate() {
            tx.sql
                .execute(
                    "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name)
                     VALUES (?1, ?2, ?3, 'other')",
                    rusqlite::params![ids::PROJECT_ATLAS, ordinal as i64, folder],
                )
                .expect("track folder");
        }
        let missions = &mut tx.internal().missions;
        missions
            .get_mut(ids::MISSION_SEARCH)
            .expect("other mission")
            .target_folders = targets;
        Ok(())
    })
    .await
    .expect("assign");
}

#[tokio::test]
async fn an_owner_whose_mission_works_in_another_folder_keeps_the_gate_closed() {
    let workspace = Workspace::new("gate-other-mission", &FILES);
    let captured = workspace.capture(PAGE);
    ui_lane(&workspace.daemon, "attached").await;
    workspace
        .commit_attach("attached", PAGE, &captured)
        .await
        .expect("attach");
    workspace.approved_lane("approved", PAGE, &captured).await;

    let elsewhere = workspace.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("folder");
    let elsewhere = elsewhere.to_str().expect("utf-8").to_owned();
    let lanes = ["attached", "approved"];
    run_from_another_mission(&workspace, &lanes, vec![elsewhere]).await;
    let approval = workspace
        .approve("attached", &captured)
        .await
        .expect_err("another folder");
    assert_eq!(code(&approval), Some(IssueCode::RevisionConflict));
    assert!(workspace.launch(Some("approved")).await.is_empty());
    assert!(!workspace.is_running("approved"));
    let admission = gate_check(&workspace.daemon, "approved")
        .await
        .expect_err("another folder");
    assert_eq!(code(&admission), Some(IssueCode::GateBlocked));
    let state = workspace.gate_state("approved").await;
    assert_eq!(state, DesignGateState::Pending);

    run_from_another_mission(&workspace, &lanes, Vec::new()).await;
    let state = workspace.gate_state("approved").await;
    assert_eq!(state, DesignGateState::Approved);
    workspace
        .approve("attached", &captured)
        .await
        .expect("same folder");
    assert!(workspace.launch(Some("approved")).await.is_empty());
    assert!(workspace.is_running("approved"));
    workspace.daemon.shutdown();
}
