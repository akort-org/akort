//! The slices as last read back, and the single changes made to them.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::ledger::{Arrivals, Ledger};
use crate::resources::limits::{Home, Observed, SeenProject, Slice, Step, margin};
use crate::resources::scopes::blocking;
use crate::resources::slices::{Names, SliceFs, SliceUsage};

/// How long a decrease waits for usage to fall.
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy)]
pub(super) struct Project {
    pub home: Home,
    pub own: SliceUsage,
    pub child: SliceUsage,
    /// Its home had no process when last read, and nothing was let in since.
    pub empty: bool,
    /// Processes the kernel ended while its limit was being changed.
    pub killed: u64,
}

/// A decrease between its first and its last phase.
#[derive(Debug, Clone, Copy)]
struct Watch {
    target: u64,
    until: Instant,
    /// `None` inside: there was no soft limit, or a restart forgot it.
    old_high: Option<u64>,
    oom_kill: u64,
}

/// A decrease that found too much in use.
#[derive(Debug, Clone, Copy)]
pub(super) struct Short {
    pub target: u64,
    pub current: u64,
}

struct Read {
    own: SliceUsage,
    child: SliceUsage,
    own_populated: bool,
    child_populated: bool,
}

pub(super) struct World {
    names: Names,
    slices: Arc<dyn SliceFs>,
    ledger: Arc<Ledger>,
    pub shared: SliceUsage,
    pub projects: BTreeMap<String, Project>,
    /// Projects whose slices could not be read, so their home is not known.
    pub unread: BTreeMap<String, String>,
    pub shared_unread: Option<String>,
    pub failed: BTreeMap<Slice, String>,
    pub short: BTreeMap<Slice, Short>,
    /// `None` until the first read of live unplaced rows succeeds.
    pub unplaced: Option<BTreeMap<String, usize>>,
    pub unplaced_unread: Option<String>,
    watches: BTreeMap<Slice, Watch>,
}

fn read_slice(slices: &dyn SliceFs, slice: &str) -> io::Result<SliceUsage> {
    Ok(slices.read(slice)?.unwrap_or_default())
}

fn read_project(slices: &dyn SliceFs, names: &Names, project: &str) -> io::Result<Read> {
    let (own, child) = (names.own(project), names.shared_child(project));
    Ok(Read {
        own: read_slice(slices, &own)?,
        child: read_slice(slices, &child)?,
        own_populated: slices.populated(&own)?,
        child_populated: slices.populated(&child)?,
    })
}

impl World {
    pub fn new(names: Names, slices: Arc<dyn SliceFs>, ledger: Arc<Ledger>) -> Self {
        Self {
            names,
            slices,
            ledger,
            shared: SliceUsage::default(),
            projects: BTreeMap::new(),
            unread: BTreeMap::new(),
            shared_unread: None,
            failed: BTreeMap::new(),
            short: BTreeMap::new(),
            unplaced: None,
            unplaced_unread: None,
            watches: BTreeMap::new(),
        }
    }

    pub fn name(&self, slice: &Slice) -> String {
        match slice {
            Slice::Shared => self.names.shared(),
            Slice::Own(project) => self.names.own(project),
            Slice::Child(project) => self.names.shared_child(project),
        }
    }

    /// Reads the shared slice, `projects` and every project known so far.
    pub async fn refresh(&mut self, projects: impl IntoIterator<Item = String>) {
        let wanted: BTreeSet<String> = projects
            .into_iter()
            .chain(self.projects.keys().cloned())
            .chain(self.unread.keys().cloned())
            .collect();
        let names = self.names.clone();
        let read = blocking(&self.slices, move |slices| {
            let shared = read_slice(slices, &names.shared()).map_err(|error| error.to_string());
            let projects: Vec<_> = wanted
                .into_iter()
                .map(|project| {
                    let read = read_project(slices, &names, &project);
                    (project, read.map_err(|error| error.to_string()))
                })
                .collect();
            Ok((shared, projects))
        })
        .await;
        let (shared, projects) = match read {
            Ok(read) => read,
            Err(error) => (Err(error), Vec::new()),
        };
        match shared {
            Ok(shared) => {
                self.shared = shared;
                self.shared_unread = None;
            }
            Err(error) => {
                tracing::error!(code = "slice_unreadable", slice = %self.names.shared(), %error, "memory limits stay as they are");
                self.shared_unread = Some(error);
            }
        }
        for (project, read) in projects {
            match read {
                Ok(read) => self.learn(project, &read),
                Err(error) => {
                    tracing::error!(code = "slice_unreadable", %project, %error, "memory limits stay as they are");
                    self.unread.insert(project, error);
                }
            }
        }
    }

    fn learn(&mut self, project: String, read: &Read) {
        self.unread.remove(&project);
        let known = self.projects.get(&project);
        let home = match known {
            Some(known) => known.home,
            None if read.own_populated => Home::Own,
            None => Home::Shared,
        };
        if read.own_populated && read.child_populated {
            tracing::error!(
                code = "project_in_two_slices",
                %project,
                "processes of one project run in two slices"
            );
        }
        let populated = read.own_populated || read.child_populated;
        let killed = known.map_or(0, |known| known.killed);
        self.projects.insert(
            project,
            Project {
                home,
                own: read.own,
                child: read.child,
                empty: !populated,
                killed,
            },
        );
    }

    /// `None` while something is unread: no limit moves on a guess.
    pub fn observed(&self) -> Option<Observed> {
        if self.shared_unread.is_some() || !self.unread.is_empty() {
            return None;
        }
        let projects = self.projects.iter().map(|(project, now)| {
            let seen = SeenProject {
                home: now.home,
                own: now.own,
                child: now.child,
                movable: now.empty && self.ledger.arrivals(project) == Arrivals::None,
            };
            (project.clone(), seen)
        });
        Some(Observed {
            shared: self.shared,
            projects: projects.collect(),
            held: self
                .failed
                .keys()
                .chain(self.short.keys())
                .cloned()
                .collect(),
        })
    }

    /// When the first empty home stops waiting for a scope that may still appear.
    pub fn next_settled(&self) -> Option<Instant> {
        self.projects
            .iter()
            .filter(|(_, now)| now.empty)
            .filter_map(|(project, _)| match self.ledger.arrivals(project) {
                Arrivals::Until(until) => Some(until),
                Arrivals::None | Arrivals::Open => None,
            })
            .min()
    }

    fn usage(&self, slice: &Slice) -> SliceUsage {
        match slice {
            Slice::Shared => Some(self.shared),
            Slice::Own(id) => self.projects.get(id).map(|now| now.own),
            Slice::Child(id) => self.projects.get(id).map(|now| now.child),
        }
        .unwrap_or_default()
    }

    fn store(&mut self, slice: &Slice, usage: SliceUsage) {
        match slice {
            Slice::Shared => self.shared = usage,
            Slice::Own(id) => {
                if let Some(now) = self.projects.get_mut(id) {
                    now.own = usage;
                }
            }
            Slice::Child(id) => {
                if let Some(now) = self.projects.get_mut(id) {
                    now.child = usage;
                }
            }
        }
    }

    /// Failed and waiting changes are tried again from what the slices say now.
    pub fn retry(&mut self) {
        self.failed.clear();
        self.short.clear();
    }

    pub fn watching(&self) -> bool {
        !self.watches.is_empty()
    }

    /// Before a new wish counts: running decreases let go of their slices, so none stays slowed down for nothing.
    pub async fn abandon_decreases(&mut self) {
        for (slice, watch) in std::mem::take(&mut self.watches) {
            let max = self.usage(&slice).max;
            self.write(&slice, max, watch.old_high, None).await;
        }
    }

    /// Reads usage for every running decrease and gives up on those that waited long enough.
    pub async fn look(&mut self) {
        for (slice, watch) in self.watches.clone() {
            let name = self.name(&slice);
            let read = blocking(&self.slices, move |slices| read_slice(slices, &name)).await;
            let usage = match read {
                Ok(usage) => usage,
                Err(error) => {
                    self.fail(&slice, error);
                    continue;
                }
            };
            self.store(&slice, usage);
            if Instant::now() < watch.until {
                continue;
            }
            let below = watch.target.saturating_sub(margin(watch.target));
            if usage.current <= below {
                continue;
            }
            tracing::info!(
                code = "limit_waits_for_memory",
                slice = %self.name(&slice),
                target = watch.target,
                current = usage.current,
                "a memory limit cannot be lowered yet"
            );
            self.watches.remove(&slice);
            self.write(&slice, usage.max, watch.old_high, None).await;
            let short = Short {
                target: watch.target,
                current: usage.current,
            };
            self.short.insert(slice, short);
        }
    }

    pub async fn apply(&mut self, step: Step) {
        match step {
            Step::Soften {
                slice,
                target,
                high,
            } => {
                let seen = self.usage(&slice);
                let old = self.watches.get(&slice);
                let watch = Watch {
                    target,
                    until: Instant::now() + PATIENCE,
                    old_high: old.map_or(seen.high, |old| old.old_high),
                    oom_kill: old.map_or(seen.oom_kill, |old| old.oom_kill),
                };
                self.watches.insert(slice.clone(), watch);
                self.write(&slice, seen.max, Some(high), None).await;
            }
            Step::Wait { slice, target, .. } => {
                let oom_kill = self.usage(&slice).oom_kill;
                self.watches.entry(slice).or_insert_with(|| Watch {
                    target,
                    until: Instant::now() + PATIENCE,
                    old_high: None,
                    oom_kill,
                });
            }
            Step::Harden {
                slice,
                target,
                below,
            } => {
                let high = self.usage(&slice).high;
                self.write(&slice, Some(target), high, Some(below)).await;
            }
            Step::Set { slice, max, high } => {
                self.write(&slice, max, high, None).await;
                self.watches.remove(&slice);
            }
            Step::Move { project, to } => {
                // A scope may have appeared after the last look, but none can from here on: no permit is out.
                self.refresh([]).await;
                if let Some(now) = self.projects.get_mut(&project)
                    && now.empty
                    && !self.unread.contains_key(&project)
                {
                    now.home = to;
                    tracing::info!(%project, home = ?to, "the project's launches go to another slice");
                }
            }
        }
    }

    /// One change and its proof. With `only_below` nothing is written if usage has grown past it since the last look.
    async fn write(
        &mut self,
        slice: &Slice,
        max: Option<u64>,
        high: Option<u64>,
        only_below: Option<u64>,
    ) {
        let name = self.name(slice);
        let done = blocking(&self.slices, move |slices| {
            let before = read_slice(slices, &name)?;
            if only_below.is_some_and(|below| before.current > below) {
                return Ok((before, before, false));
            }
            slices.set(&name, max, high)?;
            Ok((before, read_slice(slices, &name)?, true))
        })
        .await;
        let (before, after, written) = match done {
            Ok(done) => done,
            Err(error) => {
                self.fail(slice, error);
                return self.reread(slice).await;
            }
        };
        self.store(slice, after);
        if !written {
            return;
        }
        let decrease = self.watches.get_mut(slice);
        let known = decrease
            .as_ref()
            .map_or(before.oom_kill, |watch| watch.oom_kill);
        if let Some(watch) = decrease {
            watch.oom_kill = after.oom_kill;
        }
        let killed = after.oom_kill.saturating_sub(known);
        if killed > 0 {
            tracing::warn!(
                code = "limit_change_killed",
                slice = %self.name(slice),
                killed,
                "the kernel ended processes in a slice while its memory limit was changed"
            );
            if let Some(now) = slice.project().and_then(|id| self.projects.get_mut(id)) {
                now.killed += killed;
            }
        }
        if only_below.is_some() {
            self.watches.remove(slice);
        }
    }

    fn fail(&mut self, slice: &Slice, error: String) {
        tracing::error!(code = "limit_change_failed", slice = %self.name(slice), %error, "a memory limit could not be changed");
        self.watches.remove(slice);
        self.failed.insert(slice.clone(), error);
    }

    /// After a failed change, since part of it may have been applied.
    async fn reread(&mut self, slice: &Slice) {
        let name = self.name(slice);
        match blocking(&self.slices, move |slices| read_slice(slices, &name)).await {
            Ok(usage) => self.store(slice, usage),
            Err(error) => {
                tracing::error!(code = "slice_unreadable", slice = %self.name(slice), %error, "memory limits stay as they are");
                match slice.project() {
                    Some(project) => {
                        self.unread.insert(project.to_owned(), error);
                    }
                    None => self.shared_unread = Some(error),
                }
            }
        }
    }
}
