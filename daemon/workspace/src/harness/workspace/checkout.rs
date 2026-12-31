use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::state::{AgentCheckout, CheckoutState, DaemonState};
use akort_provider_types::launch_env::{ENV_CHECKOUT_FENCE, ENV_CHECKOUT_RW_DIRS};

use super::{ResolvedWorkspace, WorkspaceError, canonical_dir, invalid};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutFence {
    pub owner_agent_id: String,
    pub generation: u64,
    pub cwd: PathBuf,
}

pub(super) struct VerifiedCheckout {
    pub(super) owner_agent_id: String,
    pub(super) generation: u64,
    pub(super) cwd: PathBuf,
    pub(super) path: PathBuf,
    pub(super) bound_root: PathBuf,
    pub(super) git_dir: PathBuf,
}

pub fn agent_checkout_fence(
    state: &DaemonState,
    agent_id: &str,
) -> Result<Option<CheckoutFence>, WorkspaceError> {
    let Some((owner_agent_id, checkout)) = resolve_ready_checkout(state, agent_id)? else {
        return Ok(None);
    };
    Ok(Some(CheckoutFence {
        owner_agent_id: owner_agent_id.to_owned(),
        generation: checkout.generation,
        cwd: PathBuf::from(&checkout.cwd),
    }))
}

pub fn agent_checkout_dir(
    state: &DaemonState,
    agent_id: &str,
) -> Result<Option<PathBuf>, WorkspaceError> {
    Ok(agent_checkout_fence(state, agent_id)?.map(|fence| fence.cwd))
}

/// Every `Ready` checkout of the mission, owner order.
pub fn mission_checkout_roots(state: &DaemonState, mission_id: &str) -> Vec<CheckoutFence> {
    state
        .internal
        .agents
        .iter()
        .filter(|(_, meta)| meta.mission_id == mission_id)
        .filter_map(|(owner_id, meta)| {
            let checkout = meta.checkout.as_ref()?;
            if checkout.state != CheckoutState::Ready || checkout.cwd.trim().is_empty() {
                return None;
            }
            Some(CheckoutFence {
                owner_agent_id: owner_id.clone(),
                generation: checkout.generation,
                cwd: PathBuf::from(&checkout.cwd),
            })
        })
        .collect()
}

fn resolve_ready_checkout<'s>(
    state: &'s DaemonState,
    agent_id: &'s str,
) -> Result<Option<(&'s str, &'s AgentCheckout)>, WorkspaceError> {
    let Some(meta) = state.internal.agents.get(agent_id) else {
        return Ok(None);
    };
    let (owner_id, checkout) = if let Some(checkout) = meta.checkout.as_ref() {
        (agent_id, checkout)
    } else if let Some(owner_id) = meta.checkout_from.as_deref() {
        let Some(checkout) = state
            .internal
            .agents
            .get(owner_id)
            .and_then(|owner| owner.checkout.as_ref())
        else {
            return Err(invalid(
                agent_id,
                Path::new(""),
                &format!("shared worktree owner {owner_id:?} has no checkout"),
            ));
        };
        (owner_id, checkout)
    } else {
        return Ok(None);
    };

    if checkout.state != CheckoutState::Ready {
        let reason = match checkout.state {
            CheckoutState::Ready => unreachable!(),
            CheckoutState::Provisioning => {
                format!("worktree for {owner_id:?} is still provisioning")
            }
            CheckoutState::Removing => format!("worktree for {owner_id:?} is being removed"),
            CheckoutState::Removed => format!("worktree for {owner_id:?} has been removed"),
            CheckoutState::Failed => match checkout
                .error
                .as_deref()
                .map(str::trim)
                .filter(|err| !err.is_empty())
            {
                Some(err) => format!("worktree for {owner_id:?} failed: {err}"),
                None => format!("worktree for {owner_id:?} failed"),
            },
        };
        return Err(invalid(agent_id, Path::new(&checkout.cwd), &reason));
    }

    if checkout.cwd.trim().is_empty() {
        return Err(invalid(
            agent_id,
            Path::new(&checkout.cwd),
            &format!("ready worktree for {owner_id:?} has no cwd"),
        ));
    }

    Ok(Some((owner_id, checkout)))
}

pub(super) fn resolve_verified_checkout(
    state: &DaemonState,
    agent_id: &str,
) -> Result<Option<VerifiedCheckout>, WorkspaceError> {
    let Some((owner_id, checkout)) = resolve_ready_checkout(state, agent_id)? else {
        return Ok(None);
    };
    let cwd = verify_canonical_dir(agent_id, &checkout.cwd, "worktree cwd")?;
    let path = verify_canonical_dir(agent_id, &checkout.path, "worktree root")?;
    if !cwd.starts_with(&path) {
        return Err(invalid(
            agent_id,
            &cwd,
            &format!(
                "worktree cwd {} is not inside worktree root {}",
                cwd.display(),
                path.display()
            ),
        ));
    }
    let (bound_root, git_dir) = verify_bound_repo(agent_id, &checkout.bound_root)?;
    Ok(Some(VerifiedCheckout {
        owner_agent_id: owner_id.to_owned(),
        generation: checkout.generation,
        cwd,
        path,
        bound_root,
        git_dir,
    }))
}

fn verify_canonical_dir(id: &str, raw: &str, label: &str) -> Result<PathBuf, WorkspaceError> {
    if raw.trim().is_empty() {
        return Err(invalid(id, Path::new(raw), &format!("{label} is empty")));
    }
    let path = Path::new(raw);
    let canonical =
        canonical_dir(path).map_err(|reason| invalid(id, path, &format!("{label}: {reason}")))?;
    if canonical != path {
        return Err(invalid(
            id,
            path,
            &format!(
                "{label} is not canonical (resolves to {})",
                canonical.display()
            ),
        ));
    }
    Ok(canonical)
}

fn verify_bound_repo(id: &str, raw: &str) -> Result<(PathBuf, PathBuf), WorkspaceError> {
    let bound_root = verify_canonical_dir(id, raw, "bound repository root")?;
    let git_dir = bound_root.join(".git");
    match std::fs::symlink_metadata(&git_dir) {
        Ok(meta) if meta.is_dir() => Ok((bound_root, git_dir)),
        Ok(_) => Err(invalid(
            id,
            &git_dir,
            "bound repository .git is not a real directory",
        )),
        Err(err) => Err(invalid(
            id,
            &git_dir,
            &format!("bound repository .git is unreadable: {err}"),
        )),
    }
}

pub(super) fn strip_bound_root_folders(resolved: &mut ResolvedWorkspace, bound_root: &Path) {
    resolved
        .target_folders
        .retain(|folder| !overlaps_bound_root(Path::new(folder), bound_root));
    resolved
        .tracked_folders
        .retain(|folder| !overlaps_bound_root(Path::new(folder), bound_root));
}

fn overlaps_bound_root(folder: &Path, bound_root: &Path) -> bool {
    let candidate = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    candidate.starts_with(bound_root) || bound_root.starts_with(&candidate)
}

pub(super) fn apply_launch_env(
    env: &mut BTreeMap<String, String>,
    verified: &VerifiedCheckout,
) -> Result<(), WorkspaceError> {
    let mut rw_dirs = vec![path_utf8(
        &verified.owner_agent_id,
        &verified.git_dir,
        "repository .git directory",
    )?];
    if verified.cwd != verified.path {
        rw_dirs.push(path_utf8(
            &verified.owner_agent_id,
            &verified.path,
            "worktree root",
        )?);
    }
    let encoded = serde_json::to_string(&rw_dirs).map_err(|err| {
        invalid(
            ENV_CHECKOUT_RW_DIRS,
            &verified.cwd,
            &format!("failed to encode {ENV_CHECKOUT_RW_DIRS}: {err}"),
        )
    })?;
    env.insert(ENV_CHECKOUT_RW_DIRS.to_owned(), encoded);
    env.insert(
        ENV_CHECKOUT_FENCE.to_owned(),
        format!("{}:{}", verified.owner_agent_id, verified.generation),
    );
    Ok(())
}

fn path_utf8(id: &str, path: &Path, label: &str) -> Result<String, WorkspaceError> {
    let value = path
        .to_str()
        .ok_or_else(|| invalid(id, path, &format!("{label} path is not valid UTF-8")))?;
    if value.contains('\0') {
        return Err(invalid(
            id,
            path,
            &format!("{label} path contains a NUL byte"),
        ));
    }
    Ok(value.to_owned())
}
