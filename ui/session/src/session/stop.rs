//! Stops one agent, its subtree or a whole thread. Each request carries the revision its owner saw.

use std::fmt;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use akort_client::{ClientError, Command, Rpc, StoreSnapshot};
use gpui::{Context, SharedString};
use tokio::task::JoinError;

use super::failures::Failure;
use super::{AgentTarget, DesktopSession, ToastKind, ToastUndoAction, agent};
use crate::v1;

#[cfg(test)]
mod tests;

/// How long the first click on Stop waits for the second.
pub const STOP_WAITS: Duration = Duration::from_secs(4);

/// Why Stop was not armed or sent: the revision of its thread is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopRefused;

impl fmt::Display for StopRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("This thread is still loading. Try again in a moment.")
    }
}

/// The work a first click on Stop was meant for. Only `arm` makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopTarget {
    mission_id: String,
    title: SharedString,
    revision: NonZeroU64,
    clicked_at: Instant,
}

impl StopTarget {
    /// Fails when the thread's revision is not known, so that Stop never goes out unfenced.
    pub fn arm(
        mission_id: &str,
        snapshot: &StoreSnapshot,
        now: Instant,
    ) -> Result<Self, StopRefused> {
        let revision = shown_revision(mission_id, snapshot)?;
        let mission = snapshot.missions.get(mission_id).ok_or(StopRefused)?;
        let title = match mission.title.trim() {
            "" => "Untitled thread",
            title => title,
        };
        Ok(Self {
            mission_id: mission_id.to_owned(),
            title: SharedString::from(title.to_owned()),
            revision,
            clicked_at: now,
        })
    }

    pub fn mission_id(&self) -> &str {
        &self.mission_id
    }

    pub fn title(&self) -> &SharedString {
        &self.title
    }

    /// Whether a second click at `now` still counts.
    pub fn is_waiting(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.clicked_at) < STOP_WAITS
    }
}

/// The thread's revision in `snapshot`; the host reads `0` as "no check", so it counts as unknown.
fn shown_revision(mission_id: &str, snapshot: &StoreSnapshot) -> Result<NonZeroU64, StopRefused> {
    let mission = snapshot.missions.get(mission_id);
    mission
        .and_then(|mission| mission.r#ref.as_ref())
        .and_then(|r| NonZeroU64::new(r.revision))
        .ok_or(StopRefused)
}

type StopOutcome = Result<Result<v1::Receipt, ClientError>, JoinError>;

/// The thread's revision now, when the host refused because a person started work after the one sent.
fn newer_work(outcome: &StopOutcome) -> Option<NonZeroU64> {
    let Ok(Ok(receipt)) = outcome else {
        return None;
    };
    let issue = receipt.issue.as_ref()?;
    if issue.code != Some(v1::IssueCode::RevisionConflict as i32) {
        return None;
    }
    issue.current_revision.and_then(NonZeroU64::new)
}

impl DesktopSession {
    /// Stops the armed thread. If newer work is found there, it asks again and sends nothing by itself.
    pub fn stop_mission(&mut self, target: StopTarget, cx: &mut Context<Self>) {
        let rpc = self
            .store
            .stop_all_fenced(&target.mission_id, target.revision);
        self.run_stop(
            "stop all",
            rpc,
            cx,
            |session, revision, cx| session.ask_to_stop_newer_work(target, revision, cx),
            |session, cx| {
                session.push_info_toast("Stopped all running agents", None, cx);
            },
        );
    }

    /// Stops the agent's current turn, or the agent with everything below it.
    pub fn stop_thread(
        &mut self,
        target: &AgentTarget,
        stop_subtree: bool,
        cx: &mut Context<Self>,
    ) {
        if !stop_subtree {
            return self.stop_agent(&target.agent_id, cx);
        }
        let revision = match self.revision_for_agent(&target.agent_id) {
            Ok(revision) => revision,
            Err(refused) => return self.refuse_stop(refused, cx),
        };
        let agent_ref = self.agent(&target.agent_id).and_then(|a| a.r#ref.clone());
        let mut request = agent::build_stop_subtree_request(&self.store, target, agent_ref);
        request.meta.get_or_insert_default().expected_revision = revision.get();
        let rpc = self.store.submit(Command::StopSubtree(request));
        self.run_one_click_stop("stop subtree", rpc, cx);
    }

    pub fn stop_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        let revision = match self.revision_for_agent(agent_id) {
            Ok(revision) => revision,
            Err(refused) => return self.refuse_stop(refused, cx),
        };
        let turn = self
            .agent(agent_id)
            .and_then(|a| self.current_turn(&a.thread_id))
            .unwrap_or_default();
        let rpc = self.store.stop_agent_fenced(agent_id, &turn, revision);
        self.run_one_click_stop("stop", rpc, cx);
    }

    /// Tells the owner why nothing was stopped or armed.
    pub fn refuse_stop(&mut self, refused: StopRefused, cx: &mut Context<Self>) {
        tracing::warn!(
            code = "stop_without_revision",
            "the thread's revision is not known, so nothing was stopped"
        );
        self.report_failure(Failure::input(refused.to_string()).with_toast(), cx);
    }

    /// Of the thread the agent is in; never of the open one instead, whose revision fences other work.
    fn revision_for_agent(&self, agent_id: &str) -> Result<NonZeroU64, StopRefused> {
        let mission_id = self.snapshot.agent_mission(agent_id).ok_or(StopRefused)?;
        shown_revision(&mission_id, &self.snapshot)
    }

    fn ask_to_stop_newer_work(
        &mut self,
        refused: StopTarget,
        revision: NonZeroU64,
        cx: &mut Context<Self>,
    ) {
        let target = StopTarget {
            revision,
            clicked_at: cx.background_executor().now(),
            ..refused
        };
        let detail = format!("Stop that too? \"{}\"", target.title);
        self.push_toast(
            ToastKind::Error,
            "You started more work here.",
            Some(detail.into()),
            Some("Stop".into()),
            Some(ToastUndoAction::StopNewerWork(target)),
            cx,
        );
    }

    fn run_one_click_stop(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_stop(
            label,
            rpc,
            cx,
            |session, _, cx| {
                let detail = "Press Stop again to stop that too.".to_owned();
                let failure = Failure::action("You started more work here", Some(detail));
                session.report_failure(failure, cx);
            },
            |_, _| {},
        );
    }

    fn run_stop(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
        on_newer_work: impl FnOnce(&mut Self, NonZeroU64, &mut Context<Self>) + 'static,
        on_stopped: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                if let Some(revision) = newer_work(&outcome) {
                    tracing::warn!(
                        code = "stop_refused_newer_work",
                        action = label,
                        revision = revision.get(),
                        "a person started work after the revision of this stop"
                    );
                    on_newer_work(session, revision, cx);
                } else {
                    let as_failure = |message: String| Failure::action(message, None);
                    let settled = session.settle_receipt_outcome(label, outcome, as_failure, cx);
                    if settled.is_ok() {
                        on_stopped(session, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
