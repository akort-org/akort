//! Per-request gRPC authentication metadata and reloadable session tokens.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::RwLock;
use zeroize::Zeroizing;

use crate::ClientError;
use crate::identity::{DEFAULT_DESKTOP_DEVICE_ID, DEFAULT_OWNER_ACTOR};

pub(super) const ACTOR_HEADER: &str = "x-akort-actor";
pub(super) const DEVICE_HEADER: &str = "x-akort-device";
pub(super) const CREDENTIAL_HEADER: &str = "x-akort-credential";
pub(super) const SESSION_TOKEN_FILE: &str = "session.token";
pub const UNIX_SOCKET_FILE: &str = "akortd.sock";

struct CredentialState {
    value: Zeroizing<String>,
    generation: u64,
}

/// Per-request gRPC authentication metadata attached to every unary and streaming RPC.
#[derive(Clone)]
pub struct GrpcAuth {
    pub actor: String,
    pub device_id: String,
    credential: Arc<RwLock<CredentialState>>,
    token_path: Option<PathBuf>,
}

impl fmt::Debug for GrpcAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrpcAuth")
            .field("actor", &self.actor)
            .field("device_id", &self.device_id)
            .field("credential", &"[REDACTED]")
            .field("token_path", &self.token_path)
            .finish()
    }
}

impl PartialEq for GrpcAuth {
    fn eq(&self, other: &Self) -> bool {
        if self.actor != other.actor
            || self.device_id != other.device_id
            || self.token_path != other.token_path
        {
            return false;
        }
        if Arc::ptr_eq(&self.credential, &other.credential) {
            return true;
        }
        let lhs = self.credential.read().value.clone();
        let rhs = other.credential.read().value.clone();
        lhs.as_str() == rhs.as_str()
    }
}

impl Eq for GrpcAuth {}

fn read_token_file(path: &Path) -> Result<Zeroizing<String>, ClientError> {
    let raw = Zeroizing::new(std::fs::read_to_string(path).map_err(|error| {
        ClientError::Unauthorized(format!(
            "cannot read token file {}: {error}",
            path.display()
        ))
    })?);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Unauthorized(format!(
            "token file {} is empty",
            path.display()
        )));
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

impl GrpcAuth {
    pub fn new(
        actor: impl Into<String>,
        device_id: impl Into<String>,
        credential: impl Into<String>,
    ) -> Self {
        Self {
            actor: actor.into(),
            device_id: device_id.into(),
            credential: Arc::new(RwLock::new(CredentialState {
                value: Zeroizing::new(credential.into()),
                generation: 0,
            })),
            token_path: None,
        }
    }

    pub fn owner(device_id: impl Into<String>, credential: impl Into<String>) -> Self {
        Self::new(DEFAULT_OWNER_ACTOR, device_id, credential)
    }

    pub fn from_token_file(
        path: &Path,
        actor: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let credential = read_token_file(path)?;
        Ok(Self {
            actor: actor.into(),
            device_id: device_id.into(),
            credential: Arc::new(RwLock::new(CredentialState {
                value: credential,
                generation: 0,
            })),
            token_path: Some(path.to_path_buf()),
        })
    }

    pub fn from_state_dir(state_dir: &Path) -> Result<Self, ClientError> {
        Self::from_token_file(
            &state_dir.join(SESSION_TOKEN_FILE),
            DEFAULT_OWNER_ACTOR,
            DEFAULT_DESKTOP_DEVICE_ID,
        )
    }

    pub fn for_unix_socket(socket_path: &Path) -> Result<Self, ClientError> {
        let token_path = sibling_token_path(socket_path).ok_or_else(|| {
            ClientError::Unauthorized(format!(
                "cannot resolve sibling {SESSION_TOKEN_FILE} for {}",
                socket_path.display()
            ))
        })?;
        Self::from_token_file(&token_path, DEFAULT_OWNER_ACTOR, DEFAULT_DESKTOP_DEVICE_ID)
    }

    pub fn credential(&self) -> Zeroizing<String> {
        self.credential.read().value.clone()
    }

    pub fn token_path(&self) -> Option<&Path> {
        self.token_path.as_deref()
    }

    pub(super) fn snapshot(&self) -> (Zeroizing<String>, u64) {
        let guard = self.credential.read();
        (guard.value.clone(), guard.generation)
    }

    pub(super) fn generation(&self) -> u64 {
        self.credential.read().generation
    }

    pub fn reload_from_disk(&self) -> Result<bool, ClientError> {
        let Some(path) = self.token_path.as_deref() else {
            return Ok(false);
        };
        let fresh = read_token_file(path)?;
        let mut guard = self.credential.write();
        if guard.value.as_str() == fresh.as_str() {
            return Ok(false);
        }
        guard.value = fresh;
        guard.generation = guard.generation.saturating_add(1);
        Ok(true)
    }
}

pub fn sibling_token_path(socket_path: &Path) -> Option<PathBuf> {
    socket_path.parent().map(|dir| dir.join(SESSION_TOKEN_FILE))
}
