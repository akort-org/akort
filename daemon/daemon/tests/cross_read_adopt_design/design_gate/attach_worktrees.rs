// SPDX-License-Identifier: AGPL-3.0-only
//! Agents attaching designs from their own or shared worktrees, including fence checks at commit.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use akort_daemon_kernel::error::Rejection;
use akort_daemon_kernel::state::{AgentCheckout, CheckoutState};
use akort_daemon_workspace::design::source::RootedFs;
use akort_design_host::{Companions, capture};
use akort_proto::v1::{self, IssueCode};

use super::super::adopt_gate::{code, host};
use super::attach_agents::{LANE, LEAD, OTHER_LEAD, WORKER, admit, commit, workspace};
use super::support::{Workspace, attach_request};

const WORKTREE_ONLY_PATH: &str = "design/screens/worktree_only.akd";
const WORKTREE_ONLY_BODY: &str = "artboard \"Tree\" id=\"tree\" w=120 h=80 {\n}\n";
const WORKTREE_CHANGED_REASON: &str =
    "your worktree changed while the design was read; attach it again";

fn make_worktree_dir(
    workspace: &Workspace,
    name: &str,
    subpath: Option<&str>,
) -> (PathBuf, PathBuf) {
    let root = workspace.dir.path().join(name);
    let cwd = match subpath {
        Some(sub) => root.join(sub),
        None => root.clone(),
    };
    std::fs::create_dir_all(&cwd).expect("worktree dir");
    #[cfg(unix)]
    let root = std::fs::canonicalize(root).expect("canonical worktree root");
    #[cfg(unix)]
    let cwd = std::fs::canonicalize(cwd).expect("canonical worktree cwd");
    (root, cwd)
}

fn write_design(cwd: &Path, path: &str, content: &str) -> String {
    let manifest = cwd.join("design/akdesign.toml");
    std::fs::create_dir_all(manifest.parent().expect("manifest parent")).expect("manifest dir");
    std::fs::write(&manifest, "name = \"demo\"\n").expect("write manifest");
    let full = cwd.join(path);
    std::fs::create_dir_all(full.parent().expect("design parent")).expect("design dir");
    std::fs::write(&full, content).expect("write design");
    let fs = RootedFs::open(cwd).expect("open worktree");
    capture(&fs, path, Companions::default())
        .expect("capture worktree design")
        .bundle
        .digest()
}

async fn set_checkout(
    workspace: &Workspace,
    agent_id: &'static str,
    checkout: Option<AgentCheckout>,
) {
    host(&workspace.daemon, move |tx| {
        let meta = tx.internal().agents.get_mut(agent_id).expect("agent meta");
        meta.checkout = checkout;
        meta.checkout_from = None;
        Ok(())
    })
    .await
    .expect("set checkout");
}

async fn set_checkout_from(workspace: &Workspace, agent_id: &'static str, owner_id: &'static str) {
    host(&workspace.daemon, move |tx| {
        let meta = tx.internal().agents.get_mut(agent_id).expect("agent meta");
        meta.checkout = None;
        meta.checkout_from = Some(owner_id.into());
        Ok(())
    })
    .await
    .expect("set checkout_from");
}

fn ready_checkout(root: &Path, cwd: &Path, generation: u64) -> AgentCheckout {
    AgentCheckout {
        state: CheckoutState::Ready,
        generation,
        path: root.to_str().expect("utf-8").to_owned(),
        cwd: cwd.to_str().expect("utf-8").to_owned(),
        ..Default::default()
    }
}

fn assert_worktree_conflict(refused: &Rejection, what: &str) {
    assert_eq!(code(refused), Some(IssueCode::RevisionConflict), "{what}");
    assert_eq!(
        refused
            .issue()
            .provider
            .as_ref()
            .map(|p| p.reason_code.as_str()),
        Some(WORKTREE_CHANGED_REASON),
        "{what}"
    );
}

#[tokio::test]
async fn a_file_only_in_the_agents_worktree_is_captured_with_its_digest() {
    let workspace = workspace("agent-attach-worktree-only").await;
    let (wt_root, wt_cwd) = make_worktree_dir(&workspace, "wt-worker", None);
    let expected_digest = write_design(&wt_cwd, WORKTREE_ONLY_PATH, WORKTREE_ONLY_BODY);
    assert!(
        !workspace.root.join(WORKTREE_ONLY_PATH).exists(),
        "mission folder does not have the file"
    );
    set_checkout(
        &workspace,
        WORKER,
        Some(ready_checkout(&wt_root, &wt_cwd, 1)),
    )
    .await;

    let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
    let admitted = admit(&workspace, WORKER, &request).await;
    assert!(admitted.result.is_ok(), "admit from worktree");
    commit(&workspace, request, admitted)
        .await
        .expect("commit from worktree");

    let stored_digest = workspace.daemon.read(|state| {
        state
            .get::<v1::Artifact>(&format!("{LANE}@1"))
            .expect("artifact row")
            .digest
            .clone()
    });
    assert_eq!(stored_digest, format!("sha256:{expected_digest}"));
    assert_eq!(workspace.attached(), 1);
    assert_eq!(workspace.stored(), ["blob"]);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_worktree_project_in_a_subfolder_captures_from_its_cwd() {
    let workspace = workspace("agent-attach-worktree-subfolder").await;
    let (wt_root, wt_cwd) = make_worktree_dir(&workspace, "wt-sub", Some("packages/app"));
    let expected_digest = write_design(&wt_cwd, WORKTREE_ONLY_PATH, WORKTREE_ONLY_BODY);
    set_checkout(&workspace, LEAD, Some(ready_checkout(&wt_root, &wt_cwd, 1))).await;

    let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
    let admitted = admit(&workspace, LEAD, &request).await;
    assert!(admitted.result.is_ok(), "admit from subfolder cwd");
    commit(&workspace, request, admitted)
        .await
        .expect("commit from subfolder cwd");

    let stored_digest = workspace.daemon.read(|state| {
        state
            .get::<v1::Artifact>(&format!("{LANE}@1"))
            .expect("artifact row")
            .digest
            .clone()
    });
    assert_eq!(stored_digest, format!("sha256:{expected_digest}"));
    assert_eq!(workspace.attached(), 1);
    assert_eq!(workspace.stored(), ["blob"]);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_sharer_captures_from_its_owners_worktree() {
    let workspace = workspace("agent-attach-worktree-sharer").await;
    let (wt_root, wt_cwd) = make_worktree_dir(&workspace, "wt-lead", None);
    let expected_digest = write_design(&wt_cwd, WORKTREE_ONLY_PATH, WORKTREE_ONLY_BODY);
    set_checkout(&workspace, LEAD, Some(ready_checkout(&wt_root, &wt_cwd, 1))).await;
    set_checkout_from(&workspace, WORKER, LEAD).await;

    let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
    let admitted = admit(&workspace, WORKER, &request).await;
    assert!(admitted.result.is_ok(), "admit for sharer");
    commit(&workspace, request, admitted)
        .await
        .expect("commit for sharer");

    let stored_digest = workspace.daemon.read(|state| {
        state
            .get::<v1::Artifact>(&format!("{LANE}@1"))
            .expect("artifact row")
            .digest
            .clone()
    });
    assert_eq!(stored_digest, format!("sha256:{expected_digest}"));
    assert_eq!(workspace.attached(), 1);
    assert_eq!(workspace.stored(), ["blob"]);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_non_ready_checkout_refuses_attach_without_reading_or_staging() {
    let workspace = workspace("agent-attach-worktree-not-ready").await;
    let (wt_root, wt_cwd) = make_worktree_dir(&workspace, "wt-not-ready", None);
    write_design(&wt_cwd, WORKTREE_ONLY_PATH, WORKTREE_ONLY_BODY);
    let captures = workspace.count_captures();

    for state in [
        CheckoutState::Provisioning,
        CheckoutState::Removing,
        CheckoutState::Removed,
        CheckoutState::Failed,
    ] {
        let mut checkout = ready_checkout(&wt_root, &wt_cwd, 1);
        checkout.state = state;
        set_checkout(&workspace, WORKER, Some(checkout)).await;

        let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
        let admitted = admit(&workspace, WORKER, &request).await;
        assert!(admitted.result.is_err(), "{state:?} must refuse");
    }

    assert_eq!(captures.load(Ordering::SeqCst), 0);
    assert_eq!(workspace.attached(), 0);
    assert!(workspace.stored().is_empty());
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_changed_generation_owner_cwd_or_state_before_commit_is_a_conflict_with_no_leaks() {
    let workspace = workspace("agent-attach-worktree-fence-conflict").await;
    let (wt_root, wt_cwd) = make_worktree_dir(&workspace, "wt-a", None);
    let (wt_root_b, wt_cwd_b) = make_worktree_dir(&workspace, "wt-b", None);
    write_design(&wt_cwd, WORKTREE_ONLY_PATH, WORKTREE_ONLY_BODY);
    write_design(&wt_cwd_b, WORKTREE_ONLY_PATH, WORKTREE_ONLY_BODY);

    // 1. Generation changed between admit and commit.
    set_checkout(
        &workspace,
        WORKER,
        Some(ready_checkout(&wt_root, &wt_cwd, 1)),
    )
    .await;
    let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
    let admitted = admit(&workspace, WORKER, &request).await;
    assert!(admitted.result.is_ok());
    assert_eq!(workspace.stored(), ["claim", "data"]);
    set_checkout(
        &workspace,
        WORKER,
        Some(ready_checkout(&wt_root, &wt_cwd, 2)),
    )
    .await;
    let refused = commit(&workspace, request, admitted)
        .await
        .expect_err("generation change");
    assert_worktree_conflict(&refused, "generation changed");
    assert_eq!(workspace.attached(), 0);
    assert!(workspace.stored().is_empty());

    // 2. Cwd changed between admit and commit.
    set_checkout(
        &workspace,
        WORKER,
        Some(ready_checkout(&wt_root, &wt_cwd, 2)),
    )
    .await;
    let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
    let admitted = admit(&workspace, WORKER, &request).await;
    assert!(admitted.result.is_ok());
    set_checkout(
        &workspace,
        WORKER,
        Some(ready_checkout(&wt_root_b, &wt_cwd_b, 2)),
    )
    .await;
    let refused = commit(&workspace, request, admitted)
        .await
        .expect_err("cwd change");
    assert_worktree_conflict(&refused, "cwd changed");
    assert_eq!(workspace.attached(), 0);
    assert!(workspace.stored().is_empty());

    // 3. Checkout owner changed between admit and commit (sharer switched to another owner).
    set_checkout(&workspace, LEAD, Some(ready_checkout(&wt_root, &wt_cwd, 1))).await;
    set_checkout(
        &workspace,
        OTHER_LEAD,
        Some(ready_checkout(&wt_root, &wt_cwd, 1)),
    )
    .await;
    set_checkout_from(&workspace, WORKER, LEAD).await;
    let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
    let admitted = admit(&workspace, WORKER, &request).await;
    assert!(admitted.result.is_ok());
    set_checkout_from(&workspace, WORKER, OTHER_LEAD).await;
    let refused = commit(&workspace, request, admitted)
        .await
        .expect_err("owner change");
    assert_worktree_conflict(&refused, "owner changed");
    assert_eq!(workspace.attached(), 0);
    assert!(workspace.stored().is_empty());

    // 4. Checkout moved to Removing before commit (cleanup won the race).
    set_checkout(
        &workspace,
        WORKER,
        Some(ready_checkout(&wt_root, &wt_cwd, 3)),
    )
    .await;
    let request = attach_request(LANE, WORKTREE_ONLY_PATH, "");
    let admitted = admit(&workspace, WORKER, &request).await;
    assert!(admitted.result.is_ok());
    let mut removing = ready_checkout(&wt_root, &wt_cwd, 3);
    removing.state = CheckoutState::Removing;
    set_checkout(&workspace, WORKER, Some(removing)).await;
    let refused = commit(&workspace, request, admitted)
        .await
        .expect_err("removing");
    assert_worktree_conflict(&refused, "checkout removing");
    assert_eq!(workspace.attached(), 0);
    assert!(workspace.stored().is_empty());

    workspace.daemon.shutdown();
}
