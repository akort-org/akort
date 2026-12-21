use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use akort_gpui::theme::{self, AgentState, Token};

fn design_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../design")
}

fn agent_state_token_name(state: AgentState) -> &'static str {
    match state {
        AgentState::Running => "state.running",
        AgentState::Waiting => "state.waiting",
        AgentState::NeedsYou => "state.needs-you",
        AgentState::Queued => "state.queued",
        AgentState::Done => "state.done",
        AgentState::Failed => "state.failed",
        AgentState::Stopped => "state.stopped",
    }
}

fn canonical_theme_colors() -> BTreeMap<&'static str, Token> {
    let mut map = BTreeMap::from([
        ("elevation.bg", theme::BG),
        ("elevation.nav", theme::NAV),
        ("elevation.panel", theme::PANEL),
        ("elevation.raised", theme::RAISED),
        ("elevation.tray", theme::TRAY),
        ("elevation.menu", theme::MENU),
        ("elevation.palette", theme::PALETTE),
        ("surface.active", theme::SURFACE_ACTIVE),
        ("surface.tile", theme::TILE),
        ("surface.dots", theme::DOTS),
        ("border.hairline", theme::HAIRLINE),
        ("border.line", theme::LINE),
        ("border.card-edge", theme::CARD_EDGE),
        ("border.hover-edge", theme::HOVER_EDGE),
        ("border.track", theme::TRACK),
        ("border.edge", theme::EDGE),
        ("border.input-edge", theme::INPUT_EDGE),
        ("border.edge-idle", theme::EDGE_IDLE),
        ("border.path", theme::PATH),
        ("border.lip", theme::LIP),
        ("border.highlight", theme::HIGHLIGHT),
        ("text.ink", theme::INK),
        ("text.body", theme::BODY),
        ("text.muted", theme::MUTED),
        ("text.tertiary", theme::TERTIARY),
        ("text.disabled", theme::DISABLED),
        ("semantic.primary", theme::PRIMARY),
        ("semantic.on-primary", theme::ON_PRIMARY),
        ("semantic.accent", theme::ACCENT),
        ("semantic.focus", theme::FOCUS),
        ("semantic.tint", theme::TINT),
        ("semantic.danger", theme::DANGER),
        ("semantic.brand", theme::BRAND),
        ("semantic.reconnect", theme::RECONNECT),
        ("status.positive", theme::STATUS_POSITIVE),
        ("status.blue", theme::STATUS_BLUE),
        ("status.warn", theme::STATUS_WARN),
        ("status.purple", theme::STATUS_PURPLE),
        ("status.red", theme::STATUS_RED),
    ]);

    for state in AgentState::ALL {
        let prev = map.insert(agent_state_token_name(state), state.color());
        assert!(prev.is_none(), "duplicate canonical key for {state:?}");
    }

    map
}

fn parse_hex_color(raw: &str, line_no: usize) -> u32 {
    let hex = raw
        .strip_prefix('#')
        .unwrap_or_else(|| panic!("line {line_no}: expected `#RRGGBB`, got `{raw}`"));
    assert!(
        hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "line {line_no}: expected 6 ASCII hex digits, got `{raw}`"
    );
    u32::from_str_radix(hex, 16)
        .unwrap_or_else(|err| panic!("line {line_no}: invalid hex `{raw}`: {err}"))
}

fn parse_akdesign_color_tokens(source: &str) -> BTreeMap<String, u32> {
    let mut parsed = BTreeMap::new();
    let mut saw_tokens_block = false;
    let mut brace_depth: usize = 0;

    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }

        if brace_depth == 0 {
            if line.starts_with("tokens ") {
                assert!(
                    !saw_tokens_block,
                    "line {line_no}: multiple `tokens` blocks"
                );
                saw_tokens_block = true;
                let opens = line.matches('{').count();
                let closes = line.matches('}').count();
                assert!(
                    opens >= 1,
                    "line {line_no}: expected `{{` to open `tokens` block"
                );
                brace_depth = (brace_depth + opens)
                    .checked_sub(closes)
                    .unwrap_or_else(|| panic!("line {line_no}: unbalanced `}}`"));
            }
            continue;
        }

        if line == "}" {
            brace_depth -= 1;
            continue;
        }

        let opens = line.matches('{').count();
        let closes = line.matches('}').count();
        assert!(
            opens == 0 && closes == 0,
            "line {line_no}: unexpected brace inside `tokens` block: `{line}`"
        );

        let parts: Vec<&str> = line.split_whitespace().collect();
        assert!(
            parts.len() == 4 && parts[0] == "color" && parts[2] == "=",
            "line {line_no}: expected `color <name> = #<RRGGBB>`, got `{line}`"
        );

        let name = parts[1];
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'),
            "line {line_no}: invalid token name `{name}`"
        );

        let value = parse_hex_color(parts[3], line_no);
        assert!(
            parsed.insert(name.to_owned(), value).is_none(),
            "line {line_no}: duplicate color token `{name}`"
        );
    }

    assert!(saw_tokens_block, "missing `tokens` block in .akdesign file");
    assert!(
        brace_depth == 0,
        "unclosed `tokens` block in .akdesign file"
    );
    assert!(
        !parsed.is_empty(),
        "parsed zero color tokens from .akdesign file"
    );
    parsed
}

fn validate_akdesign_manifest(source: &str) {
    assert!(
        !source.trim().is_empty(),
        "design/akdesign.toml must not be empty"
    );

    let mut current_section: Option<String> = None;
    let mut top_keys = BTreeMap::new();
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let section = rest
                .strip_suffix(']')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| panic!("line {line_no}: malformed TOML header `{line}`"));
            assert!(
                section
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'),
                "line {line_no}: invalid TOML section `{section}`"
            );
            current_section = Some(section.to_owned());
            sections.entry(section.to_owned()).or_default();
            continue;
        }

        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("line {line_no}: expected `key = value`, got `{line}`"));
        let key = key.trim();
        let value = value.trim();
        assert!(
            !key.is_empty() && !value.is_empty(),
            "line {line_no}: empty TOML key or value in `{line}`"
        );
        if value.starts_with('"') {
            assert!(
                value.len() >= 2 && value.ends_with('"'),
                "line {line_no}: unterminated TOML string in `{line}`"
            );
        }

        let target = match current_section.as_deref() {
            Some(sec) => sections.entry(sec.to_owned()).or_default(),
            None => &mut top_keys,
        };
        assert!(
            target.insert(key.to_owned(), value.to_owned()).is_none(),
            "line {line_no}: duplicate TOML key `{key}`"
        );
    }

    assert!(
        top_keys
            .get("name")
            .is_some_and(|v| v.starts_with('"') && v.ends_with('"') && v.len() > 2),
        "design/akdesign.toml must define a non-empty quoted `name`"
    );
    assert_eq!(
        top_keys.get("default_mode").map(String::as_str),
        Some("\"oled\""),
        "design/akdesign.toml must set `default_mode = \"oled\"`"
    );
    assert_eq!(
        top_keys.get("color_profile").map(String::as_str),
        Some("\"Srgb\""),
        "design/akdesign.toml must set `color_profile = \"Srgb\"`"
    );
    let rules = sections
        .get("rules")
        .expect("design/akdesign.toml must contain a [rules] section");
    assert_eq!(
        rules.get("require_tokens").map(String::as_str),
        Some("true"),
        "design/akdesign.toml [rules] must set `require_tokens = true`"
    );
}

#[test]
fn akdesign_manifest_is_present_and_valid() {
    let manifest_path = design_dir().join("akdesign.toml");
    let source = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", manifest_path.display()));
    validate_akdesign_manifest(&source);
}

#[test]
fn akdesign_oled_tokens_match_theme_colors_bidirectionally() {
    let tokens_path = design_dir().join("tokens/akort-oled.akdesign");
    let source = fs::read_to_string(&tokens_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", tokens_path.display()));
    let akdesign_tokens = parse_akdesign_color_tokens(&source);
    let theme_tokens = canonical_theme_colors();

    let akdesign_keys: BTreeSet<&str> = akdesign_tokens.keys().map(String::as_str).collect();
    let theme_keys: BTreeSet<&str> = theme_tokens.keys().copied().collect();

    let missing_in_akdesign: Vec<&str> = theme_keys.difference(&akdesign_keys).copied().collect();
    let extra_in_akdesign: Vec<&str> = akdesign_keys.difference(&theme_keys).copied().collect();
    assert!(
        missing_in_akdesign.is_empty() && extra_in_akdesign.is_empty(),
        "token key mismatch: missing_in_akdesign={missing_in_akdesign:?}, extra_in_akdesign={extra_in_akdesign:?}"
    );

    let mut mismatches = Vec::new();
    for (name, expected_token) in &theme_tokens {
        let actual_hex = akdesign_tokens[*name];
        let expected_hex = expected_token.hex();
        if actual_hex != expected_hex {
            mismatches.push(format!(
                "{name}: akdesign=#{actual_hex:06X} != theme=#{expected_hex:06X}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "color value mismatches:\n{}",
        mismatches.join("\n")
    );

    assert_eq!(theme_tokens.len(), 46);
}

#[test]
fn theme_aliases_and_composites_match_canonical_tokens() {
    assert_eq!(theme::COMPOSER, theme::PANEL);
    assert_eq!(theme::WARN, theme::STATUS_WARN);
    assert_eq!(theme::RUNNING_DOT, AgentState::Running.color());
    assert_eq!(theme::WAITING_DOT, AgentState::Waiting.color());
    assert_eq!(theme::NEEDS_YOU_DOT, AgentState::NeedsYou.color());
    assert_eq!(theme::RECONNECTING.fill, theme::STATUS_WARN);
    assert_eq!(theme::RECONNECTING.text, theme::RECONNECT);
    assert_eq!(
        theme::ELEVATIONS,
        [
            theme::BG,
            theme::NAV,
            theme::PANEL,
            theme::RAISED,
            theme::TRAY,
            theme::MENU,
            theme::PALETTE,
        ]
    );
}
