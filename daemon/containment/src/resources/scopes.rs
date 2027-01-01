//! Ends what runs in memory groups and proves it gone: for a lease's sessions, for a verify attempt, and for the
//! `resource_scopes` rows themselves.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

use super::launch::unit_stem;
use super::slices::SliceFs;
use super::{ResourceHost, Resources, Support};
use crate::process::cgroup::{self, Created, ProcsFd, Removal, RemovalFuture};
use crate::process::session_proof::{ScopeEnd, ScopeEndFuture, SessionScopes};
use crate::state::ScopeParent;

pub(super) mod rows;
#[cfg(test)]
mod tests;

pub use rows::{ScopeKind, ScopeRow};

/// How long an end may take before the scope counts as still running.
const END_LIMIT: Duration = Duration::from_secs(10);
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// What is known once a verify attempt's scopes were ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptEnd {
    /// Every scope of the attempt was seen gone, or there was none.
    Proven,
    /// Some of it ran outside a scope, and those rows were closed without proof; every scope was seen gone.
    Unproven,
}

/// What names the scopes to end.
#[derive(Clone)]
enum Target {
    /// A session row's unit and every further start of its permit.
    Session(String),
    /// Exactly this unit: `…-1` is also how `…-10` starts.
    Unit(String),
    /// All generations of one attempt.
    Attempt(String),
}

impl Target {
    fn of(row: &ScopeRow) -> Option<Self> {
        let unit = row.unit.clone()?;
        Some(match row.kind {
            ScopeKind::Session => Self::Session(unit),
            _ => Self::Unit(unit),
        })
    }

    /// The names of the scopes that exist now. Blocks.
    fn find(&self, slices: &dyn SliceFs) -> std::io::Result<BTreeSet<String>> {
        let (prefix, exact) = match self {
            Self::Session(unit) => (unit_stem(unit), None),
            Self::Unit(unit) => (unit.as_str(), Some(unit)),
            Self::Attempt(prefix) => (prefix.as_str(), None),
        };
        let mut names = names(slices.scopes_with_prefix(prefix)?)?;
        if let Some(exact) = exact {
            names.retain(|name| name == exact);
        }
        Ok(names)
    }
}

fn names(folders: Vec<PathBuf>) -> std::io::Result<BTreeSet<String>> {
    folders
        .into_iter()
        .map(|folder| {
            folder
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("{} is not a scope folder", folder.display()),
                    )
                })
        })
        .collect()
}

/// Runs one blocking slice call off the runtime's own threads.
pub(super) async fn blocking<T: Send + 'static>(
    slices: &Arc<dyn SliceFs>,
    call: impl FnOnce(&dyn SliceFs) -> std::io::Result<T> + Send + 'static,
) -> Result<T, String> {
    let slices = slices.clone();
    match tokio::task::spawn_blocking(move || call(&*slices)).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(error) => Err(format!("the call did not finish: {error}")),
    }
}

/// Ends every scope of `target` and returns once none is left. `settled` says whether a missing scope can still
/// appear.
async fn end_target(
    slices: Arc<dyn SliceFs>,
    target: Target,
    deadline: Instant,
    settled: impl Fn() -> bool,
) -> Result<(), String> {
    loop {
        // Asked before the look, so a scope that appears in between is not missed.
        let final_look = settled();
        let searched = target.clone();
        let found = blocking(&slices, move |slices| searched.find(slices)).await?;
        if found.is_empty() && final_look {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(match found.first() {
                Some(unit) => format!("{unit} is still running"),
                None => "its last launch may still be starting".to_owned(),
            });
        }
        if found.is_empty() {
            tokio::time::sleep(LOOK_AGAIN.min(left)).await;
            continue;
        }
        let mut ends = JoinSet::new();
        for unit in found {
            let slices = slices.clone();
            ends.spawn(async move {
                let ended = unit.clone();
                match blocking(&slices, move |slices| slices.end_scope(&ended, left)).await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(format!("{unit} is still running")),
                    Err(error) => Err(format!("{unit} could not be ended: {error}")),
                }
            });
        }
        while let Some(ended) = ends.join_next().await {
            ended.map_err(|error| error.to_string())??;
        }
    }
}

fn launch_ids(rows: &[ScopeRow]) -> Vec<String> {
    rows.iter().map(|row| row.launch_id.clone()).collect()
}

async fn mark_ended(host: &Arc<dyn ResourceHost>, launch_ids: Vec<String>) -> Result<(), String> {
    if launch_ids.is_empty() {
        return Ok(());
    }
    let now = Utc::now();
    host.write(Box::new(move |sql| rows::end(sql, &launch_ids, now)))
        .await
}

/// Sets `ended_at` for every launch whose group was seen gone, then deletes the rows no proof can ask for.
pub(super) async fn check_rows(resources: &CheckRows) -> Result<(), String> {
    let open = resources.host.scopes(Box::new(rows::open)).await?;
    let candidates: Vec<(String, Target)> = open
        .iter()
        .filter(|row| resources.ledger.settled(&row.launch_id))
        .filter_map(|row| Some((row.launch_id.clone(), Target::of(row)?)))
        .collect();
    let gone = match (&resources.slices, candidates.is_empty()) {
        (Some(slices), false) => {
            blocking(slices, move |slices| {
                let mut gone = Vec::new();
                for (launch_id, target) in candidates {
                    if target.find(slices)?.is_empty() {
                        gone.push(launch_id);
                    }
                }
                Ok(gone)
            })
            .await?
        }
        _ => Vec::new(),
    };
    let now = Utc::now();
    resources
        .host
        .write(Box::new(move |sql| {
            rows::end(sql, &gone, now)?;
            rows::prune(sql)
        }))
        .await
}

/// What [`check_rows`] works on, so the keeper can run it beside its mailbox.
#[derive(Clone)]
pub(super) struct CheckRows {
    pub host: Arc<dyn ResourceHost>,
    /// `None` without memory groups: only the retention rule runs.
    pub slices: Option<Arc<dyn SliceFs>>,
    pub ledger: Arc<super::keeper::ledger::Ledger>,
}

impl Resources {
    /// Ends every scope of a verify attempt, of all generations, from its rows and from the folders that exist. Ok
    /// only once all are gone; Err keeps the claim. Waits at most 10 s, and never for a permit that is still out.
    pub async fn end_attempt(&self, attempt_id: &str) -> Result<AttemptEnd, String> {
        let host = self
            .keeper
            .host()
            .ok_or("Akort is still starting; the attempt's processes are not known yet")?;
        if self.keeper.ledger.attempt_launching(attempt_id) {
            return Err(format!(
                "a command of verify attempt {attempt_id} is being started"
            ));
        }
        let wanted = attempt_id.to_owned();
        let open = host
            .scopes(Box::new(move |sql| rows::open_of_attempt(sql, &wanted)))
            .await?;
        let (unplaced, placed): (Vec<ScopeRow>, Vec<ScopeRow>) = open
            .into_iter()
            .partition(|row| row.kind == ScopeKind::Unplaced);
        match self.support() {
            Ok(support) => self.end_placed(support, &host, attempt_id, placed).await?,
            Err(unavailable) if !placed.is_empty() => {
                return Err(format!(
                    "verify attempt {attempt_id} ran in memory groups that cannot be reached now: {unavailable}"
                ));
            }
            Err(_) => {}
        }
        if unplaced.is_empty() {
            return Ok(AttemptEnd::Proven);
        }
        mark_ended(&host, launch_ids(&unplaced)).await?;
        self.ended();
        Ok(AttemptEnd::Unproven)
    }

    /// Ends what the attempt's rows name and every folder that bears its name.
    async fn end_placed(
        &self,
        support: &Support,
        host: &Arc<dyn ResourceHost>,
        attempt_id: &str,
        placed: Vec<ScopeRow>,
    ) -> Result<(), String> {
        let attempt = Uuid::parse_str(attempt_id)
            .map_err(|error| format!("verify attempt id {attempt_id:?} is not a UUID: {error}"))?;
        let deadline = Instant::now() + END_LIMIT;
        let mut targets = vec![Target::Attempt(support.names.verify_prefix(attempt))];
        targets.extend(placed.iter().filter_map(Target::of));
        for target in targets {
            end_target(support.slices.clone(), target, deadline, || true).await?;
        }
        mark_ended(host, launch_ids(&placed)).await?;
        self.ended();
        Ok(())
    }

    /// The three points of `SessionScopes::end_all`.
    async fn end_sessions(&self, agent_id: &str, since: DateTime<Utc>) -> ScopeEnd {
        let support = match self.support() {
            Ok(support) => support,
            Err(unavailable) => return ScopeEnd::Unprovable(unavailable.to_string()),
        };
        let Some(host) = self.keeper.host() else {
            return ScopeEnd::Busy("Akort is still starting".to_owned());
        };
        if !self.keeper.rows_complete() {
            return ScopeEnd::Unprovable(
                "the record of what its sessions started is not complete".to_owned(),
            );
        }
        // Before the rows: a permit that goes back in between has left its row behind.
        if self.keeper.ledger.agent_launching(agent_id) {
            return ScopeEnd::Busy("one of its sessions is being started".to_owned());
        }
        let agent = agent_id.to_owned();
        let rows = match host
            .scopes(Box::new(move |sql| rows::of_agent(sql, &agent, since)))
            .await
        {
            Ok(rows) => rows,
            Err(error) => return ScopeEnd::Busy(format!("its launches cannot be read: {error}")),
        };
        // An ended row is gone for sure, whatever its kind.
        let open: Vec<ScopeRow> = rows
            .into_iter()
            .filter(|row| row.ended_at.is_none())
            .collect();
        if open.iter().any(|row| row.kind == ScopeKind::Unplaced) {
            return ScopeEnd::Unprovable(
                "one of its sessions was started outside a memory group".to_owned(),
            );
        }
        match self.end_rows(support, &host, open).await {
            Ok(()) => ScopeEnd::Empty,
            Err(error) => ScopeEnd::Busy(error),
        }
    }

    /// Ends the scopes of all `open` rows side by side and marks each row whose scopes are gone.
    async fn end_rows(
        &self,
        support: &Support,
        host: &Arc<dyn ResourceHost>,
        open: Vec<ScopeRow>,
    ) -> Result<(), String> {
        let deadline = Instant::now() + END_LIMIT;
        let mut ends = JoinSet::new();
        for row in open {
            let Some(target) = Target::of(&row) else {
                continue;
            };
            let (slices, ledger) = (support.slices.clone(), self.keeper.ledger.clone());
            ends.spawn(async move {
                let launch_id = row.launch_id;
                end_target(slices, target, deadline, || ledger.settled(&launch_id))
                    .await
                    .map(|()| launch_id)
            });
        }
        let mut gone = Vec::new();
        let mut left = None;
        while let Some(ended) = ends.join_next().await {
            match ended.unwrap_or_else(|error| Err(error.to_string())) {
                Ok(launch_id) => gone.push(launch_id),
                Err(error) => left = Some(error),
            }
        }
        if !gone.is_empty() {
            mark_ended(host, gone).await?;
            self.ended();
        }
        left.map_or(Ok(()), Err)
    }
}

struct Sessions(Arc<Resources>);

impl SessionScopes for Sessions {
    fn end_all<'a>(&'a self, agent_id: &'a str, since: DateTime<Utc>) -> ScopeEndFuture<'a> {
        Box::pin(self.0.end_sessions(agent_id, since))
    }
}

pub(super) fn sessions(resources: &Arc<Resources>) -> Arc<dyn SessionScopes> {
    Arc::new(Sessions(resources.clone()))
}

/// The lease scopes of `inner`, with [`Resources`] as the proof for sessions.
pub struct ScopeFs {
    inner: Arc<dyn cgroup::ScopeFs>,
    sessions: Arc<dyn SessionScopes>,
}

impl ScopeFs {
    pub fn new(inner: Arc<dyn cgroup::ScopeFs>, resources: &Arc<Resources>) -> Self {
        Self {
            inner,
            sessions: resources.sessions(),
        }
    }
}

impl cgroup::ScopeFs for ScopeFs {
    fn create(&self, scope_id: &str) -> Result<Created, String> {
        self.inner.create(scope_id)
    }

    fn remove<'a>(&'a self, parent: &'a ScopeParent, scope_id: &'a str) -> RemovalFuture<'a> {
        self.inner.remove(parent, scope_id)
    }

    fn remove_if_empty(&self, parent: &ScopeParent, scope_id: &str) -> Removal {
        self.inner.remove_if_empty(parent, scope_id)
    }

    fn sessions(&self) -> &dyn SessionScopes {
        &*self.sessions
    }

    fn open_procs(&self, parent: &ScopeParent, scope_id: &str) -> std::io::Result<ProcsFd> {
        self.inner.open_procs(parent, scope_id)
    }
}
