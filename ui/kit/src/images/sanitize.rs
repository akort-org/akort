//! Default-deny sanitizers for agent-produced SVG, HTML and Mermaid markup.

use std::collections::BTreeMap;
use std::fmt;

pub const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_HTML_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SanitizeViolation {
    ByteCapExceeded { actual: usize, max: usize },
    InvalidUtf8,
    ScriptElement,
    EventHandlerAttribute(String),
    DangerousUriScheme(String),
    NetworkAccessDenied(String),
    HostFileAccessDenied(String),
    AppBridgeAccessDenied(String),
    ActiveElementDenied(String),
    AnimationElementDenied(String),
    ExternalEntityOrStylesheet,
    ExternalReferenceDenied(String),
    UnsafeMermaidDirective(String),
}

impl fmt::Display for SanitizeViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ByteCapExceeded { actual, max } => {
                write!(f, "input is {actual} bytes, exceeding the {max} byte cap")
            }
            Self::InvalidUtf8 => write!(f, "input is not valid UTF-8"),
            Self::ScriptElement => write!(f, "script element is not allowed"),
            Self::EventHandlerAttribute(attr) => {
                write!(f, "inline event handler `{attr}` is not allowed")
            }
            Self::DangerousUriScheme(value) => write!(f, "dangerous URI scheme in `{value}`"),
            Self::NetworkAccessDenied(value) => write!(f, "network access denied for `{value}`"),
            Self::HostFileAccessDenied(value) => {
                write!(f, "host file access denied for `{value}`")
            }
            Self::AppBridgeAccessDenied(value) => {
                write!(f, "app bridge access denied for `{value}`")
            }
            Self::ActiveElementDenied(tag) => write!(f, "active element `{tag}` is not allowed"),
            Self::AnimationElementDenied(tag) => {
                write!(f, "animation `{tag}` is not allowed")
            }
            Self::ExternalEntityOrStylesheet => {
                write!(f, "external entities and stylesheets are not allowed")
            }
            Self::ExternalReferenceDenied(value) => {
                write!(f, "external reference `{value}` is not allowed")
            }
            Self::UnsafeMermaidDirective(value) => {
                write!(f, "unsafe Mermaid directive `{value}` is not allowed")
            }
        }
    }
}

impl std::error::Error for SanitizeViolation {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizedSvg {
    pub bytes: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InertHtmlResult {
    pub plain_preview: String,
    pub violations: Vec<SanitizeViolation>,
}

fn is_scheme_normalized(input: &str) -> bool {
    input
        .bytes()
        .all(|b| b > 0x20 && b != 0x7f && !b.is_ascii_uppercase())
}

pub fn normalize_for_scheme_check(input: &str) -> String {
    let mut current: String = input.to_owned();
    for _ in 0..4 {
        let decoded = decode_entities_once(&current);
        if is_scheme_normalized(&decoded) {
            return if decoded == current {
                current
            } else {
                decoded.into_owned()
            };
        }
        let stripped: String = decoded
            .chars()
            .filter(|c| {
                let code = *c as u32;
                code > 0x20 && code != 0x7f
            })
            .map(|c| {
                if c.is_ascii() {
                    c.to_ascii_lowercase()
                } else {
                    c
                }
            })
            .collect();
        if stripped == current {
            return stripped;
        }
        current = stripped;
    }
    current
}

fn decode_entities_once(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.contains('&') || !input.contains(';') {
        return std::borrow::Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_amp) = bytes[i..].iter().position(|b| *b == b'&') else {
            out.push_str(&input[i..]);
            break;
        };
        if rel_amp > 0 {
            out.push_str(&input[i..i + rel_amp]);
            i += rel_amp;
        }
        let limit = bytes.len().min(i + 18);
        let mut semi = None;
        let mut j = i + 1;
        while j < limit {
            #[cfg(test)]
            tests::record_entity_scan_step();
            if bytes[j] == b';' {
                semi = Some(j);
                break;
            }
            j += 1;
        }
        if let Some(semi) = semi
            && let Some(decoded) = decode_entity_body(&input[i + 1..semi])
        {
            out.push(decoded);
            i = semi + 1;
            continue;
        }
        out.push('&');
        i += 1;
    }
    std::borrow::Cow::Owned(out)
}

fn decode_entity_body(body: &str) -> Option<char> {
    if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(dec) = body.strip_prefix('#') {
        return dec.parse::<u32>().ok().and_then(char::from_u32);
    }
    if body.eq_ignore_ascii_case("colon") {
        Some(':')
    } else if body.eq_ignore_ascii_case("tab") {
        Some('\t')
    } else if body.eq_ignore_ascii_case("newline") {
        Some('\n')
    } else if body.eq_ignore_ascii_case("amp") {
        Some('&')
    } else if body.eq_ignore_ascii_case("lt") {
        Some('<')
    } else if body.eq_ignore_ascii_case("gt") {
        Some('>')
    } else if body.eq_ignore_ascii_case("quot") {
        Some('"')
    } else if body.eq_ignore_ascii_case("apos") {
        Some('\'')
    } else {
        None
    }
}

fn decode_html_entities(input: &str) -> String {
    decode_entities_once(input).into_owned()
}

fn is_allowed_xmlns_value(value: &str) -> bool {
    matches!(
        value.trim(),
        "http://www.w3.org/2000/svg"
            | "http://www.w3.org/1999/xlink"
            | "http://www.w3.org/XML/1998/namespace"
    )
}

fn dangerous_prefix(norm: &str) -> Option<&'static str> {
    const DANGEROUS: [&str; 6] = [
        "javascript:",
        "vbscript:",
        "livescript:",
        "data:text/html",
        "data:application/",
        "data:image/svg+xml",
    ];
    DANGEROUS.iter().copied().find(|p| norm.starts_with(p))
}

fn network_prefix(norm: &str) -> Option<&'static str> {
    const NETWORK: [&str; 5] = ["http://", "https://", "ws://", "wss://", "ftp://"];
    NETWORK.iter().copied().find(|p| norm.starts_with(p))
}

fn host_file_prefix(norm: &str) -> Option<&'static str> {
    const HOST_FILE: [&str; 3] = ["file://", "filesystem:", "blob:"];
    HOST_FILE.iter().copied().find(|p| norm.starts_with(p))
}

fn app_bridge_token(norm: &str) -> Option<&'static str> {
    const BRIDGE: [&str; 10] = [
        "akort://",
        "app://",
        "vscode://",
        "ipc://",
        "tauri://",
        "chrome://",
        "window.akort",
        "window.webkit",
        "acquirevscodeapi",
        "postmessage(",
    ];
    BRIDGE.iter().copied().find(|token| norm.contains(token))
}

fn detect_scheme_violation(norm: &str) -> Option<SanitizeViolation> {
    if let Some(p) = dangerous_prefix(norm) {
        return Some(SanitizeViolation::DangerousUriScheme(p.to_owned()));
    }
    if let Some(p) = network_prefix(norm) {
        return Some(SanitizeViolation::NetworkAccessDenied(p.to_owned()));
    }
    if let Some(p) = host_file_prefix(norm) {
        return Some(SanitizeViolation::HostFileAccessDenied(p.to_owned()));
    }
    if let Some(p) = app_bridge_token(norm) {
        return Some(SanitizeViolation::AppBridgeAccessDenied(p.to_owned()));
    }
    const DANGEROUS_ANY: [&str; 6] = [
        "javascript:",
        "vbscript:",
        "livescript:",
        "data:text/html",
        "data:application/",
        "data:image/svg+xml",
    ];
    if let Some(p) = DANGEROUS_ANY.iter().copied().find(|p| norm.contains(p)) {
        return Some(SanitizeViolation::DangerousUriScheme(p.to_owned()));
    }
    const NETWORK_ANY: [&str; 5] = ["http://", "https://", "ws://", "wss://", "ftp://"];
    if let Some(p) = NETWORK_ANY.iter().copied().find(|p| norm.contains(p)) {
        return Some(SanitizeViolation::NetworkAccessDenied(p.to_owned()));
    }
    const HOST_FILE_ANY: [&str; 3] = ["file://", "filesystem:", "blob:"];
    if let Some(p) = HOST_FILE_ANY.iter().copied().find(|p| norm.contains(p)) {
        return Some(SanitizeViolation::HostFileAccessDenied(p.to_owned()));
    }
    None
}

fn check_reference_value(raw: &str, violations: &mut Vec<SanitizeViolation>) {
    let norm = normalize_for_scheme_check(raw);
    if norm.is_empty() {
        return;
    }
    if let Some(p) = dangerous_prefix(&norm) {
        violations.push(SanitizeViolation::DangerousUriScheme(p.to_owned()));
        return;
    }
    if let Some(p) = network_prefix(&norm) {
        violations.push(SanitizeViolation::NetworkAccessDenied(p.to_owned()));
        return;
    }
    if norm.starts_with("//") {
        violations.push(SanitizeViolation::NetworkAccessDenied("//".to_owned()));
        return;
    }
    if let Some(p) = host_file_prefix(&norm) {
        violations.push(SanitizeViolation::HostFileAccessDenied(p.to_owned()));
        return;
    }
    if let Some(p) = app_bridge_token(&norm) {
        violations.push(SanitizeViolation::AppBridgeAccessDenied(p.to_owned()));
        return;
    }
    if !norm.starts_with('#') {
        violations.push(SanitizeViolation::ExternalReferenceDenied(norm));
    }
}

fn strip_css_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("*/") {
            rest = &after[end + 2..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn extract_url_args(css: &str) -> Vec<String> {
    let lower = css.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut args = Vec::new();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].eq_ignore_ascii_case(b"url(") {
            let start = i + 4;
            if let Some(rel_close) = css[start..].find(')') {
                let raw = css[start..start + rel_close].trim();
                let trimmed = raw.trim_matches(['\'', '"']).trim();
                if !trimmed.is_empty() {
                    args.push(trimmed.to_owned());
                }
                i = start + rel_close + 1;
                continue;
            }
        }
        i += 1;
    }
    args
}

fn check_style_text(raw: &str, violations: &mut Vec<SanitizeViolation>) {
    let stripped = strip_css_comments(raw);
    let compact = normalize_for_scheme_check(&stripped);

    if compact.contains("@import") {
        violations.push(SanitizeViolation::NetworkAccessDenied("@import".to_owned()));
    }
    if compact.contains("expression(") {
        violations.push(SanitizeViolation::DangerousUriScheme(
            "expression(".to_owned(),
        ));
    }
    if compact.contains("-moz-binding") {
        violations.push(SanitizeViolation::DangerousUriScheme(
            "-moz-binding".to_owned(),
        ));
    }
    if compact.contains("behavior:") {
        violations.push(SanitizeViolation::DangerousUriScheme(
            "behavior:".to_owned(),
        ));
    }
    if compact.contains("@keyframes") {
        violations.push(SanitizeViolation::AnimationElementDenied(
            "@keyframes".to_owned(),
        ));
    }
    if compact.contains("animation:") {
        violations.push(SanitizeViolation::AnimationElementDenied(
            "animation:".to_owned(),
        ));
    }
    if compact.contains("animation-name:") {
        violations.push(SanitizeViolation::AnimationElementDenied(
            "animation-name:".to_owned(),
        ));
    }
    if let Some(p) = dangerous_prefix(&compact) {
        violations.push(SanitizeViolation::DangerousUriScheme(p.to_owned()));
    }
    for p in ["javascript:", "vbscript:", "livescript:"] {
        if compact.contains(p)
            && !violations
                .iter()
                .any(|v| matches!(v, SanitizeViolation::DangerousUriScheme(s) if s == p))
        {
            violations.push(SanitizeViolation::DangerousUriScheme(p.to_owned()));
        }
    }
    for arg in extract_url_args(&stripped) {
        check_reference_value(&arg, violations);
    }
}

fn check_other_attribute_value(raw: &str, violations: &mut Vec<SanitizeViolation>) {
    let norm = normalize_for_scheme_check(raw);
    if norm.is_empty() {
        return;
    }
    if let Some(v) = detect_scheme_violation(&norm) {
        violations.push(v);
    }
}

fn is_active_tag(local: &str) -> bool {
    matches!(
        local,
        "foreignobject"
            | "iframe"
            | "frame"
            | "frameset"
            | "object"
            | "embed"
            | "applet"
            | "base"
            | "link"
            | "meta"
            | "audio"
            | "video"
            | "canvas"
            | "form"
            | "input"
            | "textarea"
            | "button"
            | "portal"
            | "handler"
    )
}

fn is_animation_tag(local: &str) -> bool {
    matches!(
        local,
        "animate"
            | "animatetransform"
            | "animatemotion"
            | "animatecolor"
            | "set"
            | "mpath"
            | "discard"
    )
}

fn check_tag_name(local: &str, violations: &mut Vec<SanitizeViolation>) {
    if local == "script" {
        violations.push(SanitizeViolation::ScriptElement);
    } else if is_active_tag(local) {
        violations.push(SanitizeViolation::ActiveElementDenied(local.to_owned()));
    } else if is_animation_tag(local) {
        violations.push(SanitizeViolation::AnimationElementDenied(local.to_owned()));
    }
}

fn check_attribute(attr_lower: &str, raw_value: &str, violations: &mut Vec<SanitizeViolation>) {
    let local = attr_lower.rsplit(':').next().unwrap_or(attr_lower);
    if local.starts_with("on") && local.len() >= 3 {
        violations.push(SanitizeViolation::EventHandlerAttribute(
            attr_lower.to_owned(),
        ));
        return;
    }
    if (attr_lower == "xmlns" || attr_lower.starts_with("xmlns:"))
        && is_allowed_xmlns_value(raw_value)
    {
        return;
    }
    if local == "style" {
        check_style_text(raw_value, violations);
        return;
    }
    if matches!(
        local,
        "href" | "src" | "action" | "formaction" | "poster" | "data"
    ) {
        check_reference_value(raw_value, violations);
        return;
    }
    check_other_attribute_value(raw_value, violations);
}

#[derive(Debug, Default)]
struct RootSvgInfo {
    saw_root: bool,
    width: Option<String>,
    height: Option<String>,
    view_box: Option<String>,
    first_element: Option<String>,
}

#[derive(Debug, Default)]
struct MarkupScan {
    violations: Vec<SanitizeViolation>,
    text: String,
    root_svg: RootSvgInfo,
    malformed: bool,
}

fn is_name_char(c: char) -> bool {
    !c.is_whitespace() && !matches!(c, '=' | '>' | '<' | '/' | '"' | '\'')
}

fn parse_tag_name(input: &str, start: usize) -> (String, usize) {
    let mut end = start;
    for (rel, ch) in input[start..].char_indices() {
        if is_name_char(ch) {
            end = start + rel + ch.len_utf8();
        } else {
            break;
        }
    }
    (input[start..end].to_ascii_lowercase(), end)
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn find_case_insensitive(haystack: &str, needle_lower: &str, from: usize) -> Option<usize> {
    if from >= haystack.len() || !haystack.is_char_boundary(from) {
        return None;
    }
    let lower_tail = haystack[from..].to_ascii_lowercase();
    lower_tail.find(needle_lower).map(|idx| from + idx)
}

fn scan_markup(input: &str, collect_text: bool) -> MarkupScan {
    let mut scan = MarkupScan::default();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_lt) = input[i..].find('<') else {
            let text = &input[i..];
            if collect_text {
                scan.text.push_str(&decode_html_entities(text));
            }
            break;
        };
        let lt = i + rel_lt;
        if lt > i && collect_text {
            scan.text.push_str(&decode_html_entities(&input[i..lt]));
        }
        if input[lt..].starts_with("<!--") {
            if let Some(end) = input[lt + 4..].find("-->") {
                i = lt + 4 + end + 3;
            } else {
                i = bytes.len();
            }
            continue;
        }
        if input[lt..].starts_with("<![CDATA[") {
            if let Some(end) = input[lt + 9..].find("]]>") {
                let content = &input[lt + 9..lt + 9 + end];
                if collect_text {
                    scan.text.push_str(content);
                }
                i = lt + 9 + end + 3;
            } else {
                i = bytes.len();
            }
            continue;
        }
        if input[lt..].starts_with("<!") {
            let mut end = bytes.len();
            let mut depth = 0i32;
            for (rel, ch) in input[lt + 2..].char_indices() {
                match ch {
                    '[' => depth += 1,
                    ']' => depth -= 1,
                    '>' if depth <= 0 => {
                        end = lt + 2 + rel + 1;
                        break;
                    }
                    _ => {}
                }
            }
            let decl = input[lt..end].to_ascii_lowercase();
            if decl.starts_with("<!entity")
                || decl.starts_with("<!doctype")
                    && (decl.contains("system") || decl.contains("public") || decl.contains('['))
            {
                scan.violations
                    .push(SanitizeViolation::ExternalEntityOrStylesheet);
            }
            i = end;
            continue;
        }
        if input[lt..].starts_with("<?") {
            let end = input[lt + 2..]
                .find("?>")
                .map(|rel| lt + 2 + rel + 2)
                .or_else(|| input[lt + 2..].find('>').map(|rel| lt + 2 + rel + 1))
                .unwrap_or(bytes.len());
            let decl = input[lt..end].to_ascii_lowercase();
            if decl.starts_with("<?xml-stylesheet") {
                scan.violations
                    .push(SanitizeViolation::ExternalEntityOrStylesheet);
            }
            i = end;
            continue;
        }
        if input[lt..].starts_with("</") {
            let (name, mut pos) = parse_tag_name(input, lt + 2);
            if let Some(rel_gt) = input[pos..].find('>') {
                pos += rel_gt + 1;
            } else {
                pos = bytes.len();
            }
            let local = local_name(&name);
            if !local.is_empty() {
                check_tag_name(local, &mut scan.violations);
            }
            i = pos;
            continue;
        }
        let (name, mut pos) = parse_tag_name(input, lt + 1);
        if name.is_empty() {
            if collect_text {
                scan.text.push('<');
            }
            i = lt + 1;
            continue;
        }
        let local = local_name(&name).to_owned();
        let is_first = scan.root_svg.first_element.is_none();
        if is_first {
            scan.root_svg.first_element = Some(local.clone());
            if local == "svg" {
                scan.root_svg.saw_root = true;
            }
        }
        check_tag_name(&local, &mut scan.violations);

        let mut attrs: BTreeMap<String, String> = BTreeMap::new();
        let mut self_closing = false;
        let mut closed = false;
        while pos < bytes.len() {
            while pos < bytes.len()
                && input[pos..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace())
            {
                pos += input[pos..].chars().next().unwrap().len_utf8();
            }
            if pos >= bytes.len() {
                break;
            }
            let ch = input[pos..].chars().next().unwrap();
            if ch == '>' {
                pos += 1;
                closed = true;
                break;
            }
            if ch == '/' {
                if input[pos + 1..].starts_with('>') {
                    self_closing = true;
                    pos += 2;
                    closed = true;
                    break;
                }
                pos += 1;
                continue;
            }
            let attr_start = pos;
            while pos < bytes.len() {
                let c = input[pos..].chars().next().unwrap();
                if c.is_whitespace() || matches!(c, '=' | '>' | '/' | '"' | '\'') {
                    break;
                }
                pos += c.len_utf8();
            }
            if pos == attr_start {
                pos += input[pos..].chars().next().unwrap().len_utf8();
                continue;
            }
            let attr_lower = input[attr_start..pos].to_ascii_lowercase();
            while pos < bytes.len()
                && input[pos..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace())
            {
                pos += input[pos..].chars().next().unwrap().len_utf8();
            }
            let mut raw_value = String::new();
            if pos < bytes.len() && input[pos..].starts_with('=') {
                pos += 1;
                while pos < bytes.len()
                    && input[pos..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_whitespace())
                {
                    pos += input[pos..].chars().next().unwrap().len_utf8();
                }
                if pos < bytes.len() {
                    let q = input[pos..].chars().next().unwrap();
                    if q == '"' || q == '\'' {
                        pos += 1;
                        let value_start = pos;
                        let mut found = false;
                        while pos < bytes.len() {
                            let c = input[pos..].chars().next().unwrap();
                            if c == q {
                                found = true;
                                break;
                            }
                            pos += c.len_utf8();
                        }
                        raw_value = input[value_start..pos].to_owned();
                        if found {
                            pos += 1;
                        } else {
                            scan.malformed = true;
                        }
                    } else {
                        let value_start = pos;
                        while pos < bytes.len() {
                            let c = input[pos..].chars().next().unwrap();
                            if c.is_whitespace() || c == '>' {
                                break;
                            }
                            if c == '/' && input[pos + 1..].starts_with('>') {
                                break;
                            }
                            pos += c.len_utf8();
                        }
                        raw_value = input[value_start..pos].to_owned();
                    }
                } else {
                    scan.malformed = true;
                }
            }
            check_attribute(&attr_lower, &raw_value, &mut scan.violations);
            if is_first && local == "svg" {
                attrs.insert(attr_lower, raw_value);
            }
        }
        if !closed {
            scan.malformed = true;
        }
        if is_first && local == "svg" {
            scan.root_svg.width = attrs.get("width").cloned();
            scan.root_svg.height = attrs.get("height").cloned();
            scan.root_svg.view_box = attrs.get("viewbox").cloned();
        }
        if (local == "style" || local == "script") && !self_closing {
            let close_needle = format!("</{local}");
            if let Some(close_start) = find_case_insensitive(input, &close_needle, pos) {
                let body = &input[pos..close_start];
                if local == "style" {
                    check_style_text(body, &mut scan.violations);
                }
                if let Some(rel_gt) = input[close_start..].find('>') {
                    i = close_start + rel_gt + 1;
                } else {
                    i = bytes.len();
                }
                continue;
            } else {
                if local == "style" {
                    check_style_text(&input[pos..], &mut scan.violations);
                }
                i = bytes.len();
                continue;
            }
        }
        i = pos;
    }
    scan
}

fn parse_svg_length(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    const UNITS: [(&str, Option<f64>); 14] = [
        ("rem", None),
        ("px", Some(1.0)),
        ("em", None),
        ("ex", None),
        ("ch", None),
        ("vw", None),
        ("vh", None),
        ("in", Some(96.0)),
        ("cm", Some(96.0 / 2.54)),
        ("mm", Some(96.0 / 25.4)),
        ("pt", Some(96.0 / 72.0)),
        ("pc", Some(16.0)),
        ("q", Some(96.0 / 101.6)),
        ("%", None),
    ];
    let mut number = lower.as_str();
    let mut factor = Some(1.0);
    let mut matched_unit = false;
    for (suffix, scale) in UNITS {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            number = stripped;
            factor = scale;
            matched_unit = true;
            break;
        }
    }
    if !matched_unit
        && lower
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '%')
    {
        return None;
    }
    let factor = factor?;
    let value: f64 = number.trim().parse().ok()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let scaled = value * factor;
    if scaled >= u32::MAX as f64 {
        return Some(u32::MAX);
    }
    if !scaled.is_finite() || scaled <= 0.0 {
        return None;
    }
    Some(scaled.ceil() as u32)
}

fn take_doctype_token<'a>(rest: &'a str, token: &str) -> Option<&'a str> {
    let rest = rest.trim_start();
    if rest.len() < token.len()
        || !rest.as_bytes()[..token.len()].eq_ignore_ascii_case(token.as_bytes())
    {
        return None;
    }
    Some(rest[token.len()..].trim_start())
}

fn take_quoted(rest: &str) -> Option<(&str, &str)> {
    let rest = rest.trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let after = &rest[quote.len_utf8()..];
    let end = after.find(quote)?;
    Some((&after[..end], &after[end + quote.len_utf8()..]))
}

fn is_w3c_svg_doctype(decl_lower: &str) -> bool {
    let Some(rest) = decl_lower.strip_prefix("<!doctype") else {
        return false;
    };
    let rest = rest.trim();
    let Some(rest) = take_doctype_token(rest, "svg") else {
        return false;
    };
    let Some(rest) = take_doctype_token(rest, "public") else {
        return false;
    };
    let Some((public_id, rest)) = take_quoted(rest) else {
        return false;
    };
    let Some((system_id, rest)) = take_quoted(rest) else {
        return false;
    };
    if !rest.trim_start().starts_with('>') {
        return false;
    }
    matches!(
        (public_id, system_id),
        (
            "-//w3c//dtd svg 1.1//en",
            "http://www.w3.org/graphics/svg/1.1/dtd/svg11.dtd"
        ) | (
            "-//w3c//dtd svg 1.0//en",
            "http://www.w3.org/tr/2001/rec-svg-20010904/dtd/svg10.dtd"
        )
    )
}

fn validate_and_strip_svg_doctypes(text: &str) -> Result<String, SanitizeViolation> {
    let lower = text.to_ascii_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("<!doctype") {
        let start = search_from + rel;
        let mut end = text.len();
        let mut depth = 0i32;
        for (rel, ch) in text[start + 2..].char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => depth -= 1,
                '>' if depth <= 0 => {
                    end = start + 2 + rel + 1;
                    break;
                }
                _ => {}
            }
        }
        let decl = &text[start..end];
        if decl.contains('[') {
            return Err(SanitizeViolation::ExternalEntityOrStylesheet);
        }
        let decl_lower = &lower[start..end];
        if decl_lower.contains("system") || decl_lower.contains("public") {
            if !is_w3c_svg_doctype(decl_lower) {
                return Err(SanitizeViolation::ExternalEntityOrStylesheet);
            }
            ranges.push((start, end));
        }
        search_from = end;
    }
    if ranges.is_empty() {
        return Ok(text.to_owned());
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in ranges {
        out.push_str(&text[cursor..start]);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

fn parse_view_box(raw: &str) -> (Option<u32>, Option<u32>) {
    let parts: Vec<&str> = raw
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 4 {
        return (None, None);
    }
    (parse_svg_length(parts[2]), parse_svg_length(parts[3]))
}

pub fn sanitize_svg(bytes: &[u8]) -> Result<SanitizedSvg, SanitizeViolation> {
    if bytes.len() > MAX_SVG_BYTES {
        return Err(SanitizeViolation::ByteCapExceeded {
            actual: bytes.len(),
            max: MAX_SVG_BYTES,
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|_| SanitizeViolation::InvalidUtf8)?;
    let lower = text.to_ascii_lowercase();
    if lower.contains("<!entity") || lower.contains("<?xml-stylesheet") {
        return Err(SanitizeViolation::ExternalEntityOrStylesheet);
    }
    let stripped_text = validate_and_strip_svg_doctypes(text)?;
    let scan = scan_markup(&stripped_text, false);
    if let Some(first) = scan.violations.first() {
        return Err(first.clone());
    }
    if !scan.root_svg.saw_root || scan.root_svg.first_element.as_deref() != Some("svg") {
        return Err(SanitizeViolation::ActiveElementDenied(
            "svg root required".to_owned(),
        ));
    }
    if scan.malformed {
        return Err(SanitizeViolation::ActiveElementDenied(
            "malformed svg".to_owned(),
        ));
    }
    let (wb_w, wb_h) = scan
        .root_svg
        .view_box
        .as_deref()
        .map(parse_view_box)
        .unwrap_or((None, None));
    let width = scan
        .root_svg
        .width
        .as_deref()
        .and_then(parse_svg_length)
        .or(wb_w);
    let height = scan
        .root_svg
        .height
        .as_deref()
        .and_then(parse_svg_length)
        .or(wb_h);
    let sanitized_bytes = if stripped_text.len() == text.len() && stripped_text == text {
        bytes.to_vec()
    } else {
        stripped_text.into_bytes()
    };
    Ok(SanitizedSvg {
        bytes: sanitized_bytes,
        width,
        height,
    })
}

fn preview_text_from(input: &str) -> String {
    let scan = scan_markup(input, true);
    scan.text
        .chars()
        .filter(|c| {
            let code = *c as u32;
            matches!(c, '\n' | '\t') || (code >= 0x20 && code != 0x7f)
        })
        .collect()
}

fn dedupe_violations(mut violations: Vec<SanitizeViolation>) -> Vec<SanitizeViolation> {
    let mut out = Vec::with_capacity(violations.len());
    for v in violations.drain(..) {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

pub fn sanitize_html_inert(input: &str) -> Result<String, SanitizeViolation> {
    if input.len() > MAX_HTML_BYTES {
        return Err(SanitizeViolation::ByteCapExceeded {
            actual: input.len(),
            max: MAX_HTML_BYTES,
        });
    }
    let scan = scan_markup(input, true);
    if let Some(first) = scan.violations.first() {
        return Err(first.clone());
    }
    Ok(preview_text_from(input))
}

pub fn inspect_html_inert(input: &str) -> InertHtmlResult {
    let mut violations = Vec::new();
    let (capped_input, exceeded) = if input.len() > MAX_HTML_BYTES {
        violations.push(SanitizeViolation::ByteCapExceeded {
            actual: input.len(),
            max: MAX_HTML_BYTES,
        });
        let mut end = MAX_HTML_BYTES;
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        (&input[..end], true)
    } else {
        (input, false)
    };
    let scan = scan_markup(capped_input, true);
    if !exceeded {
        violations.extend(scan.violations);
    }
    let violations = dedupe_violations(violations);
    let plain_preview = preview_text_from(capped_input);
    InertHtmlResult {
        plain_preview,
        violations,
    }
}

fn find_event_handler_attr(lower: &str) -> Option<String> {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i] == b'o' && bytes[i + 1] == b'n' {
            let prev_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'-');
            if prev_ok {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                if j - (i + 2) >= 3 {
                    let mut k = j;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'=' {
                        return Some(lower[i..j].to_owned());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

pub fn sanitize_mermaid_source(source: &str) -> Result<(), SanitizeViolation> {
    if source.len() > MAX_HTML_BYTES {
        return Err(SanitizeViolation::ByteCapExceeded {
            actual: source.len(),
            max: MAX_HTML_BYTES,
        });
    }
    let norm = normalize_for_scheme_check(source);
    if norm.contains("<script") {
        return Err(SanitizeViolation::ScriptElement);
    }
    let lower = source.to_ascii_lowercase();
    if let Some(attr) = find_event_handler_attr(&lower) {
        return Err(SanitizeViolation::EventHandlerAttribute(attr));
    }
    if norm.contains("javascript:") {
        return Err(SanitizeViolation::DangerousUriScheme(
            "javascript:".to_owned(),
        ));
    }
    if norm.contains("vbscript:") {
        return Err(SanitizeViolation::DangerousUriScheme(
            "vbscript:".to_owned(),
        ));
    }
    if norm.contains("http://") {
        return Err(SanitizeViolation::NetworkAccessDenied("http://".to_owned()));
    }
    if norm.contains("https://") {
        return Err(SanitizeViolation::NetworkAccessDenied(
            "https://".to_owned(),
        ));
    }
    if norm.contains("file://") {
        return Err(SanitizeViolation::HostFileAccessDenied(
            "file://".to_owned(),
        ));
    }
    for token in ["akort://", "app://", "ipc://"] {
        if norm.contains(token) {
            return Err(SanitizeViolation::AppBridgeAccessDenied(token.to_owned()));
        }
    }
    if norm.contains("window.akort") {
        return Err(SanitizeViolation::AppBridgeAccessDenied(
            "window.akort".to_owned(),
        ));
    }
    if norm.contains("<iframe") {
        return Err(SanitizeViolation::ActiveElementDenied("iframe".to_owned()));
    }
    if norm.contains("<foreignobject") {
        return Err(SanitizeViolation::ActiveElementDenied(
            "foreignobject".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static ENTITY_SCAN_STEPS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_entity_scan_step() {
        ENTITY_SCAN_STEPS.with(|steps| steps.set(steps.get() + 1));
    }

    #[test]
    fn normalize_decodes_entities_strips_controls_and_lowercases() {
        assert_eq!(
            normalize_for_scheme_check(" &#x6A;&#97;va&Tab;script&colon;alert(1)"),
            "javascript:alert(1)"
        );
        assert_eq!(
            normalize_for_scheme_check("JaVa\nScRiPt&colon;"),
            "javascript:"
        );
        assert_eq!(normalize_for_scheme_check("a&colon;b"), "a:b");
    }

    #[test]
    fn rejects_script_event_handlers_and_active_tags() {
        assert_eq!(
            sanitize_svg(
                br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#
            ),
            Err(SanitizeViolation::ScriptElement)
        );
        assert_eq!(
            sanitize_svg(br#"<svg><svg:script>alert(1)</svg:script></svg>"#),
            Err(SanitizeViolation::ScriptElement)
        );
        assert_eq!(
            sanitize_svg(br#"<svg><rect onload="x()" /></svg>"#),
            Err(SanitizeViolation::EventHandlerAttribute(
                "onload".to_owned()
            ))
        );
        assert!(matches!(
            sanitize_svg(br#"<svg><foreignObject /></svg>"#),
            Err(SanitizeViolation::ActiveElementDenied(_))
        ));
        assert_eq!(
            sanitize_svg(br#"<svg><animate attributeName="x" /></svg>"#),
            Err(SanitizeViolation::AnimationElementDenied(
                "animate".to_owned()
            ))
        );
    }

    #[test]
    fn rejects_dangerous_network_file_and_bridge_schemes() {
        assert_eq!(
            sanitize_svg(br#"<svg><a href="javascript:alert(1)">x</a></svg>"#),
            Err(SanitizeViolation::DangerousUriScheme(
                "javascript:".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><a href="java&#x73;cript&colon;alert(1)">x</a></svg>"#),
            Err(SanitizeViolation::DangerousUriScheme(
                "javascript:".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><image href="https://evil.example/a.png" /></svg>"#),
            Err(SanitizeViolation::NetworkAccessDenied(
                "https://".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><image xlink:href="file:///etc/passwd" /></svg>"#),
            Err(SanitizeViolation::HostFileAccessDenied(
                "file://".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><a href="akort://open">x</a></svg>"#),
            Err(SanitizeViolation::AppBridgeAccessDenied(
                "akort://".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><a href="window.akort.open()">x</a></svg>"#),
            Err(SanitizeViolation::AppBridgeAccessDenied(
                "window.akort".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><a href="evil.png">x</a></svg>"#),
            Err(SanitizeViolation::ExternalReferenceDenied(
                "evil.png".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br##"<svg><a href="#local">x</a></svg>"##),
            Ok(SanitizedSvg {
                bytes: br##"<svg><a href="#local">x</a></svg>"##.to_vec(),
                width: None,
                height: None,
            })
        );
    }

    #[test]
    fn xmlns_rules_only_whitelist_standard_namespaces() {
        let ok = br#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 10 20"><rect /></svg>"#;
        let sanitized = sanitize_svg(ok).expect("standard namespace declarations allowed");
        assert_eq!(sanitized.width, Some(10));
        assert_eq!(sanitized.height, Some(20));
        assert_eq!(
            sanitize_svg(br#"<svg xmlns="https://evil.example/ns"><rect /></svg>"#),
            Err(SanitizeViolation::NetworkAccessDenied(
                "https://".to_owned()
            ))
        );
    }

    #[test]
    fn style_checks_reject_imports_animations_and_external_urls() {
        assert_eq!(
            sanitize_svg(br#"<svg><style>@import url(https://x.test/a.css);</style></svg>"#),
            Err(SanitizeViolation::NetworkAccessDenied("@import".to_owned()))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><style>rect { animation: spin 1s infinite; }</style></svg>"#),
            Err(SanitizeViolation::AnimationElementDenied(
                "animation:".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><style>rect { fill: url(https://x.test/p.svg); }</style></svg>"#),
            Err(SanitizeViolation::NetworkAccessDenied(
                "https://".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br##"<svg><style>rect { fill: url(#grad); }</style></svg>"##),
            Ok(SanitizedSvg {
                bytes: br##"<svg><style>rect { fill: url(#grad); }</style></svg>"##.to_vec(),
                width: None,
                height: None,
            })
        );
        assert_eq!(
            sanitize_svg(br#"<svg><rect style="background:url(other.png)" /></svg>"#),
            Err(SanitizeViolation::ExternalReferenceDenied(
                "other.png".to_owned()
            ))
        );
        assert_eq!(
            sanitize_svg(br#"<svg><rect style="behavior:url(x.htc)" /></svg>"#),
            Err(SanitizeViolation::DangerousUriScheme(
                "behavior:".to_owned()
            ))
        );
    }

    #[test]
    fn external_entities_and_stylesheets_are_rejected() {
        assert_eq!(
            sanitize_svg(br#"<!DOCTYPE svg SYSTEM "http://x.test/a.dtd"><svg />"#),
            Err(SanitizeViolation::ExternalEntityOrStylesheet)
        );
        assert_eq!(
            sanitize_svg(br#"<?xml-stylesheet href="a.css"?><svg />"#),
            Err(SanitizeViolation::ExternalEntityOrStylesheet)
        );
        assert_eq!(
            sanitize_svg(br#"<!ENTITY xxe SYSTEM "file:///etc/passwd"><svg />"#),
            Err(SanitizeViolation::ExternalEntityOrStylesheet)
        );
        assert_eq!(
            sanitize_svg(br#"<!DOCTYPE svg><svg />"#),
            Ok(SanitizedSvg {
                bytes: br#"<!DOCTYPE svg><svg />"#.to_vec(),
                width: None,
                height: None,
            })
        );
    }

    #[test]
    fn enforces_byte_cap_utf8_root_and_dimensions() {
        assert_eq!(
            sanitize_svg(b"\xFF\xFE"),
            Err(SanitizeViolation::InvalidUtf8)
        );
        assert!(matches!(
            sanitize_svg(br#"<div />"#),
            Err(SanitizeViolation::ActiveElementDenied(_))
        ));
        let big = vec![b' '; MAX_SVG_BYTES + 1];
        assert_eq!(
            sanitize_svg(&big),
            Err(SanitizeViolation::ByteCapExceeded {
                actual: MAX_SVG_BYTES + 1,
                max: MAX_SVG_BYTES
            })
        );
        let sized =
            sanitize_svg(br#"<svg width="20px" height="10.2"><!-- <script> --><g /></svg>"#)
                .expect("comments ignored");
        assert_eq!((sized.width, sized.height), (Some(20), Some(11)));
    }

    #[test]
    fn inert_html_strips_tags_reports_all_violations_and_denies_links() {
        let result = inspect_html_inert(
            r#"<p>Hello &amp; <b>world</b></p><script>x()</script><a href="https://x.test" onclick="y()">go</a>"#,
        );
        assert!(result.plain_preview.contains("Hello & world"));
        assert!(result.plain_preview.contains("go"));
        assert!(!result.plain_preview.contains('<'));
        assert!(
            result
                .violations
                .contains(&SanitizeViolation::ScriptElement)
        );
        assert!(
            result
                .violations
                .contains(&SanitizeViolation::NetworkAccessDenied(
                    "https://".to_owned()
                ))
        );
        assert!(
            result
                .violations
                .contains(&SanitizeViolation::EventHandlerAttribute(
                    "onclick".to_owned()
                ))
        );

        assert_eq!(sanitize_html_inert(r#"<p>ok</p>"#), Ok("ok".to_owned()));
        assert_eq!(
            sanitize_html_inert(r#"<a href="https://x.test">link</a>"#),
            Err(SanitizeViolation::NetworkAccessDenied(
                "https://".to_owned()
            ))
        );
        assert_eq!(
            sanitize_html_inert(r#"<iframe src="https://x.test" />"#),
            Err(SanitizeViolation::ActiveElementDenied("iframe".to_owned()))
        );
        let over = "a".repeat(MAX_HTML_BYTES + 5);
        let result = inspect_html_inert(&over);
        assert_eq!(
            result.violations,
            vec![SanitizeViolation::ByteCapExceeded {
                actual: MAX_HTML_BYTES + 5,
                max: MAX_HTML_BYTES,
            }]
        );
    }

    #[test]
    fn entity_decode_is_linear_for_many_ampersands() {
        let measure = |n: usize| {
            let mut input = "&".repeat(n);
            input.push(';');
            ENTITY_SCAN_STEPS.with(|steps| steps.set(0));
            let normalized = normalize_for_scheme_check(&input);
            assert_eq!(normalized.len(), n + 1);
            ENTITY_SCAN_STEPS.with(Cell::get)
        };
        let (small_n, large_n) = (500, 2_000);
        let (small_steps, large_steps) = (measure(small_n), measure(large_n));
        assert!(small_steps > 0, "input must reach the entity scan loop");
        assert!(
            large_steps <= large_n * 18,
            "entity scan exceeded linear bound: {large_steps} steps for {large_n} ampersands"
        );
        assert!(
            large_steps <= small_steps * 5,
            "entity scan grew superlinearly: {small_steps} ({small_n}) -> {large_steps} ({large_n})"
        );
    }

    #[test]
    fn svg_doctype_w3c_public_allowed_stripped_and_internal_subset_rejected() {
        let w3c = br#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg width="10" height="10"><text font-family="system-ui">x</text></svg>"#;
        let sanitized = sanitize_svg(w3c).expect("w3c svg doctype allowed");
        assert!(!sanitized.bytes.windows(9).any(|w| w == b"<!DOCTYPE"));
        assert_eq!(
            sanitize_svg(br#"<!DOCTYPE svg [ <!ENTITY xxe "x"> ]><svg height="10" width="10" />"#),
            Err(SanitizeViolation::ExternalEntityOrStylesheet)
        );
        assert_eq!(
            sanitize_svg(
                br#"<!DOCTYPE svg PUBLIC "-//Example//DTD X//EN" "http://x.test/x.dtd"><svg />"#
            ),
            Err(SanitizeViolation::ExternalEntityOrStylesheet)
        );
    }

    #[test]
    fn svg_physical_units_convert_and_relative_units_fall_back() {
        for (raw, expected) in [
            (r#"<svg width="1in" height="1in"><rect /></svg>"#, (96, 96)),
            (
                r#"<svg width="2.54cm" height="25.4mm"><rect /></svg>"#,
                (96, 96),
            ),
            (r#"<svg width="72pt" height="6pc"><rect /></svg>"#, (96, 96)),
            (r#"<svg width="4q" height="1in"><rect /></svg>"#, (4, 96)),
            (
                r#"<svg width="50%" height="2em" viewBox="0 0 40 30"><rect /></svg>"#,
                (40, 30),
            ),
        ] {
            let sanitized = sanitize_svg(raw.as_bytes()).expect("svg allowed");
            assert_eq!(
                (sanitized.width, sanitized.height),
                (Some(expected.0), Some(expected.1)),
                "{raw}"
            );
        }
        let large =
            sanitize_svg(br#"<svg width="85in" height="10"><rect /></svg>"#).expect("svg allowed");
        assert_eq!(large.width, Some(8160));
        let huge =
            sanitize_svg(br#"<svg width="300cm" height="10"><rect /></svg>"#).expect("svg allowed");
        assert_eq!(huge.width, Some(11339));
    }

    #[test]
    fn mermaid_rejects_unsafe_directives() {
        assert!(sanitize_mermaid_source("graph TD\nA-->B").is_ok());
        assert_eq!(
            sanitize_mermaid_source("graph TD\nA[\"<script>x</script>\"]"),
            Err(SanitizeViolation::ScriptElement)
        );
        assert!(matches!(
            sanitize_mermaid_source("graph TD\nclick A href \"javascript:alert(1)\""),
            Err(SanitizeViolation::DangerousUriScheme(_))
        ));
        assert!(matches!(
            sanitize_mermaid_source("graph TD\nclick A href \"https://x.test\""),
            Err(SanitizeViolation::NetworkAccessDenied(_))
        ));
        assert!(matches!(
            sanitize_mermaid_source("graph TD\nA(onclick=go())"),
            Err(SanitizeViolation::EventHandlerAttribute(_))
        ));
        assert!(sanitize_mermaid_source("graph TD\nA[\"<iframe src=x>\"]").is_err());
    }
}
