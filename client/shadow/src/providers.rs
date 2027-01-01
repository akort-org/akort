//! The demo host's provider list and login scan; the texts equal each provider crate's `META`.

use akort_accounts::upstream_identity::{IdentityStrength, LoginKeys};

use crate::v1::CapabilitySupport::{self, Partial as P, Supported as S, Unavailable as U};
use crate::world::World;
use crate::{Rejection, ShadowControls, issue, v1};

const HOME: &str = if cfg!(windows) {
    r"C:\Users\me"
} else {
    "/Users/me"
};

/// The demo host's folder of account homes.
pub(crate) const ACCOUNTS_ROOT: &str = if cfg!(windows) {
    r"C:\Users\me\.akort\accounts"
} else {
    "/Users/me/.akort/accounts"
};

const CAPABILITY_KEYS: [&str; 9] = [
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

const NO_HOOKS: v1::ProviderHooks = v1::ProviderHooks {
    auth_import: false,
    identity: false,
    browser_login: false,
    endpoint: false,
    isolated_home: false,
    endpoint_accepts_stored_key: false,
    login_paste_code: false,
};

const CLI_ACCOUNT: v1::ProviderHooks = v1::ProviderHooks {
    auth_import: true,
    identity: true,
    browser_login: true,
    isolated_home: true,
    ..NO_HOOKS
};

/// What a machine that cannot use the provider's accounts says; the texts are the daemon's on Linux.
struct Held {
    /// Shown to the owner as the provider's `login_blocker`.
    reason: &'static str,
    /// Why a login that a search finds cannot be copied.
    login: &'static str,
}

/// The one account a provider offers without a login.
pub(crate) struct Keyless {
    pub(crate) account_id: &'static str,
    pub(crate) label: &'static str,
}

struct DemoProvider {
    provider_key: &'static str,
    harness_key: &'static str,
    label: &'static str,
    account_label: &'static str,
    subscription: &'static str,
    terminal_command: &'static str,
    letters: &'static str,
    /// Fill, edge and text colour.
    rgb: [u32; 3],
    hooks: v1::ProviderHooks,
    /// `None` for a provider that every machine can use.
    held: Option<Held>,
    /// `None` for a provider whose every account signs in.
    keyless: Option<Keyless>,
    turn_support: [CapabilitySupport; 9],
    turn_notes: &'static [(&'static str, &'static str)],
}

/// In display order.
static PROVIDERS: [DemoProvider; 5] = [
    DemoProvider {
        provider_key: "claude",
        harness_key: "claude",
        label: "Claude",
        account_label: "Claude",
        subscription: "Claude subscription",
        terminal_command: "claude",
        letters: "Cl",
        rgb: [0x2E2311, 0x4D3A1B, 0xFCD34D],
        hooks: CLI_ACCOUNT,
        held: None,
        keyless: None,
        turn_support: [S, S, S, S, S, S, S, S, U],
        turn_notes: &[(
            "low_memory",
            "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process.",
        )],
    },
    DemoProvider {
        provider_key: "codex",
        harness_key: "codex",
        label: "Codex",
        account_label: "Codex",
        subscription: "ChatGPT subscription",
        terminal_command: "codex",
        letters: "Cx",
        rgb: [0x11342C, 0x1D5245, 0x6EE7B7],
        hooks: CLI_ACCOUNT,
        held: None,
        keyless: None,
        turn_support: [S, S, S, S, S, S, S, S, S],
        turn_notes: &[(
            "low_memory",
            "Single shared codex app-server multiplexes concurrent threads in one process.",
        )],
    },
    DemoProvider {
        provider_key: "antigravity",
        harness_key: "antigravity",
        label: "Antigravity",
        account_label: "Antigravity",
        subscription: "",
        terminal_command: "antigravity",
        letters: "Ag",
        rgb: [0x271F3F, 0x3D2F60, 0xA78BFA],
        hooks: v1::ProviderHooks {
            login_paste_code: true,
            ..CLI_ACCOUNT
        },
        held: Some(Held {
            reason: "Akort needs a working bubblewrap (bwrap) to keep Antigravity apart from the login in this computer's keyring. Install bubblewrap, then start Akort again. If it is already installed, Akort's log says why it does not work.",
            login: "this computer cannot keep it apart from the login in its keyring",
        }),
        keyless: None,
        turn_support: [S, S, S, S, P, S, S, P, S],
        turn_notes: &[(
            "low_memory",
            "Single shared ACP server per account multiplexes concurrent sessions.",
        )],
    },
    DemoProvider {
        provider_key: "opencode",
        harness_key: "opencode",
        label: "OpenCode",
        account_label: "OpenCode",
        subscription: "",
        terminal_command: "opencode",
        letters: "Oc",
        rgb: [0x162B4D, 0x4B7BF5, 0x93C5FD],
        hooks: CLI_ACCOUNT,
        held: None,
        keyless: Some(Keyless {
            account_id: "opencode-free",
            label: "OpenCode free models",
        }),
        turn_support: [S, S, P, S, S, P, P, P, S],
        turn_notes: &[(
            "low_memory",
            "Single shared opencode serve daemon serves unlimited concurrent sessions.",
        )],
    },
    DemoProvider {
        provider_key: "local_v1",
        harness_key: "local-v1",
        label: "Local /v1",
        account_label: "Local endpoint",
        subscription: "",
        terminal_command: "",
        letters: "Lo",
        rgb: [0x1E222D, 0x32394B, 0xD5D9E4],
        hooks: v1::ProviderHooks {
            endpoint: true,
            ..NO_HOOKS
        },
        held: None,
        keyless: None,
        turn_support: [S, S, P, P, P, S, U, P, S],
        turn_notes: &[
            ("tools", "Reported by the local server."),
            ("mcp", "Reported by the local server."),
            (
                "images",
                "Vision depends on the served /v1/models checkpoint.",
            ),
            (
                "plan",
                "Plan mode uses structured tool calls over OpenAI /v1.",
            ),
            (
                "resume",
                "Resume replays compacted transcript over local prefix cache.",
            ),
            ("subagents", "Reported by the local server."),
            (
                "effort",
                "Reasoning effort is not exposed by this endpoint.",
            ),
            (
                "cost",
                "Local GPU compute reports slot hours instead of cloud tokens.",
            ),
            (
                "low_memory",
                "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess).",
            ),
        ],
    },
];

impl DemoProvider {
    fn held_in(&self, w: &World) -> Option<&Held> {
        let held = self.held.as_ref()?;
        (w.held_provider.as_deref() == Some(self.provider_key)).then_some(held)
    }

    /// A provider this machine cannot use has neither an import nor a sign-in.
    fn hooks_in(&self, w: &World) -> v1::ProviderHooks {
        match self.held_in(w) {
            Some(_) => v1::ProviderHooks {
                auth_import: false,
                browser_login: false,
                login_paste_code: false,
                ..self.hooks
            },
            None => self.hooks,
        }
    }

    fn descriptor(&self, w: &World) -> v1::ProviderDescriptor {
        let [fill_rgb, edge_rgb, text_rgb] = self.rgb;
        let note = |key| self.turn_notes.iter().find(|(noted, _)| *noted == key);
        let turn_support = CAPABILITY_KEYS.iter().zip(self.turn_support);
        v1::ProviderDescriptor {
            provider_key: self.provider_key.to_owned(),
            harness_key: self.harness_key.to_owned(),
            label: self.label.to_owned(),
            account_label: self.account_label.to_owned(),
            subscription: self.subscription.to_owned(),
            terminal_command: self.terminal_command.to_owned(),
            badge: Some(v1::ProviderBadge {
                letters: self.letters.to_owned(),
                fill_rgb,
                edge_rgb,
                text_rgb,
            }),
            hooks: Some(self.hooks_in(w)),
            turn_support: turn_support
                .map(|(&key, support)| v1::Capability {
                    key: key.to_owned(),
                    support: Some(support as i32),
                    reason: note(key).map_or_else(String::new, |(_, why)| (*why).to_owned()),
                    ..Default::default()
                })
                .collect(),
            login_blocker: self
                .held_in(w)
                .map_or_else(String::new, |held| held.reason.to_owned()),
            keyless_label: self
                .keyless
                .as_ref()
                .map_or_else(String::new, |entry| entry.label.to_owned()),
        }
    }
}

pub(crate) fn descriptors(w: &World) -> Vec<v1::ProviderDescriptor> {
    let providers = PROVIDERS.iter();
    providers.map(|provider| provider.descriptor(w)).collect()
}

impl ShadowControls {
    /// Makes this a machine that cannot use the provider's accounts; `false` when the demo has no reason to give for it.
    pub fn hold_provider(&self, provider_key: &str) -> bool {
        let mut providers = PROVIDERS.iter();
        let known = providers.any(|p| p.provider_key == provider_key && p.held.is_some());
        if known {
            self.shared.world.lock().held_provider = Some(provider_key.to_owned());
        }
        known
    }

    /// Ends [`Self::hold_provider`]; `false` when no provider was held.
    pub fn release_provider(&self) -> bool {
        self.shared.world.lock().held_provider.take().is_some()
    }
}

/// `None` for a provider the demo host does not have.
pub(crate) fn hooks(w: &World, provider_key: &str) -> Option<v1::ProviderHooks> {
    let mut providers = PROVIDERS.iter();
    let found = providers.find(|provider| provider.provider_key == provider_key)?;
    Some(found.hooks_in(w))
}

/// The daemon's hook checks for a new source: a `Custom` one is an endpoint, and an import copies a login.
pub(crate) fn admit_new_source(
    w: &World,
    source: &v1::AccountSource,
    imports: bool,
) -> Result<(), Rejection> {
    let hooks = hooks(w, &source.harness_key).unwrap_or(NO_HOOKS);
    let is_custom = source.kind == Some(v1::AccountSourceKind::Custom as i32);
    if (is_custom && !hooks.endpoint) || (imports && !hooks.auth_import) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    crate::source_rules::admit_address(source)
}

/// The daemon's `admit_keyless_add`: the provider's keyless account, or `None` when the request asks for another kind.
pub(crate) fn admit_keyless(
    request: &v1::AddAccountSourceRequest,
    source: &v1::AccountSource,
) -> Result<Option<&'static Keyless>, Rejection> {
    if !request.keyless {
        return Ok(None);
    }
    let invalid = || issue(v1::IssueCode::InvalidArgument);
    let entry = PROVIDERS
        .iter()
        .find(|provider| provider.provider_key == source.harness_key)
        .and_then(|provider| provider.keyless.as_ref())
        .ok_or_else(invalid)?;
    let imports = request
        .import_source_path
        .as_deref()
        .is_some_and(|path| !path.is_empty());
    let is_local = source.kind == Some(v1::AccountSourceKind::Local as i32);
    let id = source.r#ref.as_ref().map_or("", |r| r.id.as_str());
    if imports || !is_local || (!id.is_empty() && id != entry.account_id) {
        return Err(invalid());
    }
    Ok(Some(entry))
}

/// The logins the demo host's computer holds; no file is read.
pub(crate) fn login_scan(w: &World) -> v1::LocalLoginScan {
    let below_home = |folder: &[&str]| {
        let separator = if cfg!(windows) { "\\" } else { "/" };
        [&[HOME], folder].concat().join(separator)
    };
    let login = |provider: &'static str, folder: &[&str], ids: &[(&'static str, &str)]| {
        let mut keys = LoginKeys::new(provider);
        for (name, value) in ids {
            keys.add(name, Some(value));
        }
        let keys = keys.into_vec().into_iter();
        v1::DetectedLogin {
            provider_key: provider.to_owned(),
            source_path: below_home(folder),
            keys: keys
                .map(|identity| v1::DetectedLoginKey {
                    key: identity.key,
                    strength: Some(wire_strength(identity.strength) as i32),
                })
                .collect(),
        }
    };
    let found = [
        login(
            "claude",
            &[".claude"],
            &[
                ("acct", "5b0c7e1a-3f42-4d86-9a17-c2d4e6f80b13"),
                ("email", "me@example.com"),
            ],
        ),
        login("codex", &[".codex"], &[("email", "me@example.com")]),
        login(
            "antigravity",
            &[".gemini", "antigravity-acp"],
            &[("email", "me@example.com")],
        ),
        login(
            "opencode",
            &[".local", "share", "opencode"],
            &[("key", "6:openai|3:api|1:k")],
        ),
    ];
    let uncopyable = |provider: &str, source_path, reason: &str| v1::LocalLoginIssue {
        provider_key: provider.to_owned(),
        source_path,
        reason: reason.to_owned(),
        uncopyable: true,
    };
    let (mut logins, mut issues) = (Vec::new(), Vec::new());
    for login in found {
        let mut providers = PROVIDERS.iter();
        let provider = providers.find(|provider| provider.provider_key == login.provider_key);
        match provider.and_then(|provider| provider.held_in(w)) {
            Some(held) => issues.push(uncopyable(
                &login.provider_key,
                login.source_path,
                held.login,
            )),
            None => logins.push(login),
        }
    }
    v1::LocalLoginScan { logins, issues }
}

fn wire_strength(strength: IdentityStrength) -> v1::LoginKeyStrength {
    match strength {
        IdentityStrength::Account => v1::LoginKeyStrength::Account,
        IdentityStrength::ApiKey => v1::LoginKeyStrength::ApiKey,
        IdentityStrength::Token => v1::LoginKeyStrength::Token,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use akort_accounts::upstream_identity::is_derived_identity;

    use super::*;
    use crate::ShadowBackend;
    use crate::atlas::ENV_LOCAL;
    use crate::client::AkortClient;

    fn meta(client: &ShadowBackend) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: client.caller_device_id().into(),
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.into(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    async fn page(
        client: &ShadowBackend,
        page_size: u32,
        page_token: &str,
        scan_local_logins: bool,
    ) -> v1::ListAccountSourcesResponse {
        let window = v1::Window {
            page: Some(v1::PageRequest {
                page_size,
                page_token: page_token.into(),
            }),
            ..Default::default()
        };
        client
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: Some(window),
                scan_local_logins,
            })
            .await
            .expect("listed")
    }

    async fn sign_in(client: &ShadowBackend, provider: &str, name: &str) -> v1::Receipt {
        client
            .launch_local_account_login(v1::LaunchLocalAccountLoginRequest {
                meta: meta(client),
                provider_key: provider.into(),
                account_name: Some(name.into()),
                ..Default::default()
            })
            .await
            .expect("answered")
    }

    fn local(provider: &str, id: &str, identity: &str) -> v1::AccountSource {
        v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: provider.into(),
            label: "Imported".into(),
            enabled: true,
            upstream_identity: identity.into(),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            generation: 1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn only_the_first_page_lists_the_providers_and_scans_when_asked() {
        let (client, _controls) = ShadowBackend::atlas();
        let first = page(&client, 1, "", false).await;
        assert_eq!(first.providers, descriptors(&World::default()));
        assert_eq!(first.local_logins, None);
        let scanned = page(&client, 1, "", true).await;
        assert_eq!(scanned.local_logins, Some(login_scan(&World::default())));

        let all = page(&client, 0, "", false).await.rows;
        let token = first.page.expect("page").next_page_token;
        assert!(!token.is_empty());
        let later = page(&client, 1, &token, true).await;
        assert_eq!(
            (first.rows, later.rows),
            (vec![all[0].clone()], vec![all[1].clone()])
        );
        assert!(later.providers.is_empty());
        assert_eq!(later.local_logins, None);
    }

    #[test]
    fn the_five_descriptors_are_valid_and_in_display_order() {
        let listed = descriptors(&World::default());
        let keys: Vec<_> = listed.iter().map(|p| p.provider_key.as_str()).collect();
        assert_eq!(keys, akort_proto::ACCOUNT_PROVIDERS);
        for provider in &listed {
            let badge = provider.badge.as_ref().expect("badge");
            assert_eq!(badge.letters.chars().count(), 2);
            let colours = [badge.fill_rgb, badge.edge_rgb, badge.text_rgb];
            assert!(colours.iter().all(|rgb| *rgb <= 0xFF_FFFF));
            let texts = [
                &provider.label,
                &provider.account_label,
                &provider.subscription,
                &provider.terminal_command,
            ];
            assert!(texts.iter().all(|text| text.len() <= 256));
            assert!(!provider.label.is_empty() && !provider.account_label.is_empty());
            let columns: Vec<_> = provider.turn_support.iter().map(|c| &c.key).collect();
            assert_eq!(columns, CAPABILITY_KEYS.iter().collect::<Vec<_>>());
        }
        for demo in &PROVIDERS {
            let mut noted = demo.turn_notes.iter();
            assert!(noted.all(|(key, _)| CAPABILITY_KEYS.contains(key)));
        }
    }

    #[tokio::test]
    async fn found_logins_have_derived_keys_that_no_seeded_account_uses() {
        let (client, _controls) = ShadowBackend::atlas();
        let listed = page(&client, 0, "", true).await;
        assert!(!listed.rows.is_empty());
        let seeded: BTreeSet<_> = listed.rows.iter().map(|s| &s.upstream_identity).collect();
        let logins = listed.local_logins.expect("scan").logins;
        let providers: Vec<_> = logins.iter().map(|l| l.provider_key.as_str()).collect();
        assert_eq!(providers, ["claude", "codex", "antigravity", "opencode"]);
        assert!(ACCOUNTS_ROOT.starts_with(HOME));
        for login in &logins {
            assert!(login.source_path.starts_with(HOME));
            assert!(!login.keys.is_empty());
            for found in &login.keys {
                assert!(is_derived_identity(&found.key), "{}", found.key);
                assert!(!seeded.contains(&found.key), "{}", found.key);
            }
        }
    }

    #[tokio::test]
    async fn every_found_login_can_be_imported() {
        let (client, _controls) = ShadowBackend::atlas();
        let logins = login_scan(&World::default()).logins;
        assert_eq!(logins.len(), 4);
        for login in logins {
            let provider = &login.provider_key;
            let id = format!("{provider}-imported");
            let receipt = client
                .add_account_source(v1::AddAccountSourceRequest {
                    meta: meta(&client),
                    source: Some(local(provider, &id, &login.keys[0].key)),
                    import_source_path: Some(login.source_path.clone()),
                    ..Default::default()
                })
                .await
                .expect(provider);
            assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
            let mut listed = page(&client, 0, "", false).await.rows.into_iter();
            assert!(
                listed.any(|row| row.r#ref.is_some_and(|r| r.id == id)),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn providers_without_a_browser_login_refuse_a_named_sign_in() {
        let (client, _controls) = ShadowBackend::atlas();
        let before = page(&client, 0, "", false).await.rows;
        for provider in ["local_v1"] {
            let receipt = sign_in(&client, provider, "Work").await;
            let code = receipt.issue.and_then(|issue| issue.code);
            assert_eq!(code, Some(v1::IssueCode::Unsupported as i32), "{provider}");
        }
        assert_eq!(page(&client, 0, "", false).await.rows, before);

        let opencode = sign_in(&client, "opencode", "Work").await;
        assert!(opencode.issue.is_none(), "{opencode:?}");
        assert_eq!(opencode.phase, Some(v1::ReceiptPhase::Accepted as i32));
    }
}
