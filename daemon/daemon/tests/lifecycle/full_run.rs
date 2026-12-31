//! E1: one mission from its first goal to its last result, over a question, a quota failover, a stop and a restart.

use std::path::Path;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::session::{HandleState, RuntimeClass, list_for_agent};
use akort_daemon_kernel::state::CheckoutState;
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_runtime::daemon::Command;
use akort_proto::v1::{self, AgentState};
use rusqlite::{Connection, OpenFlags};

use super::Member;
use super::quota::{self, FIRST_CHOICE, MOVED};
use super::rig::Rig;
use crate::common::{assert_accepted, meta, mission};

const LEFT_TASK: &str = "E1-LEFT-TASK";
const RIGHT_TASK: &str = "E1-RIGHT-TASK";
const QUESTION: &str = "E1-QUESTION which name do you want?";
const ANSWER: &str = "E1-ANSWER take the short one";
const LEFT_RESULT: &str = "E1-LEFT-RESULT";
const QUEUED: &str = "E1-QUEUED";
const PARTIAL_RESULT: &str = "E1-PARTIAL-RESULT";
const RIGHT_RESULT: &str = "E1-RIGHT-RESULT";
const LEAD_RESULT: &str = "E1-LEAD-RESULT";

/// Names the step below any failure inside it, also one of the rig's own.
struct Step(&'static str);

impl Drop for Step {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("this failed in step {}", self.0);
        }
    }
}

struct Crew {
    root: Member,
    lead: Member,
    /// Asks the question and loses its account.
    left: Member,
    /// Is stopped with a message queued, and resumed after the daemon's restart.
    right: Member,
}

impl Crew {
    fn all(&self) -> [&Member; 4] {
        [&self.root, &self.lead, &self.left, &self.right]
    }
}

fn commit(rig: &Rig, member: &Member, text: &str) -> String {
    let cwd = rig.launch(member).cwd;
    rig.repo.commit(&cwd, &[("a.txt", text)])
}

/// How often `text` stands in all the turns the agent got.
fn told(rig: &Rig, member: &Member, text: &str) -> usize {
    let turns = rig.delivered(member);
    turns.iter().map(|turn| turn.matches(text).count()).sum()
}

fn queue_of(rig: &Rig, member: &Member) -> Vec<v1::QueueItem> {
    rig.daemon().read(|state| {
        let items = state.rows::<v1::QueueItem>().values();
        let own = items.filter(|item| item.thread_id == member.thread);
        own.cloned().collect()
    })
}

/// Submits what `build` makes of the agent's own command meta, as that agent with a bearer for its present pin.
async fn submit_as<R: Command + 'static>(
    rig: &Rig,
    member: &Member,
    build: impl FnOnce(Option<v1::CommandMeta>) -> R,
) -> v1::Receipt {
    let role_key = rig.agent_row(&member.agent).role_key;
    let (owner_epoch, pin_generation) = rig.daemon().read(|state| {
        let pin = state.get::<v1::Pin>(&member.agent).expect("a pinned agent");
        let mission = &state.internal.missions[&member.mission];
        (mission.owner_epoch, pin.generation)
    });
    let spec = MintTokenSpec {
        agent_id: member.agent.clone(),
        role_key: role_key.clone(),
        mission_id: member.mission.clone(),
        owner_epoch,
        pin_generation,
    };
    let authority = McpTokenAuthority::new().expect("authority");
    let minted = authority.mint_agent_token(rig.daemon(), spec).await;
    let actor = Actor::agent(
        minted.expect("a bearer").token_id,
        &member.agent,
        role_key,
        &member.mission,
        owner_epoch,
        pin_generation,
    );
    let mut own = meta(mission(&member.mission), 0).expect("meta");
    own.device_id = actor.device.clone();
    let answered = rig.daemon().submit(&actor, build(Some(own))).await;
    let receipt = answered.expect("an answer");
    assert_accepted(&receipt);
    receipt
}

/// Every session of every member was started in the member's own worktree, and no two share one.
fn assert_each_in_its_own_worktree(rig: &Rig, crew: &Crew) {
    let mut paths = Vec::new();
    for member in crew.all() {
        let checkout = rig.assert_checkout(member, CheckoutState::Ready);
        assert_eq!(Path::new(&checkout.path), rig.worktree_path(member));
        let launches = rig.launches(member);
        assert!(!launches.is_empty(), "{} never ran", member.agent);
        for launch in launches {
            assert_eq!(launch.cwd, Path::new(&checkout.cwd), "{}", member.agent);
        }
        paths.push(checkout.path);
    }
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), crew.all().len(), "one worktree each");
}

/// The agent's branch holds exactly `commits` on top of the commit it was made from.
fn assert_branch(rig: &Rig, member: &Member, commits: &[&str]) {
    let checkout = rig.checkout(member);
    let base = checkout.base_sha.expect("a base commit");
    let range = format!("{base}..refs/heads/{}", checkout.branch);
    let args = ["rev-list", "--reverse", range.as_str()];
    let found = rig.repo.git(rig.repo.main(), &args);
    let found: Vec<&str> = found.lines().collect();
    assert_eq!(found, commits, "{}", checkout.branch);
}

/// No lease, place in a lease's line, open request or queued message is left of any member.
fn assert_nothing_left(rig: &Rig, crew: &Crew) {
    let ours = |id: &str| crew.all().iter().any(|member| member.agent == id);
    rig.daemon().read(|state| {
        let mut leases = state.rows::<v1::Lease>().values();
        let lease = leases.find(|lease| ours(&lease.holder_id));
        assert_eq!(lease, None, "a lease is still held");
        let mut waiters = state.rows::<v1::Waiter>().values();
        let waiter = waiters.find(|waiter| ours(&waiter.holder_id));
        assert_eq!(waiter, None, "somebody still waits for a lease");
        let mut requests = state.rows::<v1::OwnerRequest>().values();
        let open = requests.find(|it| ours(&it.source_id) && it.resolution.is_none());
        assert_eq!(open, None, "a request is still open");
    });
    for member in crew.all() {
        assert_eq!(queue_of(rig, member), [], "{}'s queue", member.agent);
    }
}

/// The root spawns a Lead, and the Lead two implementers whose turns are both open at the end.
async fn spawn_crew(rig: &Rig) -> Crew {
    let _step = Step("1: root, Lead and two implementers at once");
    let root = rig.isolated_mission("E1-GOAL").await;
    rig.turn(&root, "E1-GOAL").await;
    let lead = rig.spawn(&root, "lead", "E1-LEAD-TASK").await;
    rig.end_turn(&root.agent, "the root has a Lead").await;
    rig.turn(&lead, "E1-LEAD-TASK").await;
    let right = rig.spawn(&lead, "implementer", RIGHT_TASK).await;
    // Only the left one gets this account: agents that share an exhausted one do not move yet, see the ignored test in `quota`.
    quota::add_first_choice_account(rig).await;
    let left = rig.spawn(&lead, "implementer", LEFT_TASK).await;
    rig.end_turn(&lead.agent, "the Lead has two implementers")
        .await;
    rig.turn(&left, LEFT_TASK).await;
    rig.turn(&right, RIGHT_TASK).await;
    let crew = Crew {
        root,
        lead,
        left,
        right,
    };
    for member in [&crew.root, &crew.lead, &crew.right] {
        assert_ne!(quota::account(rig, member), FIRST_CHOICE);
    }
    assert_eq!(quota::account(rig, &crew.left), FIRST_CHOICE);
    assert_each_in_its_own_worktree(rig, &crew);
    crew
}

/// The left one asks and ends its turn; the Lead is woken, answers, and the answer starts the left one's next turn.
async fn ask_and_answer(rig: &Rig, crew: &Crew) {
    let _step = Step("2: a question to the parent");
    let (lead, left) = (&crew.lead, &crew.left);
    quota::accepted_turn(rig, left).await;
    let asked = submit_as(rig, left, |meta| v1::AskParentRequest {
        meta,
        question: QUESTION.to_owned(),
        ..Default::default()
    })
    .await;
    let request_id = asked.result.expect("a request").id;
    rig.end_turn(&left.agent, "the left one waits").await;
    let woken = rig.turn(lead, QUESTION).await;
    assert!(woken.text.contains(&request_id), "{}", woken.text);
    rig.state(left, AgentState::Waiting).await;
    assert_eq!(told(rig, left, ANSWER), 0);

    submit_as(rig, lead, |meta| v1::AnswerRequestRequest {
        meta,
        request_id: request_id.clone(),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::CustomRef(v1::Ref {
                kind: "custom_answer".to_owned(),
                id: ANSWER.to_owned(),
                ..Default::default()
            })),
        }),
    })
    .await;
    rig.end_turn(&lead.agent, "the Lead has answered").await;
    let answered = rig.turn(left, ANSWER).await;
    assert!(answered.text.contains(&request_id), "{}", answered.text);
}

/// The left one's account runs out during its turn; it goes on under another one and finishes. Answers its last commit.
async fn change_account(rig: &Rig, crew: &Crew) -> String {
    let _step = Step("4: an account without quota");
    let (lead, left) = (&crew.lead, &crew.left);
    let before = rig.checkout(left);
    assert_eq!(quota::account_of_turn(rig, left), FIRST_CHOICE);

    quota::run_out(rig, left).await;
    rig.turn(left, MOVED).await;

    assert_ne!(quota::account(rig, left), FIRST_CHOICE);
    assert_eq!(rig.checkout(left), before);
    assert_eq!(rig.launches(left).len(), 2, "one session for each account");
    assert_each_in_its_own_worktree(rig, crew);
    let last = commit(rig, left, "left, second");
    rig.end_turn(&left.agent, LEFT_RESULT).await;
    rig.state(left, AgentState::Done).await;
    rig.turn(lead, LEFT_RESULT).await;
    rig.end_turn(&lead.agent, "the Lead waits for the right one")
        .await;
    last
}

/// A person stops the child in the middle of its turn, with a message queued behind that turn.
async fn stop_with_a_queued_message(rig: &Rig, parent: &Member, child: &Member) {
    let _step = Step("3: a stop with a message queued");
    quota::accepted_turn(rig, child).await;
    rig.send(child, QUEUED).await;
    assert_eq!(queue_of(rig, child).len(), 1, "it waits behind the turn");
    rig.stop(child).await;
    rig.state(child, AgentState::Stopped).await;
    let stopped = format!("agent {}): Stopped", child.agent);
    rig.turn(parent, &stopped).await;
    rig.end_turn(&parent.agent, PARTIAL_RESULT).await;
}

/// The daemon ends while the provider has not confirmed that the stopped turn is over, and the next one finds that out.
async fn restart_the_daemon(rig: &mut Rig, stopped: &Member) {
    let _step = Step("5: a restart of the daemon with work open");
    let open = rig.meta_of(&stopped.agent).active_attempt;
    assert!(open.is_some(), "the stop is still being carried out");

    rig.reopen().await;

    let what = format!("the stopped turn of {} to be over", stopped.agent);
    rig.until(&what, |daemon| {
        let turn_over = daemon.read(|state| {
            let meta = &state.internal.agents[&stopped.agent];
            meta.active_attempt.is_none()
        });
        let path = daemon.database_path();
        let ledger = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open ledger");
        let sessions = list_for_agent(&ledger, &stopped.agent).expect("sessions");
        let released = |state| matches!(state, HandleState::Hibernated | HandleState::Closed);
        let released = sessions.iter().all(|session| released(session.state));
        (turn_over && released).then_some(())
    })
    .await;
    let queue = queue_of(rig, stopped);
    assert_eq!(queue.len(), 1, "the message is still there");
    assert!(!queue[0].held, "{:?}", queue[0]);
    rig.state(stopped, AgentState::Stopped).await;
    assert_eq!(
        told(rig, stopped, QUEUED),
        0,
        "a stopped agent runs nothing"
    );
}

/// A person resumes the child, which gets the queued message as its next turn and finishes. Answers its commit.
async fn resume_and_finish(rig: &Rig, child: &Member) -> String {
    let _step = Step("3: the resume after the stop");
    rig.resume(child).await;
    rig.turn(child, QUEUED).await;
    let last = commit(rig, child, "right, second");
    rig.end_turn(&child.agent, RIGHT_RESULT).await;
    rig.state(child, AgentState::Done).await;
    assert_eq!(told(rig, child, QUEUED), 1, "the message ran once");
    last
}

#[tokio::test]
async fn e1_every_result_reaches_the_root_over_a_question_a_failover_a_stop_and_a_restart() {
    let mut rig = Rig::new(RuntimeClass::PerSessionSubprocess).await;
    let crew = spawn_crew(&rig).await;
    let left_first = commit(&rig, &crew.left, "left, first");
    let right_first = commit(&rig, &crew.right, "right, first");

    ask_and_answer(&rig, &crew).await;
    let left_last = change_account(&rig, &crew).await;
    stop_with_a_queued_message(&rig, &crew.lead, &crew.right).await;
    {
        // With its only working child stopped the Lead is finished for now; the resumed child brings it back.
        let _step = Step("3: the Lead's partial result");
        rig.state(&crew.lead, AgentState::Done).await;
        rig.turn(&crew.root, PARTIAL_RESULT).await;
        rig.end_turn(&crew.root.agent, "the root waits").await;
    }
    restart_the_daemon(&mut rig, &crew.right).await;
    let right_last = resume_and_finish(&rig, &crew.right).await;

    let _step = Step("6: the end");
    rig.turn(&crew.lead, RIGHT_RESULT).await;
    rig.end_turn(&crew.lead.agent, LEAD_RESULT).await;
    rig.turn(&crew.root, LEAD_RESULT).await;
    rig.end_turn(&crew.root.agent, "the goal is reached").await;
    rig.work_off(&crew.root.mission).await;

    for member in [&crew.lead, &crew.left, &crew.right] {
        rig.state(member, AgentState::Done).await;
    }
    for (member, text) in [
        (&crew.left, LEFT_TASK),
        (&crew.right, RIGHT_TASK),
        (&crew.lead, QUESTION),
        (&crew.left, ANSWER),
        (&crew.left, MOVED),
        (&crew.right, QUEUED),
        (&crew.lead, LEFT_RESULT),
        (&crew.lead, RIGHT_RESULT),
        (&crew.root, PARTIAL_RESULT),
        (&crew.root, LEAD_RESULT),
    ] {
        assert_eq!(told(&rig, member, text), 1, "{text} for {}", member.agent);
    }
    assert_branch(&rig, &crew.left, &[&left_first, &left_last]);
    assert_branch(&rig, &crew.right, &[&right_first, &right_last]);
    assert_each_in_its_own_worktree(&rig, &crew);
    assert_nothing_left(&rig, &crew);
    rig.assert_project_untouched();
}

#[tokio::test]
async fn e1_a_restart_during_a_stop_keeps_the_queued_message_for_the_resume() {
    let mut rig = Rig::new(RuntimeClass::PerSessionSubprocess).await;
    let root = rig.isolated_mission("E1-GOAL").await;
    rig.end_turn(&root.agent, "planned").await;
    let child = rig.spawn(&root, "implementer", RIGHT_TASK).await;
    rig.turn(&child, RIGHT_TASK).await;
    let first = commit(&rig, &child, "right, first");

    stop_with_a_queued_message(&rig, &root, &child).await;
    restart_the_daemon(&mut rig, &child).await;
    let last = resume_and_finish(&rig, &child).await;

    let _step = Step("6: the end");
    rig.turn(&root, RIGHT_RESULT).await;
    rig.work_off(&root.mission).await;
    assert_eq!(told(&rig, &child, RIGHT_TASK), 1);
    assert_eq!(told(&rig, &root, RIGHT_RESULT), 1);
    assert_branch(&rig, &child, &[&first, &last]);
    assert_eq!(queue_of(&rig, &child), []);
    rig.assert_project_untouched();
}
