//! Browser Native Messaging bridge: tab bindings, the per-call identity recheck and the external-origin gate.

mod bridge_hub;
mod executor;
mod origin;
mod redact;

use std::path::Path;

use akort_proto::v1;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use sha2::Digest;
use tonic::Status;

pub use bridge_hub::{
    BRIDGE_SOCKET_FILE, MAX_FRAME_BYTES, bridge_endpoint, bridge_session_connected,
};
pub use executor::{
    BrowserExecutorGuard, BrowserToolCall, BrowserToolExecutor, BrowserToolFuture,
    register_browser_executor,
};
pub use origin::canonical_origin;
pub use redact::REDACTED_VALUE;

use crate::action_prompt::{
    ActionPromptSpec, emit_or_reuse_action_prompt, is_denied_for_dedup_keys,
};
use crate::authz::ActorKind;
use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, Rejection, conflict_with, invalid, issue, not_found};
use crate::ipc::BridgeTokenRecord;
use crate::mcp::catalog::{Access, McpTool};
use crate::storage::{Accepted, Decision, Tx};
use v1::IssueCode;

pub const PENDING_RPCS: &[&str] = &[];

pub const BINDING_REF_KIND: &str = "tab_binding";
/// Mirrors `akort_client::MAX_TAB_BINDING_ROW_BYTES` so the daemon never admits a row clients refuse.
pub const MAX_TAB_BINDING_ROW_BYTES: usize = 2 * 1024;
/// Mirrors `akort_client::MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES`.
pub const MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES: usize = 4 * 1024;
const BINDING_REVISION: u64 = 1;
const UNBOUND_REVISION: u64 = 2;
const COLUMNS: &str = "binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms, revoked_at_ms";
const ORIGIN_CHANGED_PREFIX: &str = "browser.origin_changed.";
const APPROVAL_CONSUMED_PREFIX: &str = "browser.approval.consumed.";
const REQUESTS_KIND: &str = "requests";
const EXTENSION_MISSING_CATEGORY: &str = "browser.extension_missing";
const NO_TAB_ATTACHED_CATEGORY: &str = "browser.no_tab_attached";
const RETRY_ACTION: &str = "retry";
const DENY_ACTION: &str = "deny";
/// The identity the extension popup binds an owner-attached tab under (`apps/browser-extension/src/core/runtime.ts`).
const USER_ATTACHED_ACTOR: &str = "owner";
const USER_ATTACHED_MISSION: &str = "user-attached";
const USER_ATTACHED_ATTACHMENT: &str = "user_attached";

/// Tools that act on the page or run script: they pause behind `NeedsYou` for an external origin
/// and are refused to read-only roles.
const MUTATING_TOOLS: [v1::BrowserTool; 7] = [
    v1::BrowserTool::Navigate,
    v1::BrowserTool::JavascriptTool,
    v1::BrowserTool::FormInput,
    v1::BrowserTool::Computer,
    v1::BrowserTool::UploadImage,
    v1::BrowserTool::TabsCreate,
    v1::BrowserTool::ResizeWindow,
];

pub fn is_mutating(tool: v1::BrowserTool) -> bool {
    MUTATING_TOOLS.contains(&tool)
}

pub(crate) struct AdmittedBrowserOp {
    actor: Actor,
    refused: Option<Rejection>,
}

fn permission_denied() -> Rejection {
    issue(IssueCode::PermissionDenied)
}

fn identity_fields(binding: &v1::BrowserTabBinding) -> [(&'static str, &str); 7] {
    [
        ("actor_id", &binding.actor_id),
        ("mission_id", &binding.mission_id),
        ("profile_id", &binding.profile_id),
        ("tab_id", &binding.tab_id),
        ("frame_id", &binding.frame_id),
        ("document_id", &binding.document_id),
        ("origin", &binding.origin),
    ]
}

fn missing_identity(binding: &v1::BrowserTabBinding) -> Option<&'static str> {
    identity_fields(binding)
        .into_iter()
        .find(|(_, value)| value.trim().is_empty())
        .map(|(field, _)| field)
}

fn ref_bytes(r: &Option<v1::Ref>) -> usize {
    r.as_ref()
        .map_or(0, |r| r.kind.len() + r.id.len() + r.environment_id.len())
}

/// Same estimate as `akort_client::estimate_tab_binding_row_bytes`.
pub fn estimate_tab_binding_row_bytes(binding: &v1::BrowserTabBinding) -> usize {
    std::mem::size_of::<v1::BrowserTabBinding>()
        + ref_bytes(&binding.r#ref)
        + identity_fields(binding)
            .iter()
            .map(|(_, value)| value.len())
            .sum::<usize>()
}

/// Same estimate as `akort_client::estimate_owner_request_row_bytes` for a `BrowserOrigin` body.
pub fn estimate_origin_request_row_bytes(request: &v1::OwnerRequest) -> usize {
    let opt = |s: &Option<String>| s.as_deref().map_or(0, str::len);
    let body = match &request.body {
        Some(v1::owner_request::Body::BrowserOrigin(body)) => {
            body.binding.as_ref().map_or(0, |b| {
                estimate_tab_binding_row_bytes(b) - std::mem::size_of::<v1::BrowserTabBinding>()
            }) + body.target_origin.len()
                + body.summary.len()
        }
        _ => 0,
    };
    std::mem::size_of::<v1::OwnerRequest>()
        + ref_bytes(&request.r#ref)
        + request.source_id.len()
        + ref_bytes(&request.route_ref)
        + opt(&request.source_mission_id)
        + opt(&request.source_mission_title)
        + opt(&request.source_agent_title)
        + opt(&request.source_agent_role)
        + body
}

/// Whether `actor` may manage a stored binding: a bridge only within its profile, an agent only on its own mission rows.
fn caller_owns(actor: &Actor, row: &PolicyRow) -> bool {
    match &actor.kind {
        ActorKind::Bridge { profile_id, .. } => *profile_id == row.profile_id,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => *agent_id == row.actor && *mission_id == row.mission_id,
        ActorKind::Owner | ActorKind::Device => true,
    }
}

/// A tab the owner attached from the extension popup, which every browser-capable agent may use.
fn is_owner_user_attached(row: &PolicyRow) -> bool {
    row.actor == USER_ATTACHED_ACTOR
        && row.mission_id == USER_ATTACHED_MISSION
        && row.attachment == USER_ATTACHED_ATTACHMENT
}

/// Whether `actor` may run tools on a stored binding; using an owner-attached tab never grants managing it.
fn caller_can_invoke(actor: &Actor, row: &PolicyRow) -> bool {
    caller_owns(actor, row)
        || (matches!(actor.kind, ActorKind::Agent { .. }) && is_owner_user_attached(row))
}

/// `caller_can_invoke` for an agent as a SQL predicate over `?1` = agent id and `?2` = mission id.
fn agent_can_invoke_sql() -> String {
    format!(
        "((actor = ?1 AND mission_id = ?2)
          OR (actor = '{USER_ATTACHED_ACTOR}' AND mission_id = '{USER_ATTACHED_MISSION}' AND attachment = '{USER_ATTACHED_ATTACHMENT}'))"
    )
}

fn has_live_binding_for_agent(
    sql: &Connection,
    agent_id: &str,
    mission_id: &str,
) -> Result<bool, Rejection> {
    sql.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM browser_tab_policies WHERE revoked_at_ms IS NULL AND {})",
            agent_can_invoke_sql()
        ),
        params![agent_id, mission_id],
        |row| row.get(0),
    )
    .map_err(store_failure)
}

fn admit_binding(actor: &Actor, request: &v1::BindTabRequest) -> Result<(), Rejection> {
    akort_proto::validate_bind_tab(request).map_err(|_| invalid())?;
    let binding = request.binding.as_ref().ok_or_else(invalid)?;
    if missing_identity(binding).is_some()
        || estimate_tab_binding_row_bytes(binding) > MAX_TAB_BINDING_ROW_BYTES
    {
        return Err(invalid());
    }
    let allowed = match &actor.kind {
        ActorKind::Bridge { profile_id, .. } => *profile_id == binding.profile_id,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => *agent_id == binding.actor_id && *mission_id == binding.mission_id,
        ActorKind::Owner | ActorKind::Device => true,
    };
    if !allowed {
        return Err(permission_denied());
    }
    Ok(())
}

pub(crate) async fn admit_bind_tab(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::BindTabRequest,
) -> AdmittedBrowserOp {
    bridge_hub::ensure_ready(daemon).await;
    AdmittedBrowserOp {
        actor: actor.clone(),
        refused: admit_binding(actor, request).err(),
    }
}

fn attachment_column(binding: &v1::BrowserTabBinding) -> Result<&'static str, Rejection> {
    match akort_proto::require_enum::<v1::BrowserTabAttachment>(
        "binding.attachment",
        binding.attachment,
    )
    .map_err(|_| invalid())?
    {
        v1::BrowserTabAttachment::AkortTabGroup => Ok("akort_tab_group"),
        v1::BrowserTabAttachment::UserAttached => Ok(USER_ATTACHED_ATTACHMENT),
    }
}

fn initial_approval_column(binding: &v1::BrowserTabBinding) -> Result<&'static str, Rejection> {
    match akort_proto::require_enum::<v1::ExternalOriginApproval>(
        "binding.external_origin_approval",
        binding.external_origin_approval,
    )
    .map_err(|_| invalid())?
    {
        v1::ExternalOriginApproval::NotRequired => Ok("not_required"),
        v1::ExternalOriginApproval::Pending => Ok("pending"),
        v1::ExternalOriginApproval::Approved | v1::ExternalOriginApproval::Denied => Err(invalid()),
    }
}

fn store_failure(error: impl std::fmt::Display) -> Rejection {
    tracing::error!(%error, "browser_tab_policies access failed");
    issue(IssueCode::ProviderFailure)
}

/// `meta` key recording that `(actor, mission, profile, tab)` lost a binding to an origin change.
fn origin_changed_key(actor: &str, mission: &str, profile: &str, tab: &str) -> String {
    let tuple = serde_json::to_string(&[actor, mission, profile, tab]).unwrap_or_default();
    format!(
        "{ORIGIN_CHANGED_PREFIX}{}",
        hex::encode(sha2::Sha256::digest(tuple.as_bytes()))
    )
}

fn origin_changed_from(
    sql: &Connection,
    binding: &v1::BrowserTabBinding,
) -> Result<Option<String>, Rejection> {
    let key = origin_changed_key(
        &binding.actor_id,
        &binding.mission_id,
        &binding.profile_id,
        &binding.tab_id,
    );
    Ok(crate::storage::read_meta(sql, &key)
        .map_err(store_failure)?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|marker| marker["prior_origin"].as_str().map(str::to_owned)))
}

fn clear_origin_changed(sql: &Connection, row: &PolicyRow) -> Result<(), Rejection> {
    sql.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![origin_changed_key(
            &row.actor,
            &row.mission_id,
            &row.profile_id,
            &row.tab_id
        )],
    )
    .map(drop)
    .map_err(store_failure)
}

pub(crate) fn bind_tab(
    tx: &mut Tx,
    request: &v1::BindTabRequest,
    admitted: AdmittedBrowserOp,
) -> Decision {
    if let Some(refused) = admitted.refused {
        return Err(refused);
    }
    let binding = request.binding.as_ref().ok_or_else(invalid)?;
    let attachment = attachment_column(binding)?;
    let origin = canonical_origin(&binding.origin);
    let requested = initial_approval_column(binding)?;
    let approval = match origin_changed_from(tx.sql, binding)? {
        Some(prior) if prior != origin => "pending",
        _ => requested,
    };
    let binding_id = match binding
        .r#ref
        .as_ref()
        .map(|r| r.id.trim())
        .filter(|id| !id.is_empty())
    {
        Some(id) => id.to_owned(),
        None => tx.next_id("btb"),
    };
    let inserted = tx.sql.execute(
        "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            binding_id,
            binding.actor_id,
            binding.mission_id,
            binding.profile_id,
            binding.tab_id,
            binding.frame_id,
            binding.document_id,
            origin,
            attachment,
            approval,
            tx.now.timestamp_millis(),
        ],
    );
    match inserted {
        Ok(_) => Ok(Accepted::completed(
            BINDING_REVISION,
            Some(tx.make_ref(BINDING_REF_KIND, &binding_id, BINDING_REVISION)),
        )),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            let winner = active_duplicate(tx.sql, binding, &origin)
                .map_err(store_failure)?
                .unwrap_or(binding_id);
            Err(conflict_with(
                IssueCode::RevisionConflict,
                tx.make_ref(BINDING_REF_KIND, &winner, BINDING_REVISION),
            ))
        }
        Err(error) => Err(store_failure(error)),
    }
}

fn active_duplicate(
    sql: &Connection,
    binding: &v1::BrowserTabBinding,
    origin: &str,
) -> rusqlite::Result<Option<String>> {
    sql.query_row(
        "SELECT binding_id FROM browser_tab_policies
         WHERE actor = ?1 AND mission_id = ?2 AND profile_id = ?3 AND tab_id = ?4
           AND frame_id = ?5 AND document_id = ?6 AND origin = ?7 AND revoked_at_ms IS NULL",
        params![
            binding.actor_id,
            binding.mission_id,
            binding.profile_id,
            binding.tab_id,
            binding.frame_id,
            binding.document_id,
            origin,
        ],
        |row| row.get(0),
    )
    .optional()
}

pub(crate) async fn admit_unbind_tab(
    _daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::UnbindTabRequest,
) -> AdmittedBrowserOp {
    AdmittedBrowserOp {
        actor: actor.clone(),
        refused: request.binding_id.trim().is_empty().then(invalid),
    }
}

pub(crate) fn unbind_tab(
    tx: &mut Tx,
    request: &v1::UnbindTabRequest,
    admitted: AdmittedBrowserOp,
) -> Decision {
    if let Some(refused) = admitted.refused {
        return Err(refused);
    }
    let row = PolicyRow::load(tx.sql, &request.binding_id)
        .map_err(store_failure)?
        .ok_or_else(not_found)?;
    if !caller_owns(&admitted.actor, &row) {
        return Err(permission_denied());
    }
    if row.revoked_at_ms.is_none() {
        retire(tx, &row)?;
    }
    Ok(Accepted::completed(
        UNBOUND_REVISION,
        Some(tx.make_ref(BINDING_REF_KIND, &row.binding_id, UNBOUND_REVISION)),
    ))
}

/// Revokes a live binding, settles approval requests that can no longer apply, and asks the host to stop.
fn retire(tx: &mut Tx, row: &PolicyRow) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "UPDATE browser_tab_policies SET revoked_at_ms = ?1 WHERE binding_id = ?2 AND revoked_at_ms IS NULL",
            params![tx.now.timestamp_millis(), row.binding_id],
        )
        .map_err(store_failure)?;
    settle_obsolete_requests(tx, &row.binding_id)?;
    if let Some(path) = tx.sql.path() {
        bridge_hub::send_stop(Path::new(path), &row.to_wire(tx.env));
    }
    Ok(())
}

fn browser_body_binding(
    request: &v1::OwnerRequest,
) -> Option<(&v1::BrowserOriginApprovalBody, &str)> {
    let Some(v1::owner_request::Body::BrowserOrigin(body)) = &request.body else {
        return None;
    };
    let id = body.binding.as_ref()?.r#ref.as_ref()?.id.as_str();
    Some((body, id))
}

/// Denies every open `BrowserOrigin` request for a revoked binding and wakes agents nothing else blocks.
fn settle_obsolete_requests(tx: &mut Tx, binding_id: &str) -> Result<(), Rejection> {
    let open: Vec<v1::OwnerRequest> = tx
        .rows::<v1::OwnerRequest>()
        .values()
        .filter(|request| {
            request.resolution.is_none()
                && browser_body_binding(request).is_some_and(|(_, id)| id == binding_id)
        })
        .cloned()
        .collect();
    for mut request in open {
        let Some(current) = request.r#ref.clone() else {
            continue;
        };
        request.r#ref = Some(tx.make_ref(REQUESTS_KIND, &current.id, current.revision + 1));
        request.resolution = Some(v1::RequestResolution {
            actor_id: tx.actor.to_owned(),
            device_id: tx.device.to_owned(),
            resolved_at: Some(crate::clock::ts(tx.now)),
            answer: Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::Approval(
                    v1::ApprovalDecision::Deny as i32,
                )),
            }),
        });
        let source = request.source_id.clone();
        tx.put(request);
        let still_blocked = tx
            .rows::<v1::OwnerRequest>()
            .values()
            .any(|other| other.source_id == source && other.blocking && other.resolution.is_none());
        let needs_you = tx
            .get::<v1::Agent>(&source)
            .and_then(crate::state::agent_state)
            == Some(v1::AgentState::NeedsYou);
        if !still_blocked && needs_you {
            crate::mission::set_agent_state(tx, &source, v1::AgentState::Running)?;
            crate::mission::waves::enqueue_system_wake(
                tx,
                &source,
                &format!("browser_binding_revoked:{}", current.id),
                format!(
                    "Browser approval {} was withdrawn: binding {binding_id} was revoked. Bind the tab again.",
                    current.id
                ),
                None,
            )?;
        }
        if let Some(mission_id) = crate::mission::mission_of_agent(tx.state(), &source) {
            crate::mission::refresh_mission(tx, &mission_id);
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PolicyRow {
    binding_id: String,
    actor: String,
    mission_id: String,
    profile_id: String,
    tab_id: String,
    frame_id: String,
    document_id: String,
    origin: String,
    attachment: String,
    approval: String,
    created_at_ms: i64,
    revoked_at_ms: Option<i64>,
}

impl PolicyRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            binding_id: row.get(0)?,
            actor: row.get(1)?,
            mission_id: row.get(2)?,
            profile_id: row.get(3)?,
            tab_id: row.get(4)?,
            frame_id: row.get(5)?,
            document_id: row.get(6)?,
            origin: row.get(7)?,
            attachment: row.get(8)?,
            approval: row.get(9)?,
            created_at_ms: row.get(10)?,
            revoked_at_ms: row.get(11)?,
        })
    }

    fn load(sql: &Connection, binding_id: &str) -> rusqlite::Result<Option<Self>> {
        sql.query_row(
            &format!("SELECT {COLUMNS} FROM browser_tab_policies WHERE binding_id = ?1"),
            params![binding_id],
            Self::read,
        )
        .optional()
    }

    fn to_wire(&self, environment_id: &str) -> v1::BrowserTabBinding {
        let attachment = match self.attachment.as_str() {
            USER_ATTACHED_ATTACHMENT => v1::BrowserTabAttachment::UserAttached,
            _ => v1::BrowserTabAttachment::AkortTabGroup,
        };
        v1::BrowserTabBinding {
            r#ref: Some(v1::Ref {
                kind: BINDING_REF_KIND.into(),
                id: self.binding_id.clone(),
                revision: BINDING_REVISION,
                environment_id: environment_id.into(),
            }),
            actor_id: self.actor.clone(),
            mission_id: self.mission_id.clone(),
            profile_id: self.profile_id.clone(),
            tab_id: self.tab_id.clone(),
            frame_id: self.frame_id.clone(),
            document_id: self.document_id.clone(),
            origin: self.origin.clone(),
            attachment: Some(attachment as i32),
            external_origin_approval: Some(approval_from_column(&self.approval) as i32),
        }
    }

    /// The first non-origin identity field that differs from `binding`; origin is judged separately.
    fn identity_mismatch(&self, binding: &v1::BrowserTabBinding) -> Option<&'static str> {
        let stored = [
            &self.actor,
            &self.mission_id,
            &self.profile_id,
            &self.tab_id,
            &self.frame_id,
            &self.document_id,
        ];
        identity_fields(binding)
            .into_iter()
            .zip(stored)
            .find(|((_, requested), stored)| requested != stored)
            .map(|((field, _), _)| field)
    }
}

fn approval_from_column(column: &str) -> v1::ExternalOriginApproval {
    match column {
        "pending" => v1::ExternalOriginApproval::Pending,
        "approved" => v1::ExternalOriginApproval::Approved,
        "denied" => v1::ExternalOriginApproval::Denied,
        _ => v1::ExternalOriginApproval::NotRequired,
    }
}

fn attachment_label(raw: i32) -> Option<&'static str> {
    v1::BrowserTabAttachment::try_from(raw)
        .ok()
        .map(|value| match value {
            v1::BrowserTabAttachment::AkortTabGroup => "akort_tab_group",
            v1::BrowserTabAttachment::UserAttached => USER_ATTACHED_ATTACHMENT,
        })
}

fn approval_label(raw: i32) -> Option<&'static str> {
    v1::ExternalOriginApproval::try_from(raw)
        .ok()
        .map(|value| match value {
            v1::ExternalOriginApproval::NotRequired => "not_required",
            v1::ExternalOriginApproval::Pending => "pending",
            v1::ExternalOriginApproval::Approved => "approved",
            v1::ExternalOriginApproval::Denied => "denied",
        })
}

/// A binding as the `PROTOCOL.md` identity tuple, shared by MCP results and host frames.
pub fn binding_json(binding: &v1::BrowserTabBinding) -> Value {
    let mut out = Map::new();
    if let Some(id) = binding
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
    {
        out.insert("binding_id".into(), id.into());
    }
    for (key, value) in identity_fields(binding) {
        out.insert(key.into(), value.into());
    }
    if let Some(label) = binding.attachment.and_then(attachment_label) {
        out.insert("attachment".into(), label.into());
    }
    if let Some(label) = binding.external_origin_approval.and_then(approval_label) {
        out.insert("external_origin_approval".into(), label.into());
    }
    Value::Object(out)
}

/// The `PROTOCOL.md` tool name: the enum name lowercased without `BROWSER_TOOL_`.
pub fn tool_wire_name(tool: v1::BrowserTool) -> String {
    let name = tool.as_str_name();
    name.strip_prefix("BROWSER_TOOL_")
        .unwrap_or(name)
        .to_ascii_lowercase()
}

fn environment_id(sql: &Connection) -> Result<String, DaemonError> {
    Ok(sql.query_row(
        "SELECT environment_id FROM environment WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}

fn unhex(text: &str) -> Option<String> {
    String::from_utf8(hex::decode(text).ok()?).ok()
}

pub fn list_tab_bindings(
    sql: &Connection,
    actor: &Actor,
    request: &v1::ListTabBindingsRequest,
) -> Result<v1::ListTabBindingsResponse, DaemonError> {
    if let Some(path) = sql.path().filter(|path| !path.is_empty()) {
        bridge_hub::ensure_started(Path::new(path));
    }
    let env = environment_id(sql)?;
    let window = request.window.as_ref();
    let requested_mission = window
        .and_then(|w| w.target.as_ref())
        .and_then(|t| t.mission_id.as_deref())
        .filter(|id| !id.is_empty());
    let (mission, profile, owner) = match &actor.kind {
        ActorKind::Agent {
            mission_id,
            agent_id,
            ..
        } => {
            if requested_mission.is_some_and(|requested| requested != mission_id) {
                return Err(DaemonError::Rejected(permission_denied()));
            }
            (Some(mission_id.as_str()), None, Some(agent_id.as_str()))
        }
        ActorKind::Bridge { profile_id, .. } => {
            (requested_mission, Some(profile_id.as_str()), None)
        }
        ActorKind::Owner | ActorKind::Device => (requested_mission, None, None),
    };
    let page = window.and_then(|w| w.page.as_ref());
    let size = page
        .map(|p| p.page_size as usize)
        .filter(|size| *size > 0)
        .unwrap_or(crate::paging::DEFAULT_PAGE_SIZE)
        .min(crate::paging::MAX_PAGE_SIZE);
    let scope = format!(
        "{:016x}",
        crate::clock::fnv64(&[
            b"browser_tab_policies".as_slice(),
            env.as_bytes(),
            mission.unwrap_or_default().as_bytes(),
            profile.unwrap_or_default().as_bytes(),
            owner.unwrap_or_default().as_bytes(),
        ])
    );
    let after = match page.map_or("", |p| p.page_token.as_str()) {
        "" => None,
        token => Some(
            token
                .split_once('.')
                .filter(|(hash, _)| *hash == scope)
                .and_then(|(_, rest)| rest.split_once('.'))
                .and_then(|(created, id)| Some((created.parse::<i64>().ok()?, unhex(id)?)))
                .ok_or_else(|| DaemonError::Invalid("malformed tab binding page_token".into()))?,
        ),
    };
    let (after_created, after_id) = match &after {
        Some((created, id)) => (Some(*created), Some(id.as_str())),
        None => (None, None),
    };
    let visible = match owner {
        Some(_) => agent_can_invoke_sql(),
        None => "(?2 IS NULL OR mission_id = ?2)".to_owned(),
    };
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM browser_tab_policies
         WHERE revoked_at_ms IS NULL
           AND {visible}
           AND (?3 IS NULL OR profile_id = ?3)
           AND (?4 IS NULL OR created_at_ms > ?4 OR (created_at_ms = ?4 AND binding_id > ?5))
         ORDER BY created_at_ms ASC, binding_id ASC LIMIT ?6"
    ))?;
    let rows = stmt
        .query_map(
            params![
                owner,
                mission,
                profile,
                after_created,
                after_id,
                (size + 1) as i64
            ],
            PolicyRow::read,
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = rows.len() > size;
    let shown = &rows[..rows.len().min(size)];
    let next_page_token = match (has_more, shown.last()) {
        (true, Some(last)) => format!(
            "{scope}.{}.{}",
            last.created_at_ms,
            hex::encode(&last.binding_id)
        ),
        _ => String::new(),
    };
    Ok(v1::ListTabBindingsResponse {
        rows: shown.iter().map(|row| row.to_wire(&env)).collect(),
        page: Some(v1::PageInfo {
            next_page_token,
            has_more,
            total_count_hint: None,
        }),
        at: Some(v1::Cursor {
            environment_id: env,
            ..Default::default()
        }),
    })
}

/// A validated `InvokeBrowserTool` envelope; `arguments` carries the normalized destination.
struct ToolRequest {
    call_id: String,
    tool: v1::BrowserTool,
    /// `(binding_id, binding)`; only an agent's call may lack it, and the gate answers that with a prompt.
    bound: Option<(String, v1::BrowserTabBinding)>,
    arguments: Map<String, Value>,
    target_origin: Option<String>,
}

fn string_argument(arguments: &Map<String, Value>, key: &str) -> Result<Option<String>, Status> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(Status::invalid_argument(format!(
            "arguments.{key} must be a string"
        ))),
    }
}

/// Every extra destination key must resolve to `expected`; mismatches name the key, never the raw URL.
fn reject_conflicts(
    arguments: &Map<String, Value>,
    keys: &[&str],
    expected: &str,
    binding_origin: &str,
) -> Result<(), Status> {
    for key in keys {
        if let Some(raw) = string_argument(arguments, key)?
            && origin::resolved_origin(&raw, binding_origin).as_deref() != Some(expected)
        {
            return Err(Status::invalid_argument(format!(
                "arguments.{key} conflicts with the call's destination origin"
            )));
        }
    }
    Ok(())
}

fn bare_target(arguments: &Map<String, Value>) -> Result<Option<String>, Status> {
    string_argument(arguments, "target_origin")?
        .map(|raw| {
            origin::bare_origin(&raw).ok_or_else(|| {
                Status::invalid_argument("arguments.target_origin must be a bare http(s) origin")
            })
        })
        .transpose()
}

/// An unbound call's first absolute destination origin, so only arguments no binding could satisfy are refused.
fn assumed_origin(arguments: &Map<String, Value>) -> String {
    ["target_origin", "url", "origin", "href"]
        .into_iter()
        .filter_map(|key| arguments.get(key)?.as_str())
        .filter_map(|raw| origin::resolved_origin(raw.trim(), ""))
        .find(|origin| !origin.is_empty())
        .unwrap_or_default()
}

/// Validates the one destination each tool reads (`apps/browser-extension/src/core/tools.ts`), writes
/// it back canonicalized, and returns its origin so approval and execution judge the same target.
fn normalize_destination(
    tool: v1::BrowserTool,
    binding_origin: &str,
    arguments: &mut Map<String, Value>,
) -> Result<Option<String>, Status> {
    use v1::BrowserTool as T;
    match tool {
        T::Navigate | T::TabsCreate => {
            const EXTRA: [&str; 3] = ["target_origin", "origin", "href"];
            let Some(raw) = string_argument(arguments, "url")? else {
                if tool == T::Navigate {
                    return Err(Status::invalid_argument(
                        "arguments.url is required for navigate",
                    ));
                }
                if EXTRA.iter().any(|key| arguments.contains_key(*key)) {
                    return Err(Status::invalid_argument(
                        "tabs_create takes its destination only from arguments.url",
                    ));
                }
                return Ok(None);
            };
            let (url, target) = origin::canonical_destination(&raw).ok_or_else(|| {
                Status::invalid_argument(
                    "arguments.url must be an absolute http(s) URL without credentials",
                )
            })?;
            reject_conflicts(arguments, &EXTRA, &target, binding_origin)?;
            for key in EXTRA {
                arguments.remove(key);
            }
            arguments.insert("url".into(), url.into());
            Ok(Some(target))
        }
        T::JavascriptTool => {
            const EXTRA: [&str; 3] = ["url", "origin", "href"];
            let target = bare_target(arguments)?;
            let expected = target.as_deref().unwrap_or(binding_origin);
            reject_conflicts(arguments, &EXTRA, expected, binding_origin)?;
            for key in EXTRA {
                arguments.remove(key);
            }
            if let Some(target) = &target {
                arguments.insert("target_origin".into(), target.clone().into());
            }
            Ok(target)
        }
        T::FormInput | T::Computer | T::UploadImage | T::ResizeWindow => {
            let target = bare_target(arguments)?;
            let expected = target.as_deref().unwrap_or(binding_origin);
            reject_conflicts(
                arguments,
                &["url", "origin", "href"],
                expected,
                binding_origin,
            )?;
            if let Some(target) = &target {
                arguments.insert("target_origin".into(), target.clone().into());
            }
            Ok(target)
        }
        _ => Ok(None),
    }
}

/// The validated binding and its id; `Ok(None)` when `optional` and the identity is absent or incomplete.
fn parse_binding(
    binding: Option<v1::BrowserTabBinding>,
    optional: bool,
) -> Result<Option<(String, v1::BrowserTabBinding)>, Status> {
    let incomplete = |message: String| match optional {
        true => Ok(None),
        false => Err(Status::invalid_argument(message)),
    };
    let Some(mut binding) = binding else {
        return incomplete("binding is required".into());
    };
    let missing = missing_identity(&binding);
    if let Some(field) = missing
        && !optional
    {
        return incomplete(format!("binding.{field} is required"));
    }
    if !binding.origin.trim().is_empty() {
        akort_proto::validate_browser_origin("binding.origin", &binding.origin)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
    }
    akort_proto::optional_enum::<v1::BrowserTabAttachment>(
        "binding.attachment",
        binding.attachment,
    )
    .and_then(|_| {
        akort_proto::optional_enum::<v1::ExternalOriginApproval>(
            "binding.external_origin_approval",
            binding.external_origin_approval,
        )
    })
    .map_err(|e| Status::invalid_argument(e.to_string()))?;
    if missing.is_some() {
        return Ok(None);
    }
    let Some(binding_id) = binding
        .r#ref
        .as_ref()
        .map(|r| r.id.trim().to_owned())
        .filter(|id| !id.is_empty())
    else {
        return incomplete("binding.ref.id is required".into());
    };
    binding.origin = canonical_origin(&binding.origin);
    Ok(Some((binding_id, binding)))
}

fn parse_tool_request(
    request: v1::BrowserToolRequest,
    binding_optional: bool,
) -> Result<ToolRequest, Status> {
    let bad = |message: String| Status::invalid_argument(message);
    if request.call_id.trim().is_empty() {
        return Err(bad("call_id is required".into()));
    }
    let tool = akort_proto::require_enum::<v1::BrowserTool>("tool", request.tool)
        .map_err(|e| bad(e.to_string()))?;
    let bound = parse_binding(request.binding, binding_optional)?;
    let mut arguments = match request.arguments_json.trim() {
        "" => Map::new(),
        raw => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(map)) => map,
            _ => return Err(bad("arguments_json must be a JSON object".into())),
        },
    };
    let binding_origin = match &bound {
        Some((_, binding)) => binding.origin.clone(),
        None => assumed_origin(&arguments),
    };
    let target_origin = normalize_destination(tool, &binding_origin, &mut arguments)?;
    Ok(ToolRequest {
        call_id: request.call_id,
        tool,
        bound,
        arguments,
        target_origin,
    })
}

/// The bridge token record if it exists and is live at `now_ms`; revocation outranks expiry.
pub(crate) fn live_bridge_record(
    sql: &Connection,
    token_id: &str,
    now_ms: i64,
) -> Result<BridgeTokenRecord, Status> {
    let record = crate::ipc::lookup_bridge_token(sql, token_id)
        .map_err(|_| Status::internal("bridge token lookup failed"))?
        .ok_or_else(|| Status::unauthenticated("unknown bridge token"))?;
    crate::authz::check_bridge_token_live(&record, now_ms)?;
    Ok(record)
}

/// Role policy at the service boundary, so gRPC and MCP agents get the same `akort.browser` access.
fn authorize_role(sql: &Connection, role_key: &str, tool: v1::BrowserTool) -> Result<(), Status> {
    let access = crate::authz::effective_role_class(sql, role_key)
        .and_then(|role| crate::mcp::catalog::tool_access(role, McpTool::Browser));
    match access {
        None => Err(Status::permission_denied(
            "role cannot invoke browser tools",
        )),
        Some(Access::ReadOnly | Access::ReadOnlyGrantable) if is_mutating(tool) => Err(
            Status::permission_denied("read-only role cannot invoke mutating browser tool"),
        ),
        Some(_) => Ok(()),
    }
}

fn tool_error(code: &str, message: impl Into<String>) -> v1::browser_tool_response::Outcome {
    v1::browser_tool_response::Outcome::Error(v1::BrowserToolError {
        code: code.into(),
        message: message.into(),
    })
}

/// What the gate transaction decided for one call.
enum Gate {
    Execute(v1::BrowserTabBinding),
    Answer(v1::browser_tool_response::Outcome),
}

/// The native messaging host name and where `native-manifests.mjs` installs it on this platform.
fn native_host_setup_hint() -> String {
    let (chrome, firefox) = if cfg!(windows) {
        (
            r"HKCU\Software\Google\Chrome\NativeMessagingHosts\dev.akort.browser_host",
            r"HKCU\Software\Mozilla\NativeMessagingHosts\dev.akort.browser_host",
        )
    } else if cfg!(target_os = "macos") {
        (
            "~/Library/Application Support/Google/Chrome/NativeMessagingHosts/dev.akort.browser_host.json",
            "~/Library/Application Support/Mozilla/NativeMessagingHosts/dev.akort.browser_host.json",
        )
    } else {
        (
            "~/.config/google-chrome/NativeMessagingHosts/dev.akort.browser_host.json",
            "~/.mozilla/native-messaging-hosts/dev.akort.browser_host.json",
        )
    };
    format!("dev.akort.browser_host\nChrome: {chrome}\nFirefox: {firefox}")
}

fn prompt_detail(label: &str, value: String) -> v1::PromptDetail {
    v1::PromptDetail {
        label: label.into(),
        value,
        monospace: true,
    }
}

fn resolve_action(action_id: &str, label: &str, style: v1::PromptActionStyle) -> v1::PromptAction {
    v1::PromptAction {
        action_id: action_id.into(),
        label: label.into(),
        style: Some(style as i32),
        behavior: Some(v1::prompt_action::Behavior::Resolve(true)),
        keeps_open: false,
    }
}

/// Owner prompts for one agent call, with host reachability sampled before the gate transaction.
struct AgentPrompts {
    source_id: String,
    tool: String,
    extension_key: String,
    tab_key: String,
    endpoint: String,
    host_reachable: bool,
    profile_reachable: bool,
}

impl AgentPrompts {
    /// `None` for owner, device and bridge callers, which never raise a prompt.
    fn for_call(daemon: &AkortDaemon, actor: &Actor, call: &ToolRequest) -> Option<Self> {
        let ActorKind::Agent { mission_id, .. } = &actor.kind else {
            return None;
        };
        let has_executor = executor::executor_for(daemon).is_some();
        let endpoint = bridge_endpoint(daemon.state_dir()).unwrap_or_else(|error| {
            tracing::warn!(%error, "browser bridge endpoint unresolved; the prompt shows the socket name");
            BRIDGE_SOCKET_FILE.into()
        });
        Some(Self {
            source_id: actor.principal.clone(),
            tool: tool_wire_name(call.tool),
            extension_key: format!("{EXTENSION_MISSING_CATEGORY}:{mission_id}"),
            tab_key: format!("{NO_TAB_ATTACHED_CATEGORY}:{mission_id}"),
            endpoint,
            host_reachable: has_executor || bridge_hub::has_connected_host(daemon),
            profile_reachable: has_executor
                || call.bound.as_ref().is_some_and(|(_, binding)| {
                    bridge_hub::has_connected_profile(daemon, &binding.profile_id)
                }),
        })
    }

    fn denied(&self, tx: &Tx) -> bool {
        is_denied_for_dedup_keys(
            tx,
            &[self.extension_key.clone(), self.tab_key.clone()],
            DENY_ACTION,
        )
    }

    fn extension_missing(&self, tx: &mut Tx) -> Result<Gate, Rejection> {
        use v1::PromptActionStyle as Style;
        let setup = v1::PromptAction {
            action_id: "setup_extension".into(),
            label: "Set up extension".into(),
            style: Some(Style::Primary as i32),
            behavior: Some(v1::prompt_action::Behavior::NavigateRoute(
                "settings:tools#browser".into(),
            )),
            keeps_open: true,
        };
        self.emit(
            tx,
            &self.extension_key,
            EXTENSION_MISSING_CATEGORY,
            "Browser extension isn't connected",
            format!(
                "An agent wants to run {}. Akort has no built-in browser: it uses your own Chrome or Firefox through the Akort extension. Install and connect the extension in Settings -> Tools, then click Retry.",
                self.tool
            ),
            vec![
                prompt_detail("Tool", self.tool.clone()),
                prompt_detail("Bridge endpoint", self.endpoint.clone()),
                prompt_detail("Native host", native_host_setup_hint()),
            ],
            vec![
                setup,
                resolve_action(RETRY_ACTION, "Retry", Style::Secondary),
                resolve_action(DENY_ACTION, "Deny", Style::Danger),
            ],
        )
    }

    fn no_tab_attached(&self, tx: &mut Tx) -> Result<Gate, Rejection> {
        use v1::PromptActionStyle as Style;
        self.emit(
            tx,
            &self.tab_key,
            NO_TAB_ATTACHED_CATEGORY,
            "No browser tab attached",
            format!(
                "An agent wants to run {}, but it has no attached tab. Open the Akort extension popup in your browser, attach a tab, then click Retry.",
                self.tool
            ),
            vec![prompt_detail("Tool", self.tool.clone())],
            vec![
                resolve_action(RETRY_ACTION, "Retry", Style::Primary),
                resolve_action(DENY_ACTION, "Deny", Style::Ghost),
            ],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit(
        &self,
        tx: &mut Tx,
        dedup_key: &str,
        category: &str,
        title: &str,
        body: String,
        details: Vec<v1::PromptDetail>,
        actions: Vec<v1::PromptAction>,
    ) -> Result<Gate, Rejection> {
        let reference = emit_or_reuse_action_prompt(
            tx,
            ActionPromptSpec {
                dedup_key: dedup_key.into(),
                category: category.into(),
                severity: v1::PromptSeverity::ActionRequired,
                surface: v1::PromptSurface::NeedsYou,
                title: title.into(),
                body,
                details,
                actions,
                blocking: true,
                source_id: self.source_id.clone(),
                origin: v1::RequestOrigin::OwnerEscalation,
            },
        )?;
        Ok(Gate::Answer(
            v1::browser_tool_response::Outcome::ApprovalRequest(reference),
        ))
    }
}

enum OriginVerdict {
    Denied,
    Scope,
    Once(String),
    Waiting(v1::Ref),
}

fn consumed_key(request_id: &str) -> String {
    format!("{APPROVAL_CONSUMED_PREFIX}{request_id}")
}

/// `Deny` is final for `(source, binding, target)`, `AllowScope` covers every tool there, and
/// `AllowOnce` covers one unconsumed call of the approved tool.
fn origin_verdict(
    tx: &Tx,
    binding_id: &str,
    source_id: &str,
    tool: v1::BrowserTool,
    target_origin: &str,
) -> Result<Option<OriginVerdict>, Rejection> {
    let (mut denied, mut scope, mut once, mut waiting) = (false, false, None, None);
    for request in tx.rows::<v1::OwnerRequest>().values() {
        let Some((body, id)) = browser_body_binding(request) else {
            continue;
        };
        if id != binding_id || request.source_id != source_id || body.target_origin != target_origin
        {
            continue;
        }
        let Some(resolution) = &request.resolution else {
            waiting.get_or_insert_with(|| request.r#ref.clone().unwrap_or_default());
            continue;
        };
        let decision = match resolution.answer.as_ref().and_then(|a| a.answer.as_ref()) {
            Some(v1::request_answer::Answer::Approval(raw)) => {
                v1::ApprovalDecision::try_from(*raw).ok()
            }
            _ => None,
        };
        match decision {
            Some(v1::ApprovalDecision::AllowScope) => scope = true,
            Some(v1::ApprovalDecision::AllowOnce) => {
                let request_id = request
                    .r#ref
                    .as_ref()
                    .map(|r| r.id.clone())
                    .unwrap_or_default();
                let spent = crate::storage::read_meta(tx.sql, &consumed_key(&request_id))
                    .map_err(store_failure)?
                    .is_some();
                if body.tool == Some(tool as i32) && !spent && once.is_none() {
                    once = Some(request_id);
                }
            }
            _ => denied = true,
        }
    }
    Ok(if denied {
        Some(OriginVerdict::Denied)
    } else if scope {
        Some(OriginVerdict::Scope)
    } else if let Some(request_id) = once {
        Some(OriginVerdict::Once(request_id))
    } else {
        waiting.map(OriginVerdict::Waiting)
    })
}

fn settle_binding_approval(tx: &Tx, row: &PolicyRow, decided: &str) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "UPDATE browser_tab_policies SET external_origin_approval = ?1
             WHERE binding_id = ?2 AND external_origin_approval = 'pending' AND revoked_at_ms IS NULL",
            params![decided, row.binding_id],
        )
        .map(drop)
        .map_err(store_failure)
}

fn truncate_utf8(text: &mut String, max_bytes: usize) {
    if text.len() > max_bytes {
        let mut end = max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// Who a paused call belongs to: the invoking agent, else the binding's own actor.
fn approval_source<'a>(actor: &'a Actor, row: &'a PolicyRow) -> (&'a str, &'a str) {
    match &actor.kind {
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => (agent_id.as_str(), mission_id.as_str()),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => {
            (row.actor.as_str(), row.mission_id.as_str())
        }
    }
}

fn request_origin_approval(
    tx: &mut Tx,
    row: &PolicyRow,
    (source_id, source_mission_id): (&str, &str),
    tool: v1::BrowserTool,
    target_origin: &str,
) -> Result<v1::Ref, Rejection> {
    let request_id = tx.next_id("browser-origin");
    let reference = tx.make_ref(REQUESTS_KIND, &request_id, 1);
    let role = tx
        .get::<v1::Agent>(source_id)
        .map(|agent| agent.role_key.clone());
    let mut request = v1::OwnerRequest {
        r#ref: Some(reference.clone()),
        source_id: source_id.to_owned(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        route_ref: Some(tx.make_ref(BINDING_REF_KIND, &row.binding_id, BINDING_REVISION)),
        blocking: true,
        created_at: Some(crate::clock::ts(tx.now)),
        body: Some(v1::owner_request::Body::BrowserOrigin(
            v1::BrowserOriginApprovalBody {
                binding: Some(row.to_wire(tx.env)),
                tool: Some(tool as i32),
                target_origin: target_origin.to_owned(),
                summary: format!(
                    "{source_id} wants to run {} against {target_origin} from tab {} ({})",
                    tool_wire_name(tool),
                    row.tab_id,
                    row.origin
                ),
            },
        )),
        resolution: None,
        source_mission_id: Some(source_mission_id.to_owned()),
        source_mission_title: None,
        source_agent_title: None,
        source_agent_role: role,
    };
    let overflow = estimate_origin_request_row_bytes(&request)
        .saturating_sub(MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES);
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = &mut request.body
        && overflow > 0
    {
        let keep = body.summary.len().saturating_sub(overflow);
        truncate_utf8(&mut body.summary, keep);
    }
    if estimate_origin_request_row_bytes(&request) > MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES {
        return Err(invalid());
    }
    tx.put(request);
    let live = tx
        .get::<v1::Agent>(source_id)
        .and_then(crate::state::agent_state)
        .is_some_and(|state| {
            !matches!(
                state,
                v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped
            )
        });
    if live {
        crate::mission::set_agent_state(tx, source_id, v1::AgentState::NeedsYou)?;
    }
    if let Some(mission_id) = crate::mission::mission_of_agent(tx.state(), source_id) {
        crate::mission::refresh_mission(tx, &mission_id);
    }
    Ok(reference)
}

/// Answers a call with no live binding; only an agent without any usable tab raises the prompt.
fn answer_unbound(
    tx: &mut Tx,
    actor: &Actor,
    call: &ToolRequest,
    prompts: Option<&AgentPrompts>,
) -> Result<Gate, Rejection> {
    if let ActorKind::Agent {
        agent_id,
        mission_id,
        ..
    } = &actor.kind
        && has_live_binding_for_agent(tx.sql, agent_id, mission_id)?
    {
        return Ok(Gate::Answer(match call.bound {
            Some(_) => tool_error(
                "not_bound",
                "browser binding is not live; call list_bindings to select an attached tab",
            ),
            None => tool_error(
                "binding_required",
                "a browser tab is attached; call list_bindings and pass one of the live bindings",
            ),
        }));
    }
    match prompts {
        Some(prompts) => prompts.no_tab_attached(tx),
        None => Ok(Gate::Answer(tool_error(
            "not_bound",
            "browser binding is not live; bind the tab again",
        ))),
    }
}

/// Caller credential, role, stored-row ownership and the identity tuple are all checked before
/// anything is written; only a caller that also owns the binding may revoke it on an origin change.
fn gate(
    tx: &mut Tx,
    actor: &Actor,
    call: &ToolRequest,
    prompts: Option<&AgentPrompts>,
) -> Result<Result<Gate, Status>, Rejection> {
    match &actor.kind {
        ActorKind::Bridge { token_id, .. } => {
            if let Err(status) = live_bridge_record(tx.sql, token_id, tx.now.timestamp_millis()) {
                return Ok(Err(status));
            }
        }
        ActorKind::Agent { role_key, .. } => {
            if let Err(status) = authorize_role(tx.sql, role_key, call.tool) {
                return Ok(Err(status));
            }
        }
        ActorKind::Owner | ActorKind::Device => {}
    }
    if let Some(prompts) = prompts {
        if prompts.denied(tx) {
            return Ok(Ok(Gate::Answer(tool_error(
                "approval_denied",
                "the owner denied browser access for this mission",
            ))));
        }
        if !prompts.host_reachable {
            return prompts.extension_missing(tx).map(Ok);
        }
    }
    let live = match &call.bound {
        Some((binding_id, binding)) => PolicyRow::load(tx.sql, binding_id)
            .map_err(store_failure)?
            .filter(|row| row.revoked_at_ms.is_none())
            .map(|row| (row, binding)),
        None => None,
    };
    let Some((row, binding)) = live else {
        return answer_unbound(tx, actor, call, prompts).map(Ok);
    };
    if !caller_can_invoke(actor, &row) {
        return Ok(Err(Status::permission_denied(
            "browser binding belongs to another browser profile, agent or mission",
        )));
    }
    if let Some(field) = row.identity_mismatch(binding) {
        return Ok(Ok(Gate::Answer(tool_error(
            "identity_mismatch",
            format!("binding {field} does not match the bound tab"),
        ))));
    }
    if binding.origin != row.origin {
        if !caller_owns(actor, &row) {
            return Ok(Ok(Gate::Answer(tool_error(
                "identity_mismatch",
                "binding origin does not match the attached tab; call list_bindings again",
            ))));
        }
        retire(tx, &row)?;
        let marker = serde_json::json!({ "prior_origin": row.origin }).to_string();
        crate::storage::set_meta(
            tx.sql,
            &origin_changed_key(&row.actor, &row.mission_id, &row.profile_id, &row.tab_id),
            &marker,
        )
        .map_err(store_failure)?;
        return Ok(Ok(Gate::Answer(tool_error(
            "identity_mismatch",
            "binding origin changed; prior binding invalidated and fresh approval is required",
        ))));
    }
    if let Some(prompts) = prompts
        && !prompts.profile_reachable
    {
        return prompts.extension_missing(tx).map(Ok);
    }
    gate_origin(tx, actor, row, call).map(Ok)
}

fn gate_origin(
    tx: &mut Tx,
    actor: &Actor,
    row: PolicyRow,
    call: &ToolRequest,
) -> Result<Gate, Rejection> {
    let approval = approval_from_column(&row.approval);
    if !is_mutating(call.tool) {
        return Ok(Gate::Execute(row.to_wire(tx.env)));
    }
    if approval == v1::ExternalOriginApproval::Denied {
        return Ok(Gate::Answer(tool_error(
            "approval_denied",
            "the owner denied this binding's origin",
        )));
    }
    let target = call
        .target_origin
        .clone()
        .unwrap_or_else(|| row.origin.clone());
    let external = target != row.origin;
    if !external && approval != v1::ExternalOriginApproval::Pending {
        return Ok(Gate::Execute(row.to_wire(tx.env)));
    }
    let source = approval_source(actor, &row);
    match origin_verdict(tx, &row.binding_id, source.0, call.tool, &target)? {
        Some(verdict @ (OriginVerdict::Scope | OriginVerdict::Once(_))) => {
            if let OriginVerdict::Once(request_id) = &verdict {
                crate::storage::set_meta(tx.sql, &consumed_key(request_id), "1")
                    .map_err(store_failure)?;
            }
            if !external && matches!(verdict, OriginVerdict::Scope) {
                settle_binding_approval(tx, &row, "approved")?;
                clear_origin_changed(tx.sql, &row)?;
            }
            let row = PolicyRow::load(tx.sql, &row.binding_id)
                .map_err(store_failure)?
                .unwrap_or(row);
            Ok(Gate::Execute(row.to_wire(tx.env)))
        }
        Some(OriginVerdict::Denied) => {
            if !external {
                settle_binding_approval(tx, &row, "denied")?;
            }
            Ok(Gate::Answer(tool_error(
                "approval_denied",
                format!(
                    "the owner denied {} against {target}",
                    tool_wire_name(call.tool)
                ),
            )))
        }
        Some(OriginVerdict::Waiting(reference)) => Ok(Gate::Answer(
            v1::browser_tool_response::Outcome::ApprovalRequest(reference),
        )),
        None => {
            let reference = request_origin_approval(tx, &row, source, call.tool, &target)?;
            Ok(Gate::Answer(
                v1::browser_tool_response::Outcome::ApprovalRequest(reference),
            ))
        }
    }
}

/// Runs a cleared call: a registered test executor, else the connected `akort-browser-host`.
async fn execute(
    daemon: &AkortDaemon,
    call: BrowserToolCall,
) -> (v1::browser_tool_response::Outcome, Vec<v1::Attachment>) {
    let include_sensitive = redact::include_sensitive(&call.arguments);
    let tool = call.tool;
    let executed = match executor::executor_for(daemon) {
        Some(executor) => executor
            .execute(call)
            .await
            .map(|result| bridge_hub::HostReply {
                result,
                attachments: Vec::new(),
            }),
        None => {
            let profile_id = call.binding.profile_id.clone();
            bridge_hub::dispatch(daemon, &profile_id, &call)
                .await
                .unwrap_or_else(|| {
                    Err(v1::BrowserToolError {
                        code: "tool_unavailable".into(),
                        message: format!(
                            "no connected browser extension host for profile {profile_id}"
                        ),
                    })
                })
        }
    };
    match executed {
        Ok(mut reply) => {
            if tool == v1::BrowserTool::ReadNetworkRequests && !include_sensitive {
                redact::redact_network_result(&mut reply.result);
            }
            (
                v1::browser_tool_response::Outcome::ResultJson(reply.result.to_string()),
                reply.attachments,
            )
        }
        Err(error) => (v1::browser_tool_response::Outcome::Error(error), Vec::new()),
    }
}

pub async fn invoke_browser_tool(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: v1::BrowserToolRequest,
) -> Result<v1::BrowserToolResponse, Status> {
    bridge_hub::ensure_ready(daemon).await;
    let binding_optional = matches!(actor.kind, ActorKind::Agent { .. });
    let call = parse_tool_request(request, binding_optional)?;
    let prompts = AgentPrompts::for_call(daemon, actor, &call);
    let gate_actor = actor.clone();
    let (call, decided) = daemon
        .host(move |tx| {
            gate(tx, &gate_actor, &call, prompts.as_ref()).map(|decided| (call, decided))
        })
        .await?
        .map_err(|_| Status::internal("browser binding store failed"))?;
    let (outcome, attachments) = match decided? {
        Gate::Answer(outcome) => (outcome, Vec::new()),
        Gate::Execute(binding) => {
            execute(
                daemon,
                BrowserToolCall {
                    call_id: call.call_id.clone(),
                    tool: call.tool,
                    binding,
                    arguments: call.arguments,
                },
            )
            .await
        }
    };
    Ok(v1::BrowserToolResponse {
        call_id: call.call_id,
        outcome: Some(outcome),
        attachments,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    #[test]
    fn row_estimates_match_the_client_budgets() {
        let binding = v1::BrowserTabBinding {
            r#ref: Some(v1::Ref {
                kind: BINDING_REF_KIND.into(),
                id: "btb-1".into(),
                revision: 1,
                environment_id: "env".into(),
            }),
            actor_id: "agent".into(),
            mission_id: "mission".into(),
            profile_id: "default".into(),
            tab_id: "7".into(),
            frame_id: "0".into(),
            document_id: "doc".into(),
            origin: "https://a.test".into(),
            attachment: None,
            external_origin_approval: None,
        };
        assert_eq!(
            estimate_tab_binding_row_bytes(&binding),
            akort_client::estimate_tab_binding_row_bytes(&binding)
        );
        assert_eq!(
            MAX_TAB_BINDING_ROW_BYTES,
            akort_client::MAX_TAB_BINDING_ROW_BYTES
        );
        assert_eq!(
            MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES,
            akort_client::MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES
        );
        let request = v1::OwnerRequest {
            r#ref: binding.r#ref.clone(),
            source_id: "agent".into(),
            source_agent_role: Some("lead".into()),
            body: Some(v1::owner_request::Body::BrowserOrigin(
                v1::BrowserOriginApprovalBody {
                    binding: Some(binding),
                    tool: Some(v1::BrowserTool::Navigate as i32),
                    target_origin: "https://b.test".into(),
                    summary: "s".repeat(40),
                },
            )),
            ..Default::default()
        };
        assert_eq!(
            estimate_origin_request_row_bytes(&request),
            akort_client::estimate_owner_request_row_bytes(&request)
        );
    }

    #[test]
    fn destinations_are_validated_per_tool_and_written_back() {
        use v1::BrowserTool as T;
        let at = "https://app.test";
        let mut navigate = args(json!({ "url": "HTTPS://Evil.test:443/login?x=1" }));
        assert_eq!(
            normalize_destination(T::Navigate, at, &mut navigate).expect("navigate"),
            Some("https://evil.test".into())
        );
        assert_eq!(navigate["url"], "https://evil.test/login?x=1");

        let mut same = args(json!({ "url": "https://evil.test/a", "href": "https://evil.test/b" }));
        normalize_destination(T::Navigate, at, &mut same).expect("same-origin extra");
        assert!(!same.contains_key("href"), "extras are stripped");

        for (tool, bad) in [
            (T::Navigate, json!({})),
            (T::Navigate, json!({ "url": "/relative" })),
            (T::Navigate, json!({ "url": "https://u:p@evil.test/" })),
            (
                T::Navigate,
                json!({ "url": "https://app.test/", "target_origin": "https://evil.test" }),
            ),
            (
                T::Navigate,
                json!({ "url": "https://app.test/", "href": "https://evil.test/x" }),
            ),
            (T::TabsCreate, json!({ "url": "javascript:alert(1)" })),
            (T::TabsCreate, json!({ "origin": "https://evil.test" })),
            (
                T::JavascriptTool,
                json!({ "target_origin": "https://evil.test/path" }),
            ),
            (T::JavascriptTool, json!({ "url": "https://evil.test/" })),
            (
                T::JavascriptTool,
                json!({ "target_origin": "https://a.test", "href": "https://b.test" }),
            ),
            (T::FormInput, json!({ "url": "https://evil.test/" })),
            (T::Computer, json!({ "href": "https://evil.test/" })),
            (T::UploadImage, json!({ "target_origin": 7 })),
        ] {
            let mut arguments = args(bad.clone());
            assert_eq!(
                normalize_destination(tool, at, &mut arguments)
                    .expect_err("conflicting destination")
                    .code(),
                tonic::Code::InvalidArgument,
                "{tool:?} {bad}"
            );
        }
        let secret = "https://user:hunter2@evil.test/";
        let mut leaky = args(json!({ "url": secret }));
        let message = normalize_destination(T::Navigate, at, &mut leaky)
            .expect_err("credentials")
            .message()
            .to_owned();
        assert!(!message.contains("hunter2"), "{message}");

        let mut script = args(json!({ "target_origin": "HTTPS://Partner.test:443", "text": "1" }));
        assert_eq!(
            normalize_destination(T::JavascriptTool, at, &mut script).expect("script"),
            Some("https://partner.test".into())
        );
        assert_eq!(script["target_origin"], "https://partner.test");
        let mut form = args(json!({ "url": "/same-doc", "ref": "q" }));
        assert_eq!(
            normalize_destination(T::FormInput, at, &mut form).expect("relative is same-origin"),
            None
        );
        let mut read = args(json!({ "url": "https://anything.test" }));
        assert_eq!(
            normalize_destination(T::GetPageText, at, &mut read).expect("read"),
            None
        );
        assert_eq!(read["url"], "https://anything.test");
    }

    fn unbound(tool: v1::BrowserTool, arguments: &Value) -> Result<ToolRequest, Status> {
        parse_tool_request(
            v1::BrowserToolRequest {
                call_id: "c".into(),
                tool: Some(tool as i32),
                arguments_json: arguments.to_string(),
                ..Default::default()
            },
            true,
        )
    }

    #[test]
    fn unbound_calls_refuse_only_arguments_no_binding_could_satisfy() {
        use v1::BrowserTool as T;
        for (tool, bad) in [
            (T::Navigate, json!({})),
            (T::Navigate, json!({ "url": null })),
            (T::Navigate, json!({ "url": "  " })),
            (T::Navigate, json!({ "url": 7 })),
            (T::Navigate, json!({ "url": "/relative" })),
            (T::Navigate, json!({ "url": "javascript:alert(1)" })),
            (T::Navigate, json!({ "url": "file:///etc/passwd" })),
            (
                T::Navigate,
                json!({ "url": "https://a.test/", "href": "https://b.test/" }),
            ),
            (T::TabsCreate, json!({ "url": "javascript:alert(1)" })),
            (T::TabsCreate, json!({ "origin": "https://a.test" })),
            (T::JavascriptTool, json!({ "url": "file:///etc/passwd" })),
            (
                T::JavascriptTool,
                json!({ "target_origin": "https://a.test/path" }),
            ),
            (
                T::FormInput,
                json!({ "url": "https://a.test/", "href": "https://b.test/" }),
            ),
            (T::UploadImage, json!({ "target_origin": 7 })),
        ] {
            let refused = unbound(tool, &bad).err().map(|status| status.code());
            assert_eq!(
                refused,
                Some(tonic::Code::InvalidArgument),
                "{tool:?} {bad}"
            );
        }
        for (tool, good) in [
            (T::Navigate, json!({ "url": "https://a.test/x" })),
            (T::TabsCreate, json!({})),
            (T::JavascriptTool, json!({ "url": "https://a.test/x" })),
            (
                T::JavascriptTool,
                json!({ "target_origin": "https://a.test", "url": "/x" }),
            ),
            (T::FormInput, json!({ "url": "/same-doc", "ref": "q" })),
            (T::TabsContext, json!({})),
        ] {
            assert!(unbound(tool, &good).is_ok(), "{tool:?} {good}");
        }
    }

    #[test]
    fn agents_use_but_never_manage_owner_attached_tabs() {
        let agent = Actor::agent("token", "agent-a", "lead", "mission-a", 1, 1);
        let row = |actor: &str, mission: &str, attachment: &str| PolicyRow {
            binding_id: "btb-1".into(),
            actor: actor.into(),
            mission_id: mission.into(),
            profile_id: "default".into(),
            tab_id: "1".into(),
            frame_id: "0".into(),
            document_id: "doc".into(),
            origin: "https://a.test".into(),
            attachment: attachment.into(),
            approval: "not_required".into(),
            created_at_ms: 0,
            revoked_at_ms: None,
        };
        for (stored, owns, invokes) in [
            (row("agent-a", "mission-a", "akort_tab_group"), true, true),
            (row("owner", "user-attached", "user_attached"), false, true),
            (
                row("owner", "user-attached", "akort_tab_group"),
                false,
                false,
            ),
            (row("owner", "mission-a", "user_attached"), false, false),
            (
                row("agent-b", "user-attached", "user_attached"),
                false,
                false,
            ),
            (row("agent-b", "mission-a", "akort_tab_group"), false, false),
        ] {
            assert_eq!(caller_owns(&agent, &stored), owns, "{stored:?}");
            assert_eq!(caller_can_invoke(&agent, &stored), invokes, "{stored:?}");
        }
    }

    #[test]
    fn tool_wire_names_match_the_protocol() {
        assert_eq!(
            tool_wire_name(v1::BrowserTool::GetPageText),
            "get_page_text"
        );
        assert_eq!(
            tool_wire_name(v1::BrowserTool::ReadNetworkRequests),
            "read_network_requests"
        );
        let mutating: Vec<_> = MUTATING_TOOLS.iter().map(|t| tool_wire_name(*t)).collect();
        for name in crate::mcp::catalog::BROWSER_READ_ONLY_TOOLS {
            assert!(!mutating.contains(&name.to_owned()), "{name}");
        }
    }
}
