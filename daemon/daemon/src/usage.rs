use std::time::Duration;

/// Full identity of the session that produced a sample: its `session_handles` key and generation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SampleSession {
    pub harness_key: String,
    pub provider_key: String,
    pub account_key: String,
    pub session_gen: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsageSample {
    pub context_tokens: u64,
    pub cumulative_input_tokens: u64,
    pub elapsed: Duration,
    /// The producing session; `None` never arms a rotation.
    pub session: Option<SampleSession>,
    /// The runtime-reported tokens behind this sample; `None` records no `usage_calls` row.
    pub call: Option<CallUsage>,
}

/// Tokens of one runtime-reported usage unit (a model call, or a turn when the runtime only reports that); unreported fields stay 0/`None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CallUsage {
    /// Unique within the producing session: the delivering `intent_key`, plus a step index for per-call runtimes.
    pub call_key: String,
    pub model_key: String,
    pub uncached_input_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_5m_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub context_window_tokens: u64,
    pub cost_micros: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSample {
    pub command: String,
    pub output_bytes: u64,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DirectWorkThreshold {
    FileEdits,
    ChangedLoc,
    CommandOutput,
    CommandDuration,
}

impl DirectWorkThreshold {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FileEdits => "file_edits",
            Self::ChangedLoc => "changed_loc",
            Self::CommandOutput => "command_output",
            Self::CommandDuration => "command_duration",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadDelegationNudge {
    pub agent_id: String,
    pub threshold: DirectWorkThreshold,
}

impl LeadDelegationNudge {
    pub fn hint(&self) -> String {
        let what = match self.threshold {
            DirectWorkThreshold::FileEdits => "edited more than 2 files directly",
            DirectWorkThreshold::ChangedLoc => "changed more than 40 lines directly",
            DirectWorkThreshold::CommandOutput => "ran a command with more than 4 KiB output",
            DirectWorkThreshold::CommandDuration => "ran a command longer than 10s",
        };
        format!(
            "lead_delegation_nudge: you {what}; delegate edits to akort.implement and builds/tests to akort.run_tests"
        )
    }
}

/// `lead_direct_work` sink; migration 0007's `guardrail_events.kind` CHECK does not admit that kind yet.
pub trait DirectWorkTelemetry: Send + Sync {
    fn lead_direct_work(&self, nudge: &LeadDelegationNudge, counts: DirectWorkCounts);
}

/// The lead's direct-work totals at the moment a nudge threshold was crossed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectWorkCounts {
    pub edited_files: u64,
    pub changed_loc: u64,
}

/// Marker ids with this prefix are classified as advisories on the normal preamble stream.
pub const ADVISORY_MARKER_PREFIX: &str = "advisory:";
