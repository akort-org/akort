//! T13, T15 and T17: who gets which worktree, which missions cannot have any, and what waits until one is ready.

use std::path::{Path, PathBuf};

use akort_daemon_kernel::session::RuntimeClass::PerSessionSubprocess;
use akort_daemon_kernel::state::CheckoutState;
use akort_daemon_workspace::harness::workspace::{
    ENV_CHECKOUT_FENCE, ENV_CHECKOUT_RW_DIRS, ENV_TARGET_FOLDERS, ENV_TRACKED_FOLDERS,
};
use akort_proto::v1::{self, AgentState, IssueCode, WorktreePolicy};

use super::Member;
use super::rig::Rig;
use crate::common::{agent_transcripts, assert_rejected, count};

const FOREIGN: &str = "something that is not its worktree is already there";

fn text(path: &Path) -> String {
    path.to_str().expect("utf8").to_owned()
}

/// The agent's newest session was started in its own `Ready` worktree, with exactly the extra folders `rw` writable.
fn assert_launched_in_own_worktree(rig: &Rig, member: &Member, rw: &[PathBuf]) {
    let checkout = rig.assert_checkout(member, CheckoutState::Ready);
    let launch = rig.launch(member);
    assert_eq!(launch.cwd, Path::new(&checkout.cwd));
    assert_eq!(rig.worktree_path(member), Path::new(&checkout.path));
    let writable: Vec<PathBuf> =
        serde_json::from_str(&launch.env[ENV_CHECKOUT_RW_DIRS]).expect("a list of folders");
    assert_eq!(writable, rw);
    let fence = format!("{}:{}", member.agent, checkout.generation);
    assert_eq!(launch.env[ENV_CHECKOUT_FENCE], fence);
    for folders in [ENV_TARGET_FOLDERS, ENV_TRACKED_FOLDERS] {
        assert_eq!(launch.env.get(folders), None, "the project stays closed");
    }
}

#[tokio::test]
async fn t13_two_implementers_edit_the_same_file_in_worktrees_of_their_own() {
    let rig = Rig::new(PerSessionSubprocess).await;
    let git_dir = [rig.repo.main().join(".git")];
    let root = rig.isolated_mission("T13-GOAL").await;
    rig.turn(&root, "T13-GOAL").await;
    assert_launched_in_own_worktree(&rig, &root, &git_dir);
    rig.end_turn(&root.agent, "planned").await;

    let left = rig.spawn(&root, "implementer", "T13-LEFT").await;
    let right = rig.spawn(&root, "implementer", "T13-RIGHT").await;
    let base = rig.repo.tip("HEAD");
    let mut work = Vec::new();
    for (child, task) in [(&left, "T13-LEFT"), (&right, "T13-RIGHT")] {
        rig.turn(child, task).await;
        assert_launched_in_own_worktree(&rig, child, &git_dir);
        let checkout = rig.checkout(child);
        let branch = format!("akort/{}/{}", child.mission, child.agent);
        assert_eq!(checkout.branch, branch);
        assert_eq!(checkout.base_sha.as_ref(), Some(&base));
        let cwd = rig.launch(child).cwd;
        let commit = rig.repo.commit(&cwd, &[("a.txt", task)]);
        work.push((child, task, cwd, branch, commit));
    }
    assert_ne!(work[0].2, work[1].2, "two folders");
    assert_ne!(work[0].3, work[1].3, "two branches");
    for (_, task, cwd, branch, commit) in &work {
        let file = std::fs::read_to_string(cwd.join("a.txt")).expect("read");
        assert_eq!(file, *task);
        assert_eq!(rig.repo.tip(branch), *commit);
        assert_eq!(rig.repo.tip(&format!("{branch}~1")), base);
    }
    rig.assert_project_untouched();

    rig.work_off(&root.mission).await;
    for (child, _, _, branch, _) in &work {
        rig.state(child, AgentState::Done).await;
        let named = format!("Branch: {branch}, base commit {base}");
        assert_eq!(rig.times_told(&root, &named), 1);
    }
}

#[tokio::test]
async fn t13_a_project_in_a_subfolder_works_in_that_subfolder_of_the_worktree() {
    let rig = Rig::in_subfolder(PerSessionSubprocess, "apps/web").await;
    let root = rig.isolated_mission("T13-SUBFOLDER").await;
    rig.turn(&root, "T13-SUBFOLDER").await;
    let worktree = rig.worktree_path(&root);
    let writable = [rig.repo.main().join(".git"), worktree.clone()];
    assert_launched_in_own_worktree(&rig, &root, &writable);
    let cwd = rig.launch(&root).cwd;
    assert_eq!(cwd, worktree.join("apps/web"));
    assert!(cwd.join("index.txt").exists());
    rig.assert_project_untouched();
}

/// Missions, agents, transcript rows and outbox rows.
fn row_counts(rig: &Rig) -> [usize; 6] {
    let transcript = agent_transcripts(rig.daemon()).len();
    let outbox = count(rig.daemon(), "SELECT COUNT(*) FROM outbox");
    rig.daemon().read(|state| {
        [
            state.rows::<v1::Mission>().len(),
            state.rows::<v1::Agent>().len(),
            state.internal.missions.len(),
            state.internal.agents.len(),
            transcript,
            usize::try_from(outbox).expect("a count"),
        ]
    })
}

#[tokio::test]
async fn t15_a_project_that_cannot_host_worktrees_is_refused_with_the_shared_option() {
    let rig = Rig::new(PerSessionSubprocess).await;
    let folder = |name: &str| {
        let folder = rig.repo.dir().join(name);
        std::fs::create_dir_all(&folder).expect("create dir");
        folder
    };
    let (plain, empty) = (folder("plain"), folder("empty"));
    rig.repo.git(&empty, &["init", "-q", "-b", "main"]);
    let (one, two) = (folder("main/one"), folder("main/two"));
    let linked = rig.repo.worktree("linked");
    let cases = [
        ("no repository", vec![plain], false),
        ("no commit", vec![empty], false),
        ("two folders", vec![one, two], true),
        ("a linked worktree", vec![linked], false),
    ];
    for (case, folders, as_targets) in cases {
        let tracked: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
        let project = rig.add_project(case, &tracked).await;
        let named: Vec<String> = folders.iter().map(|folder| text(folder)).collect();
        let request = |policy, goal| v1::CreateMissionRequest {
            target_folders: if as_targets {
                named.clone()
            } else {
                Vec::new()
            },
            ..rig.mission_request(&project, policy, goal)
        };
        let before = row_counts(&rig);

        let isolated = request(WorktreePolicy::IsolatedPerLane, "T15-GOAL");
        let refused = rig.ask(isolated).await;

        assert_rejected(&refused, IssueCode::GateBlocked);
        let provider = refused.issue.expect("issue").provider.expect("a reason");
        let reason = provider.reason_code;
        assert!(reason.contains("use a shared mission"), "{case}: {reason}");
        for folder in &named {
            assert!(reason.contains(folder.as_str()), "{case}: {reason}");
        }
        assert_eq!(refused.result, None, "{case}");
        assert_eq!(row_counts(&rig), before, "{case} leaves no row");

        // The option the reason names works.
        rig.submit(request(WorktreePolicy::SharedCheckout, ""))
            .await;
    }
}

#[tokio::test]
async fn t17_a_goal_and_a_message_wait_for_the_worktree() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    rig.pause_worktrees().await;
    let goal = rig.isolated_mission("T17-GOAL").await;
    let sent = rig.isolated_mission("").await;
    rig.send(&sent, "T17-SEND").await;

    rig.outbox_looked().await;
    for root in [&goal, &sent] {
        rig.assert_checkout(root, CheckoutState::Provisioning);
        rig.state(root, AgentState::Waiting).await;
        assert!(rig.launches(root).is_empty());
        assert!(rig.delivered(root).is_empty());
    }

    rig.resume_worktrees();
    for (root, message) in [(&goal, "T17-GOAL"), (&sent, "T17-SEND")] {
        rig.turn(root, message).await;
        assert_launched_in_own_worktree(&rig, root, &[rig.repo.main().join(".git")]);
        rig.work_off(&root.mission).await;
        assert_eq!(rig.launches(root).len(), 1);
        assert_eq!(rig.delivered(root).len(), 1);
    }
    rig.assert_project_untouched();
}

/// Holds the worktree worker back and deletes the worktree of an idle root.
async fn delete_worktree(rig: &mut Rig, root: &Member) {
    rig.pause_worktrees().await;
    std::fs::remove_dir_all(rig.worktree_path(root)).expect("delete the worktree");
}

/// The root waits for its worktree: nothing was started for it and nothing reached its warm session.
async fn assert_waits(rig: &Rig, root: &Member) {
    rig.outbox_looked().await;
    rig.assert_checkout(root, CheckoutState::Provisioning);
    assert!(!rig.worktree_path(root).exists());
    assert_eq!(rig.launches(root).len(), 1);
    assert_eq!(rig.delivered(root).len(), 1);
}

#[tokio::test]
async fn t17_a_wake_waits_for_the_worktree() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let root = rig.isolated_mission("T17-FIRST").await;
    rig.end_turn(&root.agent, "ready").await;
    let child = rig.spawn(&root, "implementer", "T17-TASK").await;
    rig.turn(&child, "T17-TASK").await;
    delete_worktree(&mut rig, &root).await;

    rig.end_turn(&child.agent, "T17-REPLY").await;
    assert_waits(&rig, &root).await;

    rig.resume_worktrees();
    rig.turn(&root, "T17-REPLY").await;
    assert_launched_in_own_worktree(&rig, &root, &[rig.repo.main().join(".git")]);
    assert_eq!(rig.launches(&root).len(), 2);
    rig.work_off(&root.mission).await;
    assert_eq!(rig.times_told(&root, "T17-REPLY"), 1);
    rig.assert_project_untouched();
}

#[tokio::test]
async fn t17_a_restart_waits_for_the_worktree() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let root = rig.isolated_mission("T17-FIRST").await;
    rig.end_turn(&root.agent, "ready").await;
    delete_worktree(&mut rig, &root).await;

    rig.restart(&root, v1::ContextPolicy::Fresh).await;
    assert_waits(&rig, &root).await;

    rig.resume_worktrees();
    rig.turn(&root, "Your session was restarted fresh").await;
    assert_launched_in_own_worktree(&rig, &root, &[rig.repo.main().join(".git")]);
    assert_eq!(rig.launches(&root).len(), 2);
    rig.work_off(&root.mission).await;
    rig.assert_project_untouched();
}

fn markers_with(rig: &Rig, member: &Member, text: &str) -> usize {
    let rows = rig.daemon().transcript_rows(&member.thread).expect("rows");
    let holds = |item: &&v1::TranscriptItem| match &item.body {
        Some(v1::transcript_item::Body::Marker(marker)) => marker.label.contains(text),
        _ => false,
    };
    rows.iter().filter(holds).count()
}

#[tokio::test]
async fn t17_a_failed_worktree_ends_the_child_once_and_a_message_tries_again() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let root = rig.isolated_mission("T17-FIRST").await;
    rig.end_turn(&root.agent, "ready").await;
    rig.pause_worktrees().await;
    let child = rig.spawn(&root, "implementer", "T17-TASK").await;
    let taken = rig.worktree_path(&child);
    std::fs::create_dir_all(&taken).expect("create dir");
    std::fs::write(taken.join("theirs.txt"), "theirs\n").expect("write");

    rig.resume_worktrees();
    rig.state(&child, AgentState::Failed).await;
    rig.turn(&root, FOREIGN).await;
    rig.work_off(&root.mission).await;

    let failed = rig.assert_checkout(&child, CheckoutState::Failed);
    assert!(failed.error.expect("a reason").contains(FOREIGN));
    let told = format!("agent {}): Failed", child.agent);
    assert_eq!(rig.times_told(&root, &told), 1);
    assert_eq!(rig.meta_of(&child.agent).terminal_seq, 1, "it ended once");
    assert_eq!(markers_with(&rig, &child, "This agent has no worktree"), 1);
    assert!(rig.launches(&child).is_empty());
    let kept = std::fs::read_to_string(taken.join("theirs.txt")).expect("read");
    assert_eq!(kept, "theirs\n");

    std::fs::remove_dir_all(&taken).expect("free the folder");
    rig.send(&child, "T17-AGAIN").await;
    rig.turn(&child, "T17-TASK").await;
    rig.end_turn(&child.agent, "task done").await;
    rig.turn(&child, "T17-AGAIN").await;
    assert_launched_in_own_worktree(&rig, &child, &[rig.repo.main().join(".git")]);
    rig.work_off(&root.mission).await;
    rig.state(&child, AgentState::Done).await;
    assert_eq!(rig.launches(&child).len(), 1);
    for text in ["T17-TASK", "T17-AGAIN"] {
        assert_eq!(rig.times_told(&child, text), 1, "{text}");
    }
    assert_eq!(
        rig.times_told(&root, &told),
        1,
        "the failure is not told again"
    );
    rig.assert_project_untouched();
}
