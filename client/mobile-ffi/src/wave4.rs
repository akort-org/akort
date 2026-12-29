use std::collections::BTreeMap;

use akort_client::{
    AccountSourceStatus, DelegationEfficiency, MAX_ATTACHMENTS_PER_ITEM, NeedsYouKind,
    StoreSnapshot, v1, validate_transcript_attachments,
};

use crate::records::{MobileAccountLifecycleStatus, ref_id, ref_rev, ts_ms};

pub(crate) fn wire_enum<E: TryFrom<i32>>(raw: Option<i32>) -> Option<E> {
    raw.and_then(|v| E::try_from(v).ok())
}

/// Absent or unknown wire values decode to the proto default (tag 0).
pub(crate) fn from_wire<W: TryFrom<i32> + Default, M: From<W>>(raw: Option<i32>) -> M {
    wire_enum::<W>(raw).unwrap_or_default().into()
}

macro_rules! mirror_enum {
    ($mobile:ident <=> $wire:ident { $($m:ident = $w:ident),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
        pub enum $mobile {
            $($m),+
        }

        impl From<v1::$wire> for $mobile {
            fn from(value: v1::$wire) -> Self {
                match value {
                    $(v1::$wire::$w => Self::$m),+
                }
            }
        }

        impl From<$mobile> for v1::$wire {
            fn from(value: $mobile) -> Self {
                match value {
                    $($mobile::$m => Self::$w),+
                }
            }
        }

    };
}

mirror_enum!(MobileAccountSourceKind <=> AccountSourceKind {
    Local = Local,
    CliProxy = Cliproxy,
    Custom = Custom,
});
mirror_enum!(MobileAccountRefreshOwner <=> AccountRefreshOwner {
    LocalHarness = LocalHarness,
    CliProxy = Cliproxy,
    None = None,
});
mirror_enum!(MobileBrowserTabAttachment <=> BrowserTabAttachment {
    AkortTabGroup = AkortTabGroup,
    UserAttached = UserAttached,
});
mirror_enum!(MobileExternalOriginApproval <=> ExternalOriginApproval {
    NotRequired = NotRequired,
    Pending = Pending,
    Approved = Approved,
    Denied = Denied,
});
mirror_enum!(MobileHandoffReason <=> HandoffReason {
    Manual = Manual,
    Quota = Quota,
    Outage = Outage,
    Failback = Failback,
});
mirror_enum!(MobileCacheImpact <=> CacheImpact {
    Warm = Warm,
    Partial = Partial,
    Cold = Cold,
});
mirror_enum!(MobileContextPolicy <=> ContextPolicy {
    Keep = Keep,
    Compact = Compact,
    Fresh = Fresh,
});
mirror_enum!(MobileApplyTiming <=> RouteApplyTiming {
    Immediate = Immediate,
    NextTurn = NextTurn,
});
mirror_enum!(MobileDesignGateState <=> DesignGateState {
    Pending = Pending,
    Approved = Approved,
    Revise = Revise,
    Waived = Waived,
});
mirror_enum!(MobileThreadReadGranteeKind <=> ThreadReadGranteeKind {
    Principal = Principal,
    Agent = Agent,
});
mirror_enum!(MobileUpdatePhase <=> UpdatePhase {
    Idle = Idle,
    Checking = Checking,
    Available = Available,
    Staging = Staging,
    Staged = Staged,
    Draining = Draining,
    Applying = Applying,
    RolledBack = RolledBack,
    Failed = Failed,
});
mirror_enum!(MobileUpdateApplyTarget <=> UpdateApplyTarget {
    DesktopOnly = DesktopOnly,
    Daemon = Daemon,
});
mirror_enum!(MobileUpdateDrainMode <=> UpdateDrainMode {
    WaitActiveTurns = WaitActiveTurns,
    HibernateNow = HibernateNow,
});
mirror_enum!(MobileRouteExecutionMode <=> RouteExecutionMode {
    LocalExecution = LocalExecution,
    RemoteInference = RemoteInferenceLocalExecution,
});
mirror_enum!(MobileCapabilitySupport <=> CapabilitySupport {
    Supported = Supported,
    Partial = Partial,
    Unavailable = Unavailable,
    Unknown = Unknown,
});
mirror_enum!(MobileHarnessConnection <=> HarnessConnection {
    Connected = Connected,
    Available = Available,
    Disabled = Disabled,
});
mirror_enum!(MobileUpdateChannel <=> UpdateChannel {
    Stable = Stable,
    Beta = Beta,
});

fn opt_non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn ref_id_opt(r: &Option<v1::Ref>) -> Option<String> {
    r.as_ref().and_then(|r| opt_non_empty(&r.id))
}

/// Pushes at most `limit` projected rows, flagging `truncated` when more were available.
pub(crate) fn bounded<T, U>(
    rows: impl IntoIterator<Item = T>,
    limit: usize,
    truncated: &mut bool,
    project: impl FnMut(T) -> U,
) -> Vec<U> {
    let mut rows = rows.into_iter();
    let out: Vec<U> = rows.by_ref().take(limit).map(project).collect();
    if rows.next().is_some() {
        *truncated = true;
    }
    out
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileQuotaWindow {
    pub id: String,
    pub account_key: String,
    pub window_key: String,
    pub used_fraction: f64,
    pub resets_at_ms: Option<i64>,
    pub measured_at_ms: Option<i64>,
}

impl From<&v1::QuotaWindow> for MobileQuotaWindow {
    fn from(q: &v1::QuotaWindow) -> Self {
        Self {
            id: ref_id(&q.r#ref),
            account_key: q.account_key.clone(),
            window_key: q.window_key.clone(),
            used_fraction: q.used_fraction,
            resets_at_ms: ts_ms(q.resets_at),
            measured_at_ms: ts_ms(q.measured_at),
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileAccountSourceRow {
    pub id: String,
    pub revision: u64,
    pub kind: MobileAccountSourceKind,
    pub harness_key: String,
    pub label: String,
    pub priority: u32,
    pub enabled: bool,
    pub base_url: Option<String>,
    pub secret_ref: Option<String>,
    pub upstream_identity: String,
    pub refresh_owner: MobileAccountRefreshOwner,
    pub home_path: Option<String>,
    pub generation: u64,
    pub account_id: Option<String>,
    pub account_status: Option<MobileAccountLifecycleStatus>,
    pub in_cooldown: Option<bool>,
    pub active_pins: u64,
    pub window_5h: Option<MobileQuotaWindow>,
    pub window_7d: Option<MobileQuotaWindow>,
    pub quotas: Vec<MobileQuotaWindow>,
}

pub(crate) fn project_account_source(
    snap: &StoreSnapshot,
    status: &AccountSourceStatus<'_>,
) -> MobileAccountSourceRow {
    let s = status.source;
    let account_id = status.account.map(|a| ref_id(&a.r#ref));
    let pin_key = account_id.clone().unwrap_or_else(|| ref_id(&s.r#ref));
    MobileAccountSourceRow {
        id: ref_id(&s.r#ref),
        revision: ref_rev(&s.r#ref),
        kind: from_wire::<v1::AccountSourceKind, _>(s.kind),
        harness_key: s.harness_key.clone(),
        label: s.label.clone(),
        priority: s.priority,
        enabled: s.enabled,
        base_url: s.base_url.clone(),
        secret_ref: s.secret_ref.clone(),
        upstream_identity: s.upstream_identity.clone(),
        refresh_owner: from_wire::<v1::AccountRefreshOwner, _>(s.refresh_owner),
        home_path: s.home_path.clone(),
        generation: s.generation,
        account_status: status
            .account
            .and_then(|a| wire_enum::<v1::AccountLifecycleStatus>(a.status))
            .map(Into::into),
        account_id,
        in_cooldown: status.in_cooldown,
        active_pins: snap.pins_on(&pin_key) as u64,
        window_5h: status.window_5h.map(Into::into),
        window_7d: status.window_7d.map(Into::into),
        quotas: status.quotas.iter().copied().map(Into::into).collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAccountSourceInput {
    pub id: Option<String>,
    pub revision: u64,
    pub kind: MobileAccountSourceKind,
    pub harness_key: String,
    pub label: String,
    pub priority: u32,
    pub enabled: bool,
    pub base_url: Option<String>,
    pub secret_ref: Option<String>,
    pub upstream_identity: String,
    pub refresh_owner: MobileAccountRefreshOwner,
    pub home_path: Option<String>,
    pub generation: u64,
}

pub(crate) const ACCOUNT_SOURCE_REF_KIND: &str = "account_sources";

impl From<MobileAccountSourceInput> for v1::AccountSource {
    fn from(input: MobileAccountSourceInput) -> Self {
        Self {
            r#ref: input.id.filter(|id| !id.is_empty()).map(|id| v1::Ref {
                kind: ACCOUNT_SOURCE_REF_KIND.to_owned(),
                id,
                revision: input.revision,
                environment_id: String::new(),
            }),
            kind: Some(v1::AccountSourceKind::from(input.kind) as i32),
            harness_key: input.harness_key,
            label: input.label,
            priority: input.priority,
            enabled: input.enabled,
            base_url: input.base_url,
            secret_ref: input.secret_ref,
            upstream_identity: input.upstream_identity,
            refresh_owner: Some(v1::AccountRefreshOwner::from(input.refresh_owner) as i32),
            home_path: input.home_path,
            generation: input.generation,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileAccountSourcesPage {
    pub rows: Vec<MobileAccountSourceRow>,
    pub complete: bool,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileNeedsYouKind {
    ModelApproval,
    BrowserOrigin,
    Decision,
    Approval,
    Escalation,
    Grant,
    FailedCi,
    Other,
    // Appended last: UniFFI encodes variants by position.
    ActionPrompt,
}

impl From<NeedsYouKind> for MobileNeedsYouKind {
    fn from(kind: NeedsYouKind) -> Self {
        match kind {
            NeedsYouKind::ModelApproval => Self::ModelApproval,
            NeedsYouKind::BrowserOrigin => Self::BrowserOrigin,
            NeedsYouKind::ActionPrompt => Self::ActionPrompt,
            NeedsYouKind::Decision => Self::Decision,
            NeedsYouKind::Approval => Self::Approval,
            NeedsYouKind::Escalation => Self::Escalation,
            NeedsYouKind::Grant => Self::Grant,
            NeedsYouKind::FailedCi => Self::FailedCi,
            NeedsYouKind::Other => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileModelApprovalBinding {
    pub route_spec: String,
    pub selected_model: String,
    pub reasoning_effort: String,
    pub account_id: String,
    pub account_generation: u64,
    pub policy_revision: u64,
    pub role_key: String,
}

impl From<&v1::ModelApprovalBinding> for MobileModelApprovalBinding {
    fn from(b: &v1::ModelApprovalBinding) -> Self {
        Self {
            route_spec: b.route_spec.clone(),
            selected_model: b.selected_model.clone(),
            reasoning_effort: b.reasoning_effort.clone(),
            account_id: b.account_id.clone(),
            account_generation: b.account_generation,
            policy_revision: b.policy_revision,
            role_key: b.role_key.clone(),
        }
    }
}

impl From<MobileModelApprovalBinding> for v1::ModelApprovalBinding {
    fn from(b: MobileModelApprovalBinding) -> Self {
        Self {
            route_spec: b.route_spec,
            selected_model: b.selected_model,
            reasoning_effort: b.reasoning_effort,
            account_id: b.account_id,
            account_generation: b.account_generation,
            policy_revision: b.policy_revision,
            role_key: b.role_key,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileModelApprovalDetail {
    pub role_key: String,
    pub primary_model: String,
    pub binding: MobileModelApprovalBinding,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileModelApprovalPolicy {
    pub role_key: String,
    pub model_key: String,
    pub require_owner_approval: bool,
    pub min_remaining_quota_pct: Option<u32>,
    pub policy_revision: u64,
}

impl From<&v1::ModelApprovalPolicy> for MobileModelApprovalPolicy {
    fn from(p: &v1::ModelApprovalPolicy) -> Self {
        Self {
            role_key: p.role_key.clone(),
            model_key: p.model_key.clone(),
            require_owner_approval: p.require_owner_approval,
            min_remaining_quota_pct: p.min_remaining_quota_pct,
            policy_revision: p.policy_revision,
        }
    }
}

impl From<MobileModelApprovalPolicy> for v1::ModelApprovalPolicy {
    fn from(p: MobileModelApprovalPolicy) -> Self {
        Self {
            role_key: p.role_key,
            model_key: p.model_key,
            require_owner_approval: p.require_owner_approval,
            min_remaining_quota_pct: p.min_remaining_quota_pct,
            policy_revision: p.policy_revision,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileBrowserTabBinding {
    pub id: String,
    pub revision: u64,
    pub actor_id: String,
    pub mission_id: String,
    pub profile_id: String,
    pub tab_id: String,
    pub frame_id: String,
    pub document_id: String,
    pub origin: String,
    pub attachment: MobileBrowserTabAttachment,
    pub external_origin_approval: MobileExternalOriginApproval,
}

impl From<&v1::BrowserTabBinding> for MobileBrowserTabBinding {
    fn from(b: &v1::BrowserTabBinding) -> Self {
        Self {
            id: ref_id(&b.r#ref),
            revision: ref_rev(&b.r#ref),
            actor_id: b.actor_id.clone(),
            mission_id: b.mission_id.clone(),
            profile_id: b.profile_id.clone(),
            tab_id: b.tab_id.clone(),
            frame_id: b.frame_id.clone(),
            document_id: b.document_id.clone(),
            origin: b.origin.clone(),
            attachment: from_wire::<v1::BrowserTabAttachment, _>(b.attachment),
            external_origin_approval: from_wire::<v1::ExternalOriginApproval, _>(
                b.external_origin_approval,
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileBrowserOriginDetail {
    pub binding: Option<MobileBrowserTabBinding>,
    pub tool: String,
    pub target_origin: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTabBindingsPage {
    pub rows: Vec<MobileBrowserTabBinding>,
    pub complete: bool,
    pub next_page_token: Option<String>,
}

pub(crate) struct NeedsYouWave4 {
    pub(crate) typed_kind: MobileNeedsYouKind,
    pub(crate) mission_id: Option<String>,
    pub(crate) mission_title: Option<String>,
    pub(crate) agent_title: Option<String>,
    pub(crate) agent_role: Option<String>,
    pub(crate) model_approval: Option<MobileModelApprovalDetail>,
    pub(crate) browser_origin: Option<MobileBrowserOriginDetail>,
}

pub(crate) fn project_needs_you(snap: &StoreSnapshot, req: &v1::OwnerRequest) -> NeedsYouWave4 {
    let source = snap.needs_you_source(req);
    let model_approval = match &req.body {
        Some(v1::owner_request::Body::ModelApproval(m)) => Some(MobileModelApprovalDetail {
            role_key: m.role_key.clone(),
            primary_model: m.primary_model.clone(),
            binding: m
                .binding
                .as_ref()
                .map(Into::into)
                .unwrap_or_else(|| (&v1::ModelApprovalBinding::default()).into()),
        }),
        _ => None,
    };
    let browser_origin = match &req.body {
        Some(v1::owner_request::Body::BrowserOrigin(b)) => Some(MobileBrowserOriginDetail {
            binding: b.binding.as_ref().map(Into::into),
            tool: wire_enum::<v1::BrowserTool>(b.tool)
                .map_or_else(|| "Unknown".to_owned(), |t| format!("{t:?}")),
            target_origin: b.target_origin.clone(),
            summary: b.summary.clone(),
        }),
        _ => None,
    };
    NeedsYouWave4 {
        typed_kind: StoreSnapshot::needs_you_kind(req).into(),
        mission_id: source.mission_id.map(str::to_owned),
        mission_title: source.mission_title.map(str::to_owned),
        agent_title: source.agent_title.map(str::to_owned),
        agent_role: source.agent_role.map(str::to_owned),
        model_approval,
        browser_origin,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAttachment {
    pub id: String,
    pub media_type: String,
    pub byte_size: u64,
    pub sha256: String,
    pub name: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub artifact_id: Option<String>,
}

impl From<&v1::Attachment> for MobileAttachment {
    fn from(a: &v1::Attachment) -> Self {
        Self {
            id: a.id.clone(),
            media_type: a.media_type.clone(),
            byte_size: a.byte_size,
            sha256: a.sha256.clone(),
            name: a.name.clone(),
            width: a.width,
            height: a.height,
            artifact_id: ref_id_opt(&a.artifact),
        }
    }
}

/// Metadata that passes the shared caps; on violation, keeps the longest valid greedy subset.
pub(crate) fn project_attachments(attachments: &[v1::Attachment]) -> Vec<MobileAttachment> {
    if validate_transcript_attachments(attachments).is_ok() {
        return attachments.iter().map(Into::into).collect();
    }
    let mut kept: Vec<v1::Attachment> = Vec::with_capacity(MAX_ATTACHMENTS_PER_ITEM);
    for candidate in attachments.iter().take(MAX_ATTACHMENTS_PER_ITEM * 4) {
        if kept.len() == MAX_ATTACHMENTS_PER_ITEM {
            break;
        }
        kept.push(candidate.clone());
        if validate_transcript_attachments(&kept).is_err() {
            kept.pop();
        }
    }
    kept.iter().map(Into::into).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRouteTarget {
    pub environment_id: String,
    pub harness_key: String,
    pub model_key: String,
    pub pool_key: String,
    pub effort_key: Option<String>,
    pub execution_mode: MobileRouteExecutionMode,
}

impl From<&v1::RouteTarget> for MobileRouteTarget {
    fn from(r: &v1::RouteTarget) -> Self {
        Self {
            environment_id: r.environment_id.clone(),
            harness_key: r.harness_key.clone(),
            model_key: r.model_key.clone(),
            pool_key: r.pool_key.clone(),
            effort_key: r.effort_key.clone(),
            execution_mode: from_wire::<v1::RouteExecutionMode, _>(r.execution_mode),
        }
    }
}

impl From<MobileRouteTarget> for v1::RouteTarget {
    fn from(r: MobileRouteTarget) -> Self {
        Self {
            environment_id: r.environment_id,
            harness_key: r.harness_key,
            model_key: r.model_key,
            pool_key: r.pool_key,
            effort_key: r.effort_key,
            execution_mode: Some(v1::RouteExecutionMode::from(r.execution_mode) as i32),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHandoffSummaryStats {
    pub turns_compacted: u64,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub files_touched: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHandoffNotice {
    pub from_route: MobileRouteTarget,
    pub to_route: MobileRouteTarget,
    pub reason: MobileHandoffReason,
    pub summary_stats: Option<MobileHandoffSummaryStats>,
    pub cache_impact: Option<MobileCacheImpact>,
    pub from_account_key: String,
    pub to_account_key: String,
    pub context_policy: Option<MobileContextPolicy>,
    pub pin_generation: u64,
    pub artifact_id: Option<String>,
}

fn route_or_default(r: &Option<v1::RouteTarget>) -> MobileRouteTarget {
    r.as_ref()
        .map_or_else(|| (&v1::RouteTarget::default()).into(), Into::into)
}

impl From<&v1::HandoffNotice> for MobileHandoffNotice {
    fn from(n: &v1::HandoffNotice) -> Self {
        Self {
            from_route: route_or_default(&n.from_route),
            to_route: route_or_default(&n.to_route),
            reason: from_wire::<v1::HandoffReason, _>(n.reason),
            summary_stats: n.summary_stats.map(|s| MobileHandoffSummaryStats {
                turns_compacted: s.turns_compacted,
                tokens_before: s.tokens_before,
                tokens_after: s.tokens_after,
                files_touched: s.files_touched,
            }),
            cache_impact: wire_enum::<v1::CacheImpact>(n.cache_impact).map(Into::into),
            from_account_key: n.from_account_key.clone(),
            to_account_key: n.to_account_key.clone(),
            context_policy: wire_enum::<v1::ContextPolicy>(n.context_policy).map(Into::into),
            pin_generation: n.pin_generation,
            artifact_id: ref_id_opt(&n.artifact_ref),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
#[expect(
    clippy::large_enum_variant,
    reason = "UniFFI enum variants cannot hold a Box; items are short-lived FFI values"
)]
pub enum MobileTranscriptBody {
    Text {
        author_id: String,
        author_role: Option<String>,
        author_label: Option<String>,
        text: String,
        continuation_id: Option<String>,
    },
    Tool {
        tool_key: String,
        summary: String,
        outcome: Option<String>,
        detail_id: Option<String>,
    },
    Spawn {
        child_agent_id: String,
        role_key: String,
        title: String,
    },
    Approval {
        request_id: String,
        summary: String,
    },
    Marker {
        marker_id: String,
        label: String,
    },
    Evidence {
        artifact_id: String,
        kind: String,
    },
    Handoff {
        notice: MobileHandoffNotice,
    },
    Unknown,
}

fn speaker_role(raw: Option<i32>) -> Option<String> {
    wire_enum::<v1::TranscriptSpeakerRole>(raw).map(|role| {
        match role {
            v1::TranscriptSpeakerRole::TranscriptSpeakerOwner => "Owner",
            v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator => "Coordinator",
            v1::TranscriptSpeakerRole::TranscriptSpeakerAgent => "Agent",
            v1::TranscriptSpeakerRole::TranscriptSpeakerSystem => "System",
        }
        .to_owned()
    })
}

impl From<Option<&v1::transcript_item::Body>> for MobileTranscriptBody {
    fn from(body: Option<&v1::transcript_item::Body>) -> Self {
        use v1::transcript_item::Body;
        match body {
            Some(Body::Text(t)) => Self::Text {
                author_id: t.author_id.clone(),
                author_role: speaker_role(t.author_role),
                author_label: t.author_label.clone(),
                text: t.text.clone(),
                continuation_id: ref_id_opt(&t.continuation_ref),
            },
            Some(Body::Tool(t)) => Self::Tool {
                tool_key: t.tool_key.clone(),
                summary: t.summary.clone(),
                outcome: wire_enum::<v1::ToolOutcome>(t.outcome).map(|o| format!("{o:?}")),
                detail_id: ref_id_opt(&t.detail_ref),
            },
            Some(Body::Spawn(s)) => Self::Spawn {
                child_agent_id: s.child_agent_id.clone(),
                role_key: s.role_key.clone(),
                title: s.title.clone(),
            },
            Some(Body::Approval(a)) => Self::Approval {
                request_id: a.request_id.clone(),
                summary: a.summary.clone(),
            },
            Some(Body::Marker(m)) => Self::Marker {
                marker_id: m.marker_id.clone(),
                label: m.label.clone(),
            },
            Some(Body::Evidence(r)) => Self::Evidence {
                artifact_id: r.id.clone(),
                kind: r.kind.clone(),
            },
            Some(Body::Handoff(n)) => Self::Handoff { notice: n.into() },
            None => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTranscriptItem {
    pub id: String,
    pub revision: u64,
    pub thread_id: String,
    pub turn_id: String,
    pub wave_id: String,
    pub ordinal: u64,
    pub occurred_at_ms: Option<i64>,
    pub body: MobileTranscriptBody,
    /// Metadata only; bytes are fetched on demand through `fetch_artifact`.
    pub attachments: Vec<MobileAttachment>,
}

/// Snapshot projection; attachment metadata breaking the shared caps is dropped, never copied unbounded.
pub fn project_transcript_item(item: &v1::TranscriptItem) -> MobileTranscriptItem {
    MobileTranscriptItem {
        id: ref_id(&item.r#ref),
        revision: ref_rev(&item.r#ref),
        thread_id: item.thread_id.clone(),
        turn_id: item.turn_id.clone(),
        wave_id: item.wave_id.clone(),
        ordinal: item.ordinal,
        occurred_at_ms: ts_ms(item.occurred_at),
        body: item.body.as_ref().into(),
        attachments: project_attachments(&item.attachments),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTranscriptPage {
    pub items: Vec<MobileTranscriptItem>,
    pub next_page_token: String,
    pub has_more: bool,
    /// The bounded read stopped at a token or item budget; resume from `next_after_ordinal`.
    pub truncated: bool,
    pub next_after_ordinal: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileArtifactBytes {
    pub artifact_id: String,
    pub sha256: String,
    pub total_bytes: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDesignArtifactSource {
    Path { path: String },
    ExternalRef { external_ref: String },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDesignArtifact {
    pub id: String,
    pub revision: u64,
    pub plan_id: String,
    pub node_id: String,
    pub source: MobileDesignArtifactSource,
    pub content_digest: String,
}

impl From<&v1::DesignArtifact> for MobileDesignArtifact {
    fn from(a: &v1::DesignArtifact) -> Self {
        use v1::design_artifact::Source;
        Self {
            id: ref_id(&a.r#ref),
            revision: a.revision,
            plan_id: a.plan_id.clone(),
            node_id: a.node_id.clone(),
            source: match &a.source {
                Some(Source::Path(path)) => MobileDesignArtifactSource::Path { path: path.clone() },
                Some(Source::ExternalRef(r)) => MobileDesignArtifactSource::ExternalRef {
                    external_ref: r.clone(),
                },
                None => MobileDesignArtifactSource::Unknown,
            },
            content_digest: a.content_digest.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileDesignGate {
    pub node_id: String,
    pub mission_id: Option<String>,
    pub state: MobileDesignGateState,
    pub artifact: Option<MobileDesignArtifact>,
    pub decided_by: Option<String>,
    pub reason: Option<String>,
    pub decided_at_ms: Option<i64>,
    /// The plan node's cached structural revision: the `reviewed_structural_revision` design decisions guard.
    pub node_structural_revision: Option<u64>,
}

fn node_structural_revision(snap: &StoreSnapshot, node_id: &str) -> Option<u64> {
    snap.plan_nodes.get(node_id).map(|n| n.structural_revision)
}

pub(crate) fn project_design_gate(
    snap: &StoreSnapshot,
    key: &str,
    g: &v1::DesignGate,
) -> MobileDesignGate {
    let target = g.target.as_ref();
    let node_id = target
        .and_then(|t| t.node_id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| key.to_owned());
    MobileDesignGate {
        node_structural_revision: node_structural_revision(snap, &node_id),
        node_id,
        mission_id: target
            .and_then(|t| t.mission_id.clone())
            .filter(|id| !id.is_empty()),
        state: from_wire::<v1::DesignGateState, _>(g.state),
        artifact: g.artifact.as_ref().map(Into::into),
        decided_by: g.decided_by.clone(),
        reason: g.reason.clone(),
        decided_at_ms: ts_ms(g.decided_at),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePlanAdoption {
    pub agent_id: String,
    pub node_id: String,
    pub adopted_at_sha: String,
    pub dirty_snapshot_id: Option<String>,
    pub adopted_at_ms: Option<i64>,
}

impl From<&v1::PlanAdoption> for MobilePlanAdoption {
    fn from(a: &v1::PlanAdoption) -> Self {
        Self {
            agent_id: a.agent_id.clone(),
            node_id: a.node_id.clone(),
            adopted_at_sha: a.adopted_at_sha.clone(),
            dirty_snapshot_id: ref_id_opt(&a.dirty_snapshot_ref),
            adopted_at_ms: ts_ms(a.adopted_at),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLaneInspection {
    pub node_id: String,
    pub mission_id: Option<String>,
    pub untriaged_count: u64,
    pub blocking_open_count: u64,
    pub review_rounds: u32,
    pub verdict: Option<String>,
    pub reviewed_sha: Option<String>,
    pub adoption: Option<MobilePlanAdoption>,
    pub node_structural_revision: Option<u64>,
}

pub(crate) fn project_lane_inspection(
    snap: &StoreSnapshot,
    node_id: &str,
    i: &v1::LaneInspection,
) -> MobileLaneInspection {
    let target = i.target.as_ref();
    let node_id = target
        .and_then(|t| t.node_id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| node_id.to_owned());
    MobileLaneInspection {
        node_structural_revision: node_structural_revision(snap, &node_id),
        node_id,
        mission_id: target
            .and_then(|t| t.mission_id.clone())
            .filter(|id| !id.is_empty()),
        untriaged_count: i.untriaged_count,
        blocking_open_count: i.blocking_open_count,
        review_rounds: i.review_rounds,
        verdict: wire_enum::<v1::Verdict>(i.verdict).map(|v| format!("{v:?}")),
        reviewed_sha: i.reviewed_sha.clone(),
        adoption: i.adoption.as_ref().map(Into::into),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileThreadReadGrant {
    pub id: String,
    pub revision: u64,
    pub thread_id: String,
    pub mission_id: String,
    pub grantee_id: String,
    pub grantee_kind: MobileThreadReadGranteeKind,
    pub granted_by: String,
    pub created_at_ms: Option<i64>,
    pub revoked_at_ms: Option<i64>,
    pub revoked_by: Option<String>,
}

impl From<&v1::ThreadReadGrant> for MobileThreadReadGrant {
    fn from(g: &v1::ThreadReadGrant) -> Self {
        Self {
            id: ref_id(&g.r#ref),
            revision: ref_rev(&g.r#ref),
            thread_id: g.thread_id.clone(),
            mission_id: g.mission_id.clone(),
            grantee_id: g.grantee_id.clone(),
            grantee_kind: from_wire::<v1::ThreadReadGranteeKind, _>(g.grantee_kind),
            granted_by: g.granted_by.clone(),
            created_at_ms: ts_ms(g.created_at),
            revoked_at_ms: ts_ms(g.revoked_at),
            revoked_by: g.revoked_by.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileThreadReadGrantsPage {
    pub rows: Vec<MobileThreadReadGrant>,
    pub complete: bool,
    pub next_page_token: Option<String>,
}

/// A wire reference the caller already holds, such as a handoff checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRef {
    pub kind: String,
    pub id: String,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, uniffi::Record)]
pub struct MobileDelegationEfficiency {
    pub actual_total_tokens: u64,
    pub actual_input_tokens: u64,
    pub actual_cached_tokens: u64,
    pub actual_cost_micros: u64,
    pub has_cost_data: bool,
    pub priced_sample_count: u64,
    pub total_sample_count: u64,
    pub all_samples_priced: bool,
    pub usage_pages_complete: bool,
    pub active_agent_count: u64,
    pub estimated_single_thread_tokens: u64,
    pub estimated_single_thread_cost_micros: u64,
    pub input_token_savings_pct: u8,
    pub planned_lane_count: u64,
    pub planned_reviewed_count: u64,
    pub planned_first_pass_count: u64,
    pub planned_first_pass_pct: u8,
    pub planned_avg_rounds_tenths: u16,
    pub adhoc_lane_count: u64,
    pub adhoc_reviewed_count: u64,
    pub adhoc_first_pass_count: u64,
    pub adhoc_first_pass_pct: u8,
    pub adhoc_avg_rounds_tenths: u16,
    pub resolved_spec_decisions: u64,
    pub open_spec_decisions: u64,
    pub precode_spec_catches: u64,
    pub delta_review_saves: u64,
    pub file_lock_collisions: u64,
}

impl From<DelegationEfficiency> for MobileDelegationEfficiency {
    fn from(d: DelegationEfficiency) -> Self {
        Self {
            actual_total_tokens: d.actual_total_tokens,
            actual_input_tokens: d.actual_input_tokens,
            actual_cached_tokens: d.actual_cached_tokens,
            actual_cost_micros: d.actual_cost_micros,
            has_cost_data: d.has_cost_data,
            priced_sample_count: d.priced_sample_count as u64,
            total_sample_count: d.total_sample_count as u64,
            all_samples_priced: d.all_samples_priced,
            usage_pages_complete: d.usage_pages_complete,
            active_agent_count: d.active_agent_count as u64,
            estimated_single_thread_tokens: d.estimated_single_thread_tokens,
            estimated_single_thread_cost_micros: d.estimated_single_thread_cost_micros,
            input_token_savings_pct: d.input_token_savings_pct,
            planned_lane_count: d.planned_lane_count as u64,
            planned_reviewed_count: d.planned_reviewed_count as u64,
            planned_first_pass_count: d.planned_first_pass_count as u64,
            planned_first_pass_pct: d.planned_first_pass_pct,
            planned_avg_rounds_tenths: d.planned_avg_rounds_tenths,
            adhoc_lane_count: d.adhoc_lane_count as u64,
            adhoc_reviewed_count: d.adhoc_reviewed_count as u64,
            adhoc_first_pass_count: d.adhoc_first_pass_count as u64,
            adhoc_first_pass_pct: d.adhoc_first_pass_pct,
            adhoc_avg_rounds_tenths: d.adhoc_avg_rounds_tenths,
            resolved_spec_decisions: d.resolved_spec_decisions as u64,
            open_spec_decisions: d.open_spec_decisions as u64,
            precode_spec_catches: d.precode_spec_catches as u64,
            delta_review_saves: d.delta_review_saves as u64,
            file_lock_collisions: d.file_lock_collisions as u64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileMissionRoiSummary {
    pub mission_id: String,
    pub observed_cost_micros: u64,
    pub coordinator_cost_micros: u64,
    pub routing_savings_micros: i64,
    pub context_counterfactual_low_micros: i64,
    pub context_counterfactual_mid_micros: i64,
    pub context_counterfactual_high_micros: i64,
    pub compactions_observed: u64,
    pub compactions_avoided_200k: u64,
    pub spec_catches: u64,
    pub spec_spend_micros: u64,
    pub repo_median_fix_round_micros: Option<u64>,
    pub repo_fix_round_sample_count: u64,
    pub paired_delta_review_savings_pct: Option<f64>,
    pub file_lock_conflicts_prevented: u64,
    pub paired_cost_micros: u64,
}

pub(crate) fn project_roi(mission_id: &str, s: &v1::MissionRoiSummary) -> MobileMissionRoiSummary {
    MobileMissionRoiSummary {
        mission_id: s
            .target
            .as_ref()
            .and_then(|t| t.mission_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| mission_id.to_owned()),
        observed_cost_micros: s.observed_cost_micros,
        coordinator_cost_micros: s.coordinator_cost_micros,
        routing_savings_micros: s.routing_savings_micros,
        context_counterfactual_low_micros: s.context_counterfactual_low_micros,
        context_counterfactual_mid_micros: s.context_counterfactual_mid_micros,
        context_counterfactual_high_micros: s.context_counterfactual_high_micros,
        compactions_observed: s.compactions_observed,
        compactions_avoided_200k: s.compactions_avoided_200k,
        spec_catches: s.spec_catches,
        spec_spend_micros: s.spec_spend_micros,
        repo_median_fix_round_micros: s.repo_median_fix_round_micros,
        repo_fix_round_sample_count: s.repo_fix_round_sample_count,
        paired_delta_review_savings_pct: s.paired_delta_review_savings_pct,
        file_lock_conflicts_prevented: s.file_lock_conflicts_prevented,
        paired_cost_micros: s.paired_cost_micros,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileUpdatePolicy {
    pub auto_check: bool,
    pub auto_stage: bool,
    pub channel: MobileUpdateChannel,
    pub drain_grace_secs: u32,
    pub manifest_url: Option<String>,
}

impl From<&v1::UpdatePolicy> for MobileUpdatePolicy {
    fn from(p: &v1::UpdatePolicy) -> Self {
        Self {
            auto_check: p.auto_check,
            auto_stage: p.auto_stage,
            channel: from_wire::<v1::UpdateChannel, _>(p.channel),
            drain_grace_secs: p.drain_grace_secs,
            manifest_url: p.manifest_url.clone(),
        }
    }
}

impl From<MobileUpdatePolicy> for v1::UpdatePolicy {
    fn from(p: MobileUpdatePolicy) -> Self {
        Self {
            auto_check: p.auto_check,
            auto_stage: p.auto_stage,
            channel: Some(v1::UpdateChannel::from(p.channel) as i32),
            drain_grace_secs: p.drain_grace_secs,
            manifest_url: p.manifest_url,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileUpdateCandidate {
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub target: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub changelog: String,
    pub url: String,
}

impl From<&v1::UpdateCandidate> for MobileUpdateCandidate {
    fn from(c: &v1::UpdateCandidate) -> Self {
        Self {
            version: c.version.clone(),
            source_sha: c.source_sha.clone(),
            min_schema_version: c.min_schema_version,
            target: c.target.clone(),
            sha256: c.sha256.clone(),
            size_bytes: c.size_bytes,
            changelog: c.changelog.clone(),
            url: c.url.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MobileUpdateProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileUpdateStatus {
    pub current_version: String,
    pub current_source_sha: String,
    pub phase: MobileUpdatePhase,
    pub policy: Option<MobileUpdatePolicy>,
    pub available: Option<MobileUpdateCandidate>,
    pub staged: Option<MobileUpdateCandidate>,
    pub progress: Option<MobileUpdateProgress>,
    pub last_error: Option<String>,
    pub last_checked_at_ms: Option<i64>,
    pub active_update_id: Option<String>,
    pub pending_target: Option<MobileUpdateApplyTarget>,
}

impl From<&v1::UpdateStatus> for MobileUpdateStatus {
    fn from(s: &v1::UpdateStatus) -> Self {
        Self {
            current_version: s.current_version.clone(),
            current_source_sha: s.current_source_sha.clone(),
            phase: from_wire::<v1::UpdatePhase, _>(s.phase),
            policy: s.policy.as_ref().map(Into::into),
            available: s.available.as_ref().map(Into::into),
            staged: s.staged.as_ref().map(Into::into),
            progress: s.progress.map(|p| MobileUpdateProgress {
                downloaded_bytes: p.downloaded_bytes,
                total_bytes: p.total_bytes,
            }),
            last_error: s.last_error.clone(),
            last_checked_at_ms: ts_ms(s.last_checked_at),
            active_update_id: s.active_update_id.clone(),
            pending_target: wire_enum::<v1::UpdateApplyTarget>(s.pending_target).map(Into::into),
        }
    }
}

/// The canonical capability matrix columns; `MobileHarnessRow.capabilities` follows this order.
pub const MOBILE_CAPABILITY_KEYS: [&str; 9] = [
    "tools",
    "mcp",
    "images",
    "plan",
    "resume",
    "subagents",
    "effort",
    "cost",
    "low_memory",
];

/// The capability column keys, in the order of every `MobileHarnessRow.capabilities`.
#[uniffi::export]
pub fn mobile_capability_keys() -> Vec<String> {
    MOBILE_CAPABILITY_KEYS
        .iter()
        .map(|k| (*k).to_owned())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHarnessRow {
    pub id: String,
    pub revision: u64,
    pub harness_key: String,
    pub display_name: String,
    pub adapter_key: String,
    pub status: MobileHarnessConnection,
    pub handshake_verified: bool,
    pub permission_reviewed: bool,
    pub model_count: u64,
    pub account_count: u64,
    /// One entry per `MOBILE_CAPABILITY_KEYS` column; `Unknown` until fetched.
    pub capabilities: Vec<MobileCapabilitySupport>,
}

/// Orders fetched capability rows into the canonical columns; absent columns are `Unknown`.
pub(crate) fn capability_columns(rows: &[v1::Capability]) -> Vec<MobileCapabilitySupport> {
    MOBILE_CAPABILITY_KEYS
        .iter()
        .map(|key| {
            rows.iter().find(|row| row.key == *key).map_or(
                MobileCapabilitySupport::Unknown,
                |row| {
                    wire_enum::<v1::CapabilitySupport>(row.support)
                        .map_or(MobileCapabilitySupport::Unknown, Into::into)
                },
            )
        })
        .collect()
}

fn project_harness(
    h: &v1::Harness,
    harness_capabilities: &BTreeMap<String, Vec<MobileCapabilitySupport>>,
) -> MobileHarnessRow {
    MobileHarnessRow {
        id: ref_id(&h.r#ref),
        revision: ref_rev(&h.r#ref),
        harness_key: h.harness_key.clone(),
        display_name: h.label.clone(),
        adapter_key: h.adapter_key.clone(),
        status: from_wire::<v1::HarnessConnection, _>(h.connection),
        handshake_verified: h.handshake_verified,
        permission_reviewed: h.permission_reviewed,
        model_count: h.model_count,
        account_count: h.account_count,
        capabilities: harness_capabilities
            .get(&h.harness_key)
            .cloned()
            .unwrap_or_else(|| capability_columns(&[])),
    }
}

pub(crate) struct Wave4Projection {
    pub(crate) account_sources: Vec<MobileAccountSourceRow>,
    pub(crate) model_approval_policies: Vec<MobileModelApprovalPolicy>,
    pub(crate) design_gates: Vec<MobileDesignGate>,
    pub(crate) design_artifacts: Vec<MobileDesignArtifact>,
    pub(crate) plan_adoptions: Vec<MobilePlanAdoption>,
    pub(crate) thread_read_grants: Vec<MobileThreadReadGrant>,
    pub(crate) tab_bindings: Vec<MobileBrowserTabBinding>,
    pub(crate) update_status: Option<MobileUpdateStatus>,
    pub(crate) harnesses: Vec<MobileHarnessRow>,
    pub(crate) mission_roi_summaries: Vec<MobileMissionRoiSummary>,
    pub(crate) delegation_efficiency: MobileDelegationEfficiency,
    pub(crate) stale_collections: Vec<String>,
}

pub(crate) fn project_wave4(
    snap: &StoreSnapshot,
    limit: usize,
    harness_capabilities: &BTreeMap<String, Vec<MobileCapabilitySupport>>,
    truncated: &mut bool,
) -> Wave4Projection {
    let account_sources = bounded(
        snap.account_sources
            .keys()
            .filter_map(|id| snap.account_source_status(id)),
        limit,
        truncated,
        |status| project_account_source(snap, &status),
    );
    Wave4Projection {
        account_sources,
        model_approval_policies: bounded(
            snap.model_approval_policies.values(),
            limit,
            truncated,
            Into::into,
        ),
        design_gates: bounded(snap.design_gates.iter(), limit, truncated, |(k, g)| {
            project_design_gate(snap, k, g)
        }),
        design_artifacts: bounded(snap.design_artifacts.values(), limit, truncated, Into::into),
        plan_adoptions: bounded(snap.plan_adoptions.values(), limit, truncated, Into::into),
        thread_read_grants: bounded(
            snap.thread_read_grants.values(),
            limit,
            truncated,
            Into::into,
        ),
        tab_bindings: bounded(snap.tab_bindings.values(), limit, truncated, Into::into),
        update_status: snap.update_status().map(Into::into),
        harnesses: bounded(snap.harnesses.values(), limit, truncated, |h| {
            project_harness(h, harness_capabilities)
        }),
        mission_roi_summaries: bounded(snap.roi_summaries.iter(), limit, truncated, |(k, s)| {
            project_roi(k, s)
        }),
        delegation_efficiency: snap.delegation_efficiency().into(),
        stale_collections: bounded(snap.stale.iter(), limit, truncated, Clone::clone),
    }
}
