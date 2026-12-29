use crate::command::Command;
use crate::{ClientError, v1};

/// Transport health of the one environment stream; cached views stay readable while reconnecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Idle,
    Connecting,
    Live,
    Reconnecting {
        attempt: u32,
    },
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingPhase {
    Sending,
    Accepted,
    Unknown,
}

/// Local, tentative view of an outstanding intent; never an invented approval, pin switch or landing.
#[derive(Debug, Clone, PartialEq)]
pub enum PendingPreview {
    None,
    Queue {
        thread_id: String,
        text: String,
    },
    QueueEdit {
        item_id: String,
        held: Option<bool>,
        removed: bool,
        text: Option<String>,
        before_id: Option<Option<String>>,
    },
    Triage {
        finding_id: String,
        disposition: v1::TriageDisposition,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingCommand {
    pub client_request_id: String,
    pub method: &'static str,
    pub target: Option<v1::Target>,
    pub phase: PendingPhase,
    pub preview: PendingPreview,
}

/// One row of a thread's visible queue: confirmed items with tentative edits, then tentative appends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub item_id: String,
    pub order_key: String,
    pub held: bool,
    pub tentative: bool,
    pub text: Option<String>,
    pub revision: u64,
}

/// The confirmed `RecoveryBatch` projection behind **Connection restored · N leads paused — [Resume all]**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryBanner {
    pub recovery_id: String,
    pub unresolved_count: u64,
    pub total_leads: u64,
}

/// Options for `AkortStore::send_message_with_options`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SendOptions {
    pub citations: Vec<v1::MessageCitation>,
    pub delivery_mode: Option<v1::SendDeliveryMode>,
    pub fresh_context: bool,
    pub attachment_refs: Vec<v1::Ref>,
    /// Steer and Restart only: the turn it is meant for; the host refuses it once that turn is not the current one.
    pub expected_turn_id: Option<String>,
}

impl SendOptions {
    /// The send command these options describe.
    pub fn into_command(
        self,
        meta: Option<v1::CommandMeta>,
        message_ref: v1::Ref,
    ) -> Result<Command, ClientError> {
        let command = if self.attachment_refs.is_empty() {
            Command::send_with_options(
                meta,
                message_ref,
                self.citations,
                self.delivery_mode,
                self.fresh_context,
            )
        } else {
            Command::send_with_attachments_and_options(
                meta,
                message_ref,
                self.attachment_refs,
                self.citations,
                self.delivery_mode,
                self.fresh_context,
            )
        }?;
        match self.expected_turn_id {
            Some(turn_id) => command.expecting_turn(turn_id),
            None => Ok(command),
        }
    }
}

/// Queue edits a surface can request; the server alone advances one eligible item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueEdit {
    Replace(String),
    SetHeld(bool),
    Remove,
    MoveBefore(Option<String>),
}

#[derive(Debug, Clone)]
pub struct AgentRouteState<'a> {
    pub pin: Option<&'a v1::Pin>,
    pub latest_event: Option<&'a v1::RouteEvent>,
    pub account: Option<&'a v1::Account>,
    pub quotas: Vec<&'a v1::QuotaWindow>,
    pub effective_policy: Option<&'a v1::FallbackPolicy>,
    pub can_failback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYouSource<'a> {
    pub mission_id: Option<&'a str>,
    pub mission_title: Option<&'a str>,
    pub agent_title: Option<&'a str>,
    pub agent_role: Option<&'a str>,
}

/// Transparent token/cost counterfactual and planning efficiency metrics derived from snapshot state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DelegationEfficiency {
    pub actual_total_tokens: u64,
    pub actual_input_tokens: u64,
    pub actual_cached_tokens: u64,
    pub actual_cost_micros: u64,
    pub has_cost_data: bool,
    pub priced_sample_count: usize,
    pub total_sample_count: usize,
    pub all_samples_priced: bool,
    pub usage_pages_complete: bool,
    pub active_agent_count: usize,
    pub estimated_single_thread_tokens: u64,
    pub estimated_single_thread_cost_micros: u64,
    pub input_token_savings_pct: u8,
    pub planned_lane_count: usize,
    pub planned_reviewed_count: usize,
    pub planned_first_pass_count: usize,
    pub planned_first_pass_pct: u8,
    pub planned_avg_rounds_tenths: u16,
    pub adhoc_lane_count: usize,
    pub adhoc_reviewed_count: usize,
    pub adhoc_first_pass_count: usize,
    pub adhoc_first_pass_pct: u8,
    pub adhoc_avg_rounds_tenths: u16,
    pub resolved_spec_decisions: usize,
    pub open_spec_decisions: usize,
    pub precode_spec_catches: usize,
    pub delta_review_saves: usize,
    pub file_lock_collisions: usize,
}

/// One bounded listing: `complete` is false when a page or row cap, a broken continuation or an overfull page stopped it early.
#[derive(Debug, Clone, PartialEq)]
pub struct PagedList<T> {
    pub rows: Vec<T>,
    pub complete: bool,
    /// Resumes the listing via the matching `*_from` call; `None` when complete or not safely resumable.
    pub next_page_token: Option<String>,
}

/// Join of one account source with its runtime account, cooldown state and quota windows.
#[derive(Debug, Clone)]
pub struct AccountSourceStatus<'a> {
    pub source: &'a v1::AccountSource,
    pub account: Option<&'a v1::Account>,
    /// `None` when no runtime account matches the source, so cooldown is unknown.
    pub in_cooldown: Option<bool>,
    pub window_5h: Option<&'a v1::QuotaWindow>,
    pub window_7d: Option<&'a v1::QuotaWindow>,
    pub quotas: Vec<&'a v1::QuotaWindow>,
}

/// What an open owner request asks for, from its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedsYouKind {
    ModelApproval,
    BrowserOrigin,
    ActionPrompt,
    Decision,
    Approval,
    Escalation,
    Grant,
    FailedCi,
    Other,
}
