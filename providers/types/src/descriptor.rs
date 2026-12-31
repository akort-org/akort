use CapabilitySupport::{Partial as P, Supported as S, Unknown as Q};
use akort_proto::v1::{CapabilitySupport, ErrorClass};

use akort_daemon_kernel::provider_catalog::ProviderCatalog;
pub use akort_daemon_kernel::provider_catalog::{AdapterFamily, CAPABILITY_KEYS};
use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind};

/// One kind of harness: an installed provider, a custom ACP agent, or an adapter nobody described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterDescriptor {
    pub adapter_key: &'static str,
    pub label: &'static str,
    pub family: AdapterFamily,
    /// In the order of [`CAPABILITY_KEYS`].
    pub capabilities: [CapabilitySupport; 9],
    /// Capability key and the reason for its support level.
    pub notes: &'static [(&'static str, &'static str)],
}

impl AdapterDescriptor {
    /// The reason for `capability_key`'s support level, empty when the adapter gives none.
    pub fn note(&self, capability_key: &str) -> &'static str {
        self.notes
            .iter()
            .find(|(key, _)| *key == capability_key)
            .map_or("", |(_, note)| note)
    }
}

pub const CUSTOM_ACP: AdapterDescriptor = AdapterDescriptor {
    adapter_key: "acp",
    label: "Custom ACP",
    family: AdapterFamily::CustomAcp,
    capabilities: [S, P, Q, P, P, Q, Q, Q, P],
    notes: &[(
        "low_memory",
        "Depends on whether the custom ACP binary multiplexes sessions.",
    )],
};

const GENERIC: AdapterDescriptor = AdapterDescriptor {
    adapter_key: "generic",
    label: "Adapter",
    family: AdapterFamily::Generic,
    capabilities: [Q; 9],
    notes: &[],
};

/// What `adapter_key` names: an installed provider, else the custom ACP kind, else the generic row.
pub fn describe(providers: &ProviderCatalog, adapter_key: &str) -> AdapterDescriptor {
    if let Some(entry) = providers.by_harness(adapter_key) {
        let meta = &entry.meta;
        return AdapterDescriptor {
            adapter_key: meta.harness_key,
            label: meta.label,
            family: meta.family,
            capabilities: meta.turn_support,
            notes: meta.turn_notes,
        };
    }
    if adapter_key == CUSTOM_ACP.adapter_key {
        return CUSTOM_ACP;
    }
    GENERIC
}

/// A supplied but malformed or oversized wait: no deadline can be derived, so a timer hold on it is Owner-only.
pub const UNUSABLE_RETRY_AFTER_MS: u64 = u64::MAX;

/// Whether `signal` proves the provider refused the login itself; a 403 alone does not.
pub fn rejects_credential(signal: &ProviderSignal) -> bool {
    signal.credential_rejected || signal.http_status == Some(401)
}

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

#[cfg(test)]
mod tests {
    use akort_daemon_kernel::test_support::two_made_up_providers;

    use super::*;

    #[test]
    fn only_a_401_or_a_named_rejection_rejects_the_login() {
        for (http_status, credential_rejected, rejected) in [
            (Some(401), false, true),
            (None, true, true),
            (Some(403), true, true),
            (Some(403), false, false),
            (Some(429), false, false),
            (None, false, false),
        ] {
            let signal = ProviderSignal {
                http_status,
                credential_rejected,
                ..ProviderSignal::default()
            };
            assert_eq!(rejects_credential(&signal), rejected, "{signal:?}");
        }
    }

    #[test]
    fn an_installed_provider_is_described_by_its_own_meta() {
        let providers = two_made_up_providers();
        for entry in providers.entries() {
            let described = describe(&providers, entry.meta.harness_key);
            assert_eq!(described.adapter_key, entry.meta.harness_key);
            assert_eq!(described.label, entry.meta.label);
            assert_eq!(described.family, entry.meta.family);
            assert_eq!(described.capabilities, entry.meta.turn_support);
            assert_eq!(described.notes, entry.meta.turn_notes);
        }
        let sable = describe(&providers, "sable-1");
        assert_eq!(sable.note("cost"), "Sable reports no cost.");
        assert_eq!(sable.note("low_memory"), "");
    }

    #[test]
    fn kinds_that_are_no_provider_need_no_catalog_entry() {
        let providers = two_made_up_providers();
        let acp = describe(&providers, "acp");
        assert_eq!(
            (acp.label, acp.family),
            ("Custom ACP", AdapterFamily::CustomAcp)
        );
        assert_eq!(acp.capabilities, [S, P, Q, P, P, Q, Q, Q, P]);
        assert_eq!(
            acp.note("low_memory"),
            "Depends on whether the custom ACP binary multiplexes sessions."
        );
        for unknown in ["claude", "sable_1", "generic", ""] {
            assert_eq!(describe(&providers, unknown), GENERIC, "{unknown}");
        }
        assert_eq!((GENERIC.label, GENERIC.capabilities), ("Adapter", [Q; 9]));
    }
}
