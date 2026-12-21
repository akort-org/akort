use akort_proto::ACCOUNT_PROVIDERS;
use akort_proto::onboarding::isolated_account_display_path;

use crate::session::DesktopSession;

use super::catalog_probe::probe_local_providers_in;
use super::projects_cache::user_home_dir;
use super::state::ui_state;

pub(super) const ISOLATED_CLI_LOGIN_HINT: &str = "Isolated home · CLI login required";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedSubscription {
    pub uid: u64,
    pub slug: String,
    pub origin_tag: String,
    pub import_from_detected: bool,
    pub existing_account_id: Option<String>,
    pub home_path: Option<String>,
    pub base_url: Option<String>,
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

impl ProviderEntry {
    pub fn is_supported(&self) -> bool {
        is_supported_account_provider(self.account_provider_key)
    }
}

pub fn is_supported_account_provider(provider_key: Option<&str>) -> bool {
    provider_key.is_some_and(|key| ACCOUNT_PROVIDERS.contains(&key))
}

pub fn supports_local_credential_import(provider_key: Option<&str>) -> bool {
    cfg!(unix) && matches!(provider_key, Some("claude" | "codex"))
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

pub(super) struct BuiltinSpec {
    pub id: &'static str,
    pub account_key: Option<&'static str>,
    pub name: &'static str,
    pub glyph: &'static str,
    pub palette: (u32, u32, u32),
    pub path_segment: &'static str,
    pub default_slug: &'static str,
    pub base_url: Option<&'static str>,
    pub endpoint_label: Option<&'static str>,
}

const fn builtin(
    id: &'static str,
    account_key: Option<&'static str>,
    name: &'static str,
    glyph: &'static str,
    palette: (u32, u32, u32),
    paths: (&'static str, &'static str),
    endpoint: Option<(&'static str, &'static str)>,
) -> BuiltinSpec {
    BuiltinSpec {
        id,
        account_key,
        name,
        glyph,
        palette,
        path_segment: paths.0,
        default_slug: paths.1,
        base_url: match endpoint {
            Some((url, _)) => Some(url),
            None => None,
        },
        endpoint_label: match endpoint {
            Some((_, label)) => Some(label),
            None => None,
        },
    }
}

pub(super) const BUILTIN_PROVIDERS: [BuiltinSpec; 14] = [
    builtin(
        "claude",
        Some("claude"),
        "Claude Code",
        "Cl",
        (0x2E2311, 0x5A421B, 0xFCD34D),
        ("claude", "personal"),
        None,
    ),
    builtin(
        "antigravity",
        Some("antigravity"),
        "Antigravity",
        "Ag",
        (0x231B3D, 0x3F2E6E, 0xA78BFA),
        ("antigravity", "primary"),
        None,
    ),
    builtin(
        "codex",
        Some("codex"),
        "Codex",
        "Cx",
        (0x11342C, 0x1D5245, 0x6EE7B7),
        ("codex", "personal"),
        None,
    ),
    builtin(
        "opencode",
        Some("opencode"),
        "OpenCode",
        "Oc",
        (0x162B4D, 0x27467A, 0x93C5FD),
        ("opencode", "default-cli"),
        None,
    ),
    builtin(
        "local_v1",
        Some("local_v1"),
        "Ollama · Local",
        "Ol",
        (0x1D1E42, 0x343778, 0xA5B4FC),
        ("ollama", "local-gpu"),
        Some(("http://127.0.0.1:11434/v1", "localhost:11434")),
    ),
    builtin(
        "cursor",
        None,
        "Cursor",
        "Cu",
        (0x3B1D26, 0x662E3F, 0xFB7185),
        ("cursor", "personal"),
        None,
    ),
    builtin(
        "kiro",
        None,
        "Kiro",
        "Ki",
        (0x231B3D, 0x3D2F60, 0xC4B5FD),
        ("kiro", "primary"),
        None,
    ),
    builtin(
        "openrouter",
        None,
        "OpenRouter",
        "Or",
        (0x162B4D, 0x27467A, 0x7DD3FC),
        ("openrouter", "primary"),
        Some(("https://openrouter.ai/api/v1", "openrouter.ai")),
    ),
    builtin(
        "lmstudio",
        None,
        "LM Studio",
        "Lm",
        (0x1D1E42, 0x343778, 0xA5B4FC),
        ("lmstudio", "local"),
        Some(("http://127.0.0.1:1234/v1", "localhost:1234")),
    ),
    builtin(
        "bedrock",
        None,
        "Amazon Bedrock",
        "Br",
        (0x2E2311, 0x5A421B, 0xFBBF24),
        ("bedrock", "aws-prod"),
        None,
    ),
    builtin(
        "vertex",
        None,
        "Google Vertex",
        "Vx",
        (0x162B4D, 0x27467A, 0x60A5FA),
        ("vertex", "gcp-main"),
        None,
    ),
    builtin(
        "azure",
        None,
        "Azure OpenAI",
        "Az",
        (0x132B3B, 0x24506B, 0x38BDF8),
        ("azure", "enterprise"),
        None,
    ),
    builtin(
        "groq",
        None,
        "Groq",
        "Gq",
        (0x331F16, 0x5E3724, 0xFB923C),
        ("groq", "fast"),
        Some(("https://api.groq.com/openai/v1", "api.groq.com")),
    ),
    builtin(
        "together",
        None,
        "Together AI",
        "Tg",
        (0x11342C, 0x1D5245, 0x34D399),
        ("together", "primary"),
        Some(("https://api.together.xyz/v1", "api.together.xyz")),
    ),
];

pub(super) fn alloc_uid(next_uid: &mut u64) -> u64 {
    let uid = *next_uid;
    *next_uid = next_uid.saturating_add(1);
    uid
}

pub(super) fn base_entry(spec: &BuiltinSpec) -> ProviderEntry {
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

pub(super) fn mk_sub(uid: &mut u64, slug: &str, origin: &str, imported: bool) -> NamedSubscription {
    NamedSubscription {
        uid: alloc_uid(uid),
        slug: slug.to_owned(),
        origin_tag: origin.to_owned(),
        import_from_detected: imported,
        existing_account_id: None,
        home_path: None,
        base_url: None,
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
                entry.detected_hint = Some(ISOLATED_CLI_LOGIN_HINT.to_owned());
                entry.subs = vec![mk_sub(next_uid, "primary", ISOLATED_CLI_LOGIN_HINT, false)];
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
                entry.detected_hint = Some(ISOLATED_CLI_LOGIN_HINT.to_owned());
                entry.subs = vec![mk_sub(
                    next_uid,
                    "default-cli",
                    ISOLATED_CLI_LOGIN_HINT,
                    false,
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
    if !provider.is_supported() {
        if let Some(endpoint) = &provider.endpoint_label {
            return format!("{endpoint} · connect via + Custom /v1");
        }
        if let Some(hint) = &provider.detected_hint {
            return format!("{hint} · coming soon");
        }
        return "Coming soon · connect via + Custom /v1".to_owned();
    }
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
        provider.subs[0]
            .home_path
            .clone()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| {
                isolated_account_display_path(&provider.path_segment, &provider.subs[0].slug)
            })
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
        if p.is_supported() && p.checked {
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
