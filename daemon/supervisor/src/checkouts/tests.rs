//! The worker over a real repository and a real daemon. The ledger rules and the git tables have their own tests.

mod removal;
mod upkeep;
mod wakes;

use std::path::{Path, PathBuf};
use std::time::Duration;

use akort_proto::v1::{self, AgentState};

use super::*;
use crate::daemon::DaemonConfig;
use crate::plan_engine::pipelining::git::RepoGit;
use crate::plan_engine::pipelining::git::test_support::Repo;
use crate::state::{AgentCheckout, AgentMeta, CheckoutOrigin};

const PROJECT: &str = "project";
const MISSION: &str = "mission-1";
const A: &str = "agent-a";
const B: &str = "agent-b";
const PARENT: &str = "z-parent";
/// Bounds every wait; it only ever elapses when a test is about to fail.
const LIMIT: Duration = Duration::from_secs(90);

async fn within<T>(work: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(LIMIT, work).await;
    done.expect("finished within the limit")
}

struct Rig {
    repo: Repo,
    daemon: Arc<AkortDaemon>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

fn open(repo: &Repo) -> Arc<AkortDaemon> {
    crate::daemon::test_support::template::open(DaemonConfig::new(repo.dir().join("state")))
        .expect("open daemon")
}

fn branch_of(owner: &str) -> String {
    format!("akort/{MISSION}/{owner}")
}

fn put_agent(tx: &mut Tx, id: &str, state: AgentState) {
    let mut agent = tx.get::<v1::Agent>(id).cloned().unwrap_or(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        thread_id: format!("thread-{id}"),
        title: id.to_owned(),
        ..Default::default()
    });
    agent.state = Some(state as i32);
    tx.put(agent);
}

impl Rig {
    /// An archived mission, so that an ended agent's worktree may go at once.
    async fn new() -> Self {
        Self::bound_to(|repo| repo.main().to_owned()).await
    }

    /// The project's stored folder is the one `folder` picks or makes.
    async fn bound_to(folder: impl FnOnce(&Repo) -> PathBuf) -> Self {
        let repo = Repo::new();
        let folder = folder(&repo);
        let rig = Self {
            daemon: open(&repo),
            repo,
        };
        rig.tx(move |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", PROJECT, 1)),
                ..Default::default()
            });
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                project_id: PROJECT.to_owned(),
                archived: true,
                ..Default::default()
            });
            let sql = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at)
                       VALUES (?1, ?2, 'now')";
            let root = folder.to_str().expect("utf8");
            tx.sql().execute(sql, [PROJECT, root]).expect("bind");
            Ok(())
        })
        .await;
        rig
    }

    async fn tx<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        write(&self.daemon, body).await.expect("accepted")
    }

    /// A running agent whose worktree is due.
    async fn agent(&self, id: &'static str, origin: CheckoutOrigin) {
        self.agent_with(
            id,
            AgentCheckout {
                origin,
                ..Default::default()
            },
        )
        .await;
    }

    async fn agent_with(&self, id: &'static str, checkout: AgentCheckout) {
        self.tx(move |tx| {
            put_agent(tx, id, AgentState::Waiting);
            let meta = AgentMeta {
                mission_id: MISSION.to_owned(),
                turn_settled: true,
                checkout: Some(checkout),
                ..Default::default()
            };
            tx.internal().agents.insert(id.to_owned(), meta);
            Ok(())
        })
        .await;
    }

    /// An agent with a finished worktree from the project's `HEAD`.
    async fn ready(&self, id: &'static str) -> PathBuf {
        self.agent(id, CheckoutOrigin::ProjectHead).await;
        self.pass().await;
        self.assert_ready(id)
    }

    async fn set_state(&self, id: &'static str, state: AgentState) {
        self.tx(move |tx| {
            put_agent(tx, id, state);
            Ok(())
        })
        .await;
    }

    async fn pass(&self) {
        within(run_due(&self.daemon)).await.expect("pass");
    }

    async fn sweep(&self, sweeper: &mut Sweeper) {
        within(sweeper.sweep(&self.daemon)).await.expect("sweep");
    }

    /// Ends the daemon process and starts the next one, without its boot pass.
    fn restart(&mut self) {
        self.daemon.shutdown();
        self.daemon = open(&self.repo);
    }

    fn checkout(&self, id: &str) -> AgentCheckout {
        let found = self
            .daemon
            .read(|state| state.internal.agents[id].checkout.clone());
        found.expect("a checkout")
    }

    fn job(&self, id: &str) -> Job {
        Job {
            owner: id.to_owned(),
            mission_id: MISSION.to_owned(),
            project_id: PROJECT.to_owned(),
            checkout: self.checkout(id),
        }
    }

    async fn open_git(&self) -> RepoGit {
        RepoGit::open(self.repo.main()).await.expect("open repo")
    }

    fn assert_ready(&self, id: &str) -> PathBuf {
        let checkout = self.checkout(id);
        assert_eq!(checkout.state, CheckoutState::Ready, "{checkout:?}");
        let path = PathBuf::from(checkout.path);
        assert_eq!(self.repo.git(&path, &["status", "--porcelain"]), "");
        let head = self.repo.git(&path, &["symbolic-ref", "--short", "HEAD"]);
        assert_eq!(head, checkout.branch);
        path
    }

    fn assert_state(&self, id: &str, state: CheckoutState) {
        let checkout = self.checkout(id);
        assert_eq!(checkout.state, state, "{checkout:?}");
    }

    fn head(&self, path: &Path) -> String {
        self.repo.git(path, &["rev-parse", "HEAD"])
    }

    /// The commit of a branch; `None` when it is gone.
    fn branch(&self, branch: &str) -> Option<String> {
        let name = format!("refs/heads/{branch}");
        let args = ["for-each-ref", "--format=%(objectname)", &name];
        Some(self.repo.git(self.repo.main(), &args)).filter(|sha| !sha.is_empty())
    }

    fn merge_into(&self, checkout: &Path, branch: &str) {
        let args = ["merge", "-q", "--no-ff", "-m", "merge", branch];
        self.repo.git(checkout, &args);
    }

    fn rows(&self, id: &str) -> usize {
        let rows = self.daemon.transcript_rows(&format!("thread-{id}"));
        rows.expect("rows").len()
    }
}

#[tokio::test]
async fn a_worktree_is_created_beside_the_state_folder_from_the_projects_head() {
    let rig = Rig::new().await;
    std::fs::write(rig.repo.main().join("loose.txt"), "loose\n").expect("write");
    let path = rig.ready(A).await;
    let expected = rig.repo.dir().join("state-worktrees").join(PROJECT).join(A);
    assert_eq!(path, expected);
    let checkout = rig.checkout(A);
    assert_eq!(checkout.cwd, checkout.path);
    assert_eq!(checkout.branch, branch_of(A));
    assert_eq!(checkout.base_branch.as_deref(), Some("main"));
    assert_eq!(rig.head(&path), rig.repo.tip("main"));
    assert!(!path.join("loose.txt").exists(), "uncommitted work stays");

    rig.pass().await;
    let again = rig.checkout(A);
    assert_eq!(again, checkout, "a second pass changes nothing");
}

#[tokio::test]
async fn a_crash_before_ready_is_finished_at_the_stored_base() {
    for worktree_made in [true, false] {
        let mut rig = Rig::new().await;
        rig.agent(A, CheckoutOrigin::ProjectHead).await;
        let base = rig.repo.tip("main");
        let job = rig.job(A);
        let place = place::of(&rig.daemon, &job).await.expect("place");
        let git = rig.open_git().await;
        let prepared = create::prepare(&rig.daemon, &git, &job, &place).await;
        let (job, _) = prepared.expect("prepare").expect("a source");
        if worktree_made {
            within(create::make(&git, &job)).await.expect("make");
        } else {
            rig.repo
                .git(rig.repo.main(), &["branch", &branch_of(A), &base]);
        }
        rig.repo
            .commit(rig.repo.main(), &[("later.txt", "later\n")]);

        rig.restart();
        rig.pass().await;
        let path = rig.assert_ready(A);
        assert_eq!(rig.head(&path), base, "made: {worktree_made}");
        assert_eq!(rig.checkout(A).base_sha, Some(base));
    }
}

#[tokio::test]
async fn a_child_waits_for_its_parents_folder_and_starts_from_its_head() {
    let rig = Rig::new().await;
    rig.agent(A, CheckoutOrigin::Agent(PARENT.to_owned())).await;
    rig.agent(PARENT, CheckoutOrigin::ProjectHead).await;
    rig.pass().await;
    let parent = rig.assert_ready(PARENT);
    rig.assert_state(A, CheckoutState::Provisioning);

    let work = rig.repo.commit(&parent, &[("parent.txt", "parent\n")]);
    rig.pass().await;
    let child = rig.assert_ready(A);
    assert_eq!(rig.head(&child), work);
    let recorded = rig.checkout(A).base_branch;
    assert_eq!(recorded, Some(branch_of(PARENT)));
}

#[tokio::test]
async fn one_failing_job_leaves_the_others_alone() {
    let rig = Rig::new().await;
    let foreign = rig.repo.dir().join("state-worktrees").join(PROJECT).join(A);
    std::fs::create_dir_all(&foreign).expect("create dir");
    std::fs::write(foreign.join("theirs.txt"), "theirs\n").expect("write");
    rig.agent(A, CheckoutOrigin::ProjectHead).await;
    rig.agent(B, CheckoutOrigin::ProjectHead).await;
    rig.pass().await;
    let failed = rig.checkout(A);
    assert_eq!(failed.state, CheckoutState::Failed);
    assert!(failed.error.is_some());
    let kept = std::fs::read_to_string(foreign.join("theirs.txt")).expect("read");
    assert_eq!(kept, "theirs\n");
    rig.assert_ready(B);
}

#[tokio::test]
async fn a_project_in_a_subfolder_works_in_the_same_subfolder() {
    let rig = Rig::bound_to(|repo| {
        repo.commit(repo.main(), &[("apps/web/index.txt", "web\n")]);
        repo.main().join("apps/web")
    })
    .await;
    let path = rig.ready(A).await;
    let checkout = rig.checkout(A);
    assert_eq!(Path::new(&checkout.bound_root), rig.repo.main());
    assert_eq!(Path::new(&checkout.cwd), path.join("apps/web"));
    assert!(path.join("apps/web/index.txt").exists());
}

#[tokio::test]
async fn a_subfolder_that_is_not_committed_fails() {
    let rig = Rig::bound_to(|repo| {
        let folder = repo.main().join("new");
        std::fs::create_dir_all(&folder).expect("create dir");
        folder
    })
    .await;
    rig.agent(A, CheckoutOrigin::ProjectHead).await;
    rig.pass().await;
    rig.assert_state(A, CheckoutState::Failed);
}

#[tokio::test]
async fn a_linked_worktree_cannot_host_worktrees() {
    let rig = Rig::bound_to(|repo| repo.worktree("linked")).await;
    rig.agent(A, CheckoutOrigin::ProjectHead).await;
    rig.pass().await;
    let failed = rig.checkout(A);
    assert_eq!(failed.state, CheckoutState::Failed);
    let error = failed.error.expect("a reason");
    assert!(error.contains("shared mission"), "{error}");
}

#[tokio::test]
async fn an_adopted_worktree_is_used_as_it_is_and_never_removed() {
    let rig = Rig::new().await;
    let lane = rig.repo.worktree("lane");
    let adopted = AgentCheckout {
        adopted: true,
        path: lane.to_str().expect("utf8").to_owned(),
        ..Default::default()
    };
    rig.agent_with(A, adopted).await;
    rig.pass().await;
    assert_eq!(rig.assert_ready(A), lane);
    assert_eq!(rig.checkout(A).branch, "lane");

    rig.set_state(A, AgentState::Done).await;
    rig.sweep(&mut Sweeper::default()).await;
    rig.assert_ready(A);

    let missing = AgentCheckout {
        adopted: true,
        path: format!("{}-missing", lane.display()),
        ..Default::default()
    };
    rig.agent_with(B, missing).await;
    rig.pass().await;
    rig.assert_state(B, CheckoutState::Failed);
}

#[test]
fn only_one_plain_component_names_a_folder() {
    assert!(place::is_plain("agent-w001"));
    for id in ["", ".", "..", "/", "a/b", "a/", "/a", "../a"] {
        assert!(!place::is_plain(id), "{id:?}");
    }
}
