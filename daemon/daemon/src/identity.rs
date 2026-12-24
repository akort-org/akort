use sha2::Digest;

use crate::authz;

pub const AGENT_TOKEN_PREFIX: &str = "akort-agent:";
pub const BRIDGE_TOKEN_PREFIX: &str = "akort-bridge:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActorKind {
    Owner,
    Device,
    Agent {
        token_id: String,
        agent_id: String,
        role_key: String,
        mission_id: String,
        owner_epoch: u64,
        pin_generation: u64,
    },
    Bridge {
        token_id: String,
        profile_id: String,
    },
}

pub fn agent_device_id(agent_id: &str) -> String {
    format!("agent:{agent_id}")
}

pub fn token_digest_hex(bearer_token: &str) -> String {
    hex::encode(sha2::Sha256::digest(bearer_token.as_bytes()))
}

pub fn bridge_device_id(token_id: &str) -> String {
    format!("bridge:{token_id}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    pub principal: String,
    pub device: String,
    pub kind: ActorKind,
}

impl Default for Actor {
    fn default() -> Self {
        Self::owner()
    }
}

impl Actor {
    pub fn new(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self::owner_with(principal, device)
    }

    pub fn owner() -> Self {
        Self::owner_with("owner", "desktop-local")
    }

    pub fn owner_with(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            device: device.into(),
            kind: ActorKind::Owner,
        }
    }

    pub fn device(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            device: device.into(),
            kind: ActorKind::Device,
        }
    }

    pub fn agent(
        token_id: impl Into<String>,
        agent_id: impl Into<String>,
        role_key: impl Into<String>,
        mission_id: impl Into<String>,
        owner_epoch: u64,
        pin_generation: u64,
    ) -> Self {
        let agent_id = agent_id.into();
        let device = authz::agent_device_id(&agent_id);
        Self {
            principal: agent_id.clone(),
            device,
            kind: ActorKind::Agent {
                token_id: token_id.into(),
                agent_id,
                role_key: role_key.into(),
                mission_id: mission_id.into(),
                owner_epoch,
                pin_generation,
            },
        }
    }

    pub fn bridge(token_id: impl Into<String>, profile_id: impl Into<String>) -> Self {
        let token_id = token_id.into();
        let id = authz::bridge_device_id(&token_id);
        Self {
            principal: id.clone(),
            device: id,
            kind: ActorKind::Bridge {
                token_id,
                profile_id: profile_id.into(),
            },
        }
    }
}

pub fn credential_digest(device_id: &str, credential: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-auth-v1:");
    hasher.update(device_id.as_bytes());
    hasher.update(b":");
    hasher.update(credential.as_bytes());
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerTransport {
    UnixSocket,
    LoopbackTcp,
    RemoteTcp,
    InProcess,
}

impl PeerTransport {
    pub const fn is_local(self) -> bool {
        matches!(self, Self::UnixSocket | Self::LoopbackTcp | Self::InProcess)
    }
}
