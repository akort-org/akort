use subtle::ConstantTimeEq;
use tonic::Status;

use crate::identity::{AGENT_TOKEN_PREFIX, BRIDGE_TOKEN_PREFIX};

pub fn constant_time_str_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

pub fn parse_agent_bearer(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix(AGENT_TOKEN_PREFIX)?;
    let (token_id, mac_hex) = rest.split_once(':')?;
    if token_id.is_empty()
        || mac_hex.is_empty()
        || mac_hex.contains(':')
        || !mac_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some((token_id, mac_hex))
}

pub fn parse_bridge_bearer(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix(BRIDGE_TOKEN_PREFIX)?;
    let (token_id, secret) = rest.split_once(':')?;
    let well_formed =
        |part: &str| !part.is_empty() && !part.contains(':') && !part.contains(char::is_whitespace);
    (well_formed(token_id) && well_formed(secret)).then_some((token_id, secret))
}

/// Revocation outranks expiry so a revoked bridge reports `PermissionDenied` either way.
pub fn check_bridge_token_live(
    record: &crate::ipc::BridgeTokenRecord,
    now_ms: i64,
) -> Result<(), Status> {
    if record.revoked {
        return Err(Status::permission_denied("bridge token revoked"));
    }
    if !record.is_live(now_ms) {
        return Err(Status::unauthenticated("bridge token expired"));
    }
    Ok(())
}
