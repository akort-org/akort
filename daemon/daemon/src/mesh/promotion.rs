//! S6/S8 promotion (B6): Reserved → CAS `update-ref` → one settling UPDATE, with cancel-after-CAS rollback.
//!
//! The reservation is the S8 interlock token (`promotion_reserved`). The user-repo `update-ref` is the one
//! git run against the user's repo: full `-c` overrides, hooks off, and its B0 identity committed into
//! `remote_dispatches.promotion_*` before the gate opens, so boot reconcile can prove it exited.
//! Settling writes `promotion_state` and the dispatch's terminal `state` in the same UPDATE, and the
//! [`RefPromotionLock`] spans the ref read through that UPDATE.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use rusqlite::{OptionalExtension, params};

use super::git::{ContainedGit, GitSandbox};
use super::lane_process::{LaneLauncher, ProcLedger};
use super::{ProcIdentity, ProcState, PromotionState};
use crate::Io;
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, issue};
use crate::storage::Tx;
use crate::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingRef {
    pub git_dir: PathBuf,
    pub ref_name: String,
}

/// The object id `update-ref` compares against when a ref must not exist yet.
pub const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

/// `failure_reason` of a dispatch whose target ref moved away from the value read under the lock.
pub const TARGET_MOVED: &str = "promotion_target_moved";

/// The CAS's expected old value is never caller-supplied: [`Promoter::read_ref`] reads it under the promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionRequest {
    pub dispatch_id: String,
    /// The user repo's common git dir, where `target_ref` lives.
    pub repo: PathBuf,
    pub target_ref: String,
    pub candidate: String,
    /// The dispatch fence and claimed return attempt the promotion settles.
    pub fence: u64,
    pub attempt_id: String,
    /// The origin-return staging ref in `<imp>.git`; deleted when a cancel wins before reserve.
    pub staging: Option<StagingRef>,
}

/// `Committed`: the row is `completed`. `RolledBack`: the row is `cancelled` or `failed`. `Refused`: untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionOutcome {
    Committed,
    RolledBack,
    Refused(PromotionState),
}

#[derive(Clone)]
pub struct Promoter {
    pub daemon: Arc<AkortDaemon>,
    pub sandbox: GitSandbox,
    pub launcher: LaneLauncher,
    pub ro_dir: PathBuf,
    /// Writable scratch (outside the state dir) for read-only ref queries.
    pub scratch: PathBuf,
}

fn invalid(message: impl Into<String>) -> DaemonError {
    DaemonError::Invalid(message.into())
}

fn is_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    query: impl FnOnce(&Tx) -> rusqlite::Result<R> + Send + 'static,
) -> Result<R, DaemonError> {
    daemon
        .host(move |tx| query(tx).map_err(|_| issue(v1::IssueCode::Unsupported)))
        .await
        .map_err(|status| invalid(status.message().to_owned()))?
        .map_err(|_| invalid("remote_dispatches write rejected"))
}

#[derive(Default)]
struct RefSlot {
    mutex: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    contended: tokio::sync::Notify,
}

type RefSlots = Mutex<HashMap<(PathBuf, String), Arc<RefSlot>>>;

/// Held per `(repo_common_dir, target_ref)` from [`Promoter::read_ref`] through the settling UPDATE (§1.3).
struct RefPromotionLock {
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl RefPromotionLock {
    fn slot(repo: &Path, target_ref: &str) -> Result<Arc<RefSlot>, DaemonError> {
        static SLOTS: OnceLock<RefSlots> = OnceLock::new();
        let key = (std::fs::canonicalize(repo)?, target_ref.to_owned());
        Ok(SLOTS
            .get_or_init(Default::default)
            .lock()
            .entry(key)
            .or_default()
            .clone())
    }

    async fn acquire(repo: &Path, target_ref: &str) -> Result<Self, DaemonError> {
        let slot = Self::slot(repo, target_ref)?;
        let guard = match slot.mutex.clone().try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                #[cfg(test)]
                slot.contended.notify_one();
                slot.mutex.clone().lock_owned().await
            }
        };
        Ok(Self { _guard: guard })
    }
}

/// Persists the promotion git run's `ProcIdentity` into `remote_dispatches.promotion_*`.
struct PromotionLedger {
    daemon: Arc<AkortDaemon>,
    dispatch_id: String,
}

impl ProcLedger for PromotionLedger {
    fn record<'a>(&'a self, identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
        let id = self.dispatch_id.clone();
        let row = (
            identity.cgroup_path.to_string_lossy().into_owned(),
            identity.shim_pid,
            identity.start_identity.clone(),
            identity.boot_id.clone(),
            identity.state.as_str(),
            identity.exited_at_ms,
        );
        Box::pin(async move {
            host(&self.daemon, move |tx| {
                tx.sql().execute(
                    "UPDATE remote_dispatches SET promotion_cgroup_path = ?2, promotion_shim_pid = ?3,
                       promotion_start_identity = ?4, promotion_boot_id = ?5, promotion_proc_state = ?6,
                       promotion_exited_at_ms = ?7
                     WHERE dispatch_id = ?1",
                    params![id, row.0, row.1, row.2, row.3, row.4, row.5],
                )
            })
            .await
            .map(|_| ())
        })
    }
}

#[derive(Debug)]
struct Row {
    state: PromotionState,
    cancel_requested: bool,
    target_ref: Option<String>,
    expected_old: Option<String>,
    candidate: Option<String>,
    fence: u64,
    return_attempt_id: Option<String>,
    identity: Option<ProcIdentity>,
}

impl Promoter {
    fn ledger(&self, dispatch_id: &str) -> PromotionLedger {
        PromotionLedger {
            daemon: self.daemon.clone(),
            dispatch_id: dispatch_id.to_owned(),
        }
    }

    async fn load(&self, dispatch_id: &str) -> Result<Row, DaemonError> {
        let id = dispatch_id.to_owned();
        host(&self.daemon, move |tx| {
            tx.sql()
                .query_row(
                    "SELECT promotion_state, cancel_requested, target_ref, expected_old_sha, candidate_sha,
                        promotion_cgroup_path, promotion_shim_pid, promotion_start_identity,
                        promotion_boot_id, promotion_proc_state, promotion_exited_at_ms,
                        dispatch_fence, return_attempt_id
                 FROM remote_dispatches WHERE dispatch_id = ?1",
                    params![id],
                    |r| {
                        let cgroup: Option<String> = r.get(5)?;
                        let proc_state: Option<String> = r.get(9)?;
                        let identity =
                            match (cgroup, proc_state.as_deref().and_then(ProcState::parse)) {
                                (Some(cgroup), Some(state)) => Some(ProcIdentity {
                                    cgroup_path: cgroup.into(),
                                    shim_pid: r.get(6)?,
                                    start_identity: r.get(7)?,
                                    boot_id: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                                    state,
                                    exited_at_ms: r.get(10)?,
                                }),
                                _ => None,
                            };
                        Ok(Row {
                            state: PromotionState::parse(&r.get::<_, String>(0)?)
                                .unwrap_or(PromotionState::None),
                            cancel_requested: r.get::<_, i64>(1)? != 0,
                            target_ref: r.get(2)?,
                            expected_old: r.get(3)?,
                            candidate: r.get(4)?,
                            fence: r.get::<_, i64>(11)? as u64,
                            return_attempt_id: r.get(12)?,
                            identity,
                        })
                    },
                )
                .optional()
        })
        .await?
        .ok_or_else(|| invalid(format!("unknown dispatch {dispatch_id}")))
    }

    /// `completing → completed` with `promotion_state = 'committed'`, one UPDATE (E2: the claim set `return_id`).
    async fn commit(&self, request: &PromotionRequest) -> Result<bool, DaemonError> {
        let (id, fence) = (request.dispatch_id.clone(), request.fence as i64);
        host(&self.daemon, move |tx| {
            tx.sql().execute(
                "UPDATE remote_dispatches
                   SET promotion_state = 'committed', state = 'completed', updated_cursor = ?3
                 WHERE dispatch_id = ?1 AND promotion_state = 'reserved' AND cancel_requested = 0
                   AND state = 'completing' AND dispatch_fence = ?2",
                params![id, fence, tx.next_cursor as i64],
            )
        })
        .await
        .map(|rows| rows == 1)
    }

    /// `completing/cancel_requested → cancelled/failed` with `promotion_state = 'rolled_back'`, one UPDATE.
    /// From `none` only for a cancelled row whose claimed return is this request's (cancel before reserve).
    async fn roll_back(
        &self,
        request: &PromotionRequest,
        from: PromotionState,
    ) -> Result<bool, DaemonError> {
        let (id, attempt, fence) = (
            request.dispatch_id.clone(),
            request.attempt_id.clone(),
            request.fence as i64,
        );
        host(&self.daemon, move |tx| {
            tx.sql().execute(
                "UPDATE remote_dispatches
                   SET promotion_state = 'rolled_back', updated_cursor = ?5,
                       state = CASE WHEN cancel_requested = 1 AND cancel_origin = 'user'
                                    THEN 'cancelled' ELSE 'failed' END,
                       failure_reason = CASE WHEN cancel_requested = 1 THEN failure_reason ELSE ?6 END
                 WHERE dispatch_id = ?1 AND promotion_state = ?2 AND dispatch_fence = ?3
                   AND return_id IS NOT NULL AND return_attempt_id = ?4
                   AND state IN ('completing', 'cancel_requested')
                   AND (promotion_state = 'reserved' OR cancel_requested = 1)",
                params![
                    id,
                    from.as_str(),
                    fence,
                    attempt,
                    tx.next_cursor as i64,
                    TARGET_MOVED
                ],
            )
        })
        .await
        .map(|rows| rows == 1)
    }

    async fn roll_back_reserved(
        &self,
        request: &PromotionRequest,
    ) -> Result<PromotionOutcome, DaemonError> {
        if self.roll_back(request, PromotionState::Reserved).await? {
            Ok(PromotionOutcome::RolledBack)
        } else {
            Err(invalid(format!(
                "reserved promotion of {} changed under its ref lock",
                request.dispatch_id
            )))
        }
    }

    /// The ref's value, or [`ZERO_SHA`] when it does not exist yet (a create-only CAS).
    pub async fn read_ref(&self, repo: &Path, target_ref: &str) -> Result<String, DaemonError> {
        std::fs::create_dir_all(&self.scratch)?;
        let out = ContainedGit::user_read(&self.sandbox, repo, &self.scratch, &self.ro_dir)
            .run(&["rev-parse", "--verify", "--quiet", target_ref])
            .await?;
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        match out.status {
            0 if is_sha(&sha) => Ok(sha),
            1 if sha.is_empty() => Ok(ZERO_SHA.to_owned()),
            _ => Err(invalid(format!(
                "reading {target_ref} exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    }

    /// `update-ref <target> <new> <old>` in the user repo, contained, with its identity persisted first.
    /// A [`ZERO_SHA`] `new` deletes the ref, so a rollback restores an absent ref as absent.
    async fn cas(
        &self,
        dispatch_id: &str,
        repo: &Path,
        target_ref: &str,
        new: &str,
        old: &str,
    ) -> Result<bool, DaemonError> {
        let ledger: Arc<dyn ProcLedger> = Arc::new(self.ledger(dispatch_id));
        let sandbox = self.sandbox.clone().with_ledger(ledger);
        let git = ContainedGit::user_repo(&sandbox, repo, &self.ro_dir);
        let out = if new == ZERO_SHA {
            git.run(&["update-ref", "-m", "akort promotion", "-d", target_ref, old])
                .await?
        } else {
            git.run(&["update-ref", "-m", "akort promotion", target_ref, new, old])
                .await?
        };
        Ok(out.success())
    }

    /// Under the ref lock: read → reserve (claimed, published return, no cancel) → CAS → settle.
    pub async fn promote(
        &self,
        request: &PromotionRequest,
    ) -> Result<PromotionOutcome, DaemonError> {
        if !is_sha(&request.candidate) || !request.target_ref.starts_with("refs/") {
            return Err(invalid(
                "promotion needs full object ids and a refs/ target",
            ));
        }
        let _lock = RefPromotionLock::acquire(&request.repo, &request.target_ref).await?;
        let expected_old = self.read_ref(&request.repo, &request.target_ref).await?;
        let (id, target, old, new, fence, attempt) = (
            request.dispatch_id.clone(),
            request.target_ref.clone(),
            expected_old.clone(),
            request.candidate.clone(),
            request.fence as i64,
            request.attempt_id.clone(),
        );
        let reserved = host(&self.daemon, move |tx| {
            tx.sql().execute(
                "UPDATE remote_dispatches
                   SET promotion_state = 'reserved', target_ref = ?2, expected_old_sha = ?3, candidate_sha = ?4
                 WHERE dispatch_id = ?1 AND promotion_state = 'none' AND cancel_requested = 0
                   AND state = 'completing' AND dispatch_fence = ?5
                   AND result_head_sha = ?4 AND return_attempt_id = ?6
                   AND EXISTS (SELECT 1 FROM quarantine_attempts q
                               WHERE q.dispatch_id = ?1 AND q.attempt_id = ?6
                                 AND q.direction = 'origin_return'
                                 AND q.state = 'staged' AND q.published_at IS NOT NULL)",
                params![id, target, old, new, fence, attempt],
            )
        })
        .await?
            == 1;
        if !reserved {
            let row = self.load(&request.dispatch_id).await?;
            if row.cancel_requested
                && row.state == PromotionState::None
                && row.return_attempt_id.as_deref() == Some(request.attempt_id.as_str())
            {
                self.drop_staging(request).await?;
                if self.roll_back(request, PromotionState::None).await? {
                    return Ok(PromotionOutcome::RolledBack);
                }
            }
            return Ok(PromotionOutcome::Refused(
                self.load(&request.dispatch_id).await?.state,
            ));
        }
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        self.daemon
            .mesh()
            .failpoints()
            .hit(super::failpoint::Point::PromotionAfterReserve)
            .await?;
        self.finish_reserved(request, &expected_old).await
    }

    async fn finish_reserved(
        &self,
        request: &PromotionRequest,
        expected_old: &str,
    ) -> Result<PromotionOutcome, DaemonError> {
        let swapped = self
            .cas(
                &request.dispatch_id,
                &request.repo,
                &request.target_ref,
                &request.candidate,
                expected_old,
            )
            .await?;
        if !swapped {
            return self.roll_back_reserved(request).await;
        }
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        self.daemon
            .mesh()
            .failpoints()
            .hit(super::failpoint::Point::PromotionAfterCas)
            .await?;
        self.commit_or_roll_back(request, expected_old).await
    }

    async fn commit_or_roll_back(
        &self,
        request: &PromotionRequest,
        expected_old: &str,
    ) -> Result<PromotionOutcome, DaemonError> {
        if self.commit(request).await? {
            return Ok(PromotionOutcome::Committed);
        }
        let restored = self
            .cas(
                &request.dispatch_id,
                &request.repo,
                &request.target_ref,
                expected_old,
                &request.candidate,
            )
            .await?;
        if !restored {
            return Err(invalid(format!(
                "{} moved after the promotion CAS; rollback refused, reservation kept",
                request.target_ref
            )));
        }
        self.roll_back_reserved(request).await
    }

    async fn drop_staging(&self, request: &PromotionRequest) -> Result<(), DaemonError> {
        if let Some(staging) = &request.staging {
            ContainedGit::private(
                &self.sandbox,
                &staging.git_dir,
                &staging.git_dir,
                &self.ro_dir,
            )
            .run(&["update-ref", "-d", &staging.ref_name])
            .await?
            .ok("delete staging ref")?;
        }
        Ok(())
    }

    /// Boot: a `reserved` row settles under the ref lock, after the S7 exit proof of its git run, judged by
    /// [`Promoter::read_ref`] against the persisted CAS triple.
    pub async fn settle_reserved(
        &self,
        dispatch_id: &str,
        repo: &Path,
    ) -> Result<PromotionOutcome, DaemonError> {
        let row = self.load(dispatch_id).await?;
        if row.state != PromotionState::Reserved {
            return Ok(PromotionOutcome::Refused(row.state));
        }
        let Some(target_ref) = row.target_ref else {
            return Err(invalid("reserved promotion without its CAS triple"));
        };
        let _lock = RefPromotionLock::acquire(repo, &target_ref).await?;
        let row = self.load(dispatch_id).await?;
        if row.state != PromotionState::Reserved {
            return Ok(PromotionOutcome::Refused(row.state));
        }
        if let Some(mut identity) = row
            .identity
            .filter(|identity| identity.exited_at_ms.is_none())
        {
            self.launcher
                .recover(&self.ledger(dispatch_id), &mut identity, false)
                .await?;
        }
        let (Some(target_ref), Some(expected_old), Some(candidate), Some(attempt_id)) = (
            row.target_ref,
            row.expected_old,
            row.candidate,
            row.return_attempt_id,
        ) else {
            return Err(invalid("reserved promotion without its CAS triple"));
        };
        let request = PromotionRequest {
            dispatch_id: dispatch_id.to_owned(),
            repo: repo.to_path_buf(),
            target_ref,
            candidate,
            fence: row.fence,
            attempt_id,
            staging: None,
        };
        let current = self.read_ref(repo, &request.target_ref).await?;
        if current == request.candidate {
            self.commit_or_roll_back(&request, &expected_old).await
        } else if current == expected_old && !row.cancel_requested {
            self.finish_reserved(&request, &expected_old).await
        } else {
            self.roll_back_reserved(&request).await
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::containment::ContainmentPolicy;
    use crate::daemon::DaemonConfig;
    use crate::mesh::failpoint::Point;
    use crate::mesh::lane_process;

    fn host_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(repo)
            .args(args)
            .output()
            .expect("host git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    struct Fixture {
        root: PathBuf,
        promoter: Promoter,
        repo: PathBuf,
        old: String,
        new: String,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Settled {
        state: String,
        promotion: PromotionState,
        failure_reason: Option<String>,
    }

    impl Fixture {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/akp-{}", &id[id.len() - 8..]));
            for dir in ["state", "data/ro", "data/repo", "data/imp.git"] {
                std::fs::create_dir_all(root.join(dir)).expect("dir");
            }
            let daemon = AkortDaemon::open(DaemonConfig::new(root.join("state"))).expect("daemon");
            let launcher = lane_process::test_launcher(daemon.mesh(), crate::SHIM_ENTRY);
            let sandbox = GitSandbox::new(
                ContainmentPolicy::new(),
                &root.join("state"),
                launcher.clone(),
                daemon.mesh().clock().clone(),
            )
            .expect("sandbox");
            let repo = root.join("data/repo");
            host_git(&repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join("a"), "1").expect("a");
            host_git(&repo, &["add", "-A"]);
            host_git(&repo, &["commit", "-q", "-m", "old"]);
            let old = host_git(&repo, &["rev-parse", "HEAD"]);
            std::fs::write(repo.join("a"), "2").expect("a");
            host_git(&repo, &["commit", "-q", "-am", "new"]);
            let new = host_git(&repo, &["rev-parse", "HEAD"]);
            host_git(&repo, &["update-ref", "refs/akort/keep", &new]);
            host_git(&repo, &["reset", "-q", "--hard", &old]);
            let promoter = Promoter {
                daemon,
                sandbox,
                launcher,
                ro_dir: root.join("data/ro"),
                scratch: root.join("data/scratch"),
            };
            Self {
                root,
                promoter,
                repo,
                old,
                new,
            }
        }

        async fn seed(&self, dispatch: &str, published: bool) {
            self.seed_claim(dispatch, published, &self.new.clone(), Some("r"))
                .await;
        }

        /// A `completing` row whose claim (`return_id`, `return_attempt_id = 'a1'`) names `candidate`.
        async fn seed_claim(
            &self,
            dispatch: &str,
            published: bool,
            candidate: &str,
            return_id: Option<&str>,
        ) {
            let (d, c, r) = (
                dispatch.to_owned(),
                candidate.to_owned(),
                return_id.map(|r| format!("{r}-{dispatch}")),
            );
            host(&self.promoter.daemon, move |tx| {
                tx.sql().execute(
                    "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
                       owner_epoch, dispatch_fence, base_sha, dispatched_sha, result_head_sha,
                       lease_expires_at, state, updated_cursor, start_request, return_id, return_attempt_id)
                     VALUES (?1, 'm', 'l', 'a', 'peer', 1, 1, ?2, ?2, ?2, 0, 'completing', 0, x'01', ?3, 'a1')",
                    params![d, c, r],
                )?;
                tx.sql().execute(
                    "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha, published_at)
                     VALUES (?1, 'a1', 'origin_return', 'staged', ?2, ?3)",
                    params![d, c, published.then_some(1i64)],
                )
            })
            .await
            .expect("seed");
        }

        /// `cancel_in_tx` as a user cancel: `completing → cancel_requested`.
        async fn cancel(&self, dispatch: &str) {
            let d = dispatch.to_owned();
            host(&self.promoter.daemon, move |tx| {
                tx.sql().execute(
                    "UPDATE remote_dispatches SET cancel_requested = 1, cancel_origin = 'user',
                       state = 'cancel_requested' WHERE dispatch_id = ?1",
                    params![d],
                )
            })
            .await
            .expect("cancel");
        }

        fn request(&self, dispatch: &str) -> PromotionRequest {
            PromotionRequest {
                dispatch_id: dispatch.into(),
                repo: self.repo.join(".git"),
                target_ref: "refs/heads/main".into(),
                candidate: self.new.clone(),
                fence: 1,
                attempt_id: "a1".into(),
                staging: None,
            }
        }

        fn main(&self) -> String {
            host_git(&self.repo, &["rev-parse", "refs/heads/main"])
        }

        fn has_ref(&self, name: &str) -> bool {
            Command::new("git")
                .arg("-C")
                .arg(&self.repo)
                .args(["rev-parse", "--verify", "--quiet", name])
                .output()
                .expect("host git")
                .status
                .success()
        }

        async fn state(&self, dispatch: &str) -> Row {
            self.promoter.load(dispatch).await.expect("row")
        }

        async fn settled(&self, dispatch: &str) -> Settled {
            let d = dispatch.to_owned();
            host(&self.promoter.daemon, move |tx| {
                tx.sql().query_row(
                    "SELECT state, promotion_state, failure_reason FROM remote_dispatches
                     WHERE dispatch_id = ?1",
                    params![d],
                    |r| {
                        Ok(Settled {
                            state: r.get(0)?,
                            promotion: PromotionState::parse(&r.get::<_, String>(1)?)
                                .expect("promotion state"),
                            failure_reason: r.get(2)?,
                        })
                    },
                )
            })
            .await
            .expect("settled")
        }

        fn reopened(&self) -> Promoter {
            Promoter {
                launcher: lane_process::test_launcher(
                    self.promoter.daemon.mesh(),
                    crate::SHIM_ENTRY,
                ),
                ..self.promoter.clone()
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn settled(state: &str, promotion: PromotionState, reason: Option<&str>) -> Settled {
        Settled {
            state: state.into(),
            promotion,
            failure_reason: reason.map(str::to_owned),
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn promotion_reserves_swaps_and_commits_with_a_proven_exit() {
        let fx = Fixture::new();
        fx.seed("d1", true).await;
        let outcome = fx
            .promoter
            .promote(&fx.request("d1"))
            .await
            .expect("promote");
        assert_eq!(outcome, PromotionOutcome::Committed);
        assert_eq!(fx.main(), fx.new);
        let row = fx.state("d1").await;
        let identity = row.identity.expect("identity persisted");
        assert_eq!(identity.state, ProcState::Exited);
        assert!(identity.shim_pid.is_some() && identity.exited_at_ms.is_some());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn unpublished_returns_and_moved_refs_never_promote() {
        let fx = Fixture::new();
        fx.seed("d1", false).await;
        assert_eq!(
            fx.promoter
                .promote(&fx.request("d1"))
                .await
                .expect("refused"),
            PromotionOutcome::Refused(PromotionState::None)
        );
        fx.seed("d2", true).await;
        let barrier = fx
            .promoter
            .daemon
            .mesh()
            .failpoints()
            .barrier(Point::PromotionAfterReserve);
        let running = {
            let promoter = fx.promoter.clone();
            let request = fx.request("d2");
            tokio::spawn(async move { promoter.promote(&request).await })
        };
        barrier.reached().await;
        let moved = host_git(
            &fx.repo,
            &[
                "commit-tree",
                "-m",
                "moved",
                &format!("{}^{{tree}}", fx.old),
            ],
        );
        host_git(&fx.repo, &["update-ref", "refs/heads/main", &moved]);
        barrier.release();
        assert_eq!(
            running.await.expect("join").expect("cas"),
            PromotionOutcome::RolledBack
        );
        assert_eq!(fx.main(), moved);
        assert_eq!(
            fx.settled("d2").await,
            settled("failed", PromotionState::RolledBack, Some(TARGET_MOVED))
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_before_reserve_deletes_staging_and_leaves_the_ref() {
        let fx = Fixture::new();
        fx.seed("d1", true).await;
        let imp = fx.root.join("data/imp.git");
        let imp_git = ContainedGit::private(&fx.promoter.sandbox, &imp, &imp, &fx.promoter.ro_dir)
            .with_alternates([fx.repo.join(".git/objects")]);
        imp_git.init().expect("imp");
        imp_git
            .run(&["update-ref", "refs/akort/staging/d1/a1", &fx.new])
            .await
            .expect("staging");
        fx.cancel("d1").await;
        let request = PromotionRequest {
            staging: Some(StagingRef {
                git_dir: imp.clone(),
                ref_name: "refs/akort/staging/d1/a1".into(),
            }),
            ..fx.request("d1")
        };
        assert_eq!(
            fx.promoter.promote(&request).await.expect("cancel"),
            PromotionOutcome::RolledBack
        );
        assert_eq!(fx.main(), fx.old);
        assert_eq!(
            fx.settled("d1").await,
            settled("cancelled", PromotionState::RolledBack, None)
        );
        let staging = imp_git
            .run(&[
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/akort/staging/d1/a1",
            ])
            .await
            .expect("q");
        assert!(!staging.success(), "staging ref deleted");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_after_cas_rolls_the_ref_back() {
        let fx = Fixture::new();
        fx.seed("d1", true).await;
        let barrier = fx
            .promoter
            .daemon
            .mesh()
            .failpoints()
            .barrier(Point::PromotionAfterCas);
        let running = {
            let promoter = fx.promoter.clone();
            let request = fx.request("d1");
            tokio::spawn(async move { promoter.promote(&request).await })
        };
        barrier.reached().await;
        assert_eq!(fx.main(), fx.new, "CAS applied before the barrier");
        fx.cancel("d1").await;
        barrier.release();
        assert_eq!(
            running.await.expect("join").expect("promote"),
            PromotionOutcome::RolledBack
        );
        assert_eq!(fx.main(), fx.old);
        assert_eq!(
            fx.settled("d1").await,
            settled("cancelled", PromotionState::RolledBack, None)
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn crashes_after_reserve_and_after_cas_settle_on_reopen() {
        let fx = Fixture::new();
        fx.seed("d1", true).await;
        fx.promoter
            .daemon
            .mesh()
            .failpoints()
            .crash(Point::PromotionAfterReserve);
        fx.promoter
            .promote(&fx.request("d1"))
            .await
            .expect_err("crash after reserve");
        assert_eq!(fx.state("d1").await.state, PromotionState::Reserved);
        assert_eq!(fx.main(), fx.old);
        let settled = fx
            .reopened()
            .settle_reserved("d1", &fx.repo.join(".git"))
            .await
            .expect("settle");
        assert_eq!(settled, PromotionOutcome::Committed);
        assert_eq!(fx.main(), fx.new);

        host_git(&fx.repo, &["update-ref", "refs/heads/main", &fx.old]);
        fx.seed("d2", true).await;
        fx.promoter
            .daemon
            .mesh()
            .failpoints()
            .crash(Point::PromotionAfterCas);
        fx.promoter
            .promote(&fx.request("d2"))
            .await
            .expect_err("crash after cas");
        assert_eq!(fx.state("d2").await.state, PromotionState::Reserved);
        let settled = fx
            .reopened()
            .settle_reserved("d2", &fx.repo.join(".git"))
            .await
            .expect("settle");
        assert_eq!(settled, PromotionOutcome::Committed);
        assert_eq!(fx.main(), fx.new);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn commit_and_dispatch_state_land_in_one_transaction() {
        let fx = Fixture::new();
        fx.seed("d1", true).await;
        assert_eq!(
            fx.promoter
                .promote(&fx.request("d1"))
                .await
                .expect("promote"),
            PromotionOutcome::Committed
        );
        assert_eq!(
            fx.settled("d1").await,
            settled("completed", PromotionState::Committed, None)
        );

        // Without E2 the evidence trigger aborts the settling UPDATE: neither column may move alone.
        host_git(&fx.repo, &["update-ref", "refs/heads/main", &fx.old]);
        fx.seed_claim("d2", true, &fx.new.clone(), None).await;
        fx.promoter
            .promote(&fx.request("d2"))
            .await
            .expect_err("terminal write without evidence");
        assert_eq!(
            fx.settled("d2").await,
            settled("completing", PromotionState::Reserved, None)
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_lock_spans_the_ref_read_through_settlement() {
        let fx = Fixture::new();
        let second = host_git(
            &fx.repo,
            &[
                "commit-tree",
                "-p",
                &fx.new,
                "-m",
                "second",
                &format!("{}^{{tree}}", fx.new),
            ],
        );
        fx.seed("d1", true).await;
        fx.seed_claim("d2", true, &second, Some("r")).await;
        let barrier = fx
            .promoter
            .daemon
            .mesh()
            .failpoints()
            .barrier(Point::PromotionAfterReserve);
        let first = {
            let promoter = fx.promoter.clone();
            let request = fx.request("d1");
            tokio::spawn(async move { promoter.promote(&request).await })
        };
        barrier.reached().await;
        let slot = RefPromotionLock::slot(&fx.repo.join(".git"), "refs/heads/main").expect("slot");
        let contended = slot.contended.notified();
        let later = {
            let promoter = fx.promoter.clone();
            let request = PromotionRequest {
                candidate: second.clone(),
                ..fx.request("d2")
            };
            tokio::spawn(async move { promoter.promote(&request).await })
        };
        contended.await;
        let waiting = fx.state("d2").await;
        assert_eq!(waiting.state, PromotionState::None);
        assert_eq!(
            waiting.expected_old, None,
            "d2 read the ref under d1's lock"
        );
        barrier.release();
        assert_eq!(
            first.await.expect("join").expect("d1"),
            PromotionOutcome::Committed
        );
        assert_eq!(
            later.await.expect("join").expect("d2"),
            PromotionOutcome::Committed
        );
        assert_eq!(fx.state("d2").await.expected_old, Some(fx.new.clone()));
        assert_eq!(fx.main(), second);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn crash_after_reserve_with_an_absent_ref_retries_the_create_cas() {
        let fx = Fixture::new();
        let lane = "refs/akort/lanes/l";
        assert!(!fx.has_ref(lane));
        fx.seed("d1", true).await;
        let request = PromotionRequest {
            target_ref: lane.into(),
            ..fx.request("d1")
        };
        fx.promoter
            .daemon
            .mesh()
            .failpoints()
            .crash(Point::PromotionAfterReserve);
        fx.promoter
            .promote(&request)
            .await
            .expect_err("crash after reserve");
        let reserved = fx.state("d1").await;
        assert_eq!(reserved.state, PromotionState::Reserved);
        assert_eq!(reserved.expected_old.as_deref(), Some(ZERO_SHA));
        assert_eq!(
            fx.reopened()
                .settle_reserved("d1", &fx.repo.join(".git"))
                .await
                .expect("settle"),
            PromotionOutcome::Committed
        );
        assert_eq!(host_git(&fx.repo, &["rev-parse", lane]), fx.new);
        assert_eq!(
            fx.settled("d1").await,
            settled("completed", PromotionState::Committed, None)
        );

        // A cancel after the create CAS restores the ref as absent.
        let created = "refs/akort/lanes/m";
        fx.seed("d2", true).await;
        fx.promoter
            .daemon
            .mesh()
            .failpoints()
            .crash(Point::PromotionAfterCas);
        fx.promoter
            .promote(&PromotionRequest {
                target_ref: created.into(),
                ..fx.request("d2")
            })
            .await
            .expect_err("crash after cas");
        assert!(fx.has_ref(created));
        fx.cancel("d2").await;
        assert_eq!(
            fx.reopened()
                .settle_reserved("d2", &fx.repo.join(".git"))
                .await
                .expect("settle"),
            PromotionOutcome::RolledBack
        );
        assert!(!fx.has_ref(created), "rollback deletes the created ref");
        assert_eq!(
            fx.settled("d2").await,
            settled("cancelled", PromotionState::RolledBack, None)
        );
    }
}
