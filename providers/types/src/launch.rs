use std::collections::BTreeMap;
use std::path::PathBuf;

use akort_daemon_authz::authz::CanonicalRole;

pub const ENV_AGENT_ROLE: &str = "AKORT_AGENT_ROLE";

/// The generation-fenced identity of one delivery: the outbox `intent_key` and the agent turn it was issued for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnAttempt {
    pub intent_key: String,
    pub turn_id: String,
    pub turn_generation: u64,
}

/// Committed transcript `covered_from..=covered_to` a replacement session has not received, resolved from its handoff packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffReplay {
    pub packet_id: String,
    pub covered_from: i64,
    pub covered_to: i64,
    pub summary: Option<String>,
    pub messages: Vec<ReplayMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayMessage {
    pub ordinal: i64,
    pub role: ReplayRole,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayRole {
    Owner,
    Coordinator,
    Agent,
    System,
}

impl ReplayRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Coordinator => "coordinator",
            Self::Agent => "agent",
            Self::System => "system",
        }
    }
}

impl std::fmt::Display for ReplayRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct LaunchSpec {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub env: BTreeMap<String, String>,
    /// The lease scope a contained launch joins before bubblewrap forks; its outcome is the join acknowledgement.
    pub scope_join: Option<akort_daemon_containment::containment::ScopeJoin>,
}

impl LaunchSpec {
    pub fn role(&self) -> Option<CanonicalRole> {
        self.env
            .get(ENV_AGENT_ROLE)
            .and_then(|value| CanonicalRole::parse(value.trim()))
    }

    pub fn with_role(mut self, role: CanonicalRole) -> Self {
        self.env
            .insert(ENV_AGENT_ROLE.to_owned(), role.as_str().to_owned());
        self
    }
}

impl std::fmt::Debug for LaunchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchSpec")
            .field("cwd", &self.cwd)
            .field("model", &self.model)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("scope_join", &self.scope_join)
            .finish()
    }
}

/// Harnesses whose adapter seals the launch bearer into the contained worker; a session of one outlives no pin generation.
pub fn harness_seals_agent_bearer(harness_key: &str) -> bool {
    matches!(
        harness_key,
        "claude" | "codex" | "opencode" | "antigravity" | "acp" | "local-v1"
    )
}
