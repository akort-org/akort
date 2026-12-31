//! T52: a worktree that somebody deleted is created again on its branch, and no session works on in the old one.

use std::path::{Path, PathBuf};

use akort_daemon_kernel::session::RuntimeClass::{self, Multiplexed, PerSessionSubprocess};
use akort_daemon_kernel::state::{AgentCheckout, CheckoutState};
use akort_daemon_workspace::harness::workspace::ENV_CHECKOUT_FENCE;
use akort_proto::v1::AgentState;

use super::Member;
use super::rig::Rig;

const LOST: &str = "was deleted and was created again";

/// Work of an agent in its worktree: one commit, and one file that is not committed.
struct Before {
    checkout: AgentCheckout,
    tip: String,
    session_gen: i64,
}

async fn work_in(rig: &Rig, owner: &Member) -> Before {
    let checkout = rig.assert_checkout(owner, CheckoutState::Ready);
    let tip = rig
        .repo
        .commit(Path::new(&checkout.path), &[("work.txt", "work\n")]);
    rig.write(owner, "loose.txt", "loose\n");
    Before {
        checkout,
        tip,
        session_gen: rig.session(owner).await.session_gen,
    }
}

fn delete(checkout: &AgentCheckout) {
    std::fs::remove_dir_all(&checkout.path).expect("delete the worktree");
}

/// The worktree stands again where it was, on its branch at its tip and without what was not committed.
fn assert_created_again(rig: &Rig, owner: &Member, before: &Before) -> AgentCheckout {
    let now = rig.assert_checkout(owner, CheckoutState::Ready);
    let path = Path::new(&now.path);
    assert_eq!(now.path, before.checkout.path);
    assert_eq!(now.branch, before.checkout.branch);
    assert!(now.generation > before.checkout.generation, "{now:?}");
    let head = rig.repo.git(path, &["symbolic-ref", "--short", "HEAD"]);
    assert_eq!(head, before.checkout.branch);
    assert_eq!(rig.repo.git(path, &["rev-parse", "HEAD"]), before.tip);
    assert!(path.join("work.txt").exists());
    assert!(!path.join("loose.txt").exists());
    now
}

/// The agent's newest session was started in `checkout` as it is now, and what it writes lands there.
fn assert_works_in(rig: &Rig, member: &Member, owner: &Member, checkout: &AgentCheckout) {
    let launch = rig.launch(member);
    assert_eq!(launch.cwd, Path::new(&checkout.cwd));
    let fence = format!("{}:{}", owner.agent, checkout.generation);
    assert_eq!(launch.env[ENV_CHECKOUT_FENCE], fence);
    let file = format!("by-{}.txt", member.agent);
    rig.write(member, &file, "here\n");
    assert!(Path::new(&checkout.path).join(file).exists());
}

async fn a_warm_owner_and_a_sharer_move_to_the_new_folder(class: RuntimeClass) {
    let rig = Rig::new(class).await;
    let root = rig.isolated_mission("T52-GOAL").await;
    rig.end_turn(&root.agent, "ready").await;
    let sharer = rig.spawn(&root, "researcher", "T52-LOOK").await;
    rig.turn(&sharer, "T52-LOOK").await;
    assert_works_in(&rig, &sharer, &root, &rig.checkout(&root));
    rig.work_off(&root.mission).await;
    let (owner_session, sharer_session) = (rig.session(&root).await, rig.session(&sharer).await);
    if class == Multiplexed {
        let host = &owner_session.control_channel_uri;
        assert!(host.is_some());
        assert_eq!(&sharer_session.control_channel_uri, host, "one host");
    }
    assert_eq!(rig.launches(&root).len(), 1, "warm since its goal");
    let before = work_in(&rig, &root).await;
    delete(&before.checkout);

    rig.send(&root, "T52-ONE").await;
    rig.send(&root, "T52-TWO").await;
    let first = rig.turn(&root, "T52-ONE").await;

    let now = assert_created_again(&rig, &root, &before);
    assert_works_in(&rig, &root, &root, &now);
    assert!(first.text.contains(LOST), "{}", first.text);
    assert!(first.text.contains(&before.tip), "{}", first.text);
    assert!(!first.text.contains("T52-TWO"), "one message a turn");
    assert_eq!(rig.launches(&root).len(), 2);
    assert!(rig.session(&root).await.session_gen > before.session_gen);
    rig.end_turn(&root.agent, "one").await;
    rig.turn(&root, "T52-TWO").await;
    assert_eq!(rig.launches(&root).len(), 2, "the new session stays");
    rig.work_off(&root.mission).await;

    rig.send(&sharer, "T52-SHARER").await;
    rig.turn(&sharer, "T52-SHARER").await;
    assert_eq!(rig.launches(&sharer).len(), 2);
    assert!(rig.session(&sharer).await.session_gen > sharer_session.session_gen);
    assert_works_in(&rig, &sharer, &root, &now);
    rig.work_off(&root.mission).await;

    for (member, message) in [
        (&root, "T52-ONE"),
        (&root, "T52-TWO"),
        (&sharer, "T52-SHARER"),
    ] {
        assert_eq!(rig.times_told(member, message), 1, "{message}");
    }
    assert_eq!(rig.times_told(&root, LOST), 1);
    assert_eq!(rig.times_told(&sharer, LOST), 0, "only the owner is told");
    assert_eq!(rig.checkout(&root).generation, now.generation, "once");
    rig.assert_project_untouched();
}

#[tokio::test]
async fn t52_a_warm_owner_and_a_sharer_move_to_the_new_folder_per_session() {
    a_warm_owner_and_a_sharer_move_to_the_new_folder(PerSessionSubprocess).await;
}

#[tokio::test]
async fn t52_a_warm_owner_and_a_sharer_move_to_the_new_folder_on_a_shared_host() {
    a_warm_owner_and_a_sharer_move_to_the_new_folder(Multiplexed).await;
}

/// A child that has committed work and ended, with a session that is still warm.
async fn ended_child(rig: &Rig) -> (Member, Member, Before) {
    let root = rig.isolated_mission("T52-GOAL").await;
    rig.end_turn(&root.agent, "ready").await;
    let child = rig.spawn(&root, "implementer", "T52-TASK").await;
    rig.turn(&child, "T52-TASK").await;
    let before = work_in(rig, &child).await;
    rig.work_off(&root.mission).await;
    rig.state(&child, AgentState::Done).await;
    (root, child, before)
}

async fn a_daemon_restart_before_the_message_changes_nothing(class: RuntimeClass) {
    let mut rig = Rig::new(class).await;
    let (root, child, before) = ended_child(&rig).await;
    delete(&before.checkout);
    rig.reopen().await;

    rig.send(&child, "T52-AFTER").await;
    rig.turn(&child, "T52-AFTER").await;

    let now = assert_created_again(&rig, &child, &before);
    assert_works_in(&rig, &child, &child, &now);
    assert_eq!(rig.launches(&child).len(), 2);
    assert!(rig.session(&child).await.session_gen > before.session_gen);
    rig.work_off(&root.mission).await;
    assert_eq!(rig.times_told(&child, "T52-AFTER"), 1);
    assert_eq!(rig.times_told(&child, LOST), 1);
    assert_eq!(rig.times_told(&root, LOST), 1, "the parent hears of it too");
    rig.assert_project_untouched();
}

#[tokio::test]
async fn t52_a_daemon_restart_before_the_message_changes_nothing_per_session() {
    a_daemon_restart_before_the_message_changes_nothing(PerSessionSubprocess).await;
}

#[tokio::test]
async fn t52_a_daemon_restart_before_the_message_changes_nothing_on_a_shared_host() {
    a_daemon_restart_before_the_message_changes_nothing(Multiplexed).await;
}

#[tokio::test]
async fn t52_without_its_branch_the_worktree_fails_and_names_it() {
    let rig = Rig::new(PerSessionSubprocess).await;
    let (root, child, before) = ended_child(&rig).await;
    let (main, branch) = (rig.repo.main(), before.checkout.branch.as_str());
    delete(&before.checkout);
    rig.repo.git(main, &["worktree", "prune"]);
    rig.repo.git(main, &["branch", "-q", "-D", branch]);

    rig.send(&child, "T52-GONE").await;
    rig.state(&child, AgentState::Failed).await;
    let reason = format!("on branch {branch}: someone deleted the branch");
    rig.turn(&root, &reason).await;
    rig.work_off(&root.mission).await;

    let failed = rig.assert_checkout(&child, CheckoutState::Failed);
    let error = failed.error.expect("a reason");
    assert!(error.contains(&reason), "{error}");
    assert_eq!(rig.times_told(&root, &reason), 1);
    assert_eq!(rig.times_told(&child, "T52-GONE"), 0);
    assert_eq!(rig.launches(&child).len(), 1, "nothing was started");
    assert!(!Path::new(&before.checkout.path).exists());

    // A person brings the branch back, and the next message goes on from it.
    rig.repo.git(main, &["branch", branch, &before.tip]);
    rig.send(&child, "T52-BACK").await;
    rig.turn(&child, "T52-BACK").await;
    let now = assert_created_again(&rig, &child, &before);
    assert_works_in(&rig, &child, &child, &now);
    rig.work_off(&root.mission).await;
    rig.assert_project_untouched();
}

#[tokio::test]
async fn t52_a_stopped_agents_folder_is_left_alone_until_it_is_resumed() {
    let rig = Rig::new(PerSessionSubprocess).await;
    let root = rig.isolated_mission("T52-GOAL").await;
    rig.end_turn(&root.agent, "ready").await;
    let before = work_in(&rig, &root).await;
    rig.stop(&root).await;
    delete(&before.checkout);
    rig.send(&root, "T52-STOPPED").await;

    // Another mission's first turn shows that both workers have been at work since that message.
    let other = rig.isolated_mission("T52-OTHER").await;
    rig.turn(&other, "T52-OTHER").await;
    assert_eq!(rig.checkout(&root), before.checkout);
    assert!(!Path::new(&before.checkout.path).exists());
    assert_eq!(rig.delivered(&root).len(), 1);

    rig.resume(&root).await;
    rig.turn(&root, "T52-STOPPED").await;
    let now = assert_created_again(&rig, &root, &before);
    assert_works_in(&rig, &root, &root, &now);
    rig.work_off(&root.mission).await;
    assert_eq!(rig.times_told(&root, "T52-STOPPED"), 1);
    assert_eq!(rig.times_told(&root, LOST), 1);
    rig.assert_project_untouched();
}

/// Only after a restart: a warm session takes the message, because nothing looks at a person's worktree before a turn.
#[tokio::test]
async fn t52_a_deleted_worktree_of_a_person_fails_and_is_named() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let lane: PathBuf = rig.repo.worktree("lane");
    let root = rig.isolated_mission("T52-GOAL").await;
    rig.end_turn(&root.agent, "ready").await;
    let mut request = rig.spawn_request(&root, "implementer", "T52-ADOPTED");
    request.worktree_path = lane.to_str().expect("utf8").to_owned();
    let child = rig.spawn_as(request).await;
    rig.turn(&child, "T52-ADOPTED").await;
    let adopted = rig.assert_checkout(&child, CheckoutState::Ready);
    assert!(adopted.adopted);
    assert_eq!(Path::new(&adopted.path), lane);
    assert_works_in(&rig, &child, &child, &adopted);
    rig.work_off(&root.mission).await;
    std::fs::remove_dir_all(&lane).expect("delete the worktree");
    rig.reopen().await;

    rig.send(&child, "T52-GONE").await;
    rig.state(&child, AgentState::Failed).await;
    rig.turn(&root, &format!("agent {}): Failed", child.agent))
        .await;
    rig.work_off(&root.mission).await;

    let named = lane.to_str().expect("utf8");
    let told = rig.delivered(&root);
    let failure = told.iter().find(|text| text.contains("): Failed"));
    let failure = failure.expect("the failure");
    assert!(failure.contains(named), "{failure}");
    assert_eq!(rig.times_told(&child, "T52-GONE"), 0);
    assert_eq!(rig.launches(&child).len(), 1, "nothing was started");
    assert!(!lane.exists(), "a person's worktree is not created again");
    rig.assert_project_untouched();
}
