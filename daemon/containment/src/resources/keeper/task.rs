//! The keeper's loop: one message or one step at a time, so a launch waits for at most one systemd call.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

use super::ledger::{Ledger, Out};
use super::world::World;
use super::{
    Message, Offer, Permit, Returned, Signals, States, records_rows, report, shutting_down,
};
use crate::process::ProcfsHost;
use crate::resources::launch::{LaunchPrefix, Placement};
use crate::resources::limits::{self, Home, Slice, Step};
use crate::resources::scopes::{CheckRows, ScopeKind, ScopeRow, check_rows, rows};
use crate::resources::{
    Launch, PermitError, ProjectLimit, ResourceHost, Resources, Support, Unavailable,
};

/// How often a running decrease looks at usage.
const LOOK: Duration = Duration::from_millis(200);
/// How often a waiting change is tried again.
const RETRY: Duration = Duration::from_secs(60);
/// A group may outlive the moment its end is announced, so these looks follow.
const LATER_LOOKS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(6)];

type Reply = oneshot::Sender<Result<Offer, PermitError>>;

pub(super) struct Task {
    support: Result<Support, Unavailable>,
    /// `None` without memory groups.
    world: Option<World>,
    host: Arc<dyn ResourceHost>,
    inbox: mpsc::UnboundedReceiver<Message>,
    /// Weak, so the loop ends with the last sender outside it.
    messages: mpsc::WeakUnboundedSender<Message>,
    signals: Arc<Signals>,
    ledger: Arc<Ledger>,
    states: States,
    records_rows: bool,
    boot_id: Option<String>,
    wishes: BTreeMap<String, ProjectLimit>,
    /// Agents with a session permit out, and the launches queued behind it.
    launching: HashMap<String, VecDeque<(Launch, Reply)>>,
    retry_at: Option<Instant>,
    looks: Vec<Instant>,
    checking: Option<JoinHandle<()>>,
}

impl Task {
    pub fn new(
        resources: &Resources,
        host: Arc<dyn ResourceHost>,
        inbox: mpsc::UnboundedReceiver<Message>,
    ) -> Self {
        let mailbox = &resources.keeper;
        let support = resources.support().cloned().map_err(Clone::clone);
        let world = support.as_ref().ok().map(|support| {
            World::new(
                support.names.clone(),
                support.slices.clone(),
                mailbox.ledger.clone(),
            )
        });
        let messages = mailbox
            .started
            .get()
            .map(|started| started.messages.downgrade())
            .unwrap_or_else(|| mpsc::unbounded_channel().0.downgrade());
        Self {
            support,
            world,
            host,
            inbox,
            messages,
            signals: mailbox.signals.clone(),
            ledger: mailbox.ledger.clone(),
            states: mailbox.states.clone(),
            records_rows: records_rows(resources),
            boot_id: ProcfsHost::boot_id(),
            wishes: BTreeMap::new(),
            launching: HashMap::new(),
            retry_at: None,
            looks: Vec::new(),
            checking: None,
        }
    }

    /// `ready` fires once every step that needs no waiting is done.
    pub async fn run(mut self, ready: oneshot::Sender<()>) {
        let mut ready = Some(ready);
        self.first_look().await;
        let mut message_next = true;
        loop {
            self.heed_signals().await;
            if message_next && let Ok(message) = self.inbox.try_recv() {
                self.handle(message).await;
                message_next = false;
                continue;
            }
            message_next = true;
            match self.next_step() {
                Some(step @ Step::Wait { .. }) => self.apply(step).await,
                Some(step) => {
                    self.apply(step).await;
                    continue;
                }
                None => {}
            }
            self.publish();
            if let Some(ready) = ready.take() {
                let _ = ready.send(());
            }
            if !self.rest().await {
                return;
            }
        }
    }

    async fn first_look(&mut self) {
        self.wishes = self.host.wishes();
        let known = match self.host.scopes(Box::new(rows::open)).await {
            Ok(rows) => rows
                .iter()
                .filter_map(|row| self.row_project(row))
                .collect(),
            Err(error) => {
                tracing::error!(code = "resource_scopes_unreadable", %error, "projects without a limit are looked up at their next launch");
                Vec::new()
            }
        };
        self.refresh_unplaced().await;
        self.refresh(known).await;
        if self
            .world
            .as_ref()
            .is_some_and(|world| world.observed().is_none())
        {
            tracing::error!(
                code = "limit_first_pass_failed",
                "the memory groups cannot be read; projects with a limit do not launch until they can"
            );
        }
        self.check_rows();
    }

    fn row_project(&self, row: &ScopeRow) -> Option<String> {
        if !row.project_id.is_empty() {
            return Some(row.project_id.clone());
        }
        row.agent_id
            .as_deref()
            .and_then(|agent| self.host.agent_project(agent))
            .filter(|project| !project.is_empty())
    }

    fn record_unplaced(&mut self, open: &[ScopeRow]) {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for row in open.iter().filter(|row| row.kind == ScopeKind::Unplaced) {
            if let Some(project) = self.row_project(row) {
                *counts.entry(project).or_default() += 1;
            }
        }
        if let Some(world) = &mut self.world {
            world.unplaced = Some(counts);
            world.unplaced_unread = None;
        }
    }

    async fn refresh_unplaced(&mut self) {
        if self.world.is_none() {
            return;
        }
        match self.host.scopes(Box::new(rows::live_unplaced)).await {
            Ok(rows) => self.record_unplaced(&rows),
            Err(error) => {
                tracing::warn!(code = "resource_scopes_unreadable", %error, "open unplaced launches stay as last read");
                if let Some(world) = &mut self.world {
                    world.unplaced_unread = Some(error);
                }
            }
        }
    }

    async fn refresh(&mut self, more: Vec<String>) {
        let limited = self.wishes.keys().cloned();
        let projects: Vec<String> = limited
            .chain(more)
            .filter(|project| !project.is_empty())
            .collect();
        if let Some(world) = &mut self.world {
            world.refresh(projects).await;
        }
    }

    fn next_step(&self) -> Option<Step> {
        let (Ok(support), Some(world)) = (&self.support, &self.world) else {
            return None;
        };
        limits::next_step(support.pool_bytes, &self.wishes, &world.observed()?)
    }

    async fn apply(&mut self, step: Step) {
        if let Some(world) = &mut self.world {
            world.apply(step).await;
        }
    }

    async fn heed_signals(&mut self) {
        if self.signals.wishes.swap(false, Ordering::AcqRel) {
            let wishes = self.host.wishes();
            if wishes != self.wishes {
                self.new_wishes(wishes).await;
            }
        }
        if self.signals.ended.swap(false, Ordering::AcqRel) {
            let now = Instant::now();
            self.looks = LATER_LOOKS.map(|after| now + after).to_vec();
            self.try_again().await;
        }
    }

    async fn new_wishes(&mut self, wishes: BTreeMap<String, ProjectLimit>) {
        if let Some(world) = &mut self.world {
            world.abandon_decreases().await;
            world.retry();
            for (project, now) in &mut world.projects {
                if wishes.get(project) != self.wishes.get(project) {
                    now.killed = 0;
                }
            }
        }
        self.wishes = wishes;
        self.refresh_unplaced().await;
        self.refresh(Vec::new()).await;
    }

    async fn try_again(&mut self) {
        if let Some(world) = &mut self.world {
            world.retry();
        }
        self.refresh_unplaced().await;
        self.refresh(Vec::new()).await;
        self.check_rows();
    }

    /// Beside the loop, because it goes through the store.
    fn check_rows(&mut self) {
        if !self.records_rows
            || self
                .checking
                .as_ref()
                .is_some_and(|checking| !checking.is_finished())
        {
            return;
        }
        let check = CheckRows {
            host: self.host.clone(),
            slices: self
                .support
                .as_ref()
                .ok()
                .map(|support| support.slices.clone()),
            ledger: self.ledger.clone(),
        };
        self.checking = Some(tokio::spawn(async move {
            if let Err(error) = check_rows(&check).await {
                tracing::warn!(code = "resource_scopes_unchecked", %error, "ended launches stay recorded as running for now");
            }
        }));
    }

    fn publish(&mut self) {
        let Some(world) = &self.world else {
            return;
        };
        let states = report::states(world, &self.wishes);
        match report::waits(world, &states) {
            true => {
                self.retry_at.get_or_insert_with(|| Instant::now() + RETRY);
            }
            false => self.retry_at = None,
        }
        *self.states.lock() = states;
    }

    /// Sleeps until something happens; without a waiting change there is no timer. False: nobody is left to ask.
    async fn rest(&mut self) -> bool {
        let now = Instant::now();
        let watching = self.world.as_ref().is_some_and(World::watching);
        let settled = self.world.as_ref().and_then(World::next_settled);
        let next = [watching.then(|| now + LOOK), self.retry_at, settled]
            .into_iter()
            .flatten()
            .chain(self.looks.iter().copied())
            .min();
        let timer = async {
            match next {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let signals = self.signals.clone();
        tokio::select! {
            message = self.inbox.recv() => {
                let Some(message) = message else {
                    return false;
                };
                self.handle(message).await;
            }
            () = signals.wake.notified() => {}
            () = timer => self.on_time(settled).await,
        }
        true
    }

    async fn on_time(&mut self, settled: Option<Instant>) {
        let now = Instant::now();
        let looks = self.looks.len();
        self.looks.retain(|at| *at > now);
        let retry = self.retry_at.is_some_and(|at| at <= now);
        if retry {
            self.retry_at = None;
        }
        if retry || self.looks.len() < looks {
            // Not while a decrease runs: it is the newest try.
            if self.world.as_ref().is_some_and(World::watching) {
                self.look().await;
                self.check_rows();
            } else {
                self.try_again().await;
            }
            return;
        }
        if settled.is_some_and(|at| at <= now) {
            self.refresh(Vec::new()).await;
        }
        self.look().await;
    }

    async fn look(&mut self) {
        if let Some(world) = &mut self.world {
            world.look().await;
        }
    }

    async fn handle(&mut self, message: Message) {
        match message {
            Message::Reserve { who, reply } => self.reserve(who, reply).await,
            Message::Returned(returned) => self.returned(returned).await,
        }
    }

    async fn reserve(&mut self, who: Launch, reply: Reply) {
        if reply.is_closed() {
            return;
        }
        if let Launch::Session { agent_id } = &who
            && let Some(queue) = self.launching.get_mut(agent_id)
        {
            queue.push_back((who, reply));
            return;
        }
        self.answer(who, reply).await;
    }

    /// A caller that went away drops the permit inside the answer, which gives it back.
    async fn answer(&mut self, who: Launch, reply: Reply) {
        let offer = self.offer(who).await;
        if let Ok(offer) = &offer
            && let Some(agent) = &offer.permit.session_of
        {
            self.launching.entry(agent.clone()).or_default();
        }
        let _ = reply.send(offer);
    }

    async fn returned(&mut self, returned: Returned) {
        let Returned {
            launch_id,
            kind,
            session_of,
            kept,
            insert,
        } = returned;
        match (kept, kind) {
            (false, _) => {
                self.delete_row(launch_id, insert);
                self.refresh(Vec::new()).await;
            }
            // It started no process, so nothing is left once the step is over.
            (true, ScopeKind::InProcess) => self.end_row(launch_id),
            (true, ScopeKind::Session)
                if self.world.as_ref().is_some_and(|world| {
                    world
                        .unplaced
                        .as_ref()
                        .is_none_or(|counts| !counts.is_empty())
                }) =>
            {
                self.refresh_unplaced().await;
            }
            (true, _) => {}
        }
        let Some(agent) = session_of else {
            return;
        };
        let mut queue = self.launching.remove(&agent).unwrap_or_default();
        while let Some((who, reply)) = queue.pop_front() {
            if reply.is_closed() {
                continue;
            }
            self.answer(who, reply).await;
            if let Some(waiting) = self.launching.get_mut(&agent) {
                *waiting = queue;
                return;
            }
        }
    }

    fn delete_row(&self, launch_id: String, insert: Option<JoinHandle<Result<(), String>>>) {
        let (host, ledger, records) = (self.host.clone(), self.ledger.clone(), self.records_rows);
        tokio::spawn(async move {
            // The insert of a caller that went away may still be on its way, and must not land after the delete.
            if let Some(insert) = insert {
                let _ = insert.await;
            }
            let id = launch_id.clone();
            if records
                && let Err(error) = host
                    .write(Box::new(move |sql| rows::delete(sql, &id)))
                    .await
            {
                tracing::error!(code = "resource_scope_not_deleted", %launch_id, %error, "an unused launch stays recorded");
            }
            ledger.forget(&launch_id);
        });
    }

    fn end_row(&self, launch_id: String) {
        if !self.records_rows {
            return;
        }
        let host = self.host.clone();
        tokio::spawn(async move {
            let now = Utc::now();
            let ids = vec![launch_id];
            if let Err(error) = host
                .write(Box::new(move |sql| rows::end(sql, &ids, now)))
                .await
            {
                tracing::warn!(code = "resource_scopes_unchecked", %error, "an in-process launch stays recorded as running");
            }
        });
    }

    async fn offer(&mut self, who: Launch) -> Result<Offer, PermitError> {
        let messages = self.messages.upgrade().ok_or_else(shutting_down)?;
        let launch = Uuid::now_v7();
        let (project, agent, attempt) = match &who {
            Launch::Session { agent_id } | Launch::InProcess { agent_id } => {
                let project = self.host.agent_project(agent_id);
                (project, Some(agent_id.clone()), None)
            }
            Launch::Verify {
                project_id,
                attempt_id,
                ..
            } => (Some(project_id.clone()), None, Some(attempt_id.clone())),
        };
        let project = project
            .filter(|project| !project.is_empty())
            .ok_or(PermitError::ProjectUnknown)?;
        let in_process = matches!(who, Launch::InProcess { .. });
        let placement = match in_process {
            true => None,
            false => self.place(&who, &project, launch).await?,
        };
        let kind = match (&who, &placement) {
            (Launch::InProcess { .. }, _) => ScopeKind::InProcess,
            (_, None) => ScopeKind::Unplaced,
            (Launch::Session { .. }, Some(_)) => ScopeKind::Session,
            (Launch::Verify { .. }, Some(_)) => ScopeKind::Verify,
        };
        let (generation, index) = match &who {
            Launch::Verify {
                generation, index, ..
            } => (Some(*generation), Some(*index)),
            _ => (None, None),
        };
        let launch_id = launch.to_string();
        let row = self.records_rows.then(|| ScopeRow {
            launch_id: launch_id.clone(),
            kind,
            project_id: project.clone(),
            agent_id: agent.clone(),
            attempt_id: attempt.clone(),
            generation,
            index,
            unit: placement.as_ref().map(|placement| placement.unit.clone()),
            boot_id: self.boot_id.clone(),
            started_at: Utc::now(),
            ended_at: None,
        });
        let prefix = match (&self.support, &placement) {
            (Ok(support), Some(placement)) => Some(LaunchPrefix::new(&support.tools, placement)),
            _ => None,
        };
        let session_of = agent.clone().filter(|_| !in_process);
        self.ledger.issue(
            &launch_id,
            Out {
                project,
                agent,
                attempt,
                placed: placement.is_some(),
                process: !in_process,
            },
        );
        let permit = Permit {
            launch_id,
            kind,
            session_of,
            prefix,
            prefix_used: AtomicBool::new(false),
            grant: None,
            insert: None,
            started: false,
            ledger: self.ledger.clone(),
            messages,
        };
        Ok(Offer {
            permit,
            row,
            placement,
        })
    }

    /// The project's one home. `None`: this host has no memory groups and the project no limit.
    async fn place(
        &mut self,
        who: &Launch,
        project: &str,
        launch: Uuid,
    ) -> Result<Option<Placement>, PermitError> {
        let limited = self
            .wishes
            .get(project)
            .is_some_and(|wish| wish.max_bytes.is_some());
        let refused = |reason: String| Err(PermitError::Refused(reason));
        let (support, world) = match (&self.support, &mut self.world) {
            (Ok(support), Some(world)) => (support, world),
            (Err(unavailable), _) if limited => {
                return refused(format!(
                    "This project has a memory limit, but {unavailable}. Remove the limit or fix the cause."
                ));
            }
            _ => return Ok(None),
        };
        if !world.projects.contains_key(project) {
            world.refresh([project.to_owned()]).await;
        }
        let (home, max) = match world.projects.get(project) {
            Some(now) if now.home == Home::Own => (Home::Own, now.own.max),
            Some(now) => (Home::Shared, now.child.max),
            None => (Home::Shared, None),
        };
        let slice = match home {
            Home::Own => Slice::Own(project.to_owned()),
            Home::Shared => Slice::Child(project.to_owned()),
        };
        // No limit holds there yet, and the last try to set one failed or another project blocks observation.
        let error = world
            .unread
            .get(project)
            .or(world.shared_unread.as_ref())
            .or(world.failed.get(&slice));
        if limited && max.is_none() {
            if let Some(error) = error {
                return refused(format!(
                    "This project has a memory limit that cannot be applied, so nothing is started: {error}"
                ));
            }
            if world.observed().is_none() {
                let reason = match world.unread.iter().next() {
                    Some((other, error)) => {
                        format!("project {other}'s memory groups cannot be read: {error}")
                    }
                    None => "memory groups cannot be read".to_owned(),
                };
                return refused(format!(
                    "This project has a memory limit that cannot be applied, so nothing is started: {reason}"
                ));
            }
        }
        let unit = match who {
            Launch::Verify {
                attempt_id,
                generation,
                index,
                ..
            } => match Uuid::parse_str(attempt_id) {
                Ok(attempt) => support.names.verify(attempt, *generation, *index),
                Err(error) => {
                    return refused(format!(
                        "verify attempt id {attempt_id:?} is not a UUID: {error}"
                    ));
                }
            },
            Launch::Session { agent_id } | Launch::InProcess { agent_id } => {
                support.names.session(agent_id, launch)
            }
        };
        let slice = world.name(&slice);
        if let Some(now) = world.projects.get_mut(project) {
            now.empty = false;
        }
        Ok(Some(Placement { slice, unit }))
    }
}
