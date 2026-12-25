use akort_proto::v1;
use rusqlite::{OptionalExtension, params};

use super::{Actor, AkortDaemon, Command as _};
use crate::error::{Rejection, invalid, issue, not_found};
use crate::routing::accounts::login_process::offers_login;
use crate::routing::accounts::{LoginAdmission, admit_login};
use crate::routing::cliproxy::cache_dir_key;
use crate::storage::{Accepted, Decision, Tx};

const MAX_ID_BYTES: usize = 256;
const MAX_ENDPOINT_BYTES: usize = 2048;
const MAX_TOPIC_BYTES: usize = 512;
const MAX_PUSH_TOKEN_BYTES: usize = 4096;
const MAX_PROVIDER_KEY_BYTES: usize = 64;
const MAX_CALLBACK_URI_BYTES: usize = 2048;

/// A loopback `http` callback whose authority is exactly the loopback host (optional port 1..=65535), or an `akort://` app link.
pub(super) fn is_valid_callback_uri(uri: &str) -> bool {
    if uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some(rest) = ["http://127.0.0.1", "http://localhost"]
        .iter()
        .find_map(|host| uri.strip_prefix(host))
    {
        if rest.is_empty() || rest.starts_with('/') {
            return true;
        }
        let Some(after_colon) = rest.strip_prefix(':') else {
            return false;
        };
        let port = after_colon
            .split_once('/')
            .map_or(after_colon, |(port, _)| port);
        return !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p >= 1);
    }
    let Some(rest) = uri.strip_prefix("akort://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

pub(super) fn bounded_text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

fn bounded_id(value: &str) -> bool {
    !value.is_empty() && bounded_text(value, MAX_ID_BYTES)
}

fn require(ok: bool) -> Result<(), Rejection> {
    if ok { Ok(()) } else { Err(invalid()) }
}

fn sql_failed(error: rusqlite::Error) -> Rejection {
    tracing::warn!(%error, "remediation sql failed");
    issue(v1::IssueCode::Unsupported)
}

/// The `Attachment` for one artifact ref, refused unless the stored artifact carries a verifiable digest.
fn resolve_attachment(tx: &Tx, reference: &v1::Ref) -> Result<v1::Attachment, Rejection> {
    require(
        reference.kind == "artifacts"
            && bounded_id(&reference.id)
            && (reference.environment_id.is_empty() || reference.environment_id == tx.env),
    )?;
    let artifact = tx.get::<v1::Artifact>(&reference.id);
    // Agents get one answer for missing and unreadable so the attach path is no existence oracle.
    if tx.device == crate::authz::agent_device_id(tx.actor) {
        let readable = crate::authz::canonical_agent_mission(tx.state(), tx.actor)
            .zip(artifact)
            .is_some_and(|(mission_id, artifact)| {
                crate::authz::artifact_readable_by_mission(
                    tx.state(),
                    Some(tx.transcripts()),
                    mission_id,
                    tx.actor,
                    artifact,
                )
            });
        if !readable {
            return Err(issue(v1::IssueCode::PermissionDenied));
        }
    }
    let artifact = artifact.ok_or_else(not_found)?;
    let sha256 = artifact
        .digest
        .strip_prefix("sha256:")
        .unwrap_or(&artifact.digest);
    akort_proto::validate_sha256("artifact.digest", sha256).map_err(|_| invalid())?;
    require(
        bounded_id(&artifact.media_type)
            && bounded_text(&artifact.source_revision, super::MAX_UPLOAD_FILENAME_BYTES),
    )?;
    Ok(v1::Attachment {
        id: reference.id.clone(),
        media_type: artifact.media_type.clone(),
        byte_size: artifact.size_bytes,
        sha256: sha256.to_owned(),
        name: artifact.source_revision.clone(),
        artifact: Some(tx.make_ref(
            "artifacts",
            &reference.id,
            artifact.r#ref.as_ref().map_or(1, |r| r.revision.max(1)),
        )),
        ..Default::default()
    })
}

pub(super) fn send_with_attachments(
    tx: &mut Tx,
    request: &v1::SendWithAttachmentsRequest,
) -> Decision {
    let send = request.send.as_ref().ok_or_else(invalid)?;
    let outer_target = request.meta.as_ref().and_then(|m| m.target.clone());
    if let Some(inner) = send.meta.as_ref()
        && inner.target.is_some()
        && inner.target != outer_target
    {
        return Err(invalid());
    }
    require(request.attachment_refs.len() <= akort_proto::MAX_ATTACHMENTS_PER_ITEM)?;
    let mut seen = std::collections::HashSet::new();
    require(
        request
            .attachment_refs
            .iter()
            .all(|reference| seen.insert(reference.id.as_str())),
    )?;
    let attachments = request
        .attachment_refs
        .iter()
        .map(|reference| resolve_attachment(tx, reference))
        .collect::<Result<Vec<_>, _>>()?;
    akort_proto::validate_attachments(&attachments).map_err(|_| invalid())?;
    let effective = v1::SendRequest {
        meta: request.meta.clone(),
        message_ref: send.message_ref.clone(),
        citations: send.citations.clone(),
        delivery_mode: send.delivery_mode,
        fresh_context: send.fresh_context,
        expected_turn_id: send.expected_turn_id.clone(),
    };
    crate::mission::send_with_attachments(tx, &effective, attachments)
}

/// The owner may register any device's slot; a paired device only its own authenticated `device_id`.
pub(super) async fn admit_push_token(
    _daemon: &super::AkortDaemon,
    actor: &super::Actor,
    request: &v1::RegisterPushTokenRequest,
) -> Result<(), Rejection> {
    match actor.kind {
        crate::authz::ActorKind::Owner => Ok(()),
        crate::authz::ActorKind::Device if request.device_id == actor.device => Ok(()),
        _ => Err(issue(v1::IssueCode::PermissionDenied)),
    }
}

pub(super) fn register_push_token(
    tx: &mut Tx,
    request: &v1::RegisterPushTokenRequest,
    admitted: Result<(), Rejection>,
) -> Decision {
    admitted?;
    require(bounded_id(&request.device_id))?;
    let endpoint = request.endpoint.as_deref().unwrap_or_default();
    let topic = request.topic.as_deref().unwrap_or_default();
    require(bounded_text(endpoint, MAX_ENDPOINT_BYTES) && bounded_text(topic, MAX_TOPIC_BYTES))?;
    let known_platform = matches!(request.platform.as_str(), "ios" | "android");
    let result = Some(tx.make_ref("push_tokens", &request.device_id, 1));
    if request.unregister {
        require(request.platform.is_empty() || known_platform)?;
        tx.sql()
            .execute(
                "DELETE FROM push_tokens WHERE device_id = ?1",
                params![request.device_id],
            )
            .map_err(sql_failed)?;
        return Ok(Accepted::completed(1, result));
    }
    require(
        known_platform
            && !request.token.is_empty()
            && bounded_text(&request.token, MAX_PUSH_TOKEN_BYTES),
    )?;
    tx.sql()
        .execute(
            "INSERT INTO push_tokens
                 (device_id, platform, token_ciphertext_or_opaque, endpoint, topic, updated_at, owner_principal)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(device_id) DO UPDATE SET
                   platform = excluded.platform,
                   token_ciphertext_or_opaque = excluded.token_ciphertext_or_opaque,
                   endpoint = excluded.endpoint,
                   topic = excluded.topic,
                   updated_at = excluded.updated_at,
                   owner_principal = excluded.owner_principal",
            params![
                request.device_id,
                request.platform,
                request.token,
                endpoint,
                topic,
                tx.now.timestamp_millis().max(0),
                tx.actor,
            ],
        )
        .map_err(sql_failed)?;
    Ok(Accepted::completed(1, result))
}

fn admit_unnamed_login(tx: &Tx, provider: &str) -> Result<(), Rejection> {
    let state_dir = crate::scheduler::tx_state_dir(tx)
        .map(cache_dir_key)
        .ok_or_else(invalid)?;
    if !offers_login(&state_dir, &tx.state().providers, provider) {
        return Err(issue(v1::IssueCode::Unsupported));
    }
    Ok(())
}

/// What a launch must look like, whatever the ledger holds.
fn check_launch(request: &v1::LaunchLocalAccountLoginRequest) -> Result<(), Rejection> {
    let profile = request.login_profile.as_deref().unwrap_or_default();
    let callback = request.callback_uri.as_deref().unwrap_or_default();
    require(
        bounded_text(&request.source_id, MAX_ID_BYTES)
            && bounded_text(&request.provider_key, MAX_PROVIDER_KEY_BYTES)
            && bounded_text(profile, MAX_ID_BYTES)
            && bounded_text(callback, MAX_CALLBACK_URI_BYTES),
    )?;
    require(!request.source_id.is_empty() || !request.provider_key.is_empty())?;
    require(
        request.provider_key.is_empty()
            || akort_proto::ACCOUNT_PROVIDERS.contains(&request.provider_key.as_str()),
    )?;
    require(callback.is_empty() || is_valid_callback_uri(callback))
}

/// A launch that will be refused for its own fields must not end a sign-in that still waits.
pub(super) async fn admit_local_account_login(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::LaunchLocalAccountLoginRequest,
) -> LoginAdmission {
    match request.validate().is_ok() && check_launch(request).is_ok() {
        true => admit_login(daemon, actor, request).await,
        false => LoginAdmission::default(),
    }
}

pub(super) fn launch_local_account_login(
    tx: &mut Tx,
    request: &v1::LaunchLocalAccountLoginRequest,
    _admission: LoginAdmission,
) -> Decision {
    check_launch(request)?;
    let mut provider = request.provider_key.clone();
    if !request.source_id.is_empty() {
        let (source_provider, source_kind): (String, String) = tx
            .sql()
            .query_row(
                "SELECT provider, source_kind FROM account_sources WHERE account_id = ?1",
                params![request.source_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_failed)?
            .ok_or_else(not_found)?;
        require(
            source_kind == "local"
                && (request.provider_key.is_empty() || source_provider == request.provider_key),
        )?;
        provider = source_provider;
    }
    match request.account_name.as_deref() {
        Some(name) => {
            require(request.source_id.is_empty())?;
            crate::routing::accounts::admit_named_login(tx, &provider, name)?;
        }
        None => admit_unnamed_login(tx, &provider)?,
    }
    let session_id = tx.next_id("local-login");
    Ok(Accepted::intent(
        1,
        Some(tx.make_ref(crate::routing::accounts::LOGIN_SESSION_KIND, &session_id, 1)),
    ))
}

#[cfg(all(test, unix))]
mod tests;
