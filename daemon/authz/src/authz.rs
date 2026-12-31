use crate::transcript::is_imported_thread;

mod actions;
mod bearer;
mod command;
pub mod cross_read;
pub mod custom_roles;
mod fences;
mod read;
mod resolve;
mod roles;
mod schedule;
mod scope;
#[cfg(test)]
mod tests;
mod transcript_scope;
mod visibility;

pub use crate::identity::{
    AGENT_TOKEN_PREFIX, ActorKind, BRIDGE_TOKEN_PREFIX, agent_device_id, bridge_device_id,
    token_digest_hex,
};
pub use actions::{CommandAction, ReadScope};
pub use bearer::{
    check_bridge_token_live, constant_time_str_eq, parse_agent_bearer, parse_bridge_bearer,
};
pub use command::{ReplayContext, authorize_command_with_replay, authorize_command_with_sql};
pub use fences::{
    UnknownBridge, check_agent_token_unrevoked_sql, verify_actor_active_at,
    verify_actor_active_in_tx, verify_actor_active_in_tx_at, verify_agent_state_fences,
};
pub use read::{agent_can_see_wave_member, authorize_read};
pub use roles::{
    BuiltInTool, CanonicalRole, capability_allowed, effective_role_class, role_allowlist,
};
pub use schedule::mission_project;
use scope::non_empty;
pub use scope::{
    agent_may_attach, canonical_agent_mission, canonical_node_mission, canonical_thread_agent,
    coordinator_scopes_node, is_direct_child, is_direct_scope_role, is_same_or_descendant,
    is_self_or_direct_child, node_in_subtree, review_slot_holder, spawn_children,
    spawn_placement_allowed,
};
#[doc(hidden)]
pub use transcript_scope::{artifact_readable_by_mission, imported_transcript_item_visible_to};
use visibility::mission_from_identifier;
pub use visibility::{
    Viewer, agent_can_see_agent, agent_can_see_artifact, agent_can_see_edge,
    agent_can_see_lease_holder, agent_can_see_node, agent_can_see_pr, agent_can_see_pr_id,
    agent_can_see_search_hit, agent_can_see_stage, agent_can_see_stage_check, agent_can_see_thread,
    agent_can_see_watcher, agent_can_see_watcher_run, agent_mission, chunk_readable,
    contract_in_mission,
};
