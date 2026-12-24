use CapabilitySupport::{Partial as P, Supported as S, Unavailable as U, Unknown as Q};
use akort_proto::v1::{CapabilitySupport, ErrorClass};

use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind};

pub const CAPABILITY_KEYS: [&str; 9] = [
    "tools",
    "mcp",
    "images",
    "plan",
    "resume",
    "subagents",
    "effort",
    "cost",
    "low_memory",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterFamily {
    NativeCli,
    LocalOpenAiCompatible,
    CustomAcp,
    Generic,
}

#[derive(Debug, Clone, Copy)]
pub struct AdapterDescriptor {
    pub adapter_key: &'static str,
    pub label: &'static str,
    pub family: AdapterFamily,
    pub capabilities: [CapabilitySupport; 9],
}

pub const LAUNCH_ADAPTERS: [AdapterDescriptor; 4] = [
    AdapterDescriptor {
        adapter_key: "claude",
        label: "Claude",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, S, S, S, S, S, S, U],
    },
    AdapterDescriptor {
        adapter_key: "antigravity",
        label: "Antigravity",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, S, S, P, S, S, P, S],
    },
    AdapterDescriptor {
        adapter_key: "opencode",
        label: "OpenCode",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, P, S, S, P, P, P, S],
    },
    AdapterDescriptor {
        adapter_key: "codex",
        label: "Codex",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, S, S, S, S, S, S, S],
    },
];

pub const LOCAL_V1: AdapterDescriptor = AdapterDescriptor {
    adapter_key: "local-v1",
    label: "Local /v1",
    family: AdapterFamily::LocalOpenAiCompatible,
    capabilities: [S, S, P, P, P, S, U, P, S],
};

pub const CUSTOM_ACP: AdapterDescriptor = AdapterDescriptor {
    adapter_key: "acp",
    label: "Custom ACP",
    family: AdapterFamily::CustomAcp,
    capabilities: [S, P, Q, P, P, Q, Q, Q, P],
};

pub fn descriptor(adapter_key: &str) -> AdapterDescriptor {
    LAUNCH_ADAPTERS
        .iter()
        .chain([&LOCAL_V1, &CUSTOM_ACP])
        .find(|d| d.adapter_key == adapter_key)
        .copied()
        .unwrap_or(AdapterDescriptor {
            adapter_key: "generic",
            label: "Adapter",
            family: AdapterFamily::Generic,
            capabilities: [Q; 9],
        })
}

#[doc(hidden)]
pub fn low_memory_reason(adapter_key: &str) -> &'static str {
    match adapter_key {
        "claude" => {
            "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process."
        }
        "codex" => "Single shared codex app-server multiplexes concurrent threads in one process.",
        "opencode" => "Single shared opencode serve daemon serves unlimited concurrent sessions.",
        "antigravity" => "Single shared ACP server per account multiplexes concurrent sessions.",
        "local-v1" => {
            "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess)."
        }
        "acp" => "Depends on whether the custom ACP binary multiplexes sessions.",
        _ => "",
    }
}

/// A supplied but malformed or oversized wait: no deadline can be derived, so a timer hold on it is Owner-only.
pub const UNUSABLE_RETRY_AFTER_MS: u64 = u64::MAX;

pub fn classify(signal: &ProviderSignal) -> ErrorClass {
    if signal.credential_rejected || signal.unknown_model || signal.invalid_route {
        return ErrorClass::FatalConfig;
    }
    if signal.session_missing {
        return ErrorClass::SessionLost;
    }
    match signal.http_status {
        // An explicit long window is quota exhaustion even without a reset; cooling still requires `resets_at`.
        Some(429) => match signal.quota_window {
            Some(QuotaWindowKind::FiveHour | QuotaWindowKind::Weekly) => {
                ErrorClass::MacroQuotaExhausted
            }
            _ => ErrorClass::MicroRateLimit,
        },
        Some(401 | 403) => ErrorClass::FatalConfig,
        Some(status) if (500..600).contains(&status) || status == 529 => ErrorClass::ProviderOutage,
        _ => ErrorClass::TransientNetwork,
    }
}
