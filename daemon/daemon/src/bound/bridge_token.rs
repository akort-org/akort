use akort_proto::v1;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::DaemonError;
use crate::ipc::{
    AdmittedBridgeMint, BRIDGE_PENDING_PREFIX, validate_mint_bridge_token, write_private_file,
};

/// `commands!` admit hook: for a fresh valid request only, mints the secret off the writer into a 0600 pending file.
pub(crate) async fn admit_mint_bridge_token(
    daemon: &AkortDaemon,
    actor: &Actor,
    req: &v1::MintBridgeTokenRequest,
) -> Result<AdmittedBridgeMint, DaemonError> {
    use rand::TryRngCore;
    if validate_mint_bridge_token(req).is_err() {
        return Ok(AdmittedBridgeMint::Skipped);
    }
    let Some(client_request_id) = req
        .meta
        .as_ref()
        .map(|meta| meta.client_request_id.as_str())
        .filter(|id| !id.is_empty())
    else {
        return Ok(AdmittedBridgeMint::Skipped);
    };
    if daemon
        .has_receipt_for_request(actor, client_request_id)
        .await?
    {
        return Ok(AdmittedBridgeMint::Skipped);
    }
    let token_id = uuid::Uuid::now_v7().to_string();
    let mut secret = zeroize::Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng
        .try_fill_bytes(secret.as_mut())
        .map_err(|error| DaemonError::Invalid(format!("os csprng failed: {error}")))?;
    let bearer = zeroize::Zeroizing::new(format!(
        "{}{token_id}:{}",
        crate::authz::BRIDGE_TOKEN_PREFIX,
        hex::encode(*secret)
    ));
    let digest_hex = crate::authz::token_digest_hex(&bearer);
    write_private_file(
        daemon.state_dir(),
        &format!("{BRIDGE_PENDING_PREFIX}{token_id}"),
        bearer.as_bytes(),
    )?;
    Ok(AdmittedBridgeMint::Staged {
        token_id,
        digest_hex,
    })
}

#[cfg(test)]
mod tests;
