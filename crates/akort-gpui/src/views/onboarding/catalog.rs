use std::path::Path;

use akort_client::{StoreSnapshot, v1};
use akort_proto::onboarding::{isolated_account_display_path, normalize_account_slug_hint};

use crate::session::DesktopSession;

use super::projects_cache::user_home_dir;
use super::state::ui_state;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedSubscription {
    pub uid: u64,
    pub slug: String,
    pub origin_tag: String,
    pub import_from_detected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEntry {
    pub id: String,
    pub account_provider_key: Option<&'static str>,
    pub display_name: String,
    pub glyph: String,
    pub glyph_palette: (u32, u32, u32),
    pub path_segment: String,
    pub default_slug: &'static str,
    pub detected: bool,
    pub detected_hint: Option<String>,
    pub import_source_path: Option<String>,
    pub base_url: Option<String>,
    pub endpoint_label: Option<String>,
    pub checked: bool,
    pub is_custom_v1: bool,
    pub subs: Vec<NamedSubscription>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnboardingProviderSummary {
    pub total_providers: usize,
    pub detected_providers: usize,
    pub other_providers: usize,
    pub checked_providers: usize,
    pub named_accounts: usize,
    pub summary_labels: Vec<String>,
}

struct BuiltinSpec {
    id: &'static str,
    account_key: Option<&'static str>,
    name: &'static str,
    glyph: &'static str,
    palette: (u32, u32, u32),
    path_segment: &'static str,
    default_slug: &'static str,
    base_url: Option<&'static str>,
    endpoint_label: Option<&'static str>,
}

const BUILTIN_PROVIDERS: [BuiltinSpec; 14] = [
    BuiltinSpec {
        id: "claude",
        account_key: Some("claude"),
        name: "Claude Code",
        glyph: "Cl",
        palette: (0x2E2311, 0x5A421B, 0xFCD34D),
        path_segment: "claude",
        default_slug: "personal",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "antigravity",
        account_key: Some("antigravity"),
        name: "Antigravity",
        glyph: "Ag",
        palette: (0x231B3D, 0x3F2E6E, 0xA78BFA),
        path_segment: "antigravity",
        default_slug: "primary",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "codex",
        account_key: Some("codex"),
        name: "Codex",
        glyph: "Cx",
        palette: (0x11342C, 0x1D5245, 0x6EE7B7),
        path_segment: "codex",
        default_slug: "personal",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "opencode",
        account_key: Some("opencode"),
        name: "OpenCode",
        glyph: "Oc",
        palette: (0x162B4D, 0x27467A, 0x93C5FD),
        path_segment: "opencode",
        default_slug: "default-cli",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "local_v1",
        account_key: Some("local_v1"),
        name: "Ollama · Local",
        glyph: "Ol",
        palette: (0x1D1E42, 0x343778, 0xA5B4FC),
        path_segment: "ollama",
        default_slug: "local-gpu",
        base_url: Some("http://127.0.0.1:11434/v1"),
        endpoint_label: Some("localhost:11434"),
    },
    BuiltinSpec {
        id: "cursor",
        account_key: None,
        name: "Cursor",
        glyph: "Cu",
        palette: (0x3B1D26, 0x662E3F, 0xFB7185),
        path_segment: "cursor",
        default_slug: "personal",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "kiro",
        account_key: None,
        name: "Kiro",
        glyph: "Ki",
        palette: (0x231B3D, 0x3D2F60, 0xC4B5FD),
        path_segment: "kiro",
        default_slug: "primary",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "openrouter",
        account_key: None,
        name: "OpenRouter",
        glyph: "Or",
        palette: (0x162B4D, 0x27467A, 0x7DD3FC),
        path_segment: "openrouter",
        default_slug: "primary",
        base_url: Some("https://openrouter.ai/api/v1"),
        endpoint_label: Some("openrouter.ai"),
    },
    BuiltinSpec {
        id: "lmstudio",
        account_key: None,
        name: "LM Studio",
        glyph: "Lm",
        palette: (0x1D1E42, 0x343778, 0xA5B4FC),
        path_segment: "lmstudio",
        default_slug: "local",
        base_url: Some("http://127.0.0.1:1234/v1"),
        endpoint_label: Some("localhost:1234"),
    },
    BuiltinSpec {
        id: "bedrock",
        account_key: None,
        name: "Amazon Bedrock",
        glyph: "Br",
        palette: (0x2E2311, 0x5A421B, 0xFBBF24),
        path_segment: "bedrock",
        default_slug: "aws-prod",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "vertex",
        account_key: None,
        name: "Google Vertex",
        glyph: "Vx",
        palette: (0x162B4D, 0x27467A, 0x60A5FA),
        path_segment: "vertex",
        default_slug: "gcp-main",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "azure",
        account_key: None,
        name: "Azure OpenAI",
        glyph: "Az",
        palette: (0x132B3B, 0x24506B, 0x38BDF8),
        path_segment: "azure",
        default_slug: "enterprise",
        base_url: None,
        endpoint_label: None,
    },
    BuiltinSpec {
        id: "groq",
        account_key: None,
        name: "Groq",
        glyph: "Gq",
        palette: (0x331F16, 0x5E3724, 0xFB923C),
        path_segment: "groq",
        default_slug: "fast",
        base_url: Some("https://api.groq.com/openai/v1"),
        endpoint_label: Some("api.groq.com"),
    },
    BuiltinSpec {
        id: "together",
        account_key: None,
        name: "Together AI",
        glyph: "Tg",
        palette: (0x11342C, 0x1D5245, 0x34D399),
        path_segment: "together",
        default_slug: "primary",
        base_url: Some("https://api.together.xyz/v1"),
        endpoint_label: Some("api.together.xyz"),
    },
];

pub(super) fn alloc_uid(next_uid: &mut u64) -> u64 {
    let uid = *next_uid;
    *next_uid = next_uid.saturating_add(1);
    uid
}

fn base_entry(spec: &BuiltinSpec) -> ProviderEntry {
    ProviderEntry {
        id: spec.id.to_owned(),
        account_provider_key: spec.account_key,
        display_name: spec.name.to_owned(),
        glyph: spec.glyph.to_owned(),
        glyph_palette: spec.palette,
        path_segment: spec.path_segment.to_owned(),
        default_slug: spec.default_slug,
        detected: false,
        detected_hint: None,
        import_source_path: None,
        base_url: spec.base_url.map(str::to_owned),
        endpoint_label: spec.endpoint_label.map(str::to_owned),
        checked: false,
        is_custom_v1: false,
        subs: Vec::new(),
    }
}

fn mk_sub(uid: &mut u64, slug: &str, origin: &str, imported: bool) -> NamedSubscription {
    NamedSubscription {
        uid: alloc_uid(uid),
        slug: slug.to_owned(),
        origin_tag: origin.to_owned(),
        import_from_detected: imported,
    }
}

pub(super) fn build_shadow_catalog(next_uid: &mut u64) -> Vec<ProviderEntry> {
    let mut entries: Vec<ProviderEntry> = BUILTIN_PROVIDERS.iter().map(base_entry).collect();
    for entry in &mut entries {
        match entry.id.as_str() {
            "claude" => {
                entry.detected = true;
                entry.checked = true;
                entry.detected_hint = Some("from ~/.claude".to_owned());
                entry.subs = vec![
                    mk_sub(next_uid, "personal", "from ~/.claude", true),
                    mk_sub(next_uid, "work", "OAuth ready", false),
                ];
            }
            "antigravity" => {
                entry.detected = true;
                entry.checked = true;
                entry.detected_hint = Some("from ~/.antigravity".to_owned());
                entry.subs = vec![mk_sub(next_uid, "primary", "from ~/.antigravity", true)];
            }
            "codex" => {
                entry.detected = true;
                entry.checked = true;
                entry.detected_hint = Some("from ~/.codex".to_owned());
                entry.subs = vec![mk_sub(next_uid, "personal", "from ~/.codex", true)];
            }
            "opencode" => {
                entry.detected = true;
                entry.checked = true;
                entry.detected_hint = Some("from ~/.config/opencode".to_owned());
                entry.subs = vec![mk_sub(
                    next_uid,
                    "default-cli",
                    "from ~/.config/opencode",
                    true,
                )];
            }
            "local_v1" => {
                entry.detected = true;
                entry.checked = true;
                entry.detected_hint = Some("localhost:11434".to_owned());
                entry.subs = vec![mk_sub(next_uid, "local-gpu", "localhost:11434", false)];
            }
            "cursor" => {
                entry.detected = true;
                entry.checked = false;
                entry.detected_hint = Some("Found session in ~/.cursor".to_owned());
            }
            _ => {}
        }
    }
    entries
}

fn harness_is_connected(snapshot: &StoreSnapshot, key: &str) -> bool {
    snapshot.harnesses.values().any(|h| {
        (h.harness_key == key || h.adapter_key == key)
            && h.connection == Some(v1::HarnessConnection::Connected as i32)
    })
}

fn probe_dir(home: Option<&Path>, rel: &str, hint: &str) -> Option<(String, Option<String>)> {
    let path = home?.join(rel);
    path.is_dir()
        .then(|| (hint.to_owned(), Some(path.to_string_lossy().into_owned())))
}

pub fn probe_local_providers_in(
    home: Option<&Path>,
    snapshot: &StoreSnapshot,
    next_uid: &mut u64,
) -> Vec<ProviderEntry> {
    let mut entries: Vec<ProviderEntry> = BUILTIN_PROVIDERS.iter().map(base_entry).collect();
    for entry in &mut entries {
        let probe = match entry.id.as_str() {
            "claude" => probe_dir(home, ".claude", "from ~/.claude"),
            "antigravity" => probe_dir(home, ".antigravity", "from ~/.antigravity")
                .or_else(|| probe_dir(home, ".config/antigravity", "from ~/.config/antigravity")),
            "codex" => probe_dir(home, ".codex", "from ~/.codex"),
            "opencode" => probe_dir(home, ".config/opencode", "from ~/.config/opencode"),
            "local_v1" => std::env::var("OLLAMA_HOST")
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .map(|h| (h, None))
                .or_else(|| {
                    home.is_some_and(|h| h.join(".ollama").is_dir())
                        .then(|| ("localhost:11434".to_owned(), None))
                }),
            "cursor" => probe_dir(home, ".cursor", "Found session in ~/.cursor"),
            _ => None,
        };

        let existing: Vec<&v1::AccountSource> = snapshot
            .account_sources
            .values()
            .filter(|src| Some(src.harness_key.as_str()) == entry.account_provider_key)
            .collect();
        let live_connected = entry
            .account_provider_key
            .is_some_and(|k| harness_is_connected(snapshot, k));

        if let Some((hint, import_path)) = probe {
            entry.detected = true;
            entry.detected_hint = Some(hint.clone());
            entry.import_source_path = import_path;
            if entry.account_provider_key.is_some() {
                entry.checked = true;
                entry.subs.push(mk_sub(
                    next_uid,
                    entry.default_slug,
                    &hint,
                    entry.base_url.is_none(),
                ));
            }
        } else if live_connected || !existing.is_empty() {
            entry.detected = true;
            entry.checked = true;
            entry.detected_hint = Some("Connected in daemon".to_owned());
        }

        for src in existing {
            let slug = normalize_account_slug_hint(&src.label);
            if !entry.subs.iter().any(|s| s.slug == slug) {
                entry
                    .subs
                    .push(mk_sub(next_uid, &slug, "Existing account", false));
            }
        }
        if entry.checked && entry.subs.is_empty() {
            entry
                .subs
                .push(mk_sub(next_uid, entry.default_slug, "OAuth ready", false));
        }
    }
    entries
}

pub(super) fn ensure_catalog_initialized(session: &DesktopSession) {
    let mut st = ui_state().lock();
    if st.catalog_initialized {
        return;
    }
    let mut uid = st.next_sub_uid;
    st.providers = if session.is_shadow() {
        build_shadow_catalog(&mut uid)
    } else {
        let home = user_home_dir();
        probe_local_providers_in(home.as_deref(), &session.snapshot, &mut uid)
    };
    st.next_sub_uid = uid;
    st.catalog_initialized = true;
}

pub(super) fn provider_path_summary(provider: &ProviderEntry) -> String {
    if !provider.checked || provider.subs.is_empty() {
        if let Some(hint) = &provider.detected_hint {
            return hint.clone();
        }
        if let Some(endpoint) = &provider.endpoint_label {
            return format!("{endpoint} · not enabled");
        }
        return format!("~/.akort/accounts/{}/<name>", provider.path_segment);
    }
    let path = if provider.subs.len() == 1 {
        isolated_account_display_path(&provider.path_segment, &provider.subs[0].slug)
    } else {
        let joined = provider
            .subs
            .iter()
            .map(|s| s.slug.as_str())
            .collect::<Vec<_>>()
            .join(",");
        format!("~/.akort/accounts/{}/{{{joined}}}", provider.path_segment)
    };
    match &provider.endpoint_label {
        Some(endpoint) => format!("{endpoint} · {path}"),
        None => path,
    }
}

pub fn onboarding_provider_summary(session: &DesktopSession) -> OnboardingProviderSummary {
    ensure_catalog_initialized(session);
    let st = ui_state().lock();
    let mut summary = OnboardingProviderSummary {
        total_providers: st.providers.len(),
        ..OnboardingProviderSummary::default()
    };
    for p in &st.providers {
        if p.detected {
            summary.detected_providers += 1;
        } else {
            summary.other_providers += 1;
        }
        if p.checked {
            summary.checked_providers += 1;
            summary.named_accounts += p.subs.len();
            if p.subs.len() == 1 {
                summary
                    .summary_labels
                    .push(format!("{}/{}", p.path_segment, p.subs[0].slug));
            } else if p.subs.len() > 1 {
                let slugs = p
                    .subs
                    .iter()
                    .map(|s| s.slug.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                summary
                    .summary_labels
                    .push(format!("{}/{{{slugs}}}", p.path_segment));
            }
        }
    }
    summary
}
