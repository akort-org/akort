//! Wave 4 governance shadow, mirroring the daemon's `routing::{governance,accounts}`, `authz::cross_read` and `updater::control`.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::ConversionError;
use akort_proto::account_name::account_home_path;

use super::providers::{self, ACCOUNTS_ROOT};
use super::world::{World, bump, ts};
use super::{Committed, Rejection, Shared, issue, revision_conflict};
use crate::v1::event::Change;
use crate::{ClientError, staging, v1};

mod account_homes;
mod account_login;
mod named_login;
pub(super) use account_homes::seed_account_homes;
pub(super) use named_login::add_named_account;

type R<T> = Result<T, ClientError>;

const DEFAULT_POLICY_REVISION: u64 = 1;
const SCARCE_TIER_MODELS: &[&str] = &["gpt-6.3-astra"];
const NO_REASONING_EFFORT: &str = "<absent>";
const OWNER_PRINCIPAL: &str = "owner";
/// The route a seeded approval binds; the shadow resolves no real adapter route.
const SEED_ROUTE_SPEC: &str = r#"["shadow","","unspecified","shadow","default"]"#;
const POLICY_REF_KIND: &str = "model_approval_policies";
const APPROVAL_REF_KIND: &str = "model_approvals";
const SOURCE_REF_KIND: &str = "account_sources";
const GRANT_REF_KIND: &str = "thread_read_grants";
const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: usize = 500;
const MAX_PAGE_BYTES: usize = 1 << 20;
const STALE_APPROVAL: &str = "the approval is stale, already used, or does not match this dispatch";
const UPDATE_REF_KIND: &str = "update";
const DEFAULT_DRAIN_GRACE_SECS: u32 = 60;
const MAX_DRAIN_GRACE_SECS: u32 = 3600;
const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "";
const RELEASE_KEY_UNPROVISIONED: &str = "release signing public key is not provisioned";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalScope {
    Once,
    Mission,
    Role,
}

impl ApprovalScope {
    fn parse(scope: &str) -> Option<Self> {
        match scope {
            "once" => Some(Self::Once),
            "mission" => Some(Self::Mission),
            "role" => Some(Self::Role),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingState {
    Pending,
    Approved,
    Used,
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Policy {
    require_owner_approval: bool,
    min_remaining_quota_pct: Option<u32>,
    policy_revision: u64,
}

impl Policy {
    fn default_for(model: &str) -> Self {
        Self {
            require_owner_approval: SCARCE_TIER_MODELS.contains(&model),
            min_remaining_quota_pct: None,
            policy_revision: DEFAULT_POLICY_REVISION,
        }
    }

    /// With no live quota reading in the shadow, a quota floor always gates, like an unknown remaining quota.
    fn gates(&self) -> bool {
        self.require_owner_approval || self.min_remaining_quota_pct.is_some()
    }
}

/// The exact `(role, route, model, effort, account, generation, policy revision)` an approval covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tuple {
    role: String,
    route_spec: String,
    selected_model: String,
    reasoning_effort: String,
    account_id: String,
    account_generation: u64,
    policy_revision: u64,
}

impl Tuple {
    /// The daemon's `ApprovalTuple::from_binding`: exact ids, nonzero epochs, canonical effort.
    fn from_binding(binding: &v1::ModelApprovalBinding) -> Result<Self, Rejection> {
        let effort = match binding.reasoning_effort.as_str() {
            "" | NO_REASONING_EFFORT => NO_REASONING_EFFORT.to_owned(),
            effort => exact(effort)?.to_owned(),
        };
        if binding.account_generation == 0 || binding.policy_revision == 0 {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        Ok(Self {
            role: exact(&binding.role_key)?.to_owned(),
            route_spec: exact(&binding.route_spec)?.to_owned(),
            selected_model: exact(&binding.selected_model)?.to_owned(),
            reasoning_effort: effort,
            account_id: exact(&binding.account_id)?.to_owned(),
            account_generation: binding.account_generation,
            policy_revision: binding.policy_revision,
        })
    }

    fn binding(&self) -> v1::ModelApprovalBinding {
        v1::ModelApprovalBinding {
            route_spec: self.route_spec.clone(),
            selected_model: self.selected_model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            account_id: self.account_id.clone(),
            account_generation: self.account_generation,
            policy_revision: self.policy_revision,
            role_key: self.role.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct Approval {
    tuple: Tuple,
    mission_id: String,
    agent_id: String,
    state: BindingState,
    scope: ApprovalScope,
}

/// The resolved spawn a gated dispatch rechecks, as the daemon's `GovernanceInput` and `ResolvedSpawn` name it.
#[derive(Debug, Clone, Copy)]
struct ModelDispatch<'a> {
    mission_id: &'a str,
    agent_id: &'a str,
    role: &'a str,
    model: &'a str,
    route_spec: &'a str,
    reasoning_effort: &'a str,
    account_id: &'a str,
}

#[derive(Debug, Clone)]
struct ApprovalGrant {
    scope: ApprovalScope,
    mission_id: Option<String>,
    tuple: Tuple,
}

#[derive(Debug)]
struct UpdateState {
    revision: u64,
    policy: v1::UpdatePolicy,
    last_error_overlay: Option<(u64, String)>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            revision: 0,
            policy: v1::UpdatePolicy {
                auto_check: true,
                auto_stage: true,
                channel: Some(v1::UpdateChannel::Stable as i32),
                drain_grace_secs: DEFAULT_DRAIN_GRACE_SECS,
                manifest_url: None,
            },
            last_error_overlay: None,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct GovernanceState {
    policies: BTreeMap<(String, String), Policy>,
    approvals: BTreeMap<String, Approval>,
    approval_grants: BTreeMap<String, ApprovalGrant>,
    sources: BTreeMap<String, v1::AccountSource>,
    /// Generations of accounts the shadow knows only from seeded approvals, not from an `AccountSource` row.
    seeded_generations: BTreeMap<String, u64>,
    read_grants: BTreeMap<String, v1::ThreadReadGrant>,
    update: UpdateState,
}

impl GovernanceState {
    fn policy(&self, role: &str, model: &str) -> Policy {
        self.policies
            .get(&(role.to_owned(), model.to_owned()))
            .copied()
            .unwrap_or_else(|| Policy::default_for(model))
    }

    /// The daemon's `account_generation`: the generation of an enabled source, `None` when disabled or unknown.
    fn account_generation(&self, account_id: &str) -> Option<u64> {
        match self.sources.get(account_id) {
            Some(source) => source.enabled.then_some(source.generation),
            None => self.seeded_generations.get(account_id).copied(),
        }
    }

    /// F529: an approval lands only on a tuple whose account generation and policy revision are current.
    fn tuple_is_live(&self, tuple: &Tuple) -> bool {
        self.account_generation(&tuple.account_id) == Some(tuple.account_generation)
            && self
                .policy(&tuple.role, &tuple.selected_model)
                .policy_revision
                == tuple.policy_revision
    }

    /// The daemon's `put_policy`: an unchanged row past the default keeps its revision, anything else lands at >= 2.
    fn put_policy(&mut self, role: &str, model: &str, require: bool, pct: Option<u32>) -> u64 {
        let reserved = DEFAULT_POLICY_REVISION + 1;
        let key = (role.to_owned(), model.to_owned());
        let revision = match self.policies.get(&key) {
            Some(row)
                if row.require_owner_approval == require
                    && row.min_remaining_quota_pct == pct
                    && row.policy_revision > DEFAULT_POLICY_REVISION =>
            {
                row.policy_revision
            }
            Some(row)
                if row.require_owner_approval == require && row.min_remaining_quota_pct == pct =>
            {
                reserved
            }
            Some(row) => (row.policy_revision + 1).max(reserved),
            None => reserved,
        };
        self.policies.insert(
            key,
            Policy {
                require_owner_approval: require,
                min_remaining_quota_pct: pct,
                policy_revision: revision,
            },
        );
        revision
    }

    /// The daemon's `assess`: `None` when ungated, else the id of the live grant or approved `once` binding covering it.
    fn assess(&self, dispatch: &ModelDispatch) -> R<Option<String>> {
        let mission_id = exact_field("requester.mission_id", dispatch.mission_id)?;
        let role = exact_field("role", dispatch.role)?;
        let model = exact_field("model", dispatch.model)?;
        let account = exact_field("account_id", dispatch.account_id)?;
        let route_spec = exact_field("route_spec", dispatch.route_spec)?;
        let reasoning_effort = match dispatch.reasoning_effort {
            "" | NO_REASONING_EFFORT => NO_REASONING_EFFORT,
            effort => exact_field("reasoning_effort", effort)?,
        };
        if self.sources.get(account).is_some_and(|s| !s.enabled) {
            return Err(ClientError::Conflict("account is not eligible".into()));
        }
        let policy = self.policy(role, model);
        if !policy.gates() {
            return Ok(None);
        }
        let generation = self
            .account_generation(account)
            .ok_or_else(|| ClientError::NotFound(format!("account {account} is not registered")))?;
        let tuple = Tuple {
            role: role.to_owned(),
            route_spec: route_spec.to_owned(),
            selected_model: model.to_owned(),
            reasoning_effort: reasoning_effort.to_owned(),
            account_id: account.to_owned(),
            account_generation: generation,
            policy_revision: policy.policy_revision,
        };
        let grant = self.approval_grants.iter().find(|(_, grant)| {
            grant.tuple == tuple
                && match grant.scope {
                    ApprovalScope::Mission => grant.mission_id.as_deref() == Some(mission_id),
                    ApprovalScope::Role => grant.mission_id.is_none(),
                    ApprovalScope::Once => false,
                }
        });
        let once = || {
            self.approvals.iter().find(|(_, approval)| {
                approval.state == BindingState::Approved
                    && approval.scope == ApprovalScope::Once
                    && approval.mission_id == mission_id
                    && approval.agent_id == dispatch.agent_id
                    && approval.tuple == tuple
            })
        };
        match grant.map(|(id, _)| id).or_else(|| once().map(|(id, _)| id)) {
            Some(id) => Ok(Some(id.clone())),
            None => Err(ClientError::Conflict(STALE_APPROVAL.into())),
        }
    }

    /// The daemon's `recheck_before_dispatch`: the handed approval must still be the one `assess` picks; a `once` is consumed.
    fn recheck(&mut self, dispatch: &ModelDispatch, handed: Option<&str>) -> R<()> {
        let current = self.assess(dispatch)?;
        if current.as_deref() != handed {
            return Err(ClientError::Conflict(STALE_APPROVAL.into()));
        }
        if let Some(approval) = current.and_then(|id| self.approvals.get_mut(&id))
            && approval.scope == ApprovalScope::Once
        {
            approval.state = BindingState::Used;
        }
        Ok(())
    }

    fn active_alias(&self, source: &v1::AccountSource, account_id: &str) -> Option<String> {
        self.sources
            .values()
            .filter(|other| {
                other.enabled
                    && other.harness_key == source.harness_key
                    && other.upstream_identity == source.upstream_identity
            })
            .map(|other| source_id(other).to_owned())
            .find(|id| id != account_id)
    }
}

/// The daemon's `exact_id`: non-empty and never padded; refusals are `InvalidArgument` receipts.
fn exact(value: &str) -> Result<&str, Rejection> {
    if value.is_empty() || value.trim() != value {
        Err(issue(v1::IssueCode::InvalidArgument))
    } else {
        Ok(value)
    }
}

fn check_update_revision(expected: u64, current: u64) -> Result<(), Rejection> {
    if expected != 0 && expected != current {
        Err(revision_conflict(current))
    } else {
        Ok(())
    }
}

/// The daemon's `validate_safe_version`: a safe path component and a strict SemVer.
fn valid_update_version(version: &str) -> bool {
    if version.contains('/')
        || version.contains('\\')
        || version.contains('\0')
        || version.starts_with('.')
    {
        return false;
    }
    if version.is_empty() || version.len() > 128 || version.contains("..") {
        return false;
    }
    let (without_build, build) = match version.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (version, None),
    };
    if let Some(build) = build
        && (build.is_empty()
            || build.split('.').any(|seg| {
                seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }))
    {
        return false;
    }
    let (core, pre) = match without_build.split_once('-') {
        Some((left, right)) => (left, Some(right)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let valid_core = |seg: &str| {
        !seg.is_empty()
            && seg.bytes().all(|b| b.is_ascii_digit())
            && (seg.len() == 1 || !seg.starts_with('0'))
            && seg.parse::<u64>().is_ok()
    };
    if !valid_core(major) || !valid_core(minor) || !valid_core(patch) {
        return false;
    }
    if let Some(pre) = pre {
        if pre.is_empty() {
            return false;
        }
        for seg in pre.split('.') {
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return false;
            }
            if seg.bytes().all(|b| b.is_ascii_digit()) && seg.len() > 1 && seg.starts_with('0') {
                return false;
            }
        }
    }
    true
}

/// The daemon's `validate_update_url` under the default production (no loopback HTTP) policy.
fn valid_update_url(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || raw.contains('#')
    {
        return false;
    }
    let Ok(uri) = raw.parse::<tonic::transport::Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return false;
    }
    if uri.scheme_str() != Some("https") {
        return false;
    }
    let path = uri.path();
    if path.is_empty() || path == "/" || path.ends_with('/') {
        return false;
    }
    !path.split('/').any(|seg| seg == "..")
}

fn exact_field<'s>(field: &str, value: &'s str) -> R<&'s str> {
    exact(value)
        .map_err(|_| ClientError::InvalidArgument(format!("governance field {field} is invalid")))
}

fn serves(w: &World, target: Option<&v1::Target>) -> R<()> {
    match target {
        Some(target) if !target.environment_id.is_empty() && target.environment_id != w.env_id => {
            Err(ClientError::NotFound(
                "environment is not served by this host".into(),
            ))
        }
        _ => Ok(()),
    }
}

fn present<'a, T>(value: &'a Option<T>, field: &'static str) -> Result<&'a T, ConversionError> {
    value.as_ref().ok_or(ConversionError::Missing { field })
}

/// FNV-1a 64 over separated parts, the daemon's `clock::fnv64` page-token scope hash.
fn fnv64(parts: &[&[u8]]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in *part {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

fn page_size(window: Option<&v1::Window>) -> usize {
    window
        .and_then(|w| w.page.as_ref())
        .map(|page| page.page_size as usize)
        .filter(|size| *size > 0)
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .min(MAX_PAGE_SIZE)
}

fn source_id(source: &v1::AccountSource) -> &str {
    source.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

/// Account source refs carry no environment, like the daemon's `source_ref`.
fn source_ref(source: &v1::AccountSource) -> v1::Ref {
    v1::Ref {
        kind: SOURCE_REF_KIND.into(),
        id: source_id(source).to_owned(),
        revision: source.generation,
        ..Default::default()
    }
}

fn source_page_key(source: &v1::AccountSource) -> String {
    format!(
        "{}\0{}\0{}",
        source.harness_key,
        source.priority,
        source_id(source)
    )
}

fn decode_source_page_key(hex: &str) -> Option<(String, u32, String)> {
    let key = String::from_utf8(hex_decode(hex)?).ok()?;
    let mut parts = key.splitn(3, '\0');
    let (provider, priority, account_id) = (parts.next()?, parts.next()?, parts.next()?);
    if provider.is_empty() || account_id.is_empty() {
        return None;
    }
    Some((
        provider.to_owned(),
        priority.parse().ok()?,
        account_id.to_owned(),
    ))
}

/// The daemon's `accounts::Binding`: what an account reaches; kind and refresh owner follow from the variant.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Binding {
    Local {
        home_path: String,
    },
    Cliproxy {
        base_url: String,
        secret_ref: String,
    },
    Custom {
        base_url: String,
        secret_ref: Option<String>,
    },
}

impl Binding {
    /// The daemon's `new_account_from_wire`: only the kind's own fields survive, and each required one is present.
    fn from_wire(source: &v1::AccountSource) -> Result<Self, Rejection> {
        let missing = || issue(v1::IssueCode::InvalidArgument);
        let kind = source
            .kind
            .and_then(|kind| v1::AccountSourceKind::try_from(kind).ok())
            .ok_or_else(missing)?;
        Ok(match kind {
            v1::AccountSourceKind::Local => Self::Local {
                home_path: source.home_path.clone().ok_or_else(missing)?,
            },
            v1::AccountSourceKind::Cliproxy => Self::Cliproxy {
                base_url: source.base_url.clone().ok_or_else(missing)?,
                secret_ref: source.secret_ref.clone().ok_or_else(missing)?,
            },
            v1::AccountSourceKind::Custom => Self::Custom {
                base_url: source.base_url.clone().ok_or_else(missing)?,
                secret_ref: source.secret_ref.clone(),
            },
        })
    }

    /// The daemon's `checked_binding`: a Local home is the account's own, and a secret ref is the one the store issued it.
    fn checked(source: &v1::AccountSource, account_id: &str) -> Result<Self, Rejection> {
        let provider = source.harness_key.as_str();
        if !single_component(account_id) || !single_component(provider) {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        let binding = Self::from_wire(source)?;
        if let Self::Local { home_path } = &binding
            && !is_account_home(home_path, provider, account_id)
        {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        if let Some(secret_ref) = binding.secret_ref()
            && !["keychain", "vault"]
                .iter()
                .any(|scheme| secret_ref == account_secret_ref(scheme, provider, account_id))
        {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        Ok(binding)
    }

    fn kind(&self) -> v1::AccountSourceKind {
        match self {
            Self::Local { .. } => v1::AccountSourceKind::Local,
            Self::Cliproxy { .. } => v1::AccountSourceKind::Cliproxy,
            Self::Custom { .. } => v1::AccountSourceKind::Custom,
        }
    }

    fn refresh_owner(&self) -> v1::AccountRefreshOwner {
        match self {
            Self::Local { .. } => v1::AccountRefreshOwner::LocalHarness,
            Self::Cliproxy { .. } => v1::AccountRefreshOwner::Cliproxy,
            Self::Custom { .. } => v1::AccountRefreshOwner::None,
        }
    }

    fn home_path(&self) -> Option<&str> {
        match self {
            Self::Local { home_path } => Some(home_path),
            _ => None,
        }
    }

    fn base_url(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Cliproxy { base_url, .. } | Self::Custom { base_url, .. } => Some(base_url),
        }
    }

    fn secret_ref(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Cliproxy { secret_ref, .. } => Some(secret_ref),
            Self::Custom { secret_ref, .. } => secret_ref.as_deref(),
        }
    }
}

/// The daemon's `single_component`: one normal path component, so it can name a directory.
fn single_component(value: &str) -> bool {
    let mut components = std::path::Path::new(value).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(part)), None) if part == value
    )
}

/// The daemon's `account_secret_ref`: the one name the secret store files an account's API key under.
fn account_secret_ref(scheme: &str, provider: &str, account_id: &str) -> String {
    format!("{scheme}:akort/account/{provider}/{account_id}/api-key")
}

/// The daemon's F180 containment, lexically: the home is `<state>/accounts/<provider>/<account_id>`, with no `..`.
fn is_account_home(home: &str, provider: &str, account_id: &str) -> bool {
    use std::path::Component;
    let path = std::path::Path::new(home);
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let tail: Vec<Component> = path.components().rev().take(3).collect();
    tail == [
        Component::Normal(account_id.as_ref()),
        Component::Normal(provider.as_ref()),
        Component::Normal("accounts".as_ref()),
    ]
}

/// The stored wire row, as the daemon's `to_wire` renders it from the checked binding.
fn stored_source(
    source: &v1::AccountSource,
    binding: &Binding,
    id: &str,
    generation: u64,
) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: SOURCE_REF_KIND.into(),
            id: id.to_owned(),
            revision: generation,
            ..Default::default()
        }),
        kind: Some(binding.kind() as i32),
        harness_key: source.harness_key.clone(),
        label: source.label.clone(),
        priority: source.priority,
        enabled: source.enabled,
        base_url: binding.base_url().map(str::to_owned),
        secret_ref: binding.secret_ref().map(str::to_owned),
        upstream_identity: source.upstream_identity.clone(),
        refresh_owner: Some(binding.refresh_owner() as i32),
        home_path: binding.home_path().map(str::to_owned),
        generation,
    }
}

fn alias_conflict(active_account_id: String) -> Rejection {
    let mut rejection = issue(v1::IssueCode::GateBlocked);
    rejection.blockers = Some(v1::Ref {
        kind: SOURCE_REF_KIND.into(),
        id: active_account_id,
        ..Default::default()
    });
    rejection.blocker_count = Some(1);
    rejection
}

fn is_stopped(rec: &super::world::AgentRec) -> bool {
    rec.explicit_stop
        || matches!(
            rec.agent
                .state
                .and_then(|s| v1::AgentState::try_from(s).ok()),
            Some(v1::AgentState::Stopped | v1::AgentState::Done | v1::AgentState::Failed)
        )
}

/// F224's precondition half: the model-approval card to resolve; refused when resolved or echoing another tuple.
fn owner_request_to_resolve(
    w: &World,
    request_id: &str,
    approved: Option<&Tuple>,
) -> Result<Option<String>, Rejection> {
    let Some(request) = w.requests.get(request_id) else {
        return Ok(None);
    };
    let current = || revision_conflict(super::world::ref_rev(&request.r#ref));
    if request.resolution.is_some() {
        return Err(current());
    }
    let Some(v1::owner_request::Body::ModelApproval(body)) = request.body.as_ref() else {
        return Ok(None);
    };
    if let Some(expected) = approved {
        let binding = body.binding.as_ref().ok_or_else(current)?;
        if Tuple::from_binding(binding)? != *expected {
            return Err(current());
        }
    }
    Ok(Some(request_id.to_owned()))
}

/// F224's write half: resolves the card and wakes its parked source agent once no blocker remains.
fn resolve_owner_request(
    w: &mut World,
    request_id: &str,
    decision: v1::ApprovalDecision,
    device_id: &str,
) {
    let now = w.now;
    let Some(request) = w.requests.get_mut(request_id) else {
        return;
    };
    request.resolution = Some(v1::RequestResolution {
        actor_id: OWNER_PRINCIPAL.to_owned(),
        device_id: device_id.to_owned(),
        resolved_at: ts(now),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::Approval(decision as i32)),
        }),
    });
    bump(&mut request.r#ref);
    let request = request.clone();
    let source = request.source_id.clone();
    w.emit(Change::OwnerRequest(request));
    let still_blocked = w
        .requests
        .values()
        .any(|other| other.source_id == source && other.blocking && other.resolution.is_none());
    let parked = w.agents.get(&source).is_some_and(|rec| {
        !is_stopped(rec)
            && matches!(
                rec.agent
                    .state
                    .and_then(|s| v1::AgentState::try_from(s).ok()),
                Some(v1::AgentState::NeedsYou | v1::AgentState::Waiting)
            )
    });
    if !still_blocked && parked {
        w.update_agent(&source, |rec| {
            rec.agent.state = Some(v1::AgentState::Running as i32)
        });
    }
    if let Some(mission_id) = w.agent_mission(&source) {
        w.refresh_mission(&mission_id);
    }
}

impl Shared {
    pub(crate) fn list_thread_read_grants(
        &self,
        request: v1::ListThreadReadGrantsRequest,
    ) -> R<v1::ListThreadReadGrantsResponse> {
        let w = self.world.lock();
        let window = request.window.as_ref();
        let target = window.and_then(|w| w.target.as_ref());
        serves(&w, target)?;
        fn non_empty(value: Option<&String>) -> Option<&str> {
            value.map(String::as_str).filter(|v| !v.is_empty())
        }
        let target_thread = match (
            non_empty(target.and_then(|t| t.thread_id.as_ref())),
            non_empty(target.and_then(|t| t.entity_id.as_ref())),
        ) {
            (Some(thread), Some(entity)) if thread != entity => {
                return Err(ClientError::InvalidArgument(
                    "window.target.thread_id and window.target.entity_id disagree".into(),
                ));
            }
            (Some(thread), _) | (None, Some(thread)) => Some(thread),
            (None, None) => None,
        };
        if let Some(at) = window.and_then(|w| w.at.as_ref())
            && !at.stream_epoch.is_empty()
            && (at.stream_epoch != w.epoch || at.cursor > w.head)
        {
            return Err(ClientError::InvalidPageCut("SNAPSHOT_EXPIRED".into()));
        }
        let backward = match window
            .and_then(|w| w.direction)
            .map(v1::Direction::try_from)
            .transpose()
            .map_err(|_| ClientError::InvalidArgument("window.direction is unknown".into()))?
        {
            None | Some(v1::Direction::Forward) => false,
            Some(v1::Direction::Backward) => true,
            Some(v1::Direction::Around) => {
                return Err(ClientError::IncompatibleProtocol(
                    "DIRECTION_AROUND windows are not served yet; page forward from the anchor"
                        .into(),
                ));
            }
        };
        let target_mission = non_empty(target.and_then(|t| t.mission_id.as_ref()));
        let filter = window.map(|w| w.filter.as_str()).unwrap_or_default();
        let anchor = window
            .and_then(|w| w.anchor_id.as_deref())
            .unwrap_or_default();
        let scope = format!(
            "thread_read_grants:owner:{}:{}",
            target_thread.unwrap_or(""),
            target_mission.unwrap_or(""),
        );
        let scope_hash = format!(
            "{:016x}",
            fnv64(&[
                w.env_id.as_bytes(),
                scope.as_bytes(),
                filter.as_bytes(),
                anchor.as_bytes(),
                &[u8::from(backward)],
            ])
        );
        let size = page_size(window);
        let token = window
            .and_then(|w| w.page.as_ref())
            .map_or("", |page| page.page_token.as_str());
        let after = if token.is_empty() {
            None
        } else {
            let malformed = || ClientError::InvalidArgument("malformed page_token".into());
            let mut parts = token.splitn(3, '.');
            let (Some(hash), Some(watermark), Some(last)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(malformed());
            };
            if hash != scope_hash {
                return Err(ClientError::InvalidArgument(
                    "page_token belongs to another query".into(),
                ));
            }
            let watermark: u64 = watermark.parse().map_err(|_| malformed())?;
            if watermark > w.head {
                return Err(ClientError::InvalidArgument(
                    "page_token is from the future".into(),
                ));
            }
            Some(
                hex_decode(last)
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .ok_or_else(malformed)?,
            )
        };
        let bound = after.as_deref().or((!anchor.is_empty()).then_some(anchor));
        let in_window = |id: &str| match (backward, after.is_some(), bound) {
            (_, _, None) => true,
            (false, true, Some(b)) => id > b,
            (false, false, Some(b)) => id >= b,
            (true, true, Some(b)) => id < b,
            (true, false, Some(b)) => id <= b,
        };
        let mut matching: Vec<&v1::ThreadReadGrant> = w
            .governance
            .read_grants
            .iter()
            .filter(|(id, grant)| {
                target_thread.is_none_or(|thread| grant.thread_id == thread)
                    && target_mission.is_none_or(|mission| grant.mission_id == mission)
                    && (filter.is_empty() || id.contains(filter))
                    && in_window(id)
            })
            .map(|(_, grant)| grant)
            .collect();
        if backward {
            matching.reverse();
        }
        let (mut rows, mut bytes, mut has_more) = (Vec::new(), 0usize, false);
        for grant in matching {
            if rows.len() == size {
                has_more = true;
                break;
            }
            let len = prost::Message::encoded_len(grant);
            if len > MAX_PAGE_BYTES && rows.is_empty() {
                return Err(ClientError::InvalidArgument(format!(
                    "row exceeds page byte budget ({len} > {MAX_PAGE_BYTES} bytes)"
                )));
            }
            if bytes + len > MAX_PAGE_BYTES {
                has_more = true;
                break;
            }
            bytes += len;
            rows.push(grant.clone());
        }
        let next_page_token = match (has_more, rows.last()) {
            (true, Some(last)) => format!(
                "{scope_hash}.{}.{}",
                w.head,
                hex_encode(super::world::ref_id(&last.r#ref).as_bytes())
            ),
            _ => String::new(),
        };
        let total_count_hint =
            (!has_more && after.is_none() && anchor.is_empty()).then_some(rows.len() as u64);
        Ok(v1::ListThreadReadGrantsResponse {
            page: Some(v1::PageInfo {
                next_page_token,
                has_more,
                total_count_hint,
            }),
            at: Some(w.cursor(w.head)),
            rows,
        })
    }

    pub(crate) fn create_thread_read_grant(
        &self,
        request: v1::CreateThreadReadGrantRequest,
    ) -> R<v1::Receipt> {
        akort_proto::validate_create_thread_read_grant(&request)?;
        self.command(
            "create_thread_read_grant",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                let kind = match request
                    .grantee_kind
                    .map(v1::ThreadReadGranteeKind::try_from)
                {
                    Some(Ok(
                        kind @ (v1::ThreadReadGranteeKind::Agent
                        | v1::ThreadReadGranteeKind::Principal),
                    )) => kind,
                    _ => return Err(issue(v1::IssueCode::InvalidArgument)),
                };
                if request.grantee_id.is_empty() {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                if kind == v1::ThreadReadGranteeKind::Agent
                    && !w.agents.contains_key(&request.grantee_id)
                {
                    return Err(issue(v1::IssueCode::NotFound));
                }
                let mission_id = w
                    .agents
                    .values()
                    .find(|rec| rec.agent.thread_id == request.thread_id)
                    .map(|rec| rec.mission_id.clone())
                    .filter(|mission| !mission.is_empty())
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                let grant_id = format!(
                    "trg-{}",
                    staging::digest(format!("{OWNER_PRINCIPAL}\0{}", ctx.request_id).as_bytes())
                );
                let same = |grant: &v1::ThreadReadGrant| {
                    grant.grantee_kind == Some(kind as i32)
                        && grant.grantee_id == request.grantee_id
                        && grant.thread_id == request.thread_id
                };
                let accepted = |w: &World, id: &str, revoked: bool| {
                    Committed::completed(w.r(GRANT_REF_KIND, id, if revoked { 2 } else { 1 }))
                };
                if let Some(existing) = w.governance.read_grants.get(&grant_id) {
                    return match same(existing) {
                        true => Ok(accepted(w, &grant_id, existing.revoked_at.is_some())),
                        false => Err(issue(v1::IssueCode::IdempotencyConflict)),
                    };
                }
                if let Some(active) = w
                    .governance
                    .read_grants
                    .values()
                    .find(|grant| same(grant) && grant.revoked_at.is_none())
                {
                    let id = super::world::ref_id(&active.r#ref).to_owned();
                    return Ok(accepted(w, &id, false));
                }
                let grant = v1::ThreadReadGrant {
                    r#ref: Some(w.r(GRANT_REF_KIND, &grant_id, 1)),
                    thread_id: request.thread_id.clone(),
                    grantee_id: request.grantee_id.clone(),
                    granted_by: OWNER_PRINCIPAL.to_owned(),
                    created_at: ts(w.now),
                    revoked_at: None,
                    grantee_kind: Some(kind as i32),
                    mission_id,
                    revoked_by: None,
                };
                w.governance.read_grants.insert(grant_id.clone(), grant);
                Ok(accepted(w, &grant_id, false))
            },
        )
    }

    pub(crate) fn revoke_thread_read_grant(
        &self,
        request: v1::RevokeThreadReadGrantRequest,
    ) -> R<v1::Receipt> {
        self.command(
            "revoke_thread_read_grant",
            &request,
            request.meta.as_ref(),
            |w, _| {
                let now = w.now;
                let grant = w
                    .governance
                    .read_grants
                    .get_mut(&request.grant_id)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                if grant.revoked_at.is_none() {
                    grant.revoked_at = ts(now);
                    grant.revoked_by = Some(OWNER_PRINCIPAL.to_owned());
                    if let Some(r) = grant.r#ref.as_mut() {
                        r.revision = 2;
                    }
                }
                Ok(Committed::completed(w.r(
                    GRANT_REF_KIND,
                    &request.grant_id,
                    2,
                )))
            },
        )
    }

    pub(crate) fn get_model_approval_policy(
        &self,
        request: v1::GetModelApprovalPolicyRequest,
    ) -> R<v1::ModelApprovalPolicy> {
        let w = self.world.lock();
        serves(&w, request.target.as_ref())?;
        let role = exact_field("role", &request.role_key)?;
        let model = exact_field("model", &request.model_key)?;
        let policy = w.governance.policy(role, model);
        Ok(v1::ModelApprovalPolicy {
            role_key: request.role_key.clone(),
            model_key: request.model_key.clone(),
            require_owner_approval: policy.require_owner_approval,
            min_remaining_quota_pct: policy.min_remaining_quota_pct,
            policy_revision: policy.policy_revision,
        })
    }

    pub(crate) fn set_model_approval_policy(
        &self,
        request: v1::SetModelApprovalPolicyRequest,
    ) -> R<v1::Receipt> {
        present(&request.policy, "policy").and_then(akort_proto::validate_model_approval_policy)?;
        self.command(
            "set_model_approval_policy",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                let policy = request
                    .policy
                    .as_ref()
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                let role = exact(&policy.role_key)?;
                let model = exact(&policy.model_key)?;
                let current = w.governance.policy(role, model).policy_revision;
                if ctx.expected_revision != 0 && ctx.expected_revision != current {
                    return Err(revision_conflict(current));
                }
                if policy.min_remaining_quota_pct.is_some_and(|pct| pct > 100) {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let revision = w.governance.put_policy(
                    role,
                    model,
                    policy.require_owner_approval,
                    policy.min_remaining_quota_pct,
                );
                Ok(Committed::completed(w.r(
                    POLICY_REF_KIND,
                    &format!("{role}/{model}"),
                    revision,
                )))
            },
        )
    }

    pub(crate) fn approve_model(&self, request: v1::ApproveModelRequest) -> R<v1::Receipt> {
        akort_proto::validate_approve_model(&request)?;
        self.command(
            "approve_model",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                let request_id = exact(&request.request_id)?;
                let binding = request
                    .binding
                    .as_ref()
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                let tuple = Tuple::from_binding(binding)?;
                let stale = || issue(v1::IssueCode::RevisionConflict);
                if !w.governance.tuple_is_live(&tuple) {
                    return Err(stale());
                }
                let pending = w
                    .governance
                    .approvals
                    .get(request_id)
                    .is_some_and(|approval| {
                        approval.state == BindingState::Pending && approval.tuple == tuple
                    });
                if !pending {
                    return Err(stale());
                }
                let card = owner_request_to_resolve(w, request_id, Some(&tuple))?;
                if let Some(approval) = w.governance.approvals.get_mut(request_id) {
                    approval.state = BindingState::Approved;
                }
                if let Some(card) = card {
                    resolve_owner_request(
                        w,
                        &card,
                        v1::ApprovalDecision::AllowOnce,
                        &ctx.device_id,
                    );
                }
                Ok(Committed::completed(w.r(APPROVAL_REF_KIND, request_id, 1)))
            },
        )
    }

    pub(crate) fn deny_model(&self, request: v1::DenyModelRequest) -> R<v1::Receipt> {
        self.command("deny_model", &request, request.meta.as_ref(), |w, ctx| {
            let request_id = exact(&request.request_id)?;
            match w.governance.approvals.get(request_id).map(|a| a.state) {
                Some(BindingState::Pending) => {}
                Some(_) => return Err(issue(v1::IssueCode::RevisionConflict)),
                None => return Err(issue(v1::IssueCode::NotFound)),
            }
            let card = owner_request_to_resolve(w, request_id, None)?;
            if let Some(approval) = w.governance.approvals.get_mut(request_id) {
                approval.state = BindingState::Denied;
            }
            if let Some(card) = card {
                resolve_owner_request(w, &card, v1::ApprovalDecision::Deny, &ctx.device_id);
            }
            Ok(Committed::completed(w.r(APPROVAL_REF_KIND, request_id, 1)))
        })
    }

    pub(crate) fn list_account_sources(
        &self,
        request: v1::ListAccountSourcesRequest,
    ) -> R<v1::ListAccountSourcesResponse> {
        let w = self.world.lock();
        let window = request.window.as_ref();
        serves(&w, window.and_then(|w| w.target.as_ref()))?;
        let filter = window.map(|w| w.filter.trim()).unwrap_or_default();
        let provider = filter.strip_prefix("harness_key=").unwrap_or(filter);
        let size = page_size(window);
        let scope = format!(
            "{:016x}",
            fnv64(&[b"account_sources".as_slice(), provider.as_bytes()])
        );
        let token = window
            .and_then(|w| w.page.as_ref())
            .map_or("", |page| page.page_token.as_str());
        let first_page = token.is_empty();
        let after = match token {
            "" => None,
            token => Some(
                token
                    .split_once('.')
                    .filter(|(hash, _)| *hash == scope)
                    .and_then(|(_, key)| decode_source_page_key(key))
                    .ok_or_else(|| {
                        ClientError::InvalidArgument("malformed account source page_token".into())
                    })?,
            ),
        };
        let mut rows: Vec<&v1::AccountSource> = w
            .governance
            .sources
            .values()
            .filter(|source| provider.is_empty() || source.harness_key == provider)
            .collect();
        let total = rows.len() as u64;
        let order =
            |s: &v1::AccountSource| (s.harness_key.clone(), s.priority, source_id(s).to_owned());
        rows.sort_by_key(|s| order(s));
        let rows: Vec<&v1::AccountSource> = rows
            .into_iter()
            .filter(|s| after.as_ref().is_none_or(|after| order(s) > *after))
            .take(size + 1)
            .collect();
        let (mut out, mut bytes) = (Vec::new(), 0usize);
        for row in rows.iter().take(size) {
            let len = prost::Message::encoded_len(*row);
            if out.is_empty() && len > MAX_PAGE_BYTES {
                return Err(ClientError::InvalidArgument(
                    "account source row exceeds page byte limit".into(),
                ));
            }
            if bytes + len > MAX_PAGE_BYTES {
                break;
            }
            bytes += len;
            out.push((*row).clone());
        }
        let has_more = rows.len() > out.len();
        let next_page_token = match out.last() {
            Some(last) if has_more => {
                format!("{scope}.{}", hex_encode(source_page_key(last).as_bytes()))
            }
            _ => String::new(),
        };
        Ok(v1::ListAccountSourcesResponse {
            page: Some(v1::PageInfo {
                next_page_token,
                has_more,
                total_count_hint: Some(total),
            }),
            rows: out,
            at: None,
            accounts_root: Some(ACCOUNTS_ROOT.to_owned()),
            providers: first_page.then(providers::descriptors).unwrap_or_default(),
            local_logins: (first_page && request.scan_local_logins).then(providers::login_scan),
        })
    }

    pub(crate) fn add_account_source(
        &self,
        request: v1::AddAccountSourceRequest,
    ) -> R<v1::Receipt> {
        let source = present(&request.source, "source")?;
        let is_local = source.kind == Some(v1::AccountSourceKind::Local as i32);
        let needs_shadow_home = is_local && source.home_path.as_deref().is_none_or(str::is_empty);
        if needs_shadow_home {
            crate::command::validate_single_path_component("harness_key", &source.harness_key)?;
            let id = source_id(source);
            if !id.is_empty() {
                crate::command::validate_single_path_component("account_id", id)?;
            }
            let mut probe = source.clone();
            let probe_id = match id {
                "" => "pending",
                id => id,
            };
            probe.home_path = Some(account_home_path(
                ACCOUNTS_ROOT,
                &source.harness_key,
                probe_id,
            ));
            akort_proto::validate_account_source(&probe)?;
        } else {
            akort_proto::validate_account_source(source)?;
        }
        if let Some(raw) = request.import_source_path.as_deref() {
            crate::command::validate_import_source_path(is_local, raw)?;
        }
        self.command(
            "add_account_source",
            &request,
            request.meta.as_ref(),
            |w, _| {
                let source = request
                    .source
                    .as_ref()
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                if request.import_source_path.is_some() {
                    providers::require_auth_import(&source.harness_key)?;
                }
                let id = match source_id(source) {
                    "" => uuid::Uuid::now_v7().to_string(),
                    id => id.to_owned(),
                };
                if w.governance.sources.contains_key(&id) {
                    return Err(issue(v1::IssueCode::RevisionConflict));
                }
                if source.enabled
                    && let Some(active) = w.governance.active_alias(source, &id)
                {
                    return Err(alias_conflict(active));
                }
                let effective = if needs_shadow_home {
                    let mut derived = source.clone();
                    derived.home_path =
                        Some(account_home_path(ACCOUNTS_ROOT, &source.harness_key, &id));
                    derived
                } else {
                    source.clone()
                };
                let binding = Binding::checked(&effective, &id)?;
                let row = stored_source(&effective, &binding, &id, 1);
                let result = source_ref(&row);
                w.governance.sources.insert(id, row);
                Ok(Committed::completed(result))
            },
        )
    }

    pub(crate) fn update_account_source(
        &self,
        request: v1::UpdateAccountSourceRequest,
    ) -> R<v1::Receipt> {
        present(&request.source, "source").and_then(akort_proto::validate_account_source)?;
        self.command(
            "update_account_source",
            &request,
            request.meta.as_ref(),
            |w, _| {
                let wanted = request
                    .source
                    .as_ref()
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                let id = match source_id(wanted) {
                    "" => return Err(issue(v1::IssueCode::InvalidArgument)),
                    id => id.to_owned(),
                };
                let current = w
                    .governance
                    .sources
                    .get(&id)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                if wanted.generation != current.generation {
                    return Err(issue(v1::IssueCode::RevisionConflict));
                }
                if wanted.harness_key != current.harness_key
                    || wanted.upstream_identity != current.upstream_identity
                {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let was = Binding::from_wire(current)?;
                let binding = Binding::checked(wanted, &id)?;
                if binding.kind() != was.kind() {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                if let (
                    Binding::Cliproxy { base_url: from, .. },
                    Binding::Cliproxy { base_url, .. },
                ) = (&was, &binding)
                    && from != base_url
                {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                if wanted.enabled
                    && !current.enabled
                    && let Some(active) = w.governance.active_alias(current, &id)
                {
                    return Err(alias_conflict(active));
                }
                let changed = binding != was || wanted.label != current.label;
                let generation = current.generation + u64::from(changed);
                let row = stored_source(wanted, &binding, &id, generation);
                let result = source_ref(&row);
                w.governance.sources.insert(id, row);
                Ok(Committed::completed(result))
            },
        )
    }

    /// Removing a source disables it; the row stays for history (`account_sources_never_deleted`).
    pub(crate) fn remove_account_source(
        &self,
        request: v1::RemoveAccountSourceRequest,
    ) -> R<v1::Receipt> {
        self.command(
            "remove_account_source",
            &request,
            request.meta.as_ref(),
            |w, _| {
                if request.source_id.is_empty() {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let row = w
                    .governance
                    .sources
                    .get_mut(&request.source_id)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                row.enabled = false;
                Ok(Committed::completed(source_ref(row)))
            },
        )
    }

    pub(crate) fn reorder_account_sources(
        &self,
        request: v1::ReorderAccountSourcesRequest,
    ) -> R<v1::Receipt> {
        self.command(
            "reorder_account_sources",
            &request,
            request.meta.as_ref(),
            |w, _| {
                if !akort_proto::ACCOUNT_PROVIDERS.contains(&request.harness_key.as_str()) {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let mut named = BTreeSet::new();
                if !request
                    .source_ids
                    .iter()
                    .all(|id| named.insert(id.as_str()))
                {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let existing: BTreeSet<&str> = w
                    .governance
                    .sources
                    .values()
                    .filter(|source| source.harness_key == request.harness_key)
                    .map(source_id)
                    .collect();
                if existing != named {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                for (priority, id) in request.source_ids.iter().enumerate() {
                    if let Some(row) = w.governance.sources.get_mut(id) {
                        row.priority = priority as u32;
                    }
                }
                Ok(Committed::completed_without_result(1))
            },
        )
    }

    /// The daemon's `meta_identity` target check: every updater mutation must name this host's environment.
    fn require_update_env(&self, meta: Option<&v1::CommandMeta>) -> R<()> {
        let w = self.world.lock();
        let meta = meta.ok_or_else(|| ClientError::InvalidArgument("meta is required".into()))?;
        akort_proto::parse_request_id("meta.client_request_id", &meta.client_request_id)?;
        if meta.device_id.is_empty() {
            return Err(ClientError::InvalidArgument(
                "meta.device_id is required".into(),
            ));
        }
        let target = meta
            .target
            .as_ref()
            .ok_or_else(|| ClientError::InvalidArgument("meta.target is required".into()))?;
        if target.environment_id != w.env_id {
            return Err(ClientError::NotFound(format!(
                "environment {:?} is not served by this host",
                target.environment_id
            )));
        }
        Ok(())
    }

    pub(crate) fn get_update_status(
        &self,
        request: v1::GetUpdateStatusRequest,
    ) -> R<v1::UpdateStatus> {
        let w = self.world.lock();
        if let Some(target) = request.target.as_ref()
            && !target.environment_id.is_empty()
            && target.environment_id != w.env_id
        {
            return Err(ClientError::InvalidArgument(
                "target environment_id does not match daemon environment".into(),
            ));
        }
        let update = &w.governance.update;
        let last_error = update
            .last_error_overlay
            .as_ref()
            .filter(|(revision, _)| *revision == update.revision)
            .map(|(_, message)| message.clone());
        Ok(v1::UpdateStatus {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            current_source_sha: option_env!("AKORT_SOURCE_SHA").unwrap_or("").to_owned(),
            phase: Some(v1::UpdatePhase::Idle as i32),
            policy: Some(update.policy.clone()),
            available: None,
            staged: None,
            progress: None,
            last_error,
            last_checked_at: None,
            active_update_id: None,
            pending_target: None,
        })
    }

    pub(crate) fn check_for_update(&self, request: v1::CheckForUpdateRequest) -> R<v1::Receipt> {
        self.require_update_env(request.meta.as_ref())?;
        self.command(
            "check_for_update",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                check_update_revision(ctx.expected_revision, w.governance.update.revision)?;
                if RELEASE_SIGNING_PUBLIC_KEY_B64URL.trim().is_empty() {
                    let revision = w.governance.update.revision;
                    w.governance.update.last_error_overlay = Some((
                        revision,
                        format!("bundle quarantine rejected: {RELEASE_KEY_UNPROVISIONED}"),
                    ));
                }
                Err(issue(v1::IssueCode::GateBlocked))
            },
        )
    }

    pub(crate) fn stage_update(&self, request: v1::StageUpdateRequest) -> R<v1::Receipt> {
        self.require_update_env(request.meta.as_ref())?;
        self.command("stage_update", &request, request.meta.as_ref(), |w, ctx| {
            check_update_revision(ctx.expected_revision, w.governance.update.revision)?;
            if !valid_update_version(&request.version) {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            Err(issue(v1::IssueCode::NotFound))
        })
    }

    pub(crate) fn apply_update(&self, request: v1::ApplyUpdateRequest) -> R<v1::Receipt> {
        self.require_update_env(request.meta.as_ref())?;
        self.command("apply_update", &request, request.meta.as_ref(), |w, ctx| {
            check_update_revision(ctx.expected_revision, w.governance.update.revision)?;
            if !valid_update_version(&request.version) {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            if let Some(raw) = request.apply_target
                && v1::UpdateApplyTarget::try_from(raw).is_err()
            {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            if let Some(raw) = request.drain_mode
                && v1::UpdateDrainMode::try_from(raw).is_err()
            {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            if request
                .grace_secs
                .is_some_and(|grace| grace > MAX_DRAIN_GRACE_SECS)
            {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            Err(issue(v1::IssueCode::NotFound))
        })
    }

    pub(crate) fn cancel_update(&self, request: v1::CancelUpdateRequest) -> R<v1::Receipt> {
        self.require_update_env(request.meta.as_ref())?;
        self.command(
            "cancel_update",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                check_update_revision(ctx.expected_revision, w.governance.update.revision)?;
                if let Some(version) = request.version.as_deref()
                    && !valid_update_version(version)
                {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                if request.version.is_some() {
                    return Err(issue(v1::IssueCode::NotFound));
                }
                let revision = w.governance.update.revision + 1;
                w.governance.update.revision = revision;
                w.governance.update.last_error_overlay = None;
                Ok(Committed::completed(w.r(
                    UPDATE_REF_KIND,
                    "active",
                    revision,
                )))
            },
        )
    }

    pub(crate) fn set_update_policy(&self, request: v1::SetUpdatePolicyRequest) -> R<v1::Receipt> {
        self.require_update_env(request.meta.as_ref())?;
        self.command(
            "set_update_policy",
            &request,
            request.meta.as_ref(),
            |w, ctx| {
                check_update_revision(ctx.expected_revision, w.governance.update.revision)?;
                let policy = request
                    .policy
                    .as_ref()
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                let channel = match policy.channel {
                    None => v1::UpdateChannel::Stable as i32,
                    Some(raw) => v1::UpdateChannel::try_from(raw)
                        .map(|channel| channel as i32)
                        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?,
                };
                if policy.drain_grace_secs > MAX_DRAIN_GRACE_SECS {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                if let Some(url) = policy.manifest_url.as_deref()
                    && !valid_update_url(url)
                {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let revision = w.governance.update.revision + 1;
                w.governance.update.revision = revision;
                w.governance.update.policy = v1::UpdatePolicy {
                    auto_check: policy.auto_check,
                    auto_stage: policy.auto_stage,
                    channel: Some(channel),
                    drain_grace_secs: policy.drain_grace_secs,
                    manifest_url: policy.manifest_url.clone(),
                };
                w.governance.update.last_error_overlay = None;
                Ok(Committed::completed(w.r(
                    UPDATE_REF_KIND,
                    "policy",
                    revision,
                )))
            },
        )
    }
}

/// Records a pending `once` binding and its blocking owner card, parking the requesting agent.
#[allow(clippy::too_many_arguments)]
pub(crate) fn inject_seed_model_approval_pending(
    w: &mut World,
    request_id: String,
    agent_id: String,
    mission_id: String,
    role_key: String,
    model_key: String,
    account_id: String,
    account_generation: u64,
    policy_revision: u64,
) -> R<()> {
    for (field, value) in [
        ("request_id", &request_id),
        ("agent_id", &agent_id),
        ("mission_id", &mission_id),
        ("role_key", &role_key),
        ("model_key", &model_key),
        ("account_id", &account_id),
    ] {
        exact_field(field, value)?;
    }
    if account_generation == 0 || policy_revision == 0 {
        return Err(ClientError::InvalidArgument(
            "account_generation and policy_revision start at 1".into(),
        ));
    }
    if w.governance.approvals.contains_key(&request_id) || w.requests.contains_key(&request_id) {
        return Err(ClientError::Conflict(format!(
            "approval {request_id} exists"
        )));
    }
    if !w.governance.sources.contains_key(&account_id) {
        w.governance
            .seeded_generations
            .entry(account_id.clone())
            .or_insert(account_generation);
    }
    let key = (role_key.clone(), model_key.clone());
    if policy_revision > DEFAULT_POLICY_REVISION && !w.governance.policies.contains_key(&key) {
        w.governance.policies.insert(
            key,
            Policy {
                require_owner_approval: true,
                min_remaining_quota_pct: None,
                policy_revision,
            },
        );
    }
    let tuple = Tuple {
        role: role_key.clone(),
        route_spec: SEED_ROUTE_SPEC.to_owned(),
        selected_model: model_key,
        reasoning_effort: NO_REASONING_EFFORT.to_owned(),
        account_id,
        account_generation,
        policy_revision,
    };
    let request = v1::OwnerRequest {
        r#ref: Some(w.r("requests", &request_id, 1)),
        source_id: agent_id.clone(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        route_ref: Some(w.r("environments", &w.env_id, 1)),
        blocking: true,
        created_at: ts(w.now),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: role_key.clone(),
                primary_model: String::new(),
                binding: Some(tuple.binding()),
            },
        )),
        resolution: None,
        source_mission_id: Some(mission_id.clone()),
        source_mission_title: None,
        source_agent_title: None,
        source_agent_role: Some(role_key),
    };
    w.governance.approvals.insert(
        request_id.clone(),
        Approval {
            tuple,
            mission_id: mission_id.clone(),
            agent_id: agent_id.clone(),
            state: BindingState::Pending,
            scope: ApprovalScope::Once,
        },
    );
    w.requests.insert(request_id, request.clone());
    w.emit(Change::OwnerRequest(request));
    if w.agents.get(&agent_id).is_some_and(|rec| !is_stopped(rec)) {
        w.update_agent(&agent_id, |rec| {
            rec.agent.state = Some(v1::AgentState::NeedsYou as i32)
        });
    } else {
        w.refresh_mission(&mission_id);
    }
    Ok(())
}

/// The daemon's `decide_approval_with_scope` on a pending binding; `mission` and `role` also issue a reusable grant.
pub(crate) fn inject_approve_model_with_scope(
    w: &mut World,
    request_id: String,
    scope: String,
) -> R<()> {
    let scope = ApprovalScope::parse(&scope)
        .ok_or_else(|| ClientError::InvalidArgument(format!("unknown approval scope {scope}")))?;
    let approval = w
        .governance
        .approvals
        .get(&request_id)
        .ok_or_else(|| ClientError::NotFound(format!("approval {request_id}")))?;
    if approval.state != BindingState::Pending || !w.governance.tuple_is_live(&approval.tuple) {
        return Err(ClientError::Conflict(STALE_APPROVAL.into()));
    }
    let (tuple, mission_id) = (approval.tuple.clone(), approval.mission_id.clone());
    if scope != ApprovalScope::Once {
        let mission_id = (scope == ApprovalScope::Mission).then_some(mission_id);
        let exists = w.governance.approval_grants.values().any(|grant| {
            grant.scope == scope && grant.mission_id == mission_id && grant.tuple == tuple
        });
        if !exists {
            let grant_id = w.next_id("model-grant");
            w.governance.approval_grants.insert(
                grant_id,
                ApprovalGrant {
                    scope,
                    mission_id,
                    tuple,
                },
            );
        }
    }
    if let Some(approval) = w.governance.approvals.get_mut(&request_id) {
        approval.state = BindingState::Approved;
        approval.scope = scope;
    }
    Ok(())
}

/// A seeded spawn's assess-then-recheck: the requester is the agent its `once` card parked, on the seeded route and effort.
pub(crate) fn inject_check_model_dispatch(
    w: &mut World,
    mission_id: String,
    role_key: String,
    model_key: String,
    account_id: String,
) -> R<()> {
    let governance = &mut w.governance;
    let parked = governance
        .approvals
        .values()
        .find(|approval| {
            approval.state == BindingState::Approved
                && approval.scope == ApprovalScope::Once
                && approval.mission_id == mission_id
                && approval.tuple.role == role_key
                && approval.tuple.selected_model == model_key
                && approval.tuple.account_id == account_id
        })
        .map(|approval| approval.agent_id.clone())
        .unwrap_or_default();
    let dispatch = ModelDispatch {
        mission_id: &mission_id,
        agent_id: &parked,
        role: &role_key,
        model: &model_key,
        route_spec: SEED_ROUTE_SPEC,
        reasoning_effort: NO_REASONING_EFFORT,
        account_id: &account_id,
    };
    let handed = governance.assess(&dispatch)?;
    governance.recheck(&dispatch, handed.as_deref())
}

/// Moves an account to `generation`, staling every approval bound to an earlier one.
pub(crate) fn inject_set_account_generation(
    w: &mut World,
    account_id: String,
    generation: u64,
) -> R<()> {
    exact_field("account_id", &account_id)?;
    if generation == 0 {
        return Err(ClientError::InvalidArgument(
            "account generation starts at 1".into(),
        ));
    }
    match w.governance.sources.get_mut(&account_id) {
        Some(source) => {
            source.generation = generation;
            if let Some(r) = source.r#ref.as_mut() {
                r.revision = generation;
            }
        }
        None => {
            w.governance
                .seeded_generations
                .insert(account_id, generation);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlas::ENV_LOCAL;
    use crate::client::AkortClient;
    use crate::{ScenarioInput, ShadowBackend, ShadowControls};

    const ROLE: &str = "builder";
    const MODEL: &str = "gpt-6.3-astra";
    const ACCOUNT: &str = "acct-claude-1";

    fn meta(client: &ShadowBackend) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: client.caller_device_id().into(),
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.into(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn code(receipt: &v1::Receipt) -> Option<v1::IssueCode> {
        receipt
            .issue
            .as_ref()
            .and_then(|issue| issue.code)
            .and_then(|code| v1::IssueCode::try_from(code).ok())
    }

    fn completed(receipt: &v1::Receipt) -> bool {
        receipt.phase == Some(v1::ReceiptPhase::Completed as i32)
    }

    /// A live agent with a thread, from the atlas.
    fn live_agent(client: &ShadowBackend) -> (String, String, String) {
        let w = client.shared.world.lock();
        w.agents
            .iter()
            .find(|(_, rec)| {
                !rec.agent.thread_id.is_empty() && !is_stopped(rec) && !rec.mission_id.is_empty()
            })
            .map(|(id, rec)| {
                (
                    id.clone(),
                    rec.agent.thread_id.clone(),
                    rec.mission_id.clone(),
                )
            })
            .expect("atlas has a live agent")
    }

    async fn seed(
        controls: &ShadowControls,
        request_id: &str,
        agent: &str,
        mission: &str,
        generation: u64,
        revision: u64,
    ) {
        controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: request_id.into(),
                agent_id: agent.into(),
                mission_id: mission.into(),
                role_key: ROLE.into(),
                model_key: MODEL.into(),
                account_id: ACCOUNT.into(),
                account_generation: generation,
                policy_revision: revision,
            })
            .await
            .expect("seed");
    }

    async fn dispatch(controls: &ShadowControls, mission: &str) -> R<()> {
        controls
            .inject(ScenarioInput::CheckModelDispatch {
                mission_id: mission.into(),
                role_key: ROLE.into(),
                model_key: MODEL.into(),
                account_id: ACCOUNT.into(),
            })
            .await
    }

    fn binding(generation: u64, revision: u64) -> v1::ModelApprovalBinding {
        v1::ModelApprovalBinding {
            route_spec: SEED_ROUTE_SPEC.into(),
            selected_model: MODEL.into(),
            reasoning_effort: NO_REASONING_EFFORT.into(),
            account_id: ACCOUNT.into(),
            account_generation: generation,
            policy_revision: revision,
            role_key: ROLE.into(),
        }
    }

    #[tokio::test]
    async fn policies_default_to_the_scarce_tier_and_bump_past_the_reserved_revision() {
        let (client, _) = ShadowBackend::atlas();
        let get = |model: &str| v1::GetModelApprovalPolicyRequest {
            role_key: ROLE.into(),
            model_key: model.into(),
            ..Default::default()
        };
        let scarce = client.get_model_approval_policy(get(MODEL)).await.unwrap();
        assert!(scarce.require_owner_approval);
        assert_eq!(scarce.policy_revision, DEFAULT_POLICY_REVISION);
        assert!(
            !client
                .get_model_approval_policy(get("haiku"))
                .await
                .unwrap()
                .require_owner_approval
        );
        assert!(matches!(
            client
                .get_model_approval_policy(v1::GetModelApprovalPolicyRequest {
                    role_key: " builder".into(),
                    ..get(MODEL)
                })
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        let policy = |revision| v1::ModelApprovalPolicy {
            role_key: ROLE.into(),
            model_key: "haiku".into(),
            require_owner_approval: true,
            min_remaining_quota_pct: None,
            policy_revision: revision,
        };
        let refused = client
            .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
                meta: meta(&client),
                policy: Some(policy(0)),
            })
            .await;
        assert!(
            matches!(refused, Err(ClientError::InvalidArgument(_))),
            "wire validator runs first: {refused:?}"
        );
        let set = client
            .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
                meta: meta(&client),
                policy: Some(policy(1)),
            })
            .await
            .unwrap();
        assert!(completed(&set));
        assert_eq!(set.revision, 2);
        let result = set.result.unwrap();
        assert_eq!(
            (result.kind.as_str(), result.id.as_str()),
            (POLICY_REF_KIND, "builder/haiku")
        );
        let mut stale = meta(&client);
        stale.as_mut().unwrap().expected_revision = 1;
        let conflict = client
            .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
                meta: stale,
                policy: Some(policy(1)),
            })
            .await
            .unwrap();
        assert_eq!(code(&conflict), Some(v1::IssueCode::RevisionConflict));
        assert_eq!(conflict.issue.unwrap().current_revision, Some(2));
        let unchanged = client
            .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
                meta: meta(&client),
                policy: Some(policy(1)),
            })
            .await
            .unwrap();
        assert_eq!(unchanged.revision, 2, "an unchanged row keeps its revision");
    }

    #[tokio::test]
    async fn approving_resolves_the_card_resumes_the_agent_and_a_once_approval_is_consumed() {
        let (client, controls) = ShadowBackend::atlas();
        let (agent, _, mission) = live_agent(&client);
        seed(&controls, "appr-1", &agent, &mission, 1, 1).await;
        assert_eq!(
            client.shared.world.lock().agents[&agent].agent.state,
            Some(v1::AgentState::NeedsYou as i32)
        );
        assert!(
            dispatch(&controls, &mission).await.is_err(),
            "pending is not approved"
        );
        let mismatched = client
            .approve_model(v1::ApproveModelRequest {
                meta: meta(&client),
                request_id: "appr-1".into(),
                binding: Some(binding(2, 1)),
            })
            .await
            .unwrap();
        assert_eq!(code(&mismatched), Some(v1::IssueCode::RevisionConflict));
        let approved = client
            .approve_model(v1::ApproveModelRequest {
                meta: meta(&client),
                request_id: "appr-1".into(),
                binding: Some(binding(1, 1)),
            })
            .await
            .unwrap();
        assert!(completed(&approved), "{approved:?}");
        let result = approved.result.unwrap();
        assert_eq!(
            (result.kind.as_str(), result.id.as_str(), result.revision),
            (APPROVAL_REF_KIND, "appr-1", 1)
        );
        {
            let w = client.shared.world.lock();
            let answer = w.requests["appr-1"]
                .resolution
                .as_ref()
                .and_then(|r| r.answer.clone());
            assert_eq!(
                answer.and_then(|a| a.answer),
                Some(v1::request_answer::Answer::Approval(
                    v1::ApprovalDecision::AllowOnce as i32
                ))
            );
            assert_eq!(
                w.agents[&agent].agent.state,
                Some(v1::AgentState::Running as i32)
            );
        }
        dispatch(&controls, &mission).await.expect("approved once");
        assert!(
            dispatch(&controls, &mission).await.is_err(),
            "a once approval is used up"
        );
        let again = client
            .deny_model(v1::DenyModelRequest {
                meta: meta(&client),
                request_id: "appr-1".into(),
            })
            .await
            .unwrap();
        assert_eq!(code(&again), Some(v1::IssueCode::RevisionConflict));
    }

    #[tokio::test]
    async fn scoped_grants_survive_dispatches_until_the_generation_or_policy_moves() {
        let (client, controls) = ShadowBackend::atlas();
        let (agent, _, mission) = live_agent(&client);
        seed(&controls, "appr-m", &agent, &mission, 1, 1).await;
        controls
            .inject(ScenarioInput::ApproveModelWithScope {
                request_id: "appr-m".into(),
                scope: "mission".into(),
            })
            .await
            .unwrap();
        for _ in 0..3 {
            dispatch(&controls, &mission)
                .await
                .expect("a mission grant is reusable");
        }
        assert!(
            dispatch(&controls, "mission-other").await.is_err(),
            "another mission is not covered"
        );
        controls
            .inject(ScenarioInput::SetAccountGeneration {
                account_id: ACCOUNT.into(),
                generation: 2,
            })
            .await
            .unwrap();
        assert!(
            dispatch(&controls, &mission).await.is_err(),
            "a new account generation stales the grant"
        );

        seed(&controls, "appr-r", &agent, &mission, 2, 1).await;
        controls
            .inject(ScenarioInput::ApproveModelWithScope {
                request_id: "appr-r".into(),
                scope: "role".into(),
            })
            .await
            .unwrap();
        dispatch(&controls, "mission-other")
            .await
            .expect("a role grant covers every mission");
        let policy = v1::ModelApprovalPolicy {
            role_key: ROLE.into(),
            model_key: MODEL.into(),
            require_owner_approval: true,
            min_remaining_quota_pct: Some(10),
            policy_revision: 1,
        };
        let set = client
            .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
                meta: meta(&client),
                policy: Some(policy),
            })
            .await
            .unwrap();
        assert!(completed(&set));
        assert!(
            dispatch(&controls, &mission).await.is_err(),
            "a new policy revision stales the grant"
        );
        seed(&controls, "appr-stale", &agent, &mission, 2, 1).await;
        let stale = controls
            .inject(ScenarioInput::ApproveModelWithScope {
                request_id: "appr-stale".into(),
                scope: "once".into(),
            })
            .await;
        assert!(
            matches!(stale, Err(ClientError::Conflict(_))),
            "F529: {stale:?}"
        );
    }

    #[tokio::test]
    async fn deny_refuses_unknown_and_resolves_the_card_with_deny() {
        let (client, controls) = ShadowBackend::atlas();
        let (agent, _, mission) = live_agent(&client);
        let unknown = client
            .deny_model(v1::DenyModelRequest {
                meta: meta(&client),
                request_id: "nope".into(),
            })
            .await
            .unwrap();
        assert_eq!(code(&unknown), Some(v1::IssueCode::NotFound));
        let empty = client
            .deny_model(v1::DenyModelRequest {
                meta: meta(&client),
                request_id: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(code(&empty), Some(v1::IssueCode::InvalidArgument));
        seed(&controls, "appr-d", &agent, &mission, 1, 1).await;
        let denied = client
            .deny_model(v1::DenyModelRequest {
                meta: meta(&client),
                request_id: "appr-d".into(),
            })
            .await
            .unwrap();
        assert!(completed(&denied));
        let w = client.shared.world.lock();
        let answer = w.requests["appr-d"]
            .resolution
            .as_ref()
            .and_then(|r| r.answer.clone());
        assert_eq!(
            answer.and_then(|a| a.answer),
            Some(v1::request_answer::Answer::Approval(
                v1::ApprovalDecision::Deny as i32
            ))
        );
    }

    fn source(id: &str, identity: &str, priority: u32, enabled: bool) -> v1::AccountSource {
        v1::AccountSource {
            r#ref: (!id.is_empty()).then(|| v1::Ref {
                kind: SOURCE_REF_KIND.into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Custom as i32),
            harness_key: "claude".into(),
            priority,
            enabled,
            base_url: Some("https://proxy.example:8443".into()),
            upstream_identity: identity.into(),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            generation: 1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn account_sources_add_page_update_remove_and_reorder_like_the_daemon() {
        let (client, _) = ShadowBackend::atlas();
        let add = |s| v1::AddAccountSourceRequest {
            meta: meta(&client),
            source: Some(s),
            import_source_path: None,
        };
        let invalid = client
            .add_account_source(v1::AddAccountSourceRequest {
                meta: meta(&client),
                source: None,
                import_source_path: None,
            })
            .await;
        assert!(matches!(invalid, Err(ClientError::InvalidArgument(_))));
        let a = client
            .add_account_source(add(source("src-a", "u-a", 0, true)))
            .await
            .unwrap();
        assert!(completed(&a));
        assert_eq!(a.revision, 1);
        assert_eq!(
            a.result.as_ref().map(|r| r.environment_id.as_str()),
            Some("")
        );
        let minted = client
            .add_account_source(add(source("", "u-b", 1, true)))
            .await
            .unwrap();
        let minted_id = minted.result.unwrap().id;
        assert!(uuid::Uuid::parse_str(&minted_id).is_ok());
        let dup = client
            .add_account_source(add(source("src-a", "u-z", 0, false)))
            .await
            .unwrap();
        assert_eq!(code(&dup), Some(v1::IssueCode::RevisionConflict));
        let alias = client
            .add_account_source(add(source("src-c", "u-a", 2, true)))
            .await
            .unwrap();
        assert_eq!(code(&alias), Some(v1::IssueCode::GateBlocked));
        assert_eq!(
            alias.issue.unwrap().blockers.map(|b| b.id),
            Some("src-a".to_owned())
        );
        client
            .add_account_source(add(source("src-c", "u-a", 2, false)))
            .await
            .unwrap();

        let page1 = client
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: Some(v1::Window {
                    filter: "harness_key=claude".into(),
                    page: Some(v1::PageRequest {
                        page_size: 2,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page1.rows.len(), 2);
        assert!(page1.at.is_none());
        let page = page1.page.unwrap();
        assert!(page.has_more);
        assert_eq!(page.total_count_hint, Some(3));
        let page2 = client
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: Some(v1::Window {
                    filter: "claude".into(),
                    page: Some(v1::PageRequest {
                        page_size: 2,
                        page_token: page.next_page_token.clone(),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            page2.rows.iter().map(source_id).collect::<Vec<_>>(),
            ["src-c"]
        );
        let bad = client
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: Some(v1::Window {
                    page: Some(v1::PageRequest {
                        page_token: "zz.00".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await;
        assert!(matches!(bad, Err(ClientError::InvalidArgument(_))));

        let update = |s| v1::UpdateAccountSourceRequest {
            meta: meta(&client),
            source: Some(s),
        };
        let mut rebound = source("src-a", "u-a", 0, true);
        rebound.base_url = Some("https://other.example".into());
        let bumped = client
            .update_account_source(update(rebound.clone()))
            .await
            .unwrap();
        assert_eq!(bumped.revision, 2, "a binding change bumps the generation");
        let stale = client
            .update_account_source(update(rebound.clone()))
            .await
            .unwrap();
        assert_eq!(code(&stale), Some(v1::IssueCode::RevisionConflict));
        let mut moved = rebound;
        moved.generation = 2;
        moved.upstream_identity = "u-other".into();
        let refused = client.update_account_source(update(moved)).await.unwrap();
        assert_eq!(code(&refused), Some(v1::IssueCode::InvalidArgument));
        let missing = client
            .update_account_source(update(source("src-x", "u-x", 0, true)))
            .await
            .unwrap();
        assert_eq!(code(&missing), Some(v1::IssueCode::NotFound));

        let removed = client
            .remove_account_source(v1::RemoveAccountSourceRequest {
                meta: meta(&client),
                source_id: "src-a".into(),
            })
            .await
            .unwrap();
        assert!(completed(&removed));
        assert_eq!(removed.revision, 2);
        assert!(
            !client.shared.world.lock().governance.sources["src-a"].enabled,
            "removal disables, never deletes"
        );

        let reorder = |ids: Vec<&str>| v1::ReorderAccountSourcesRequest {
            meta: meta(&client),
            harness_key: "claude".into(),
            source_ids: ids.into_iter().map(str::to_owned).collect(),
        };
        let partial = client
            .reorder_account_sources(reorder(vec!["src-a"]))
            .await
            .unwrap();
        assert_eq!(code(&partial), Some(v1::IssueCode::InvalidArgument));
        let doubled = client
            .reorder_account_sources(reorder(vec!["src-a", "src-a", "src-c", &minted_id]))
            .await
            .unwrap();
        assert_eq!(code(&doubled), Some(v1::IssueCode::InvalidArgument));
        let ordered = client
            .reorder_account_sources(reorder(vec!["src-c", &minted_id, "src-a"]))
            .await
            .unwrap();
        assert!(completed(&ordered));
        assert_eq!((ordered.revision, ordered.result), (1, None));
        assert_eq!(
            client.shared.world.lock().governance.sources["src-c"].priority,
            0
        );
    }

    #[test]
    fn once_recheck_binds_requester_route_effort_and_the_handed_approval() {
        let (client, _) = ShadowBackend::atlas();
        let (agent, _, mission) = live_agent(&client);
        let mut w = client.shared.world.lock();
        for id in ["req-once-a", "req-once-b"] {
            inject_seed_model_approval_pending(
                &mut w,
                id.into(),
                agent.clone(),
                mission.clone(),
                ROLE.into(),
                MODEL.into(),
                ACCOUNT.into(),
                1,
                1,
            )
            .unwrap();
            inject_approve_model_with_scope(&mut w, id.into(), "once".into()).unwrap();
        }
        let exact = ModelDispatch {
            mission_id: &mission,
            agent_id: &agent,
            role: ROLE,
            model: MODEL,
            route_spec: SEED_ROUTE_SPEC,
            reasoning_effort: NO_REASONING_EFFORT,
            account_id: ACCOUNT,
        };
        let governance = &mut w.governance;
        assert_eq!(
            governance.assess(&exact).unwrap().as_deref(),
            Some("req-once-a")
        );
        let state = |g: &GovernanceState, id: &str| g.approvals[id].state;
        let stale = Err(ClientError::Conflict(STALE_APPROVAL.into()));
        for (case, dispatch, handed) in [
            (
                "requester agent",
                ModelDispatch {
                    agent_id: "agent-other",
                    ..exact
                },
                Some("req-once-a"),
            ),
            (
                "route_spec",
                ModelDispatch {
                    route_spec: "[\"other\"]",
                    ..exact
                },
                Some("req-once-a"),
            ),
            (
                "reasoning_effort",
                ModelDispatch {
                    reasoning_effort: "high",
                    ..exact
                },
                Some("req-once-a"),
            ),
            ("approval_id", exact, Some("req-once-b")),
            ("no handed approval", exact, None),
        ] {
            assert_eq!(governance.recheck(&dispatch, handed), stale, "{case}");
            assert_eq!(
                state(governance, "req-once-a"),
                BindingState::Approved,
                "{case}"
            );
        }
        let absent_effort = ModelDispatch {
            reasoning_effort: "",
            ..exact
        };
        assert_eq!(
            governance.recheck(&absent_effort, Some("req-once-a")),
            Ok(())
        );
        assert_eq!(state(governance, "req-once-a"), BindingState::Used);
        assert_eq!(state(governance, "req-once-b"), BindingState::Approved);
        assert_eq!(
            governance.recheck(&exact, Some("req-once-a")),
            stale,
            "consumed once"
        );
        assert_eq!(governance.recheck(&exact, Some("req-once-b")), Ok(()));
        assert_eq!(
            governance.assess(&exact),
            Err(ClientError::Conflict(STALE_APPROVAL.into()))
        );
    }

    fn bound_source(id: &str, kind: v1::AccountSourceKind) -> v1::AccountSource {
        let local = kind == v1::AccountSourceKind::Local;
        v1::AccountSource {
            r#ref: (!id.is_empty()).then(|| v1::Ref {
                kind: SOURCE_REF_KIND.into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(kind as i32),
            harness_key: "codex".into(),
            upstream_identity: format!("u-{id}"),
            enabled: true,
            refresh_owner: Some(if local {
                v1::AccountRefreshOwner::LocalHarness
            } else {
                v1::AccountRefreshOwner::Cliproxy
            } as i32),
            home_path: local.then(|| format!("/state/accounts/codex/{id}")),
            base_url: (!local).then(|| "http://127.0.0.1:8317".into()),
            secret_ref: (!local).then(|| account_secret_ref("keychain", "codex", id)),
            generation: 1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn local_and_cliproxy_sources_bind_their_own_home_and_issued_secret_ref() {
        let (client, _) = ShadowBackend::atlas();
        let add = |source| {
            client.add_account_source(v1::AddAccountSourceRequest {
                meta: meta(&client),
                source: Some(source),
                import_source_path: None,
            })
        };
        let update = |source| {
            client.update_account_source(v1::UpdateAccountSourceRequest {
                meta: meta(&client),
                source: Some(source),
            })
        };
        let stored = |id: &str| client.shared.world.lock().governance.sources[id].clone();
        let invalid = Some(v1::IssueCode::InvalidArgument);

        let mut foreign_home = bound_source("acct-local", v1::AccountSourceKind::Local);
        foreign_home.home_path = Some("/state/accounts/codex/acct-other".into());
        let mut escaping = bound_source("acct-local", v1::AccountSourceKind::Local);
        escaping.home_path = Some("/state/accounts/codex/../codex/acct-local".into());
        let mut minted_local = bound_source("", v1::AccountSourceKind::Local);
        minted_local.home_path = Some("/state/accounts/codex/acct-local".into());
        for refused in [foreign_home, escaping, minted_local] {
            assert_eq!(code(&add(refused).await.unwrap()), invalid);
        }
        let mut local = bound_source("acct-local", v1::AccountSourceKind::Local);
        local.secret_ref = Some(account_secret_ref("keychain", "codex", "acct-local"));
        let added = add(local.clone()).await.unwrap();
        assert!(completed(&added));
        let row = stored("acct-local");
        assert_eq!(
            (
                row.kind,
                row.refresh_owner,
                row.home_path.as_deref(),
                &row.base_url,
                &row.secret_ref
            ),
            (
                Some(v1::AccountSourceKind::Local as i32),
                Some(v1::AccountRefreshOwner::LocalHarness as i32),
                Some("/state/accounts/codex/acct-local"),
                &None,
                &None,
            ),
            "a Local row keeps only its home"
        );
        local.secret_ref = None;
        local.priority = 3;
        let reprioritized = update(local.clone()).await.unwrap();
        assert_eq!(
            reprioritized.revision, 1,
            "priority is not a binding change"
        );
        local.home_path = Some("/state/accounts/codex/acct-other".into());
        assert_eq!(code(&update(local.clone()).await.unwrap()), invalid);
        local.home_path = Some("/moved/accounts/codex/acct-local".into());
        let rehomed = update(local.clone()).await.unwrap();
        assert_eq!(rehomed.revision, 2);
        assert_eq!(
            stored("acct-local").home_path.as_deref(),
            Some("/moved/accounts/codex/acct-local")
        );
        let mut to_proxy = bound_source("acct-local", v1::AccountSourceKind::Cliproxy);
        to_proxy.generation = 2;
        assert_eq!(
            code(&update(to_proxy).await.unwrap()),
            invalid,
            "a kind change is a move"
        );

        let mut local_without_home = bound_source("claude-work", v1::AccountSourceKind::Local);
        local_without_home.harness_key = "claude".into();
        local_without_home.home_path = None;
        let derived_receipt = add(local_without_home).await.unwrap();
        assert!(completed(&derived_receipt));
        assert_eq!(
            stored("claude-work").home_path.as_deref(),
            Some("/Users/me/.akort/accounts/claude/claude-work")
        );
        let mut local_empty_home = bound_source("codex-home", v1::AccountSourceKind::Local);
        local_empty_home.home_path = Some(String::new());
        let empty_receipt = add(local_empty_home).await.unwrap();
        assert!(completed(&empty_receipt));
        assert_eq!(
            stored("codex-home").home_path.as_deref(),
            Some("/Users/me/.akort/accounts/codex/codex-home")
        );

        let mut foreign_secret = bound_source("acct-proxy", v1::AccountSourceKind::Cliproxy);
        foreign_secret.secret_ref = Some(account_secret_ref("keychain", "codex", "acct-local"));
        let mut minted_proxy = bound_source("", v1::AccountSourceKind::Cliproxy);
        minted_proxy.secret_ref = Some(account_secret_ref("keychain", "codex", "acct-proxy"));
        for refused in [foreign_secret, minted_proxy] {
            assert_eq!(code(&add(refused).await.unwrap()), invalid);
        }
        let mut proxy = bound_source("acct-proxy", v1::AccountSourceKind::Cliproxy);
        assert!(completed(&add(proxy.clone()).await.unwrap()));
        let row = stored("acct-proxy");
        assert_eq!(
            (
                row.refresh_owner,
                &row.home_path,
                row.base_url.as_deref(),
                row.secret_ref.as_deref()
            ),
            (
                Some(v1::AccountRefreshOwner::Cliproxy as i32),
                &None,
                Some("http://127.0.0.1:8317"),
                Some("keychain:akort/account/codex/acct-proxy/api-key"),
            )
        );
        proxy.base_url = Some("http://127.0.0.1:9000".into());
        assert_eq!(
            code(&update(proxy.clone()).await.unwrap()),
            invalid,
            "the base is fixed"
        );
        proxy.base_url = Some("http://127.0.0.1:8317".into());
        proxy.secret_ref = Some(account_secret_ref("keychain", "codex", "acct-other"));
        assert_eq!(code(&update(proxy.clone()).await.unwrap()), invalid);
        proxy.secret_ref = Some(account_secret_ref("vault", "codex", "acct-proxy"));
        let rekeyed = update(proxy).await.unwrap();
        assert_eq!(rekeyed.revision, 2);
        assert_eq!(
            stored("acct-proxy").secret_ref.as_deref(),
            Some("vault:akort/account/codex/acct-proxy/api-key")
        );
    }

    #[tokio::test]
    async fn thread_read_grants_are_deterministic_reused_and_revoked_once() {
        let (client, _) = ShadowBackend::atlas();
        let (agent, thread, mission) = live_agent(&client);
        let create = |meta, grantee: &str| v1::CreateThreadReadGrantRequest {
            meta,
            thread_id: thread.clone(),
            grantee_id: grantee.into(),
            grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        };
        let unknown = client
            .create_thread_read_grant(create(meta(&client), "agent-nope"))
            .await
            .unwrap();
        assert_eq!(code(&unknown), Some(v1::IssueCode::NotFound));
        let first_meta = meta(&client);
        let request_id = first_meta.as_ref().unwrap().client_request_id.clone();
        let first = client
            .create_thread_read_grant(create(first_meta, &agent))
            .await
            .unwrap();
        let grant = first.result.clone().unwrap();
        assert_eq!(
            grant.id,
            format!(
                "trg-{}",
                staging::digest(format!("{OWNER_PRINCIPAL}\0{request_id}").as_bytes())
            )
        );
        assert_eq!((grant.kind.as_str(), grant.revision), (GRANT_REF_KIND, 1));
        let reused = client
            .create_thread_read_grant(create(meta(&client), &agent))
            .await
            .unwrap();
        assert_eq!(
            reused.result.unwrap().id,
            grant.id,
            "an active grant covering the tuple is returned"
        );

        let listed = client
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        mission_id: Some(mission.clone()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })
            .await
            .unwrap();
        assert_eq!(listed.rows.len(), 1);
        assert_eq!(listed.page.unwrap().total_count_hint, Some(1));
        for (window, around) in [
            (
                v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some("a".into()),
                        entity_id: Some("b".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                false,
            ),
            (
                v1::Window {
                    direction: Some(v1::Direction::Around as i32),
                    ..Default::default()
                },
                true,
            ),
        ] {
            let refused = client
                .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
                    window: Some(window),
                })
                .await;
            match around {
                true => assert!(
                    matches!(refused, Err(ClientError::IncompatibleProtocol(_))),
                    "{refused:?}"
                ),
                false => assert!(
                    matches!(refused, Err(ClientError::InvalidArgument(_))),
                    "{refused:?}"
                ),
            }
        }

        let revoke = |id: &str| v1::RevokeThreadReadGrantRequest {
            meta: meta(&client),
            grant_id: id.into(),
        };
        for _ in 0..2 {
            let revoked = client
                .revoke_thread_read_grant(revoke(&grant.id))
                .await
                .unwrap();
            assert!(completed(&revoked));
            assert_eq!(revoked.revision, 2);
        }
        let missing = client
            .revoke_thread_read_grant(revoke("trg-missing"))
            .await
            .unwrap();
        assert_eq!(code(&missing), Some(v1::IssueCode::NotFound));
    }

    #[tokio::test]
    async fn updater_commands_mirror_live_status_revisions_and_policy() {
        let (client, _) = ShadowBackend::atlas();
        let initial = client
            .get_update_status(v1::GetUpdateStatusRequest::default())
            .await
            .expect("initial update status");
        assert_eq!(initial.current_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            initial.current_source_sha,
            option_env!("AKORT_SOURCE_SHA").unwrap_or("")
        );
        assert_eq!(initial.phase, Some(v1::UpdatePhase::Idle as i32));
        assert_eq!(
            initial.policy,
            Some(v1::UpdatePolicy {
                auto_check: true,
                auto_stage: true,
                channel: Some(v1::UpdateChannel::Stable as i32),
                drain_grace_secs: DEFAULT_DRAIN_GRACE_SECS,
                manifest_url: None,
            })
        );
        assert!(initial.last_error.is_none());
        assert!(
            client
                .get_update_status(v1::GetUpdateStatusRequest {
                    target: Some(v1::Target {
                        environment_id: "env-nowhere".into(),
                        ..Default::default()
                    }),
                })
                .await
                .is_err()
        );

        let check = client
            .check_for_update(v1::CheckForUpdateRequest {
                meta: meta(&client),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(code(&check), Some(v1::IssueCode::GateBlocked));
        assert_eq!(check.revision, 0);
        let after_check = client
            .get_update_status(v1::GetUpdateStatusRequest::default())
            .await
            .unwrap();
        assert_eq!(
            after_check.last_error.as_deref(),
            Some("bundle quarantine rejected: release signing public key is not provisioned")
        );

        let invalid_version = client
            .stage_update(v1::StageUpdateRequest {
                meta: meta(&client),
                version: "../1.2.3".into(),
            })
            .await
            .unwrap();
        assert_eq!(code(&invalid_version), Some(v1::IssueCode::InvalidArgument));
        let missing_version = client
            .stage_update(v1::StageUpdateRequest {
                meta: meta(&client),
                version: "1.2.3".into(),
            })
            .await
            .unwrap();
        assert_eq!(code(&missing_version), Some(v1::IssueCode::NotFound));

        let bad_grace = client
            .apply_update(v1::ApplyUpdateRequest {
                meta: meta(&client),
                version: "1.2.3".into(),
                grace_secs: Some(MAX_DRAIN_GRACE_SECS + 1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(code(&bad_grace), Some(v1::IssueCode::InvalidArgument));
        let bad_target = client
            .apply_update(v1::ApplyUpdateRequest {
                meta: meta(&client),
                version: "1.2.3".into(),
                apply_target: Some(99),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(code(&bad_target), Some(v1::IssueCode::InvalidArgument));
        let unstaged = client
            .apply_update(v1::ApplyUpdateRequest {
                meta: meta(&client),
                version: "1.2.3".into(),
                grace_secs: Some(MAX_DRAIN_GRACE_SECS),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(code(&unstaged), Some(v1::IssueCode::NotFound));

        let cancel_missing = client
            .cancel_update(v1::CancelUpdateRequest {
                meta: meta(&client),
                version: Some("1.2.3".into()),
            })
            .await
            .unwrap();
        assert_eq!(code(&cancel_missing), Some(v1::IssueCode::NotFound));

        let mut stale_meta = meta(&client).unwrap();
        stale_meta.expected_revision = 99;
        let stale = client
            .check_for_update(v1::CheckForUpdateRequest {
                meta: Some(stale_meta),
                manifest_url: None,
            })
            .await
            .unwrap();
        assert_eq!(code(&stale), Some(v1::IssueCode::RevisionConflict));
        assert_eq!(stale.revision, 0);

        let cancelled = client
            .cancel_update(v1::CancelUpdateRequest {
                meta: meta(&client),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(completed(&cancelled));
        assert_eq!(cancelled.revision, 1);
        assert_eq!(
            cancelled
                .result
                .as_ref()
                .map(|r| (r.kind.as_str(), r.id.as_str(), r.revision)),
            Some((UPDATE_REF_KIND, "active", 1))
        );
        let after_cancel = client
            .get_update_status(v1::GetUpdateStatusRequest::default())
            .await
            .unwrap();
        assert!(after_cancel.last_error.is_none());

        let missing_policy = client
            .set_update_policy(v1::SetUpdatePolicyRequest {
                meta: meta(&client),
                policy: None,
            })
            .await
            .unwrap();
        assert_eq!(code(&missing_policy), Some(v1::IssueCode::InvalidArgument));
        let bad_url = client
            .set_update_policy(v1::SetUpdatePolicyRequest {
                meta: meta(&client),
                policy: Some(v1::UpdatePolicy {
                    manifest_url: Some("http://insecure.example/release.json".into()),
                    ..Default::default()
                }),
            })
            .await
            .unwrap();
        assert_eq!(code(&bad_url), Some(v1::IssueCode::InvalidArgument));
        let mut updated_meta = meta(&client).unwrap();
        updated_meta.expected_revision = 1;
        let updated_policy = v1::UpdatePolicy {
            auto_check: true,
            auto_stage: false,
            channel: Some(v1::UpdateChannel::Beta as i32),
            drain_grace_secs: 45,
            manifest_url: Some("https://releases.akort.dev/beta/release-manifest.json".into()),
        };
        let policy_receipt = client
            .set_update_policy(v1::SetUpdatePolicyRequest {
                meta: Some(updated_meta),
                policy: Some(updated_policy.clone()),
            })
            .await
            .unwrap();
        assert!(completed(&policy_receipt));
        assert_eq!(policy_receipt.revision, 2);
        assert_eq!(
            policy_receipt
                .result
                .as_ref()
                .map(|r| (r.kind.as_str(), r.id.as_str(), r.revision)),
            Some((UPDATE_REF_KIND, "policy", 2))
        );
        let after_policy = client
            .get_update_status(v1::GetUpdateStatusRequest::default())
            .await
            .unwrap();
        assert_eq!(after_policy.policy, Some(updated_policy));
    }

    #[tokio::test]
    async fn updater_stale_revision_precedes_payload_validation_like_the_daemon() {
        let (client, _) = ShadowBackend::atlas();
        // An earlier mutation advances the revision to 1 so expected_revision=99 is stale.
        let cancelled = client
            .cancel_update(v1::CancelUpdateRequest {
                meta: meta(&client),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cancelled.revision, 1);

        let stale = || {
            let mut stale = meta(&client).unwrap();
            stale.expected_revision = 99;
            Some(stale)
        };
        let cases = vec![
            client
                .stage_update(v1::StageUpdateRequest {
                    meta: stale(),
                    version: "../1.2.3".into(),
                })
                .await
                .unwrap(),
            client
                .apply_update(v1::ApplyUpdateRequest {
                    meta: stale(),
                    version: "1.2.3".into(),
                    grace_secs: Some(MAX_DRAIN_GRACE_SECS + 1),
                    ..Default::default()
                })
                .await
                .unwrap(),
            client
                .apply_update(v1::ApplyUpdateRequest {
                    meta: stale(),
                    version: "1.2.3".into(),
                    apply_target: Some(99),
                    ..Default::default()
                })
                .await
                .unwrap(),
            client
                .apply_update(v1::ApplyUpdateRequest {
                    meta: stale(),
                    version: "1.2.3".into(),
                    drain_mode: Some(99),
                    ..Default::default()
                })
                .await
                .unwrap(),
            client
                .cancel_update(v1::CancelUpdateRequest {
                    meta: stale(),
                    version: Some("../1.2.3".into()),
                })
                .await
                .unwrap(),
            client
                .set_update_policy(v1::SetUpdatePolicyRequest {
                    meta: stale(),
                    policy: None,
                })
                .await
                .unwrap(),
            client
                .set_update_policy(v1::SetUpdatePolicyRequest {
                    meta: stale(),
                    policy: Some(v1::UpdatePolicy {
                        channel: Some(99),
                        ..Default::default()
                    }),
                })
                .await
                .unwrap(),
            client
                .set_update_policy(v1::SetUpdatePolicyRequest {
                    meta: stale(),
                    policy: Some(v1::UpdatePolicy {
                        drain_grace_secs: MAX_DRAIN_GRACE_SECS + 1,
                        ..Default::default()
                    }),
                })
                .await
                .unwrap(),
            client
                .set_update_policy(v1::SetUpdatePolicyRequest {
                    meta: stale(),
                    policy: Some(v1::UpdatePolicy {
                        manifest_url: Some("http://insecure.example/release.json".into()),
                        ..Default::default()
                    }),
                })
                .await
                .unwrap(),
        ];
        for (i, receipt) in cases.iter().enumerate() {
            assert_eq!(
                code(receipt),
                Some(v1::IssueCode::RevisionConflict),
                "stale+invalid case {i} matches the daemon's revision-first check"
            );
            assert_eq!(receipt.revision, 1);
        }

        // With a matching revision the invalid payload is still refused as InvalidArgument.
        let invalid = client
            .stage_update(v1::StageUpdateRequest {
                meta: meta(&client),
                version: "../1.2.3".into(),
            })
            .await
            .unwrap();
        assert_eq!(code(&invalid), Some(v1::IssueCode::InvalidArgument));
    }

    #[tokio::test]
    async fn updater_requires_this_host_environment_on_status_and_mutations() {
        let (client, _) = ShadowBackend::atlas();
        let empty = v1::Target::default();
        let foreign = v1::Target {
            environment_id: "env-nowhere".into(),
            ..Default::default()
        };
        // GetUpdateStatus: empty means this host; foreign is InvalidArgument.
        client
            .get_update_status(v1::GetUpdateStatusRequest {
                target: Some(empty.clone()),
            })
            .await
            .expect("empty environment_id is this host");
        assert!(matches!(
            client
                .get_update_status(v1::GetUpdateStatusRequest {
                    target: Some(foreign.clone())
                })
                .await,
            Err(ClientError::InvalidArgument(_))
        ));

        for target in [empty, foreign] {
            let m = || {
                Some(v1::CommandMeta {
                    target: Some(target.clone()),
                    ..meta(&client).unwrap()
                })
            };
            let receipts = vec![
                client
                    .check_for_update(v1::CheckForUpdateRequest {
                        meta: m(),
                        manifest_url: None,
                    })
                    .await,
                client
                    .stage_update(v1::StageUpdateRequest {
                        meta: m(),
                        version: "1.2.3".into(),
                    })
                    .await,
                client
                    .apply_update(v1::ApplyUpdateRequest {
                        meta: m(),
                        version: "1.2.3".into(),
                        ..Default::default()
                    })
                    .await,
                client
                    .cancel_update(v1::CancelUpdateRequest {
                        meta: m(),
                        version: None,
                    })
                    .await,
                client
                    .set_update_policy(v1::SetUpdatePolicyRequest {
                        meta: m(),
                        policy: Some(v1::UpdatePolicy::default()),
                    })
                    .await,
            ];
            for (i, result) in receipts.into_iter().enumerate() {
                assert!(
                    matches!(result, Err(ClientError::NotFound(_))),
                    "updater mutation {i} rejects environment {:?}: {result:?}",
                    target.environment_id
                );
            }
        }
    }

    #[tokio::test]
    async fn add_account_source_validates_import_source_path_and_derived_home_like_daemon() {
        let (client, _) = ShadowBackend::atlas();
        let local = |id: &str, provider: &str, identity: &str| v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: provider.into(),
            priority: 1,
            enabled: true,
            upstream_identity: identity.into(),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            home_path: None,
            generation: 1,
            ..Default::default()
        };
        let add = |s, import_path: Option<&str>| v1::AddAccountSourceRequest {
            meta: meta(&client),
            source: Some(s),
            import_source_path: import_path.map(str::to_owned),
        };

        let claude_ok = client
            .add_account_source(add(
                local("claude-personal", "claude", "local:claude:personal"),
                Some("/home/user/.claude"),
            ))
            .await
            .unwrap();
        assert!(completed(&claude_ok));
        let codex_ok = client
            .add_account_source(add(
                local("codex-personal", "codex", "local:codex:personal"),
                Some("/home/user/.codex"),
            ))
            .await
            .unwrap();
        assert!(completed(&codex_ok));

        assert!(matches!(
            client
                .add_account_source(add(
                    source("custom-a", "u-custom", 1, true),
                    Some("/home/user/.claude"),
                ))
                .await,
            Err(ClientError::InvalidArgument(_))
        ));

        for bad_path in [
            "",
            "   ",
            "relative/.claude",
            "/home/user/./.claude",
            "/home/user/../.claude",
            "/bad\0path",
        ] {
            let res = client
                .add_account_source(add(
                    local("claude-bad-path", "claude", "local:claude:bad-path"),
                    Some(bad_path),
                ))
                .await;
            assert!(
                matches!(res, Err(ClientError::InvalidArgument(_))),
                "expected InvalidArgument for import_source_path {bad_path:?}, got {res:?}"
            );
        }

        for unsupported in ["opencode", "local_v1"] {
            let res = client
                .add_account_source(add(
                    local(
                        &format!("{unsupported}-acct"),
                        unsupported,
                        &format!("local:{unsupported}:acct"),
                    ),
                    Some("/home/user/.cli"),
                ))
                .await
                .unwrap();
            assert_eq!(code(&res), Some(v1::IssueCode::Unsupported), "{res:?}");
        }

        for bad_id in ["../escape", "a/b", "a\\b", "."] {
            let res = client
                .add_account_source(add(local(bad_id, "claude", "local:claude:escape"), None))
                .await;
            assert!(
                matches!(res, Err(ClientError::InvalidArgument(_))),
                "expected InvalidArgument for account_id {bad_id:?}, got {res:?}"
            );
        }
    }
}
