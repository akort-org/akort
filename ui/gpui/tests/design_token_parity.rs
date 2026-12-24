use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use akort_gpui::theme::{self, AgentState, Token};

macro_rules! const_entries {
    ($(($c:ident, $k:literal)),* $(,)?) => {
        &[$((stringify!($c), $k, theme::$c)),*]
    };
}

const CANONICAL_CONST_ENTRIES: &[(&str, &str, Token)] = const_entries![
    (BG, "elevation.bg"),
    (NAV, "elevation.nav"),
    (PANEL, "elevation.panel"),
    (RAISED, "elevation.raised"),
    (TRAY, "elevation.tray"),
    (MENU, "elevation.menu"),
    (PALETTE, "elevation.palette"),
    (SURFACE_ACTIVE, "surface.active"),
    (TILE, "surface.tile"),
    (DOTS, "surface.dots"),
    (HAIRLINE, "border.hairline"),
    (LINE, "border.line"),
    (CARD_EDGE, "border.card-edge"),
    (HOVER_EDGE, "border.hover-edge"),
    (TRACK, "border.track"),
    (EDGE, "border.edge"),
    (INPUT_EDGE, "border.input-edge"),
    (EDGE_IDLE, "border.edge-idle"),
    (PATH, "border.path"),
    (LIP, "border.lip"),
    (HIGHLIGHT, "border.highlight"),
    (BORDER_PRIMARY, "border.primary"),
    (BORDER_AMBER, "border.amber"),
    (BORDER_POSITIVE, "border.positive"),
    (INK, "text.ink"),
    (BODY, "text.body"),
    (MUTED, "text.muted"),
    (TERTIARY, "text.tertiary"),
    (DISABLED, "text.disabled"),
    (PRIMARY, "semantic.primary"),
    (ON_PRIMARY, "semantic.on-primary"),
    (ACCENT, "semantic.accent"),
    (FOCUS, "semantic.focus"),
    (TINT, "semantic.tint"),
    (DANGER, "semantic.danger"),
    (BRAND, "semantic.brand"),
    (RECONNECT, "semantic.reconnect"),
    (STATUS_POSITIVE, "status.positive"),
    (STATUS_BLUE, "status.blue"),
    (STATUS_WARN, "status.warn"),
    (STATUS_PURPLE, "status.purple"),
    (STATUS_RED, "status.red"),
];
const VERIFIED_ALIASES: &[&str] = &[
    "COMPOSER",
    "WARN",
    "RUNNING_DOT",
    "WAITING_DOT",
    "NEEDS_YOU_DOT",
];

#[derive(Default)]
struct ThemeInventory {
    literals: BTreeMap<String, u32>,
    aliases: BTreeSet<String>,
    state_colors: BTreeMap<String, u32>,
}

struct AkdesignTokens {
    modes: Vec<String>,
    colors: BTreeMap<String, u32>,
    radii: BTreeMap<String, u32>,
}

fn repo_file(rel: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
        .unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

fn valid_name(s: &str, dot: bool) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || (dot && b == b'.'))
}

fn diff<'a>(a: &BTreeSet<&'a str>, b: &BTreeSet<&'a str>) -> (Vec<&'a str>, Vec<&'a str>) {
    (
        a.difference(b).copied().collect(),
        b.difference(a).copied().collect(),
    )
}

fn state_key(s: AgentState) -> &'static str {
    match s {
        AgentState::Running => "state.running",
        AgentState::Waiting => "state.waiting",
        AgentState::NeedsYou => "state.needs-you",
        AgentState::Queued => "state.queued",
        AgentState::Done => "state.done",
        AgentState::Failed => "state.failed",
        AgentState::Stopped => "state.stopped",
    }
}

fn canonical_colors() -> BTreeMap<&'static str, Token> {
    let mut map = BTreeMap::new();
    for &(_, k, t) in CANONICAL_CONST_ENTRIES {
        assert!(map.insert(k, t).is_none(), "dup `{k}`");
    }
    for s in AgentState::ALL {
        assert!(map.insert(state_key(s), s.color()).is_none(), "dup {s:?}");
    }
    map
}

fn tokenize_rust(src: &str) -> Vec<&str> {
    let (bytes, mut out, mut i) = (src.as_bytes(), Vec::new(), 0usize);
    while i < src.len() {
        let rest = &src[i..];
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(src.len(), |n| i + n + 1);
            continue;
        }
        if rest.starts_with("/*") {
            let (mut d, mut j) = (1usize, i + 2);
            while j < bytes.len() && d > 0 {
                if bytes[j..].starts_with(b"/*") {
                    d += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    d -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            assert_eq!(d, 0, "unterminated block comment");
            i = j;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        if ch == '"' {
            i += 1;
            let mut closed = false;
            while i < src.len() {
                let c = src[i..].chars().next().unwrap();
                i += c.len_utf8();
                if c == '\\' && i < src.len() {
                    i += src[i..].chars().next().unwrap().len_utf8();
                } else if c == '"' {
                    closed = true;
                    break;
                }
            }
            assert!(closed, "unterminated string");
        } else if ch == '\'' {
            let mut it = rest.char_indices();
            it.next();
            let hit = it
                .next()
                .and_then(|(_, f)| if f == '\\' { it.next() } else { Some((0, f)) })
                .and_then(|_| it.next())
                .filter(|&(_, c)| c == '\'');
            i = hit.map_or(i + 1, |(o, _)| i + o + 1);
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            while i < src.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
        } else {
            i += ch.len_utf8();
        }
        out.push(&src[start..i]);
    }
    out
}

fn match_delim(toks: &[&str], open_idx: usize, open: &str, close: &str) -> usize {
    assert_eq!(toks[open_idx], open, "expected `{open}` at {open_idx}");
    let mut depth = 0usize;
    for (idx, &t) in toks.iter().enumerate().skip(open_idx) {
        depth = depth + usize::from(t == open) - usize::from(t == close);
        if depth == 0 {
            return idx;
        }
    }
    panic!("unclosed `{open}` at {open_idx}");
}

fn find_top<'a>(
    toks: &[&'a str],
    start: usize,
    targets: &[&str],
    stop_semi: bool,
) -> Option<(usize, &'a str)> {
    let (mut p, mut b, mut br) = (0usize, 0usize, 0usize);
    for (idx, &t) in toks.iter().enumerate().skip(start) {
        match t {
            _ if p == 0 && b == 0 && br == 0 && targets.contains(&t) => return Some((idx, t)),
            ";" if stop_semi && p == 0 && b == 0 && br == 0 => return None,
            "(" => p += 1,
            ")" => p = p.saturating_sub(1),
            "[" => b += 1,
            "]" => b = b.saturating_sub(1),
            "{" => br += 1,
            "}" => br = br.saturating_sub(1),
            _ => {}
        }
    }
    None
}

fn strip_cfg_test<'a>(toks: &[&'a str]) -> Vec<&'a str> {
    let (mut out, mut i) = (Vec::with_capacity(toks.len()), 0usize);
    while i < toks.len() {
        if toks.get(i..i + 2) != Some(&["#", "["][..]) {
            out.push(toks[i]);
            i += 1;
            continue;
        }
        let end = match_delim(toks, i + 1, "[", "]");
        if toks[i + 2..end] != ["cfg", "(", "test", ")"] {
            out.extend_from_slice(&toks[i..=end]);
            i = end + 1;
            continue;
        }
        i = end + 1;
        while toks.get(i..i + 2) == Some(&["#", "["][..]) {
            i = match_delim(toks, i + 1, "[", "]") + 1;
        }
        let (pos, tok) =
            find_top(toks, i, &[";", "{"], false).expect("unterminated #[cfg(test)] item");
        i = if tok == "{" {
            match_delim(toks, pos, "{", "}") + 1
        } else {
            pos + 1
        };
    }
    out
}

fn parse_rust_hex(rhs: &[&str], label: &str) -> Option<u32> {
    let rest = if rhs.first() == Some(&"Token") {
        &rhs[1..]
    } else {
        &rhs[rhs.windows(3).rposition(|w| w == [":", ":", "Token"])? + 3..]
    };
    let arg = match rest {
        ["(", h, ")"] | ["(", h, ",", ")"] => *h,
        _ => return None,
    };
    let clean: String = arg
        .strip_prefix("0x")
        .or_else(|| arg.strip_prefix("0X"))?
        .chars()
        .filter(|&c| c != '_')
        .collect();
    assert!(
        !clean.is_empty() && clean.len() <= 6 && clean.bytes().all(|b| b.is_ascii_hexdigit()),
        "{label}: bad hex `{arg}`"
    );
    Some(u32::from_str_radix(&clean, 16).unwrap())
}

/// The OLED value behind a `Token::themed(Slot::X)` constant.
fn oled_hex(slot: &str) -> u32 {
    let mut field = String::new();
    for (i, c) in slot.chars().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            field.push('_');
        }
        field.push(c.to_ascii_lowercase());
    }
    let src = repo_file("../kit/src/theme/palette.rs");
    let toks = tokenize_rust(&src);
    let start = toks
        .windows(2)
        .position(|w| w == ["static", "OLED"])
        .expect("OLED palette");
    let (open, _) = find_top(&toks, start, &["{"], false).expect("OLED body");
    let body = &toks[open..match_delim(&toks, open, "{", "}")];
    let value = body
        .windows(3)
        .find(|w| w[0] == field && w[1] == ":")
        .unwrap_or_else(|| panic!("OLED palette lacks `{field}`"))[2];
    let hex = value.strip_prefix("0x").expect("hex literal");
    u32::from_str_radix(hex, 16).expect("hex literal")
}

fn parse_theme_inventory(source: &str) -> ThemeInventory {
    let toks = strip_cfg_test(&tokenize_rust(source));
    let (mut inv, mut i) = (ThemeInventory::default(), 0usize);
    while i < toks.len() {
        let cur = if toks[i] != "pub" {
            i += 1;
            continue;
        } else if toks.get(i + 1) == Some(&"(") {
            match_delim(&toks, i + 1, "(", ")") + 1
        } else {
            i + 1
        };
        let (Some(&"const"), Some(&name), Some(&":")) =
            (toks.get(cur), toks.get(cur + 1), toks.get(cur + 2))
        else {
            i += 1;
            continue;
        };
        let Some((eq, _)) = (name != "fn")
            .then(|| find_top(&toks, cur + 3, &["="], true))
            .flatten()
        else {
            i += 1;
            continue;
        };
        let ty = &toks[cur + 3..eq];
        if ty != ["Token"] && !(ty.len() >= 3 && ty[ty.len() - 3..] == [":", ":", "Token"]) {
            i += 1;
            continue;
        }
        let (semi, _) = find_top(&toks, eq + 1, &[";"], false)
            .unwrap_or_else(|| panic!("unterminated `{name}`"));
        let hex = match &toks[eq + 1..semi] {
            [
                "Token",
                ":",
                ":",
                "themed",
                "(",
                "Slot",
                ":",
                ":",
                slot,
                ")",
            ] => Some(oled_hex(slot)),
            rhs => parse_rust_hex(rhs, name),
        };
        match hex {
            Some(hex) => assert!(
                inv.literals.insert(name.to_owned(), hex).is_none(),
                "dup `{name}`"
            ),
            None => assert!(inv.aliases.insert(name.to_owned()), "dup alias `{name}`"),
        }
        i = semi + 1;
    }
    const SIG: &[&str] = &["fn", "color", "(", "self", ")", "-", ">", "Token", "{"];
    let hits: Vec<usize> = (0..toks.len())
        .filter(|&k| toks.get(k..k + SIG.len()) == Some(SIG))
        .collect();
    assert_eq!(hits.len(), 1, "expected one `fn color(self) -> Token`");
    let open = hits[0] + SIG.len() - 1;
    let close = match_delim(&toks, open, "{", "}");
    assert_eq!(
        toks.get(open + 1..open + 4),
        Some(&["match", "self", "{"][..])
    );
    let mclose = match_delim(&toks, open + 3, "{", "}");
    assert_eq!(mclose + 1, close, "trailing tokens in `fn color`");
    let (body, mut pos) = (&toks[open + 4..mclose], 0usize);
    while pos < body.len() {
        let end = find_top(body, pos, &[","], false).map_or(body.len(), |(p, _)| p);
        let arm = &body[pos..end];
        pos = end + 1;
        if arm.is_empty() {
            continue;
        }
        let arrow = arm
            .windows(2)
            .position(|w| w == ["=", ">"])
            .expect("bad `color` arm");
        let v = match &arm[..arrow] {
            ["Self", ":", ":", v] | ["AgentState", ":", ":", v] => *v,
            p => panic!("bad arm {p:?}"),
        };
        let hex = parse_rust_hex(&arm[arrow + 2..], v).expect("state arm must be Token(0x...)");
        assert!(
            inv.state_colors.insert(v.to_owned(), hex).is_none(),
            "dup arm `{v}`"
        );
    }
    inv
}

fn check_inventory(
    inv: &ThemeInventory,
    entries: &[(&str, &str, Token)],
    aliases: &[&str],
) -> Result<(), String> {
    let mut mapped = BTreeMap::new();
    for &(n, _, t) in entries {
        if mapped.insert(n, t.hex()).is_some() {
            return Err(format!("dup `{n}`"));
        }
    }
    let inv_n: BTreeSet<&str> = inv.literals.keys().map(String::as_str).collect();
    let map_n: BTreeSet<&str> = mapped.keys().copied().collect();
    if inv_n != map_n {
        return Err(format!("unmirrored/stale={:?}", diff(&inv_n, &map_n)));
    }
    let diffs: Vec<String> = mapped
        .iter()
        .filter(|(n, h)| inv.literals[**n] != **h)
        .map(|(n, h)| format!("{n}: #{:06X}!=#{h:06X}", inv.literals[*n]))
        .collect();
    if !diffs.is_empty() {
        return Err(format!("hex mismatches: {}", diffs.join(", ")));
    }
    let exp: BTreeSet<&str> = aliases.iter().copied().collect();
    let act: BTreeSet<&str> = inv.aliases.iter().map(String::as_str).collect();
    if act != exp {
        return Err(format!("aliases unverified/stale={:?}", diff(&act, &exp)));
    }
    Ok(())
}

fn parse_hex(raw: &str, ln: usize) -> Result<u32, String> {
    let h = raw
        .strip_prefix('#')
        .filter(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| format!("line {ln}: expected `#RRGGBB`, got `{raw}`"))?;
    u32::from_str_radix(h, 16).map_err(|e| format!("line {ln}: {e}"))
}

fn parse_tokens_header(line: &str, ln: usize) -> Result<(String, Vec<String>), String> {
    let e = |m: &str| format!("line {ln}: {m}");
    let rest = line
        .strip_prefix("tokens")
        .filter(|s| s.starts_with(char::is_whitespace))
        .and_then(|s| s.trim_start().strip_prefix('"'))
        .ok_or_else(|| e("malformed header"))?;
    let (name, after) = rest.split_once('"').ok_or_else(|| e("unterminated name"))?;
    if name.trim().is_empty() || !after.starts_with(char::is_whitespace) {
        return Err(e("invalid header"));
    }
    let body = after
        .trim_start()
        .strip_prefix("modes")
        .and_then(|s| s.trim_start().strip_prefix('='))
        .and_then(|s| s.trim_start().strip_prefix('['))
        .ok_or_else(|| e("missing `modes=[...]`"))?;
    let (raw, _) = body
        .split_once(']')
        .filter(|(_, t)| t.trim() == "{")
        .ok_or_else(|| e("malformed `modes=[...] {`"))?;
    let (mut modes, mut seen) = (Vec::new(), BTreeSet::new());
    for m in raw.split(',').map(str::trim) {
        if !valid_name(m, false) || !seen.insert(m) {
            return Err(e(&format!("bad mode `{m}`")));
        }
        modes.push(m.to_owned());
    }
    Ok((name.to_owned(), modes))
}

fn parse_akdesign(src: &str, req_mode: &str) -> Result<AkdesignTokens, String> {
    let (mut colors, mut modes, mut saw, mut depth) = (BTreeMap::new(), Vec::new(), false, 0usize);
    let mut radii = BTreeMap::new();
    for (idx, raw) in src.lines().enumerate() {
        let (ln, line) = (idx + 1, raw.split("//").next().unwrap_or("").trim());
        if line.is_empty() {
            continue;
        }
        if depth == 0 {
            if line.starts_with("tokens") {
                if saw {
                    return Err(format!("line {ln}: multiple `tokens` blocks"));
                }
                let (name, parsed) = parse_tokens_header(line, ln)?;
                if parsed.len() != 1 || parsed[0] != req_mode {
                    return Err(format!(
                        "line {ln}: tokens `{name}` modes={parsed:?} must be exactly [`{req_mode}`]"
                    ));
                }
                (modes, saw, depth) = (parsed, true, 1);
            }
            continue;
        }
        if line == "}" {
            depth -= 1;
            continue;
        }
        if line.contains('{') || line.contains('}') {
            return Err(format!("line {ln}: unexpected brace"));
        }
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() == 4 && p[0] == "radius" && p[2] == "=" && valid_name(p[1], true) {
            let val = p[3]
                .parse::<u32>()
                .map_err(|e| format!("line {ln}: bad radius `{}`: {e}", p[3]))?;
            if radii.insert(p[1].to_owned(), val).is_some() {
                return Err(format!("line {ln}: dup `{}`", p[1]));
            }
            continue;
        }
        if p.len() != 4 || p[0] != "color" || p[2] != "=" || !valid_name(p[1], true) {
            return Err(format!(
                "line {ln}: expected `color <name> = #RRGGBB` without mode overrides, got `{line}`"
            ));
        }
        let val = parse_hex(p[3], ln)?;
        if colors.insert(p[1].to_owned(), val).is_some() {
            return Err(format!("line {ln}: dup `{}`", p[1]));
        }
    }
    if !saw || depth != 0 || colors.is_empty() {
        return Err("invalid or empty `tokens` block".to_owned());
    }
    Ok(AkdesignTokens {
        modes,
        colors,
        radii,
    })
}

fn validate_manifest(src: &str) -> String {
    let (mut sec, mut vals) = (
        None::<String>,
        BTreeMap::<(Option<String>, String), String>::new(),
    );
    for (idx, raw) in src.lines().enumerate() {
        let (ln, line) = (idx + 1, raw.split('#').next().unwrap_or("").trim());
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let s = rest
                .strip_suffix(']')
                .map(str::trim)
                .filter(|s| valid_name(s, true))
                .unwrap_or_else(|| panic!("line {ln}: bad section"));
            sec = Some(s.to_owned());
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .map(|(k, v)| (k.trim(), v.trim()))
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
            .unwrap_or_else(|| panic!("line {ln}: bad entry"));
        assert!(
            !v.starts_with('"') || (v.len() >= 2 && v.ends_with('"')),
            "line {ln}: unterminated string"
        );
        assert!(
            vals.insert((sec.clone(), k.to_owned()), v.to_owned())
                .is_none(),
            "line {ln}: dup `{k}`"
        );
    }
    let get = |s: Option<&str>, k: &str| {
        vals.get(&(s.map(str::to_owned), k.to_owned()))
            .map(String::as_str)
    };
    assert!(
        get(None, "name").is_some_and(|v| v.starts_with('"') && v.ends_with('"') && v.len() > 2)
    );
    assert_eq!(get(None, "default_mode"), Some("\"oled\""));
    assert_eq!(get(None, "color_profile"), Some("\"Srgb\""));
    assert_eq!(get(Some("rules"), "require_tokens"), Some("true"));
    "oled".to_owned()
}

#[test]
fn akdesign_manifest_is_present_and_valid() {
    assert_eq!(
        validate_manifest(&repo_file("../../design/akdesign.toml")),
        "oled"
    );
}

#[test]
fn akdesign_oled_tokens_match_theme_colors_bidirectionally() {
    let mode = validate_manifest(&repo_file("../../design/akdesign.toml"));
    let inv = parse_theme_inventory(&repo_file("../kit/src/theme.rs"));
    check_inventory(&inv, CANONICAL_CONST_ENTRIES, VERIFIED_ALIASES)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(inv.state_colors.len(), AgentState::ALL.len());
    let mut state_keys = BTreeSet::new();
    for s in AgentState::ALL {
        assert_eq!(
            inv.state_colors.get(&format!("{s:?}")).copied(),
            Some(s.color().hex()),
            "{s:?}"
        );
        assert!(state_keys.insert(state_key(s)));
    }
    let ak = parse_akdesign(&repo_file("../../design/tokens/akort-oled.akdesign"), &mode)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(ak.modes, ["oled"]);
    let theme_tokens = canonical_colors();
    let (ak_k, th_k): (BTreeSet<&str>, BTreeSet<&str>) = (
        ak.colors.keys().map(String::as_str).collect(),
        theme_tokens.keys().copied().collect(),
    );
    let (missing, extra) = diff(&th_k, &ak_k);
    assert!(
        missing.is_empty() && extra.is_empty(),
        "missing={missing:?}, extra={extra:?}"
    );
    let diffs: Vec<String> = theme_tokens
        .iter()
        .filter(|(n, t)| ak.colors[**n] != t.hex())
        .map(|(n, t)| format!("{n}: #{:06X}!=#{:06X}", ak.colors[*n], t.hex()))
        .collect();
    assert!(diffs.is_empty(), "mismatches:\n{}", diffs.join("\n"));
    let radii: BTreeMap<String, u32> = [
        ("radius.card", theme::radius::CARD),
        ("radius.input", theme::radius::INPUT),
        ("radius.btn", theme::radius::BTN),
        ("radius.chip", theme::radius::CHIP),
        ("radius.pill", theme::radius::PILL),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value as u32))
    .collect();
    assert_eq!(ak.radii, radii);
    assert_eq!(
        theme_tokens.len(),
        inv.literals.len() + inv.state_colors.len()
    );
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
            theme::PALETTE
        ]
    );
}

#[test]
fn self_test_detects_unmirrored_canonical_color_in_theme_source() {
    let mut src = repo_file("../kit/src/theme.rs");
    src.push_str("\npub const NEW_UNMIRRORED: Token = Token(0x123456);\n");
    let err = check_inventory(
        &parse_theme_inventory(&src),
        CANONICAL_CONST_ENTRIES,
        VERIFIED_ALIASES,
    )
    .unwrap_err();
    assert!(err.contains("NEW_UNMIRRORED"), "unexpected error: {err}");
}

#[test]
fn self_test_rejects_invalid_tokens_header_modes_and_overrides() {
    for (src, needle) in [
        (
            "tokens \"OLED\" modes=[light, oled] {\n  color elevation.bg = #000000 light=#FFFFFF\n}",
            "must be exactly",
        ),
        (
            "tokens \"OLED\" modes=[oled, light] {\n  color elevation.bg = #000000\n}",
            "must be exactly",
        ),
        (
            "tokens \"OLED\" modes=[light] {\n  color elevation.bg = #000000\n}",
            "must be exactly",
        ),
        (
            "tokens \"OLED\" {\n  color elevation.bg = #000000\n}",
            "modes=",
        ),
        (
            "tokens \"OLED\" modes=[oled] {\n  color elevation.bg = #000000 oled=#111111\n}",
            "without mode overrides",
        ),
        (
            "tokens \"OLED\" modes=[oled] {\n  color elevation.bg = #000000 extra=#222222\n}",
            "without mode overrides",
        ),
    ] {
        let err = parse_akdesign(src, "oled").err().expect("expected error");
        assert!(err.contains(needle), "expected `{needle}` in `{err}`");
    }
    let ok = "tokens \"OLED\" modes=[oled] {\n  color elevation.bg = #09090B\n  radius radius.card = 14\n}";
    let parsed = parse_akdesign(ok, "oled").unwrap();
    assert_eq!(parsed.modes, ["oled"]);
    assert_eq!(parsed.colors["elevation.bg"], 0x09090B);
    assert_eq!(parsed.radii["radius.card"], 14);
}
