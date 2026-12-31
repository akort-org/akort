//! Where a launch starts: the `systemd-run` prefix, and the placements the keeper has handed out.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::OsString;
use std::sync::Arc;

use parking_lot::Mutex;

use super::probe::Tools;

#[cfg(test)]
mod tests;

/// Where one process tree starts: the scope and the slice it goes into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub slice: String,
    pub unit: String,
}

impl Placement {
    /// The placement of the `launch`-th start (from 1) in one permit: `U.scope`, `U-2.scope`, `U-3.scope`.
    fn nth(&self, launch: u32) -> Self {
        let mut placement = self.clone();
        if launch > 1 {
            placement.unit = format!("{}-{launch}.scope", unit_stem(&self.unit));
        }
        placement
    }
}

/// A session row's unit without `.scope`: `SliceFs::scopes_with_prefix` of it finds every start of that permit.
pub fn unit_stem(unit: &str) -> &str {
    unit.strip_suffix(".scope").unwrap_or(unit)
}

struct Grant {
    placement: Option<Placement>,
    launches: u32,
}

struct Shared {
    tools: Option<Arc<Tools>>,
    grants: Mutex<HashMap<String, Grant>>,
}

/// Shared by the containment policy and the keeper: agent id -> what its next launch gets. Cheap to clone.
#[derive(Clone)]
pub struct Placements(Arc<Shared>);

impl std::fmt::Debug for Placements {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Placements")
            .field("supported", &self.supported())
            .finish_non_exhaustive()
    }
}

impl Placements {
    pub(crate) fn new(tools: Option<Arc<Tools>>) -> Self {
        Self(Arc::new(Shared {
            tools,
            grants: Mutex::default(),
        }))
    }

    /// Whether launches can be placed in a scope on this host.
    pub fn supported(&self) -> bool {
        self.0.tools.is_some()
    }

    /// Lets `agent_id` launch until the grant is dropped; `None` lets it run outside a scope.
    /// Err: another permit of this agent is still out, or this host cannot place anything.
    pub(crate) fn grant(
        &self,
        agent_id: &str,
        placement: Option<Placement>,
    ) -> Result<PlacementGrant, String> {
        if placement.is_some() && !self.supported() {
            return Err("this computer cannot place a launch in a memory group".to_owned());
        }
        match self.0.grants.lock().entry(agent_id.to_owned()) {
            Entry::Occupied(_) => Err(format!("another launch of agent {agent_id} is under way")),
            Entry::Vacant(slot) => {
                slot.insert(Grant {
                    placement,
                    launches: 0,
                });
                Ok(PlacementGrant {
                    placements: self.clone(),
                    agent_id: agent_id.to_owned(),
                    live: true,
                })
            }
        }
    }

    /// The placement for this agent's launch. Err: no permit is out, so the launch is refused.
    /// Ok(None): permitted to run outside a scope (host without support, no stored limit).
    /// Each call under one permit gets a unit name of its own.
    pub(crate) fn take(&self, agent_id: &str) -> Result<Option<LaunchPrefix>, String> {
        let mut grants = self.0.grants.lock();
        let grant = grants
            .get_mut(agent_id)
            .ok_or_else(|| format!("agent {agent_id} has no launch permit"))?;
        let Some(placement) = &grant.placement else {
            grant.launches += 1;
            return Ok(None);
        };
        let tools = self
            .0
            .tools
            .as_ref()
            .ok_or("this computer cannot place a launch in a memory group")?;
        grant.launches += 1;
        Ok(Some(LaunchPrefix::new(
            tools,
            &placement.nth(grant.launches),
        )))
    }
}

/// Held by a session's `Permit`; dropping it refuses every later launch of the agent.
#[must_use]
#[derive(Debug)]
pub struct PlacementGrant {
    placements: Placements,
    agent_id: String,
    live: bool,
}

impl PlacementGrant {
    /// How many launches were let through so far, unplaced ones included; the scope of a placed one may still
    /// appear late. More can follow.
    pub fn taken(&self) -> u32 {
        let grants = self.placements.0.grants.lock();
        grants.get(&self.agent_id).map_or(0, |grant| grant.launches)
    }

    /// Ends the grant and returns the final count: no launch is let through after it was read.
    pub fn withdraw(mut self) -> u32 {
        self.end()
    }

    fn end(&mut self) -> u32 {
        if !std::mem::take(&mut self.live) {
            return 0;
        }
        let ended = self.placements.0.grants.lock().remove(&self.agent_id);
        ended.map_or(0, |grant| grant.launches)
    }
}

impl Drop for PlacementGrant {
    fn drop(&mut self) {
        self.end();
    }
}

/// The `systemd-run ... /bin/sh -c SCRIPT sh` argv plus the one variable it needs. It goes in front of the whole
/// argv, supervisor included. Every step execs, so pid, process group, working directory and fds stay the caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPrefix {
    pub argv: Vec<OsString>,
    /// For `systemd-run` only; set after the program's own variables. The script unsets it again.
    pub env: Vec<(OsString, OsString)>,
}

impl LaunchPrefix {
    pub fn new(tools: &Tools, placement: &Placement) -> Self {
        let mut argv = vec![tools.systemd_run.clone().into_os_string()];
        argv.extend(
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--expand-environment=no",
            ]
            .map(OsString::from),
        );
        argv.push(format!("--slice={}", placement.slice).into());
        argv.push(format!("--unit={}", placement.unit).into());
        // Its default is the whole command line, secrets included, which the journal keeps.
        argv.push(format!("--description={}", placement.unit).into());
        argv.extend(["-p", "Delegate=yes", "-p", "OOMPolicy=continue", "--"].map(OsString::from));
        argv.push(tools.sh.clone().into_os_string());
        argv.push("-c".into());
        argv.push(script(tools).into());
        argv.push("sh".into());
        Self {
            argv,
            env: vec![(
                "XDG_RUNTIME_DIR".into(),
                tools.runtime_dir.clone().into_os_string(),
            )],
        }
    }
}

/// Absolute tool paths, because the launch may bring no `PATH` or the program's own; the probe refuses unsafe ones.
fn script(tools: &Tools) -> String {
    format!(
        r#"g=/sys/fs/cgroup$({sed} -n "s/^0:://p" /proc/self/cgroup)
{mkdir} "$g/main" && echo 0 >"$g/main/cgroup.procs" && echo "+memory" >"$g/cgroup.subtree_control" || exit 94
unset XDG_RUNTIME_DIR; exec "$@""#,
        sed = tools.sed.display(),
        mkdir = tools.mkdir.display(),
    )
}
