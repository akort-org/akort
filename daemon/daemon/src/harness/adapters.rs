//! Provider adapters, one module per provider crate.

pub use akort_daemon_supervisor::harness::adapters::{
    AcpConfig, AntigravityAcp, ClaudeCli, ClaudeConfig, CodexAppServer, CodexConfig, LocalOpenAiV1,
    LocalV1Config, OpenCodeConfig, OpenCodeServe,
};

pub mod acp {
    pub use akort_daemon_supervisor::harness::adapters::acp::{
        AcpCapabilities, AcpConfig, AcpHost, AcpLauncher, AcpRuntime, AntigravityAcp,
    };
}

pub mod claude {
    pub use akort_daemon_supervisor::harness::adapters::claude::{
        CLAUDE_API_BASE, ClaudeCli, ClaudeConfig, EGRESS_SOCKET_FILE, McpBridge,
    };
}

pub mod codex {
    pub use akort_daemon_supervisor::harness::adapters::codex::{
        CODEX_API_BASE, CodexAppServer, CodexConfig, CodexHost, CodexLauncher, Version,
    };
}

pub mod local_v1 {
    pub use akort_daemon_supervisor::harness::adapters::local_v1::{
        ApiKey, ApiKeySource, EndpointSource, LocalOpenAiV1, LocalV1Config, StaticEndpoints,
    };

    pub mod secret_ref {
        pub use akort_daemon_supervisor::harness::adapters::local_v1::secret_ref::{
            Stat, check_stat, read_file, resolve,
        };
    }
}

pub mod opencode {
    pub use akort_daemon_supervisor::harness::adapters::opencode::{
        AgentServe, HostPid, OpenCodeConfig, OpenCodeHost, OpenCodeLauncher, OpenCodeServe,
        ProcessServe, ServeBackend, ServeListener,
    };
}

pub mod shared_host {
    pub use akort_daemon_supervisor::harness::adapters::shared_host::{
        DurableBinding, HostBinding, HostInstance, HostLauncher, HostLookup, HostProof,
        ReattachTarget, SharedHostSupervisor, StartedHost, UnbindProof, terminate_detached,
    };
}
