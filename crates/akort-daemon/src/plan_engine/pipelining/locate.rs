//! Finds the branch, tip and worktree of a lane in the bound repository.

use std::path::{Path, PathBuf};

use akort_proto::v1;
use rusqlite::{OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use super::git::{Head, RepoGit, WorktreeEntry, needs, short_branch};
use super::{NeedsReconcile, ReconcileReason};
use crate::error::{Rejection, issue};
use crate::plan_engine::lane_pr;
use crate::state::DaemonState;
use crate::storage::Tx;

const SET_WORKTREE: &str =
    r#"edit_node(patch_ref={kind:"worktree", id:"/absolute/path/of/the/worktree"})"#;

/// The project's repository as bound right now; every off-lock git fact carries the one it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoBinding {
    pub project_id: String,
    pub repo_root: PathBuf,
}

impl RepoBinding {
    /// `None` when the node has no mission, the mission no project, or the project no bound repository.
    pub(crate) fn current(tx: &Tx, node_id: &str) -> Result<Option<Self>, Rejection> {
        let project_id = tx
            .state()
            .internal
            .nodes
            .get(node_id)
            .and_then(|meta| tx.get::<v1::Mission>(&meta.mission_id))
            .map(|mission| mission.project_id.clone())
            .filter(|project_id| !project_id.is_empty());
        let Some(project_id) = project_id else {
            return Ok(None);
        };
        let repo_root: Option<String> = tx
            .sql()
            .query_row(
                "SELECT repo_root FROM project_repo_bindings WHERE project_id = ?1",
                params![project_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| issue(v1::IssueCode::Unsupported))?;
        Ok(repo_root.map(|repo_root| Self {
            project_id,
            repo_root: repo_root.into(),
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Locator {
    Worktree(PathBuf),
    Branch(String),
}

/// `branch` is the short name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Lane {
    pub branch: String,
    pub tip: String,
    pub worktree: Option<PathBuf>,
}

/// The first input that is present decides, even if `resolve` then fails on it.
pub(super) fn locator(state: &DaemonState, node: &v1::PlanNode) -> Option<Locator> {
    let worktree = node
        .worktree_ref
        .as_ref()
        .map(|worktree| Path::new(&worktree.id))
        .filter(|path| path.is_absolute());
    if let Some(path) = worktree {
        return Some(Locator::Worktree(path.to_owned()));
    }
    let marked = state
        .internal
        .pipelining
        .mark(&node.id)
        .and_then(|mark| mark.branch.as_deref())
        .filter(|branch| !branch.is_empty());
    let branch = marked.or_else(|| {
        lane_pr(state, &node.id)
            .map(|pr| pr.branch.as_str())
            .filter(|branch| !branch.is_empty())
    })?;
    Some(Locator::Branch(short_branch(branch).to_owned()))
}

fn unresolved(detail: &str) -> NeedsReconcile {
    needs(ReconcileReason::WorktreeUnresolved, detail, Vec::new())
}

/// Rejects names that git would read as an expression such as `main~1` instead of a branch.
fn is_branch_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && !name.contains("@{")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
}

/// A listed worktree whose directory was deleted stays listed until `git worktree prune`.
async fn is_present(entry: &WorktreeEntry) -> bool {
    matches!(
        tokio::fs::try_exists(entry.path.join(".git")).await,
        Ok(true)
    )
}

/// A path of the lane's worktree that another repository has taken over.
pub(super) fn foreign(path: &Path) -> NeedsReconcile {
    unresolved(&format!(
        "{} now holds a checkout of another repository, not of the bound one; put the lane's worktree back or correct it with {SET_WORKTREE}, then rerun reconcile_upstream",
        path.display()
    ))
}

/// What the registered worktree at `path` has checked out.
async fn head_at(
    git: &RepoGit,
    entries: &[WorktreeEntry],
    path: &Path,
) -> Result<Head, NeedsReconcile> {
    let shown = path.display();
    let wanted = tokio::fs::canonicalize(path).await.map_err(|error| {
        unresolved(&format!(
            "the lane's worktree {shown} cannot be opened ({error}); correct it with {SET_WORKTREE}"
        ))
    })?;
    for entry in entries {
        let listed = tokio::fs::canonicalize(&entry.path).await;
        if listed.is_ok_and(|listed| listed == wanted) && is_present(entry).await {
            return git.head(&wanted).await?.ok_or_else(|| foreign(path));
        }
    }
    Err(unresolved(&format!(
        "{shown} is not a worktree of the bound repository; correct it with {SET_WORKTREE}"
    )))
}

pub(super) async fn resolve(
    git: &RepoGit,
    locator: Option<&Locator>,
) -> Result<Lane, NeedsReconcile> {
    let Some(locator) = locator else {
        return Err(unresolved(&format!(
            "the lane has no absolute worktree_ref, no branch from mark_code_ready and no linked PR with a branch; set one with {SET_WORKTREE}"
        )));
    };
    let entries = git.worktrees().await?;
    let (branch, tip) = match locator {
        Locator::Worktree(path) => {
            let head = head_at(git, &entries, path).await?;
            let Some(branch) = head.branch else {
                let detail = format!(
                    "HEAD of {} is detached at {}; check out the lane's branch there",
                    path.display(),
                    head.tip.as_deref().unwrap_or("no commit")
                );
                return Err(needs(
                    ReconcileReason::WorktreeDetached,
                    &detail,
                    Vec::new(),
                ));
            };
            (branch, head.tip)
        }
        Locator::Branch(name) => {
            let branch = short_branch(name).to_owned();
            let tip = if is_branch_name(&branch) {
                git.commit(&format!("refs/heads/{branch}")).await?
            } else {
                None
            };
            (branch, tip)
        }
    };
    let Some(tip) = tip else {
        return Err(unresolved(&format!(
            "the bound repository has no branch {branch:?} with a commit; fetch or create it, or set the lane's worktree with {SET_WORKTREE}"
        )));
    };
    let mut holders = Vec::new();
    for entry in &entries {
        if entry.branch.as_deref() != Some(branch.as_str()) || !is_present(entry).await {
            continue;
        }
        if git.owns(&entry.path).await? {
            holders.push(entry.path.clone());
        } else {
            tracing::warn!(branch, path = %entry.path.display(), "a registered worktree now holds another repository; ignoring it");
        }
    }
    if holders.len() > 1 {
        return Err(unresolved(&format!(
            "branch {branch:?} is checked out in several worktrees, so moving it would leave the others stale: {holders:?}"
        )));
    }
    Ok(Lane {
        branch,
        tip,
        worktree: holders.pop(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::CodeReady;
    use super::super::git::tests::Repo;
    use super::*;
    use crate::AkortDaemon;
    use crate::daemon::DaemonConfig;
    use crate::state::NodeMeta;

    const NODE: &str = "lane-n";

    fn worktree_ref(id: &str) -> Option<v1::Ref> {
        Some(v1::Ref {
            kind: "worktree".into(),
            id: id.into(),
            ..Default::default()
        })
    }

    fn node(worktree: &str) -> v1::PlanNode {
        v1::PlanNode {
            id: NODE.into(),
            worktree_ref: worktree_ref(worktree),
            ..Default::default()
        }
    }

    fn state(marked: Option<&str>, pr: Option<&str>) -> DaemonState {
        let mut state = DaemonState::default();
        if let Some(branch) = marked {
            let mark = CodeReady {
                code_ready: true,
                sha: "1".repeat(40),
                branch: Some(branch.into()),
                final_sha: None,
            };
            let pipelining = Arc::make_mut(&mut state.internal.pipelining);
            pipelining.nodes.insert(NODE.into(), mark);
        }
        if let Some(branch) = pr {
            let pr = v1::PullRequest {
                lane_id: NODE.into(),
                branch: branch.into(),
                ..Default::default()
            };
            state.tables.prs.insert("pr-1".into(), pr);
        }
        state
    }

    fn branch(name: &str) -> Option<Locator> {
        Some(Locator::Branch(name.into()))
    }

    async fn refused(git: &RepoGit, locator: Option<Locator>) -> NeedsReconcile {
        resolve(git, locator.as_ref())
            .await
            .expect_err("the lane must not resolve")
    }

    #[test]
    fn the_first_present_input_decides() {
        let all = state(Some("marked"), Some("pull"));
        assert_eq!(
            locator(&all, &node("/w t/lane")),
            Some(Locator::Worktree("/w t/lane".into()))
        );
        for opaque in ["", "wt-7", "relative/dir"] {
            assert_eq!(locator(&all, &node(opaque)), branch("marked"));
        }
        assert_eq!(
            locator(
                &all,
                &v1::PlanNode {
                    id: NODE.into(),
                    ..Default::default()
                }
            ),
            branch("marked")
        );
        assert_eq!(
            locator(&state(None, Some("refs/heads/pull")), &node("")),
            branch("pull")
        );
        assert_eq!(
            locator(&state(Some(""), Some("pull")), &node("")),
            branch("pull")
        );
    }

    #[tokio::test]
    async fn an_empty_pr_branch_falls_through_to_unresolved() {
        let found = locator(&state(None, Some("")), &node(""));
        assert_eq!(found, None);
        let repo = Repo::new();
        let record = refused(&repo.open().await, found).await;
        assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
        for named in ["worktree_ref", "mark_code_ready", "linked PR", "edit_node("] {
            assert!(record.detail.contains(named), "{named}: {}", record.detail);
        }
    }

    #[tokio::test]
    async fn worktree_and_branch_find_the_same_lane() {
        let repo = Repo::new();
        let lane = repo.worktree("lane");
        let tip = repo.commit(&lane, &[("l.txt", "lane\n")]);
        let git = repo.open().await;
        let expected = Lane {
            branch: "lane".into(),
            tip,
            worktree: Some(lane.clone()),
        };
        for found in [
            Locator::Worktree(lane.clone()),
            Locator::Branch("lane".into()),
        ] {
            assert_eq!(resolve(&git, Some(&found)).await, Ok(expected.clone()));
        }
        let alias = repo.dir().join("alias");
        std::os::unix::fs::symlink(&lane, &alias).expect("symlink");
        let found = resolve(&git, Some(&Locator::Worktree(alias))).await;
        assert_eq!(found, Ok(expected));
    }

    #[tokio::test]
    async fn a_clone_at_a_registered_path_is_not_the_lane() {
        let repo = Repo::new();
        let lane = repo.worktree("lane");
        let tip = repo.commit(&lane, &[("l.txt", "lane\n")]);
        std::fs::rename(&lane, repo.dir().join("away")).expect("move away");
        let shown = lane.to_str().expect("utf8");
        repo.git(repo.main(), &["clone", "-q", "-b", "lane", ".", shown]);
        repo.commit(&lane, &[("l.txt", "elsewhere\n")]);
        let git = repo.open().await;
        let record = refused(&git, Some(Locator::Worktree(lane.clone()))).await;
        assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
        assert!(record.detail.contains("edit_node("), "{}", record.detail);
        let found = resolve(&git, branch("lane").as_ref()).await.expect("lane");
        assert_eq!((found.tip, found.worktree), (tip, None));
    }

    #[tokio::test]
    async fn moved_and_submodule_worktrees_are_still_the_lane() {
        let repo = Repo::new();
        let (lane, moved) = (repo.worktree("lane"), repo.dir().join("moved lane"));
        let args = ["worktree", "move", lane.to_str().expect("utf8")];
        let to = moved.to_str().expect("utf8");
        repo.git(repo.main(), &[&args[..], &[to]].concat());
        let git = repo.open().await;
        let found = resolve(&git, Some(&Locator::Worktree(moved.clone()))).await;
        assert_eq!(found.expect("moved").worktree, Some(moved));
        refused(&git, Some(Locator::Worktree(lane))).await;

        let outer = Repo::new();
        let source = repo.main().to_str().expect("utf8");
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            source,
            "sub",
        ];
        outer.git(outer.main(), &add);
        let (inner, linked) = (outer.main().join("sub"), outer.dir().join("sub lane"));
        let shown = linked.to_str().expect("utf8");
        outer.git(&inner, &["worktree", "add", "-q", "-b", "sub-lane", shown]);
        let git = RepoGit::open(&inner).await.expect("submodule");
        let found = resolve(&git, Some(&Locator::Worktree(linked.clone()))).await;
        let found = found.expect("submodule lane");
        assert_eq!(
            (found.branch.as_str(), found.worktree),
            ("sub-lane", Some(linked))
        );
        let other = Some(Locator::Worktree(outer.main().to_owned()));
        assert_eq!(
            refused(&git, other).await.reason,
            ReconcileReason::WorktreeUnresolved
        );
    }

    #[tokio::test]
    async fn a_branch_without_a_worktree_still_has_a_tip() {
        let repo = Repo::new();
        repo.git(repo.main(), &["branch", "idle"]);
        let gone = repo.worktree("gone");
        std::fs::remove_dir_all(&gone).expect("delete worktree");
        let git = repo.open().await;
        for name in ["idle", "gone"] {
            let lane = resolve(&git, branch(name).as_ref()).await.expect("lane");
            assert_eq!((lane.tip, lane.worktree), (repo.tip("main"), None));
        }
    }

    #[tokio::test]
    async fn an_input_that_fails_never_falls_through() {
        let repo = Repo::new();
        let elsewhere = Repo::new();
        let nested = repo.main().join("nested");
        std::fs::create_dir(&nested).expect("dir");
        let git = repo.open().await;
        let missing = repo.dir().join("missing");
        for path in [missing, nested, elsewhere.main().to_owned()] {
            let node = node(path.to_str().expect("utf8"));
            let found = locator(&state(Some("main"), Some("main")), &node);
            let record = refused(&git, found).await;
            assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
            assert!(record.detail.contains("edit_node("), "{}", record.detail);
        }
        for name in ["nope", "main~0", "main^{commit}", "main@{0}", "a b", ""] {
            let record = refused(&git, branch(name)).await;
            assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved, "{name}");
        }
    }

    #[tokio::test]
    async fn a_detached_worktree_is_named() {
        let repo = Repo::new();
        let lane = repo.worktree("lane");
        repo.git(&lane, &["checkout", "-q", "--detach"]);
        let git = repo.open().await;
        let record = refused(&git, Some(Locator::Worktree(lane.clone()))).await;
        assert_eq!(record.reason, ReconcileReason::WorktreeDetached);
        assert!(record.detail.contains(lane.to_str().expect("utf8")));
        let by_branch = resolve(&git, branch("lane").as_ref()).await.expect("lane");
        assert_eq!(by_branch.worktree, None);
    }

    #[tokio::test]
    async fn a_branch_checked_out_twice_is_refused() {
        let repo = Repo::new();
        let lane = repo.worktree("lane");
        let second = repo.dir().join("second");
        let second = second.to_str().expect("utf8");
        repo.git(
            repo.main(),
            &["worktree", "add", "-q", "--force", second, "lane"],
        );
        let git = repo.open().await;
        for found in [Locator::Branch("lane".into()), Locator::Worktree(lane)] {
            let record = refused(&git, Some(found)).await;
            assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
            assert!(record.detail.contains("second"), "{}", record.detail);
        }
    }

    #[tokio::test]
    async fn the_binding_follows_node_mission_and_project() {
        let repo = Repo::new();
        let config = DaemonConfig::new(repo.dir().join("state"));
        let daemon = AkortDaemon::open(config).expect("open daemon");
        let bindings = daemon
            .host(|tx| {
                for (node, mission) in [(NODE, "m-bound"), ("unbound", "m-unbound")] {
                    let meta = NodeMeta {
                        mission_id: mission.into(),
                        ..Default::default()
                    };
                    tx.internal().nodes.insert(node.into(), meta);
                    tx.put(v1::Mission {
                        r#ref: Some(tx.make_ref("missions", mission, 1)),
                        project_id: format!("project-{mission}"),
                        ..Default::default()
                    });
                }
                let insert = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES ('project-m-bound', '/the repo', 'now')";
                tx.sql()
                    .execute(insert, [])
                    .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                [NODE, "unbound", "unknown"]
                    .into_iter()
                    .map(|node| RepoBinding::current(tx, node))
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .expect("host")
            .expect("bindings");
        let bound = RepoBinding {
            project_id: "project-m-bound".into(),
            repo_root: "/the repo".into(),
        };
        assert_eq!(bindings, [Some(bound), None, None]);
    }
}
