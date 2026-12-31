//! T24 and T12: agents attach designs that only their own worktree has, and Run ready starts a step with an approved one.
//!
//! [`super::removal`] uses the step and the attach of this file.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::session::RuntimeClass::PerSessionSubprocess;
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_workspace::design::source::RootedFs;
use akort_design_host::{Companions, capture};
use akort_proto::v1;

use super::Member;
use super::rig::Rig;
use crate::common::{assert_accepted, count, meta, mission, node, node_revision};

pub(super) const STEP: &str = "lifecycle-step";
const REPO: &str = "lifecycle";
const DESIGN: &str = "design/screens/map.akd";
const LAUNCHED: &str = "These plan nodes you own were launched";

/// Writes a small design below `folder`; another `title` makes another digest.
pub(super) fn write_design(folder: &Path, title: &str) {
    let body = format!("artboard \"{title}\" id=\"home\" w=100 h=100 {{\n}}\n");
    std::fs::create_dir_all(folder.join("design/screens")).expect("create dir");
    std::fs::write(folder.join("design/akdesign.toml"), "name = \"demo\"\n").expect("manifest");
    std::fs::write(folder.join(DESIGN), body).expect("design");
}

/// The digest of the design as it lies in `folder`.
pub(super) fn digest_in(folder: &Path) -> String {
    let files = RootedFs::open(folder).expect("open the folder");
    let captured = capture(&files, DESIGN, Companions::default()).expect("capture");
    captured.bundle.digest()
}

/// Adds [`STEP`], which belongs to `owner` and changes a UI file, so that it needs a design.
pub(super) async fn add_step(rig: &Rig, owner: &Member) {
    let step = v1::PlanNode {
        id: STEP.to_owned(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        requires_pr: Some(false),
        ..Default::default()
    };
    let added = rig.daemon().plan_add_node(&owner.mission, REPO, step).await;
    added.expect("add the step");
    rig.submit(v1::EditNodeRequest {
        meta: meta(node(STEP), node_revision(rig.daemon(), STEP)),
        patch_ref: Some(v1::Ref {
            kind: "owner".to_owned(),
            id: owner.agent.clone(),
            ..Default::default()
        }),
    })
    .await;
    rig.submit(v1::GrantFilesRequest {
        meta: meta(node(STEP), node_revision(rig.daemon(), STEP)),
        repo_id: REPO.to_owned(),
        ownership_version: step_row(rig).ownership_version,
        paths: vec!["web/src/Map.tsx".to_owned()],
        batch_ref: None,
    })
    .await;
}

pub(super) fn step_row(rig: &Rig) -> v1::PlanNode {
    let row = rig
        .daemon()
        .read(|state| state.get::<v1::PlanNode>(STEP).cloned());
    row.expect("the step")
}

/// The agent as the MCP server knows it by its bearer.
pub(super) async fn caller(rig: &Rig, member: &Member) -> Actor {
    let (owner_epoch, pin_generation) = rig.daemon().read(|state| {
        let mission = state.internal.missions.get(&member.mission);
        let pin = state.get::<v1::Pin>(&member.agent);
        (
            mission.expect("mission").owner_epoch,
            pin.expect("pin").generation,
        )
    });
    let spec = MintTokenSpec {
        agent_id: member.agent.clone(),
        role_key: rig.agent_row(&member.agent).role_key,
        mission_id: member.mission.clone(),
        owner_epoch,
        pin_generation,
    };
    let authority = McpTokenAuthority::new().expect("a key");
    let minted = authority.mint_agent_token(rig.daemon(), spec).await;
    let bearer = minted.expect("a bearer");
    let actor = authority.verify_agent_token(rig.daemon(), bearer.bearer());
    actor.await.expect("a known agent")
}

/// What the tool `akort.attach_design` does with its arguments.
pub(super) async fn attach(
    daemon: Arc<AkortDaemon>,
    actor: Actor,
) -> Result<v1::Receipt, tonic::Status> {
    let mut meta = meta(node(STEP), 0).expect("meta");
    meta.device_id = actor.device.clone();
    daemon
        .attach_workspace_design(&actor, meta, DESIGN.to_owned())
        .await
}

pub(super) async fn attach_as(rig: &Rig, member: &Member) -> Result<v1::Receipt, tonic::Status> {
    let actor = caller(rig, member).await;
    attach(rig.daemon().clone(), actor).await
}

/// How many designs were attached, whatever was decided on them.
pub(super) fn attached(rig: &Rig) -> i64 {
    count(rig.daemon(), "SELECT COUNT(*) FROM design_approvals")
}

/// The digest that is stored for a revision of the step's design.
pub(super) fn stored_digest(rig: &Rig, revision: u64) -> String {
    let id = format!("{STEP}@{revision}");
    let row = rig
        .daemon()
        .read(|state| state.get::<v1::Artifact>(&id).cloned());
    let digest = row.expect("the stored design").digest;
    let digest = digest.strip_prefix("sha256:").expect("a sha256 digest");
    digest.to_owned()
}

/// The names of all files in the artifact folder, claims and unfinished data included.
pub(super) fn artifact_files(rig: &Rig) -> Vec<String> {
    let folder = rig.repo.dir().join("state/artifacts/sha256");
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("read the artifact folder: {error}"),
    };
    let names = entries.map(|entry| entry.expect("entry").file_name());
    let mut names: Vec<String> = names
        .map(|name| name.into_string().expect("utf8"))
        .collect();
    names.sort_unstable();
    names
}

async fn run_ready(rig: &Rig, of: &Member) {
    rig.submit(v1::RunReadyRequest {
        meta: meta(mission(&of.mission), 0),
        selection_ref: Some(v1::Ref {
            kind: "plan_nodes".to_owned(),
            id: STEP.to_owned(),
            ..Default::default()
        }),
    })
    .await;
}

fn is_running(rig: &Rig) -> bool {
    rig.daemon().read(|state| {
        let step = state.internal.nodes.get(STEP);
        step.expect("the step").running
    })
}

async fn spawn_at_work(rig: &Rig, parent: &Member, role: &str, task: &str) -> Member {
    let member = rig.spawn(parent, role, task).await;
    rig.turn(&member, task).await;
    member
}

async fn a_design_from_a_worktree_opens_the_step(rig: Rig, subfolder: &str) {
    let root = rig.isolated_mission("T24-GOAL").await;
    rig.end_turn(&root.agent, "ready").await;
    let lead = spawn_at_work(&rig, &root, "lead", "T24-LEAD").await;
    let other_lead = spawn_at_work(&rig, &root, "lead", "T24-OTHER-LEAD").await;
    let owner = spawn_at_work(&rig, &lead, "implementer", "T24-OWNER").await;
    let other = spawn_at_work(&rig, &lead, "implementer", "T24-OTHER").await;
    let stranger = rig.isolated_mission("T24-STRANGER").await;
    rig.turn(&stranger, "T24-STRANGER").await;
    add_step(&rig, &owner).await;
    let mut digests = Vec::new();
    for (member, title) in [
        (&lead, "Lead"),
        (&other_lead, "Other lead"),
        (&owner, "Owner"),
        (&other, "Other"),
        (&stranger, "Stranger"),
    ] {
        let cwd = rig.launch(member).cwd;
        assert_eq!(cwd, rig.worktree_path(member).join(subfolder));
        write_design(&cwd, title);
        let digest = digest_in(&cwd);
        assert!(!digests.contains(&digest), "every worktree has its own");
        digests.push(digest);
    }

    let files = artifact_files(&rig);
    for member in [&other_lead, &other, &stranger] {
        let refused = attach_as(&rig, member).await.expect_err("denied");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused}");
    }
    assert_eq!(attached(&rig), 0);
    assert_eq!(artifact_files(&rig), files);

    // The Lead comes last, so the design to approve lies in another worktree than the step's owner works in.
    for (revision, member) in [(1, &owner), (2, &lead)] {
        let receipt = attach_as(&rig, member).await.expect("an answer");
        assert_accepted(&receipt);
        assert_eq!(receipt.revision, revision);
        let digest = digest_in(&rig.launch(member).cwd);
        assert_eq!(stored_digest(&rig, revision), digest);
    }
    assert_eq!(attached(&rig), 2);
    rig.assert_project_untouched();

    rig.work_off(&root.mission).await;
    run_ready(&rig, &root).await;
    assert!(!is_running(&rig), "nobody has approved the design");
    rig.submit(v1::ApproveDesignRequest {
        meta: meta(node(STEP), step_row(&rig).structural_revision),
        artifact_revision: 2,
        content_digest: stored_digest(&rig, 2),
    })
    .await;
    run_ready(&rig, &root).await;
    assert!(is_running(&rig));

    let told = rig.turn(&owner, LAUNCHED).await;
    assert!(told.text.contains(STEP), "{}", told.text);
    rig.work_off(&root.mission).await;
    assert_eq!(rig.times_told(&owner, LAUNCHED), 1);
    rig.assert_project_untouched();
}

#[tokio::test]
async fn t24_t12_the_lead_and_the_owner_attach_from_their_worktrees_and_the_step_starts() {
    let rig = Rig::new(PerSessionSubprocess).await;
    a_design_from_a_worktree_opens_the_step(rig, "").await;
}

#[tokio::test]
async fn t24_t12_the_same_for_a_project_in_a_subfolder() {
    let rig = Rig::in_subfolder(PerSessionSubprocess, "apps/web").await;
    a_design_from_a_worktree_opens_the_step(rig, "apps/web").await;
}
