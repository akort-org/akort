//! T37 and T14: a worktree that is being removed, or is gone, against a message, a sharing spawn and a design attach.
//!
//! The owner ends its turn, a daemon restart leaves its session hibernated, and the archived mission makes the sweep
//! of akortd's own maintenance reserve the worktree. What happens between two git commands of a removal is tested in
//! `daemon/supervisor/src/checkouts/tests/removal.rs`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

use akort_daemon_kernel::session::HandleState;
use akort_daemon_kernel::session::RuntimeClass::PerSessionSubprocess;
use akort_daemon_kernel::state::{AgentCheckout, CheckoutState};
use akort_daemon_plan_engine::plan_engine::verify::VerifyConfig;
use akort_daemon_supervisor::maintenance::{MIN_MAINTENANCE_INTERVAL, spawn_maintenance};
use akort_daemon_workspace::harness::workspace::ENV_CHECKOUT_FENCE;
use akort_proto::v1::{self, AgentState, IssueCode};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::Member;
use super::designs::{
    STEP, add_step, artifact_files, attach, attach_as, attached, caller, digest_in, step_row,
    stored_digest, write_design,
};
use super::rig::{LIMIT, Rig};
use crate::common::{assert_accepted, assert_rejected, issue, meta, mission, node};

const OWN_FILE: &str = "own.txt";
const OWN_TEXT: &str = "own\n";
const WORK: &str = "T37-WORK";
const REMOVED: &str = "was removed after your work had ended";
const CHANGED: &str = "your worktree changed while the design was read; attach it again";

/// A Lead that has ended; its branch has a commit of its own, which the project's `main` has too.
struct Finished {
    root: Member,
    lead: Member,
    /// Ended as well and without a commit, so its worktree goes with the first sweep after the mission is archived.
    canary: Member,
    before: AgentCheckout,
    tip: String,
}

async fn finished_lead(rig: &mut Rig) -> Finished {
    let root = rig.isolated_mission("T37-GOAL").await;
    rig.end_turn(&root.agent, "ready").await;
    let lead = rig.spawn(&root, "lead", "T37-LEAD").await;
    rig.turn(&lead, "T37-LEAD").await;
    let canary = rig.spawn(&root, "implementer", "T37-CANARY").await;
    rig.turn(&canary, "T37-CANARY").await;
    let before = rig.assert_checkout(&lead, CheckoutState::Ready);
    let folder = Path::new(&before.path);
    write_design(folder, "Map");
    let tip = rig.repo.commit(folder, &[(OWN_FILE, OWN_TEXT)]);
    assert_ne!(before.base_sha.as_ref(), Some(&tip));
    rig.work_off(&root.mission).await;
    for member in [&lead, &canary] {
        rig.state(member, AgentState::Done).await;
    }
    let main = rig.repo.main();
    rig.repo
        .git(main, &["merge", "-q", "--no-edit", &before.branch]);
    rig.reopen().await;
    for member in [&lead, &canary] {
        let session = rig.session(member).await;
        assert_eq!(session.state, HandleState::Hibernated, "{session:?}");
    }
    Finished {
        root,
        lead,
        canary,
        before,
        tip,
    }
}

/// Akortd's maintenance at its shortest interval, in place of the rig's worktree worker.
struct Sweeping(JoinHandle<()>);

impl Sweeping {
    async fn start(rig: &mut Rig) -> Self {
        rig.pause_worktrees().await;
        Self(spawn_maintenance(
            rig.daemon().clone(),
            VerifyConfig::default(),
            MIN_MAINTENANCE_INTERVAL,
        ))
    }
}

impl Drop for Sweeping {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Lets git read the status of a worktree once and fails it from then on, by a clean filter on [`OWN_FILE`].
///
/// The sweep reads it before it reserves and the removal reads it again before it deletes anything, so the worktree
/// stays reserved and whole until [`Hold::release`].
struct Hold {
    armed: PathBuf,
}

impl Hold {
    fn arm(rig: &Rig, worktree: &Path) -> Self {
        let folder = rig.repo.dir().join("hold");
        std::fs::create_dir(&folder).expect("create dir");
        let (armed, looked) = (folder.join("armed"), folder.join("looked"));
        let clean = format!(
            "if [ -e '{}' ] && ! mkdir '{}' 2>/dev/null; then exit 1; fi; cat",
            armed.display(),
            looked.display()
        );
        let main = rig.repo.main();
        for (key, value) in [
            ("filter.hold.clean", clean.as_str()),
            ("filter.hold.smudge", "cat"),
            ("filter.hold.required", "true"),
        ] {
            rig.repo.git(main, &["config", key, value]);
        }
        let info = main.join(".git/info");
        std::fs::create_dir_all(&info).expect("create dir");
        let attributes = format!("{OWN_FILE} filter=hold\n");
        std::fs::write(info.join("attributes"), attributes).expect("attributes");
        std::fs::write(&armed, "").expect("arm");
        // Git runs the filter only for a file that was written since the commit.
        std::fs::write(worktree.join(OWN_FILE), OWN_TEXT).expect("write");
        Self { armed }
    }

    fn release(self) {
        std::fs::remove_file(self.armed).expect("release");
    }
}

/// Reads the mission again when something else changed it, as a client does.
async fn archive(rig: &Rig, mission_id: &str, archived: bool) {
    for _ in 0..10 {
        let revision = rig.daemon().read(|state| {
            let row = state.get::<v1::Mission>(mission_id).expect("mission");
            row.r#ref.as_ref().expect("ref").revision
        });
        let request = v1::ArchiveMissionRequest {
            meta: meta(mission(mission_id), revision),
            archived,
        };
        let receipt = rig.ask(request).await;
        if issue(&receipt) != Some(IssueCode::RevisionConflict) {
            assert_accepted(&receipt);
            return;
        }
    }
    panic!("mission {mission_id} changed all the time");
}

async fn until_checkout(rig: &Rig, member: &Member, state: CheckoutState) -> AgentCheckout {
    let what = format!("the worktree of {} to be {state:?}", member.agent);
    rig.until(&what, |daemon| {
        let checkout = daemon.read(|it| it.internal.agents.get(&member.agent)?.checkout.clone());
        checkout.filter(|checkout| checkout.state == state)
    })
    .await
}

fn assert_gone(rig: &Rig, finished: &Finished) {
    assert!(!Path::new(&finished.before.path).exists());
    let branch = finished.before.branch.as_str();
    let left = rig.repo.git(rig.repo.main(), &["branch", "--list", branch]);
    assert_eq!(left, "", "the branch went with its worktree");
}

/// The worktree has its files and stands on its branch at the commit the Lead made, not at the one it started from.
fn assert_whole(rig: &Rig, finished: &Finished) -> AgentCheckout {
    let now = rig.assert_checkout(&finished.lead, CheckoutState::Ready);
    let before = &finished.before;
    assert_eq!((&now.path, &now.cwd), (&before.path, &before.cwd));
    assert_eq!(now.branch, before.branch);
    let path = Path::new(&now.path);
    assert_eq!(rig.repo.git(path, &["rev-parse", "HEAD"]), finished.tip);
    let head = rig.repo.git(path, &["symbolic-ref", "--short", "HEAD"]);
    assert_eq!(head, before.branch);
    let own = std::fs::read_to_string(path.join(OWN_FILE)).expect("read");
    assert_eq!(own, OWN_TEXT);
    now
}

/// `member` runs in the Lead's worktree as it was created again.
fn assert_works_in_the_new_one(rig: &Rig, finished: &Finished, member: &Member) {
    let now = assert_whole(rig, finished);
    assert!(now.generation > finished.before.generation, "{now:?}");
    assert_eq!(now.base_sha, finished.before.base_sha);
    assert_eq!(now.tip_sha, None, "used up");
    let launch = rig.launch(member);
    assert_eq!(launch.cwd, Path::new(&now.cwd));
    let fence = format!("{}:{}", finished.lead.agent, now.generation);
    assert_eq!(launch.env[ENV_CHECKOUT_FENCE], fence);
}

/// What asks for the worktree of the ended Lead.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asks {
    Message,
    Sharer,
}

impl Asks {
    /// Answers with the agent that has to work in the worktree.
    async fn send(self, rig: &Rig, finished: &Finished) -> Member {
        match self {
            Self::Message => {
                rig.send(&finished.lead, WORK).await;
                finished.lead.clone()
            }
            Self::Sharer => rig.spawn(&finished.lead, "researcher", WORK).await,
        }
    }
}

async fn after_the_reservation(asks: Asks, still_reserved: bool) {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let finished = finished_lead(&mut rig).await;
    let (lead, folder) = (&finished.lead, Path::new(&finished.before.path));
    let hold = still_reserved.then(|| Hold::arm(&rig, folder));
    archive(&rig, &lead.mission, true).await;
    let _sweeping = Sweeping::start(&mut rig).await;
    let reserved = match still_reserved {
        true => until_checkout(&rig, lead, CheckoutState::Removing).await,
        false => {
            let removed = until_checkout(&rig, lead, CheckoutState::Removed).await;
            assert_eq!(removed.tip_sha.as_ref(), Some(&finished.tip));
            assert_gone(&rig, &finished);
            removed
        }
    };
    if asks == Asks::Sharer {
        // An archived mission takes no new agents.
        archive(&rig, &lead.mission, false).await;
    }

    let launches = rig.launches(lead).len();
    let member = asks.send(&rig, &finished).await;
    if let Some(hold) = hold {
        rig.outbox_looked().await;
        assert_eq!(rig.checkout(lead).generation, reserved.generation);
        rig.assert_checkout(lead, CheckoutState::Removing);
        assert!(folder.join(OWN_FILE).exists(), "nothing is deleted yet");
        assert_eq!(rig.launches(lead).len(), launches);
        assert_eq!(rig.times_told(&member, WORK), 0);
        hold.release();
    }

    let first = rig.turn(&member, WORK).await;
    assert_works_in_the_new_one(&rig, &finished, &member);
    if asks == Asks::Message {
        assert!(first.text.contains(REMOVED), "{}", first.text);
        assert!(first.text.contains(&finished.tip), "{}", first.text);
    }
    rig.work_off(&finished.root.mission).await;
    assert_eq!(rig.times_told(&member, WORK), 1);
    assert_whole(&rig, &finished);
}

#[tokio::test]
async fn t37_a_message_to_a_reserved_worktree_brings_it_back() {
    after_the_reservation(Asks::Message, true).await;
}

#[tokio::test]
async fn t37_a_message_after_the_removal_brings_back_the_branch_at_its_commit() {
    after_the_reservation(Asks::Message, false).await;
}

#[tokio::test]
async fn t37_a_spawn_that_shares_a_reserved_worktree_brings_it_back() {
    after_the_reservation(Asks::Sharer, true).await;
}

#[tokio::test]
async fn t37_a_spawn_that_shares_a_removed_worktree_brings_back_the_branch_at_its_commit() {
    after_the_reservation(Asks::Sharer, false).await;
}

/// A sweep has looked at the Lead's worktree and left it alone; it goes by agent, and the canary is the later one.
async fn assert_swept_and_kept(rig: &Rig, finished: &Finished) {
    assert!(finished.lead.agent < finished.canary.agent);
    until_checkout(rig, &finished.canary, CheckoutState::Removed).await;
    assert_eq!(rig.checkout(&finished.lead), finished.before);
    assert_whole(rig, finished);
}

async fn before_the_reservation(asks: Asks) {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let finished = finished_lead(&mut rig).await;
    let member = asks.send(&rig, &finished).await;
    rig.turn(&member, WORK).await;
    archive(&rig, &member.mission, true).await;
    let _sweeping = Sweeping::start(&mut rig).await;

    assert_swept_and_kept(&rig, &finished).await;
    assert_eq!(rig.launch(&member).cwd, Path::new(&finished.before.cwd));
    rig.work_off(&finished.root.mission).await;
    assert_eq!(rig.times_told(&member, WORK), 1);
}

#[tokio::test]
async fn t37_a_message_that_comes_first_prevents_the_removal() {
    before_the_reservation(Asks::Message).await;
}

#[tokio::test]
async fn t37_a_spawn_that_comes_first_prevents_the_removal() {
    before_the_reservation(Asks::Sharer).await;
}

/// An attach of the Lead that has been admitted and is about to open its worktree.
struct HeldAttach {
    answer: JoinHandle<Result<v1::Receipt, tonic::Status>>,
    go_on: mpsc::Sender<()>,
}

impl HeldAttach {
    async fn start(rig: &Rig, lead: &Member) -> Self {
        let actor = caller(rig, lead).await;
        let reached = Arc::new(Notify::new());
        let (go_on, wait) = mpsc::channel::<()>();
        let (signal, wait) = (reached.clone(), Mutex::new(wait));
        rig.daemon().on_design_capture(move || {
            signal.notify_one();
            // Ends at once, for later attaches too, when the sender is dropped.
            let _ = wait.lock().expect("one at a time").recv_timeout(LIMIT);
        });
        let answer = tokio::spawn(attach(rig.daemon().clone(), actor));
        let started = tokio::time::timeout(LIMIT, reached.notified()).await;
        started.expect("the attach reaches the files");
        Self { answer, go_on }
    }

    async fn finish(self) -> v1::Receipt {
        drop(self.go_on);
        let answer = tokio::time::timeout(LIMIT, self.answer).await;
        let receipt = answer.expect("an answer in time").expect("no panic");
        receipt.expect("a receipt")
    }
}

/// The held attach is refused because of the worktree and leaves neither a row nor a file.
async fn assert_refused_without_a_trace(rig: &Rig, held: HeldAttach, files: &[String]) {
    let refused = held.finish().await;
    assert_rejected(&refused, IssueCode::RevisionConflict);
    let provider = refused.issue.expect("issue").provider.expect("a reason");
    assert_eq!(provider.reason_code, CHANGED);
    assert_eq!(attached(rig), 0);
    assert_eq!(artifact_files(rig), files);
}

/// The Lead, at work again, attaches the design from the worktree it has now.
async fn assert_attaches_now(rig: &Rig, finished: &Finished) {
    let receipt = attach_as(rig, &finished.lead).await.expect("an answer");
    assert_accepted(&receipt);
    assert_eq!(attached(rig), 1);
    let cwd = rig.launch(&finished.lead).cwd;
    assert_eq!(stored_digest(rig, 1), digest_in(&cwd));
}

#[tokio::test]
async fn t14_t37_an_attach_whose_worktree_gets_reserved_is_refused_and_works_on_retry() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let finished = finished_lead(&mut rig).await;
    let lead = &finished.lead;
    add_step(&rig, lead).await;
    let files = artifact_files(&rig);
    let held = HeldAttach::start(&rig, lead).await;
    let hold = Hold::arm(&rig, Path::new(&finished.before.path));
    archive(&rig, &lead.mission, true).await;
    let _sweeping = Sweeping::start(&mut rig).await;
    until_checkout(&rig, lead, CheckoutState::Removing).await;

    let late = attach_as(&rig, lead).await.expect("an answer");
    assert_rejected(&late, IssueCode::Unsupported);
    assert_refused_without_a_trace(&rig, held, &files).await;
    rig.assert_checkout(lead, CheckoutState::Removing);

    hold.release();
    rig.send(lead, WORK).await;
    rig.turn(lead, WORK).await;
    assert_works_in_the_new_one(&rig, &finished, lead);
    assert_attaches_now(&rig, &finished).await;
    rig.work_off(&finished.root.mission).await;
}

/// The whole detour has to fit into the 15 seconds a design job gets.
#[tokio::test]
async fn t14_an_attach_whose_worktree_was_removed_and_created_again_is_refused() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let finished = finished_lead(&mut rig).await;
    let lead = &finished.lead;
    add_step(&rig, lead).await;
    archive(&rig, &lead.mission, true).await;
    let held = HeldAttach::start(&rig, lead).await;
    let _sweeping = Sweeping::start(&mut rig).await;
    until_checkout(&rig, lead, CheckoutState::Removed).await;
    rig.send(lead, WORK).await;
    rig.turn(lead, WORK).await;
    assert_works_in_the_new_one(&rig, &finished, lead);

    let files = artifact_files(&rig);
    assert_refused_without_a_trace(&rig, held, &files).await;
    assert_attaches_now(&rig, &finished).await;
    rig.work_off(&finished.root.mission).await;
}

#[tokio::test]
async fn t14_t37_an_attach_that_comes_first_keeps_the_worktree_until_the_design_is_waived() {
    let mut rig = Rig::new(PerSessionSubprocess).await;
    let finished = finished_lead(&mut rig).await;
    let lead = &finished.lead;
    add_step(&rig, lead).await;
    assert_attaches_now(&rig, &finished).await;
    archive(&rig, &lead.mission, true).await;
    let _sweeping = Sweeping::start(&mut rig).await;
    assert_swept_and_kept(&rig, &finished).await;

    // Only the design held it.
    rig.submit(v1::WaiveDesignGateRequest {
        meta: meta(node(STEP), step_row(&rig).structural_revision),
        reason: "no design needed".to_owned(),
    })
    .await;
    until_checkout(&rig, lead, CheckoutState::Removed).await;
    assert_gone(&rig, &finished);
}
