//! The one task that moves memory limits towards the stored wish and hands out launch permits. The stored settings
//! are the wish, the slices are the state, and nothing else changes a slice.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use chrono::Utc;
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::launch::{Placement, PlacementGrant};
use super::scopes::{ScopeKind, ScopeRow, rows};
use super::{Launch, LaunchPrefix, PermitError, ResourceHost, Resources};
use crate::process::ProcfsHost;

pub(super) mod ledger;
mod report;
mod task;
#[cfg(test)]
pub(super) mod tests;
mod world;

use ledger::Ledger;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitState {
    None,
    /// The project has a slice of its own: limited, and protected from the others.
    Applied,
    /// It cannot exceed its limit, but projects without one can still take memory it needs.
    Capped,
    WaitingForAgents,
    WaitingForMemory,
    Failed,
}

/// `max_bytes` and `high_bytes` are what was read back, not the wish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectState {
    pub limit: LimitState,
    pub detail: String,
    pub max_bytes: Option<u64>,
    pub high_bytes: Option<u64>,
}

type States = Arc<Mutex<BTreeMap<String, ProjectState>>>;

/// Two flags instead of messages, so any number of changes costs one look at the newest state.
#[derive(Default)]
struct Signals {
    wishes: AtomicBool,
    ended: AtomicBool,
    wake: Notify,
}

impl Signals {
    fn raise(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        self.wake.notify_one();
    }
}

struct Started {
    host: Arc<dyn ResourceHost>,
    messages: mpsc::UnboundedSender<Message>,
    /// Every live session has its row, so a missing row means that nothing ran.
    rows_complete: bool,
    /// True once the keeper panicked; closed without that when it ended with the daemon.
    crashed: watch::Receiver<bool>,
}

/// The keeper's side of [`Resources`].
#[derive(Default)]
pub struct Mailbox {
    started: OnceLock<Started>,
    signals: Arc<Signals>,
    states: States,
    pub(super) ledger: Arc<Ledger>,
}

impl Mailbox {
    /// `None` before [`start`].
    pub(super) fn host(&self) -> Option<Arc<dyn ResourceHost>> {
        self.started.get().map(|started| started.host.clone())
    }

    pub(super) fn rows_complete(&self) -> bool {
        self.started
            .get()
            .is_some_and(|started| started.rows_complete)
    }
}

enum Message {
    Reserve {
        who: Launch,
        reply: oneshot::Sender<Result<Offer, PermitError>>,
    },
    Returned(Returned),
}

/// A permit came back.
struct Returned {
    launch_id: String,
    kind: ScopeKind,
    /// Its next queued launch may go on.
    session_of: Option<String>,
    /// Something was started under it, so its row stays.
    kept: bool,
    /// The insert that was still running when the caller went away.
    insert: Option<JoinHandle<Result<(), String>>>,
}

/// A reserved place in the project's home; the caller commits the row.
struct Offer {
    permit: Permit,
    row: Option<ScopeRow>,
    placement: Option<Placement>,
}

/// Held while a launch step runs, and given back by dropping it. A session's row stays if a launch was let through,
/// whether or not the step succeeded; the row of a verify command or an in-process session stays after `started()`.
/// Any other row is deleted.
#[must_use]
pub struct Permit {
    launch_id: String,
    kind: ScopeKind,
    session_of: Option<String>,
    prefix: Option<LaunchPrefix>,
    prefix_used: AtomicBool,
    grant: Option<PlacementGrant>,
    insert: Option<JoinHandle<Result<(), String>>>,
    started: bool,
    ledger: Arc<Ledger>,
    messages: mpsc::UnboundedSender<Message>,
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit")
            .field("launch_id", &self.launch_id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Permit {
    /// The prefix for a caller that builds its own command (verify). None: runs outside a scope.
    pub fn prefix(&self) -> Option<&LaunchPrefix> {
        if self.prefix.is_some() {
            self.prefix_used.store(true, Ordering::Release);
        }
        self.prefix.as_ref()
    }

    /// The launch step ran. For a session this alone keeps nothing: most steps start no process.
    pub fn started(mut self) {
        self.started = true;
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let taken = self.grant.take().map_or(0, PlacementGrant::withdraw);
        let used = taken > 0 || *self.prefix_used.get_mut();
        let kept = match self.session_of {
            Some(_) => used,
            None => self.started,
        };
        self.ledger.give_back(&self.launch_id, kept, used);
        let returned = Returned {
            launch_id: std::mem::take(&mut self.launch_id),
            kind: self.kind,
            session_of: self.session_of.take(),
            kept,
            insert: self.insert.take(),
        };
        if self.messages.send(Message::Returned(returned)).is_err() {
            tracing::debug!("a launch permit came back after the keeper stopped");
        }
    }
}

/// Starts the keeper and awaits its first pass over the real slices. Err: the rows of earlier launches could not be
/// brought up to date; permits work, but no session proof does.
pub(super) async fn start(
    resources: &Arc<Resources>,
    host: Arc<dyn ResourceHost>,
) -> Result<(), String> {
    let mailbox = &resources.keeper;
    if mailbox.started.get().is_some() {
        return Err("the memory limit keeper is already running".to_owned());
    }
    if let Err(unavailable) = resources.support() {
        tracing::warn!(
            code = "resource_limits_unavailable",
            step = unavailable.step,
            detail = %unavailable.detail,
            "memory limits are off; launches run outside memory groups"
        );
    }
    let rows = first_rows(resources, &host).await;
    if let Err(error) = &rows {
        tracing::error!(code = "resource_scopes_unreadable", %error, "launch rows could not be brought up to date");
    }
    let (messages, inbox) = mpsc::unbounded_channel();
    let (crash, crashed) = watch::channel(false);
    let started = Started {
        host: host.clone(),
        messages,
        rows_complete: rows.is_ok(),
        crashed,
    };
    if mailbox.started.set(started).is_err() {
        return Err("the memory limit keeper is already running".to_owned());
    }
    let (ready, first_pass) = oneshot::channel();
    let keeper = tokio::spawn(task::Task::new(resources, host, inbox).run(ready));
    tokio::spawn(report_crash(keeper, crash));
    first_pass
        .await
        .map_err(|_| "the memory limit keeper stopped in its first pass".to_owned())?;
    rows
}

/// Rows exist where a scope could: on every Linux host, and wherever limits work.
fn records_rows(resources: &Resources) -> bool {
    cfg!(target_os = "linux") || resources.support().is_ok()
}

async fn first_rows(resources: &Resources, host: &Arc<dyn ResourceHost>) -> Result<(), String> {
    if !records_rows(resources) {
        return Ok(());
    }
    let boot = ProcfsHost::boot_id();
    host.write(Box::new(move |sql| {
        let now = Utc::now();
        rows::end_earlier_boots(sql, boot.as_deref(), now)?;
        rows::backfill(sql, boot.as_deref(), now)
    }))
    .await
}

/// The keeper returns when nobody can ask it any more and is cancelled with the runtime; only a panic is a crash.
async fn report_crash(keeper: JoinHandle<()>, crash: watch::Sender<bool>) {
    if let Err(error) = keeper.await
        && error.is_panic()
    {
        tracing::error!(code = "resource_keeper_stopped", %error, "memory limits stopped working; launches are refused until Akort is restarted");
        crash.send_replace(true);
    }
}

fn shutting_down() -> PermitError {
    PermitError::Refused("Akort is shutting down, so nothing new is started".to_owned())
}

/// Why the keeper no longer answers; waits until its end is known.
async fn stopped(started: &Started) -> PermitError {
    let mut crashed = started.crashed.clone();
    if crashed.wait_for(|crashed| *crashed).await.is_ok() {
        return PermitError::Refused(
            "Memory limits stopped working, so nothing new is started. Restart Akort to continue."
                .to_owned(),
        );
    }
    shutting_down()
}

/// Cancel-safe at every await: the permit inside goes back through its `Drop`.
pub(super) async fn permit(resources: &Resources, who: Launch) -> Result<Permit, PermitError> {
    let Some(started) = resources.keeper.started.get() else {
        return Err(PermitError::Refused(
            "Akort is still starting; try again in a moment".to_owned(),
        ));
    };
    let (reply, answer) = oneshot::channel();
    if started
        .messages
        .send(Message::Reserve { who, reply })
        .is_err()
    {
        return Err(stopped(started).await);
    }
    let Ok(offer) = answer.await else {
        return Err(stopped(started).await);
    };
    let Offer {
        mut permit,
        row,
        placement,
    } = offer?;
    if let Some(row) = row {
        let host = started.host.clone();
        let undecided: BTreeSet<String> = resources.keeper.ledger.undecided();
        let insert = permit.insert.insert(tokio::spawn(async move {
            host.write(Box::new(move |sql| match row.kind {
                ScopeKind::Unplaced => rows::insert_unplaced(sql, &row, &undecided),
                _ => rows::insert(sql, &row),
            }))
            .await
        }));
        let written = insert.await.unwrap_or_else(|error| Err(error.to_string()));
        permit.insert = None;
        written.map_err(|error| {
            tracing::error!(code = "resource_scope_not_recorded", %error, "a launch was refused because its row could not be written");
            PermitError::Refused(format!("this launch could not be recorded: {error}"))
        })?;
    }
    if let Some(agent) = &permit.session_of {
        let grant = resources
            .placements
            .grant(agent, placement)
            .map_err(PermitError::Refused)?;
        permit.grant = Some(grant);
    }
    Ok(permit)
}

pub(super) fn wishes_changed(resources: &Resources) {
    let signals = &resources.keeper.signals;
    signals.raise(&signals.wishes);
}

pub(super) fn ended(resources: &Resources) {
    let signals = &resources.keeper.signals;
    signals.raise(&signals.ended);
}

pub(super) fn project_states(resources: &Resources) -> BTreeMap<String, ProjectState> {
    let states = resources.keeper.states.lock().clone();
    match resources.keeper.started.get() {
        Some(started) if *started.crashed.borrow() => {
            report::after_crash(&states, &started.host.wishes())
        }
        _ => states,
    }
}
