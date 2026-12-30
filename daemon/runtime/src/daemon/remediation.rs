use akort_proto::v1;
use rusqlite::params;

use super::{Actor, AkortDaemon, Command as _};
use crate::error::{Rejection, invalid, issue};
use crate::routing::accounts::{
    LoginAdmission, admit_login, admit_named_login, admit_renewal, ensure_login_offered,
};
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

/// The owner may register any device's slot; a paired device only its own authenticated `device_id`.
pub(super) async fn admit_push_token(
    _daemon: &super::AkortDaemon,
    actor: &super::Actor,
    request: &v1::RegisterPushTokenRequest,
) -> Result<(), Rejection> {
    match actor.kind {
        akort_daemon_authz::authz::ActorKind::Owner => Ok(()),
        akort_daemon_authz::authz::ActorKind::Device if request.device_id == actor.device => Ok(()),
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
    match (
        request.account_name.as_deref(),
        request.source_id.is_empty(),
    ) {
        (Some(name), true) => admit_named_login(tx, &request.provider_key, name)?,
        (Some(_), false) => return Err(invalid()),
        (None, true) => ensure_login_offered(tx, &request.provider_key).map(drop)?,
        (None, false) => admit_renewal(tx, request)?,
    }
    let session_id = tx.next_id("local-login");
    Ok(Accepted::intent(
        1,
        Some(tx.make_ref(crate::routing::accounts::LOGIN_SESSION_KIND, &session_id, 1)),
    ))
}

#[cfg(all(test, unix))]
mod tests;
