//! Proof that a revoked lease is free when no lease scope covers it: the sandboxes its holder's sessions ran in, or
//! the kernel groups Wave E starts sessions in. Also whose sessions count, and whether the lease has moved.

use std::future::Future;
use std::pin::Pin;

use akort_daemon_kernel::session::{self, HandleState, LaunchMarker, session_process_id};
use akort_proto::v1;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::cgroup::member_key;
use super::{ProcessHost, holder_agents, ownership_revision};
use crate::state::{DaemonState, HeldSandboxes, LeaseScope, SandboxInit};
use crate::storage::Tx;

pub type ScopeEndFuture<'a> = Pin<Box<dyn Future<Output = ScopeEnd> + Send + 'a>>;

/// Kernel groups that hold everything an agent's sessions started.
pub trait SessionScopes: Send + Sync {
    /// Ends what still runs. `Empty` only if every session of `agent_id` that ran at or after `since`, and every
    /// host that served one, was started inside such a group, and all of those groups are empty now.
    fn end_all<'a>(&'a self, agent_id: &'a str, since: DateTime<Utc>) -> ScopeEndFuture<'a>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeEnd {
    Empty,
    Busy(String),
    Unprovable(String),
}

/// No session runs in a group of its own, so nothing is ended and nothing is proven.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoSessionScopes;

impl SessionScopes for NoSessionScopes {
    fn end_all<'a>(&'a self, _agent_id: &'a str, _since: DateTime<Utc>) -> ScopeEndFuture<'a> {
        Box::pin(async {
            ScopeEnd::Unprovable("its sessions do not run in kernel groups of their own".to_owned())
        })
    }
}

/// The lease is still held by exactly the agents it was granted to. Without a scope record it counts as moved.
pub fn unmoved(state: &DaemonState, lease_id: &str) -> bool {
    let (Some(scope), Some(lease)) = (
        state.internal.lease_scopes.get(lease_id),
        state.get::<v1::Lease>(lease_id),
    ) else {
        return false;
    };
    !scope.moved
        && scope.granted_agents == holder_agents(state, &lease.holder_id)
        && scope.granted_revision == ownership_revision(state, &lease.holder_id)
}

/// The processes a revocation of the lease may watch and end; a later owner's are never among them.
pub fn granted_processes(state: &DaemonState, lease_id: &str) -> Vec<v1::OwnedProcess> {
    let Some(scope) = state.internal.lease_scopes.get(lease_id) else {
        return Vec::new();
    };
    processes_of(state, &scope.granted_agents)
        .cloned()
        .collect()
}

fn processes_of<'a>(
    state: &'a DaemonState,
    agents: &'a [String],
) -> impl Iterator<Item = &'a v1::OwnedProcess> {
    state
        .rows::<v1::OwnedProcess>()
        .values()
        .filter(|process| agents.contains(&process.agent_id))
}

/// One contained session as the grant saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldSession {
    pub process_ref: String,
    pub pid: u32,
    pub start_identity: String,
}

/// The `lease_scope` intent: the scope to make, and the sessions the grant saw (`None`: not all can be covered).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantedScope {
    pub scope_id: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub held: Option<Vec<HeldSession>>,
}

/// Every id is an agent or a lane, and at least one is an agent: of any other holder, such as a linked host's
/// dispatch, no session is on record, which says nothing about what it runs.
pub(super) fn on_record(state: &DaemonState, agents: &[String]) -> bool {
    let is_agent = |id: &String| state.get::<v1::Agent>(id).is_some();
    agents.iter().any(is_agent)
        && agents
            .iter()
            .all(|id| is_agent(id) || state.get::<v1::PlanNode>(id).is_some())
}

/// Every session of `agents`, or `None` unless each one is warm with a process row here and no other row exists.
pub(super) fn held_sessions(tx: &Tx, agents: &[String]) -> Option<Vec<HeldSession>> {
    if !on_record(tx.state(), agents) {
        return None;
    }
    let mut held = Vec::new();
    for agent in agents {
        let handles = session::list_for_agent(tx.sql, agent)
            .inspect_err(|error| {
                tracing::warn!(code = "lease_sessions_unreadable", %agent, %error, "a lease holder's sessions cannot be read; it gets no sandbox proof");
            })
            .ok()?;
        for handle in handles {
            let launching = matches!(
                handle.launch_marker,
                LaunchMarker::PreSpawn | LaunchMarker::Spawning
            );
            if handle.state != HandleState::Warm || launching {
                return None;
            }
            let process_ref = session_process_id(&handle.key);
            let process = tx.get::<v1::OwnedProcess>(&process_ref)?;
            if process.environment_id != tx.env || process.start_identity.is_empty() {
                return None;
            }
            held.push(HeldSession {
                process_ref,
                pid: process.pid,
                start_identity: process.start_identity.clone(),
            });
        }
    }
    (processes_of(tx.state(), agents).count() == held.len()).then_some(held)
}

/// The sandbox init of every held session, or `None` when one cannot be found. Reads the host, so never in a tx.
pub fn find_inits(host: &dyn ProcessHost, held: &[HeldSession]) -> Option<Vec<SandboxInit>> {
    held.iter()
        .map(|session| {
            let (pid, start_identity) = host.sandbox_init(session.pid, &session.start_identity)?;
            Some(SandboxInit {
                session: member_key(session.pid, &session.start_identity),
                pid,
                start_identity,
            })
        })
        .collect()
}

/// Settles a grant's `Pending` record once: `Known` only if every init was found and nothing changed since the grant.
pub fn decide_sandboxes(
    tx: &mut Tx,
    lease_id: &str,
    granted: &GrantedScope,
    inits: Option<Vec<SandboxInit>>,
) {
    let Some(scope) = tx.internal_ref().lease_scopes.get(lease_id) else {
        return;
    };
    if scope.scope_id != granted.scope_id || scope.sandboxes != HeldSandboxes::Pending {
        return;
    }
    let now = held_sessions(tx, &scope.granted_agents);
    let unchanged = now.is_some() && now == granted.held;
    let decided = match inits {
        Some(inits) if unchanged => HeldSandboxes::Known(inits),
        _ => HeldSandboxes::Incomplete,
    };
    if let Some(scope) = tx.internal().lease_scopes.get_mut(lease_id) {
        scope.sandboxes = decided;
    }
}

/// A launch of `agent_id` starts a sandbox the grant never saw: every live lease of the agent loses this proof.
pub(super) fn void_sandboxes(tx: &mut Tx, agent_id: &str) {
    let state = tx.state();
    let held: Vec<String> = state
        .internal
        .lease_scopes
        .iter()
        .filter(|(lease_id, scope)| {
            state.get::<v1::Lease>(lease_id).is_some_and(|lease| {
                scope.granted_agents.iter().any(|agent| agent == agent_id)
                    || holder_agents(state, &lease.holder_id)
                        .iter()
                        .any(|agent| agent == agent_id)
            })
        })
        .map(|(lease_id, _)| lease_id.clone())
        .collect();
    for lease_id in held {
        if let Some(scope) = tx.internal().lease_scopes.get_mut(&lease_id) {
            scope.sandboxes = HeldSandboxes::Incomplete;
        }
    }
}

/// The recorded sandboxes cover the whole roster: every `gone` key is a recorded session or init, and every init is
/// among them. The caller has seen each of `gone` gone.
pub(super) fn sandboxes_cover(scope: &LeaseScope, gone: &[String]) -> bool {
    let HeldSandboxes::Known(inits) = &scope.sandboxes else {
        return false;
    };
    let keys: Vec<String> = inits
        .iter()
        .map(|init| member_key(init.pid, &init.start_identity))
        .collect();
    keys.iter().all(|key| gone.contains(key))
        && gone
            .iter()
            .all(|key| keys.contains(key) || inits.iter().any(|init| init.session == *key))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn sandbox_init(_pid: u32, _start_identity: &str) -> Option<(u32, String)> {
    None
}

#[cfg(target_os = "linux")]
pub(super) use walk::sandbox_init;

#[cfg(target_os = "linux")]
mod walk {
    use super::super::ProcfsHost;

    /// The registered launcher included.
    const MAX_WALK: usize = 16;

    struct Status {
        parent: u32,
        /// The pid in each nested namespace, outermost first.
        namespaces: Vec<u32>,
    }

    fn status(pid: u32) -> Option<Status> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let field = |name: &str| text.lines().find_map(|line| line.strip_prefix(name));
        let namespaces: Vec<u32> = field("NSpid:")?
            .split_whitespace()
            .map(|pid| pid.parse().ok())
            .collect::<Option<_>>()?;
        Some(Status {
            parent: field("PPid:")?.trim().parse().ok()?,
            namespaces,
        })
    }

    /// The one child of `pid`; `None` for none or several.
    fn only_child(pid: u32) -> Option<u32> {
        let mut found = None;
        for task in std::fs::read_dir(format!("/proc/{pid}/task")).ok()? {
            let children = std::fs::read_to_string(task.ok()?.path().join("children")).ok()?;
            for child in children.split_whitespace() {
                if found.replace(child.parse().ok()?).is_some() {
                    return None;
                }
            }
        }
        found
    }

    /// Walks from the outer launcher down a line of single children to the first process of a deeper PID namespace,
    /// which must be its init. Identities are read again at the end, so no reused pid passes.
    pub(in crate::process) fn sandbox_init(
        pid: u32,
        start_identity: &str,
    ) -> Option<(u32, String)> {
        let registered = || ProcfsHost::start_identity(pid).as_deref() == Some(start_identity);
        if !registered() {
            return None;
        }
        let depth = status(pid)?.namespaces.len();
        let mut parent = pid;
        for _ in 1..MAX_WALK {
            let child = only_child(parent)?;
            let identity = ProcfsHost::start_identity(child)?;
            let seen = status(child)?;
            if seen.parent != parent {
                return None;
            }
            if seen.namespaces.len() > depth {
                let proven = seen.namespaces.last() == Some(&1)
                    && ProcfsHost::start_identity(child).as_ref() == Some(&identity)
                    && registered();
                return proven.then_some((child, identity));
            }
            parent = child;
        }
        None
    }
}

#[cfg(test)]
mod tests;
