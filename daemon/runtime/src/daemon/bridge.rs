use std::path::{Path, PathBuf};

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon, PeerTransport};
use crate::error::DaemonError;
use crate::mesh;

/// Holds the bridge-mint lock until `bridge.token` is reconciled, even when the minting future is dropped.
struct BridgeMintLock {
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    state_dir: PathBuf,
    db_path: PathBuf,
}

impl BridgeMintLock {
    fn reconcile(mut self) -> Result<(), DaemonError> {
        let result = reconcile_bridge_files_at(&self.state_dir, &self.db_path);
        self.guard = None;
        result
    }
}

impl Drop for BridgeMintLock {
    fn drop(&mut self) {
        if self.guard.is_some()
            && let Err(error) = reconcile_bridge_files_at(&self.state_dir, &self.db_path)
        {
            tracing::warn!(%error, "bridge token reconcile after an abandoned mint failed");
        }
    }
}

/// Promotes the ledger's active bridge token file and sweeps every other pending secret.
pub(super) fn reconcile_bridge_files_at(
    state_dir: &Path,
    db_path: &Path,
) -> Result<(), DaemonError> {
    let reader = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let active_token_id = akort_daemon_kernel::ipc::current_active_bridge_token_id(&reader)?;
    drop(reader);
    akort_daemon_kernel::ipc::reconcile_bridge_token_files(state_dir, active_token_id.as_deref())
}

impl AkortDaemon {
    pub async fn mint_bridge_token(
        &self,
        actor: &Actor,
        request: v1::MintBridgeTokenRequest,
    ) -> Result<v1::MintBridgeTokenResponse, Status> {
        let local = mesh::ConnCtx::from_peer_transport(PeerTransport::InProcess);
        self.mint_bridge_token_from(actor, &local, request).await
    }

    /// Owner-only, serialized mint: submits, then reconciles `bridge.token` against the ledger's active token.
    pub async fn mint_bridge_token_from(
        &self,
        actor: &Actor,
        ctx: &mesh::ConnCtx,
        request: v1::MintBridgeTokenRequest,
    ) -> Result<v1::MintBridgeTokenResponse, Status> {
        if actor.kind != ActorKind::Owner {
            return Err(Status::permission_denied(
                "MintBridgeToken is restricted to the owner",
            ));
        }
        let state_dir = self.state_dir();
        let lock = BridgeMintLock {
            guard: Some(self.bridge_mint.clone().lock_owned().await),
            state_dir: state_dir.to_path_buf(),
            db_path: self.store.path.clone(),
        };
        let receipt = self
            .submit_then(actor, ctx, request, move || lock.reconcile())
            .await?;
        let accepted = (receipt.phase == Some(v1::ReceiptPhase::Completed as i32))
            .then(|| receipt.result.as_ref().map(|r| r.id.clone()))
            .flatten();
        let Some(token_id) = accepted else {
            return Ok(v1::MintBridgeTokenResponse {
                token_id: String::new(),
                token_path: String::new(),
                expires_at: None,
                receipt: Some(receipt),
            });
        };
        let record = self
            .live_bridge_token(token_id.clone())
            .await
            .map_err(|_| Status::internal("accepted bridge token missing from ledger"))?;
        let expires_at =
            chrono::DateTime::from_timestamp_millis(record.expires_at_ms).map(crate::clock::ts);
        Ok(v1::MintBridgeTokenResponse {
            token_id,
            token_path: akort_daemon_kernel::ipc::bridge_token_path(state_dir)
                .display()
                .to_string(),
            expires_at,
            receipt: Some(receipt),
        })
    }
}
