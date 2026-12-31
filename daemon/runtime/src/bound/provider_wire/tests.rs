use std::path::Path;
use std::sync::Arc;

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, EndpointRules, HomeContract, ProviderBadge, ProviderCapabilities,
    ProviderCatalog,
};
use akort_daemon_routing::routing::provider_port::KeylessEntry;
use akort_proto::v1::CapabilitySupport;

use super::*;

pub(in crate::bound) fn entry(key: &'static str) -> CatalogEntry {
    CatalogEntry {
        meta: ProviderMeta {
            harness_key: key,
            account_key: key,
            label: "Label",
            account_label: "Account",
            subscription: None,
            terminal_command: None,
            badge: ProviderBadge {
                letters: "Çé",
                fill: 1,
                edge: 2,
                text: 3,
            },
            family: AdapterFamily::NativeCli,
            turn_support: [CapabilitySupport::Unknown; 9],
            turn_notes: &[],
            seals_agent_bearer: true,
            uncopyable_traces: &[],
        },
        capabilities: ProviderCapabilities::from_hooks(true, true, true, false, true),
        home: HomeContract::None,
        endpoint: None,
        held: None,
        preferred_models: &[],
    }
}

struct Listed {
    catalog: Arc<ProviderCatalog>,
    blocker: Option<String>,
    keyless: Option<(&'static str, KeylessEntry)>,
}

impl AccountProviders for Listed {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }
    fn login_layout(&self, _: &str) -> Option<&'static LoginLayout> {
        None
    }
    fn login_candidates(&self, _: &str) -> &'static [CandidateFolder] {
        &[]
    }
    fn check_login(&self, _: &str, _: &LoginFiles) -> Result<(), &'static str> {
        Err("not used")
    }
    fn side_files(&self, _: &str) -> &'static [SideFile] {
        &[]
    }
    fn identify(
        &self,
        _: &str,
        _: &LoginFiles,
        _: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        Ok(Vec::new())
    }
    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        match provider {
            "pasted" => Some(LoginStyle::PasteCode { url_hosts: &[] }),
            "printed" => Some(LoginStyle::OpensPrintedUrl { url_hosts: &[] }),
            "second" => Some(LoginStyle::OpensBrowser),
            _ => None,
        }
    }
    fn login_command(&self, _: &str, _: &Path) -> Option<Result<LocalLoginCommand, String>> {
        None
    }
    fn login_blocker(&self, _: &str) -> Option<String> {
        self.blocker.clone()
    }
    fn keyless(&self, provider: &str) -> Option<KeylessEntry> {
        self.keyless
            .filter(|(key, _)| *key == provider)
            .map(|(_, entry)| entry)
    }
}

fn list(entries: Vec<CatalogEntry>, blocker: Option<String>) -> Vec<v1::ProviderDescriptor> {
    list_with_keyless(entries, blocker, None)
}

fn list_with_keyless(
    entries: Vec<CatalogEntry>,
    blocker: Option<String>,
    keyless: Option<(&'static str, KeylessEntry)>,
) -> Vec<v1::ProviderDescriptor> {
    let catalog = Arc::new(ProviderCatalog::new(entries).expect("the keys differ"));
    provider_descriptors(&Listed {
        catalog,
        blocker,
        keyless,
    })
}

fn text(bytes: usize) -> &'static str {
    "a".repeat(bytes).leak()
}

fn is_listed(change: impl FnOnce(&mut ProviderMeta)) -> bool {
    let mut changed = entry("changed");
    change(&mut changed.meta);
    let rows = list(vec![changed, entry("other")], None);
    assert_eq!(rows.last().unwrap().provider_key, "other");
    rows.len() == 2
}

#[test]
fn every_fact_of_an_entry_reaches_its_descriptor() {
    let mut full = entry("local_v1");
    full.meta.harness_key = "local-v1";
    full.meta.subscription = Some("Plan");
    full.meta.terminal_command = Some("cli");
    full.meta.turn_support[8] = CapabilitySupport::Unavailable;
    full.meta.turn_notes = &[("low_memory", "why")];
    full.capabilities = ProviderCapabilities::from_hooks(false, true, false, true, false);
    full.endpoint = Some(EndpointRules {
        accepts_stored_key: true,
        custom: true,
        cliproxy: false,
    });
    let rows = list(vec![full, entry("second"), entry("pasted")], None);
    let row = &rows[0];
    assert_eq!(
        (row.provider_key.as_str(), row.harness_key.as_str()),
        ("local_v1", "local-v1")
    );
    assert_eq!(
        (row.label.as_str(), row.account_label.as_str()),
        ("Label", "Account")
    );
    assert_eq!(
        (row.subscription.as_str(), row.terminal_command.as_str()),
        ("Plan", "cli")
    );
    let badge = v1::ProviderBadge {
        letters: "Çé".into(),
        fill_rgb: 1,
        edge_rgb: 2,
        text_rgb: 3,
    };
    assert_eq!(row.badge, Some(badge));
    let hooks = v1::ProviderHooks {
        identity: true,
        endpoint: true,
        endpoint_accepts_stored_key: true,
        ..Default::default()
    };
    assert_eq!(row.hooks, Some(hooks));
    let keys: Vec<_> = row.turn_support.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, CAPABILITY_KEYS);
    assert_eq!(row.turn_support[8].reason, "why");
    assert_eq!(
        row.turn_support[8].support,
        Some(CapabilitySupport::Unavailable as i32)
    );
    assert_eq!(row.login_blocker, "");
    assert_eq!(rows[1].provider_key, "second", "in catalog order");
    let hooks = v1::ProviderHooks {
        auth_import: true,
        identity: true,
        browser_login: true,
        isolated_home: true,
        ..Default::default()
    };
    assert_eq!(rows[1].hooks, Some(hooks));
    let pasted = rows[2].hooks.as_ref().unwrap();
    assert!(pasted.browser_login && pasted.login_paste_code);
}

#[test]
fn a_provider_that_only_runs_through_a_cliproxy_offers_no_custom_endpoint() {
    let endpoint_on_the_wire = |custom, cliproxy| {
        let mut row = entry("a");
        row.capabilities = ProviderCapabilities::from_hooks(true, true, true, true, true);
        row.endpoint = Some(EndpointRules {
            accepts_stored_key: false,
            custom,
            cliproxy,
        });
        list(vec![row], None)[0].hooks.as_ref().unwrap().endpoint
    };
    assert!(!endpoint_on_the_wire(false, true));
    assert!(endpoint_on_the_wire(true, false));
}

#[test]
fn opens_printed_url_sets_browser_login_without_paste_code() {
    let rows = list(vec![entry("printed")], None);
    let hooks = rows[0].hooks.as_ref().unwrap();
    assert!(hooks.browser_login);
    assert!(!hooks.login_paste_code);
}

#[test]
fn at_most_32_providers_are_listed() {
    let many = |count: usize| {
        let entries = (0..count).map(|n| entry(format!("p{n}").leak()));
        list(entries.collect(), None)
    };
    assert_eq!(many(32).len(), 32);
    let rows = many(33);
    assert_eq!(rows.len(), 32);
    assert_eq!(rows[31].provider_key, "p31");
}

#[test]
fn a_malformed_key_drops_only_its_own_row() {
    for good in ["a", "0_z-9", text(64)] {
        assert!(is_listed(|meta| meta.account_key = good), "{good}");
        assert!(is_listed(|meta| meta.harness_key = good), "{good}");
    }
    for bad in ["", "A", "a b", "a.b", "é", text(65)] {
        assert!(!is_listed(|meta| meta.account_key = bad), "{bad}");
        assert!(!is_listed(|meta| meta.harness_key = bad), "{bad}");
    }
}

#[test]
fn a_badge_has_exactly_two_characters() {
    for (letters, listed) in [("", false), ("A", false), ("Çé", true), ("ABC", false)] {
        assert_eq!(is_listed(|meta| meta.badge.letters = letters), listed);
    }
}

#[test]
fn a_text_has_at_most_256_bytes() {
    for (bytes, listed) in [(256, true), (257, false)] {
        let long = text(bytes);
        assert_eq!(is_listed(|meta| meta.label = long), listed);
        assert_eq!(is_listed(|meta| meta.account_label = long), listed);
        assert_eq!(is_listed(|meta| meta.subscription = Some(long)), listed);
        assert_eq!(is_listed(|meta| meta.terminal_command = Some(long)), listed);
        let notes = vec![("cost", long)].leak();
        assert_eq!(is_listed(|meta| meta.turn_notes = notes), listed);
    }
}

#[test]
fn a_long_blocker_is_cut_between_characters_and_keeps_the_row() {
    let blocker = format!("{}é tail", "a".repeat(1023));
    let rows = list(vec![entry("a")], Some(blocker));
    assert_eq!(rows[0].login_blocker, "a".repeat(1023));
    let rows = list(vec![entry("a")], Some("b".repeat(1024)));
    assert_eq!(rows[0].login_blocker.len(), 1024);
}

#[test]
fn keyless_label_reaches_descriptor_and_respects_text_bound() {
    let free = KeylessEntry {
        account_id: "opencode-free",
        label: "OpenCode free models",
    };
    let rows = list_with_keyless(
        vec![entry("opencode"), entry("claude")],
        None,
        Some(("opencode", free)),
    );
    assert_eq!(rows[0].keyless_label, "OpenCode free models");
    assert_eq!(rows[1].keyless_label, "");

    let too_long = KeylessEntry {
        account_id: "opencode-free",
        label: text(257),
    };
    let rows = list_with_keyless(
        vec![entry("opencode"), entry("claude")],
        None,
        Some(("opencode", too_long)),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider_key, "claude");
}
