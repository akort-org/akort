//! Which launch permits are out, and which launches are so young that their scope may not exist yet.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

/// How long after a launch step a scope may still appear.
pub(in crate::resources) const SETTLE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::resources) struct Out {
    pub project: String,
    pub agent: Option<String>,
    pub attempt: Option<String>,
    /// It may start a process below one of our slices.
    pub placed: bool,
    /// It may start a process at all.
    pub process: bool,
}

struct Launched {
    project: String,
    at: Instant,
}

#[derive(Default)]
struct Inner {
    out: BTreeMap<String, Out>,
    /// Given back unused; the row is about to be deleted.
    unused: BTreeSet<String>,
    launched: BTreeMap<String, Launched>,
}

#[derive(Default)]
pub(in crate::resources) struct Ledger(Mutex<Inner>);

impl Ledger {
    pub fn issue(&self, launch_id: &str, out: Out) {
        self.0.lock().out.insert(launch_id.to_owned(), out);
    }

    /// The permit is back. `kept`: its row stays. `used`: a scope may still appear within [`SETTLE`].
    pub fn give_back(&self, launch_id: &str, kept: bool, used: bool) {
        let mut inner = self.0.lock();
        let now = Instant::now();
        inner
            .launched
            .retain(|_, launched| now < launched.at + SETTLE);
        if !kept {
            inner.unused.insert(launch_id.to_owned());
        }
        if let Some(out) = inner.out.remove(launch_id)
            && out.placed
            && (kept || used)
        {
            let project = out.project;
            inner
                .launched
                .insert(launch_id.to_owned(), Launched { project, at: now });
        }
    }

    /// The row of an unused permit is deleted.
    pub fn forget(&self, launch_id: &str) {
        self.0.lock().unused.remove(launch_id);
    }

    /// Launches whose row may still be deleted.
    pub fn undecided(&self) -> BTreeSet<String> {
        let inner = self.0.lock();
        inner.out.keys().chain(&inner.unused).cloned().collect()
    }

    /// A missing scope proves that this launch is over: its permit is back and it had time to appear.
    pub fn settled(&self, launch_id: &str) -> bool {
        let inner = self.0.lock();
        !inner.out.contains_key(launch_id)
            && !inner.unused.contains(launch_id)
            && inner
                .launched
                .get(launch_id)
                .is_none_or(|launched| Instant::now() >= launched.at + SETTLE)
    }

    pub fn agent_launching(&self, agent_id: &str) -> bool {
        self.any(|out| out.process && out.agent.as_deref() == Some(agent_id))
    }

    pub fn attempt_launching(&self, attempt_id: &str) -> bool {
        self.any(|out| out.attempt.as_deref() == Some(attempt_id))
    }

    fn any(&self, wanted: impl Fn(&Out) -> bool) -> bool {
        self.0.lock().out.values().any(wanted)
    }

    /// Whether a process of the project may still appear in its home, and if only a young launch is the reason,
    /// when that is over.
    pub fn arrivals(&self, project: &str) -> Arrivals {
        let inner = self.0.lock();
        if inner
            .out
            .values()
            .any(|out| out.placed && out.project == project)
        {
            return Arrivals::Open;
        }
        let now = Instant::now();
        inner
            .launched
            .values()
            .filter(|launched| launched.project == project)
            .map(|launched| launched.at + SETTLE)
            .filter(|until| *until > now)
            .max()
            .map_or(Arrivals::None, Arrivals::Until)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::resources) enum Arrivals {
    None,
    Until(Instant),
    Open,
}
