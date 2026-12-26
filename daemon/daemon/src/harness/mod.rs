pub mod adapters;
pub mod pool;
pub mod providers;
pub mod session_store;

pub use crate::bound::harness::read_role_config;
pub use akort_daemon_mcp::mcp::drain::{
    McpDrainConsumer, close_unreadable_mcp_drain, spawn_mcp_drain_consumer,
};
pub use akort_daemon_mission::harness::{
    AdapterDescriptor, AdapterFamily, CAPABILITY_KEYS, CUSTOM_ACP, DiscoveredModel,
    MCP_SERVER_GENERATION_META_PREFIX, McpServerDrainAction, McpServerDrainEvent,
    OUTBOX_KIND_MCP_SERVER_DRAIN, ProviderSignal, QuotaWindowKind, ROLE_CONFIG_META_PREFIX,
    RoleConfigOverride, UNUSABLE_RETRY_AFTER_MS, classify, close_unreadable_mcp_drain_in_tx,
    effective_capabilities, provider_error, update_role,
};

pub mod workspace {
    pub use akort_daemon_workspace::harness::workspace::{
        DIR_BINDING_KIND, ENV_FOLDERS_MANIFEST, ENV_TARGET_FOLDERS, ENV_TRACKED_FOLDERS,
        LAUNCH_CONTEXT_DIR, LaunchSpecSource, MAX_LAUNCH_FOLDERS_ENV_BYTES,
        MAX_LAUNCH_FOLDERS_MANIFEST_BYTES, ResolvedWorkspace, WorkspaceError, WorkspaceOrigin,
        WorkspaceResolver, agent_workspace_id, launch_folder_env,
        resolve_mission_or_project_workspace,
    };
}

pub mod agent_sockets {
    pub use akort_daemon_supervisor::harness::agent_sockets::{
        AgentSockets, WithAgentSockets, agent_mcp_endpoint, windows_agent_mcp_pipe_name,
    };
}

pub mod discovery {
    pub use akort_daemon_supervisor::harness::discovery::{HarnessSync, start_harness_sync};
}

pub mod hibernation {
    pub use akort_daemon_supervisor::harness::hibernation::{
        CHECKPOINT_DIR, Candidate, CheckpointManifest, DispatchBlock, DispatchGate,
        DispatchGateDecision, DispatchPoll, HeldPass, HibernationError, Hibernator,
        HibernatorConfig, OpenGate, RESUME_DRAIN, Reconciled, ResumeStep, RetireOutcome,
        RetirePlan, SAMPLE_INTERVAL, TickReport, Trigger, WakeOutcome, read_checkpoint,
        verify_checkpoint, write_checkpoint,
    };
}

pub mod memory {
    pub use akort_daemon_supervisor::harness::memory::{
        FakeSampler, MemoryError, MemorySampler, ProcMeminfo, UnsupportedSampler, default_sampler,
        parse_meminfo_used_pct,
    };
}

pub mod outage {
    pub use akort_daemon_supervisor::harness::outage::{
        DueAccount, HealthBridge, NO_PROBE, PROBE_CONCURRENCY, PROBE_TIMEOUT, PROBE_UNREACHABLE,
        RoundReport, SUPERVISOR_TICK, Supervisor, due_set, models_uri, probe_base,
        probe_fixed_base, proves_path,
    };
}

pub mod restart {
    pub use akort_daemon_supervisor::harness::restart::{
        MAX_SEED_ATTEMPTS, RETRY_SUFFIX, release_attempt_in_tx, retry_index, retry_key,
        seed_in_flight,
    };
}

pub mod runner {
    pub use akort_daemon_supervisor::harness::runner::{
        NOT_WIRED_REASON, OutboxWorker, PoolRunner, shutdown_dispatch, spawn_outbox_worker,
    };
}

pub mod settle {
    pub use akort_daemon_supervisor::harness::settle::{
        ATTEMPT_CAP, DRAIN_TICKS, FanOut, HOLD_ATTEMPTS, OutageClose, OutageTerminal, POISON_AFTER,
        SettleTicket, Settled, SettlementBridge, TICK, TICK_BYTES, TICK_TOOLS, TOOL_COST,
        TOTAL_CAP, TickReport, TurnLedger, Watermark, cost,
    };
}

pub mod transcript {
    pub use akort_daemon_supervisor::harness::transcript::{
        Cursor, OpenSegment, Output, RowWrites, SEGMENT_BYTES, TOOL_KEY_BYTES, TOOL_SUMMARY_BYTES,
        TranscriptBridge, write_in_tx,
    };
}
