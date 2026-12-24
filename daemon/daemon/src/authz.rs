//! Service-layer authorization of the authz crate, plus the transcript reads that need a daemon.

pub mod cross_read;

pub use akort_daemon_authz::authz::{
    AGENT_TOKEN_PREFIX, ActorKind, BRIDGE_TOKEN_PREFIX, BuiltInTool, CanonicalRole, CommandAction,
    ReadScope, ReplayContext, Viewer, agent_can_see_agent, agent_can_see_artifact,
    agent_can_see_edge, agent_can_see_lease_holder, agent_can_see_node, agent_can_see_pr,
    agent_can_see_pr_id, agent_can_see_search_hit, agent_can_see_stage, agent_can_see_stage_check,
    agent_can_see_structural_change, agent_can_see_thread, agent_can_see_watcher,
    agent_can_see_watcher_run, agent_can_see_wave_member, agent_device_id, agent_mission,
    authorize_command_with_replay, authorize_command_with_sql, authorize_read, bridge_device_id,
    canonical_agent_mission, canonical_node_mission, canonical_thread_agent, capability_allowed,
    check_agent_token_unrevoked_sql, check_bridge_token_live, chunk_readable, constant_time_str_eq,
    contract_in_mission, coordinator_scopes_node, effective_role_class, is_direct_child,
    is_direct_scope_role, is_same_or_descendant, is_self_or_direct_child, node_in_subtree,
    parse_agent_bearer, parse_bridge_bearer, review_slot_holder, role_allowlist, spawn_children,
    spawn_placement_allowed, token_digest_hex, verify_actor_active_in_tx,
    verify_actor_active_in_tx_at, verify_agent_state_fences,
};

pub mod custom_roles {
    pub use akort_daemon_authz::authz::custom_roles::{base_class, permitted_base};
}
