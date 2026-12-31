//! Workspace-scoped `file:line` link resolution and token extraction.

use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use akort_proto::design_file_kind;
use gpui::{App, Global};
use parking_lot::Mutex;

use crate::session::DesktopSession;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileLink {
    pub display: String,
    pub relative_path: String,
    pub resolved_path: PathBuf,
    pub line: Option<u32>,
    pub end_line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    Empty,
    DisallowedScheme(String),
    InvalidCharacters,
    AbsoluteOutsideWorkspace,
    TraversalOutsideWorkspace,
    SymlinkEscape,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "link is empty"),
            Self::DisallowedScheme(scheme) => write!(f, "URI scheme `{scheme}` is not allowed"),
            Self::InvalidCharacters => write!(f, "link contains invalid characters"),
            Self::AbsoluteOutsideWorkspace => write!(f, "absolute path is outside the workspace"),
            Self::TraversalOutsideWorkspace => {
                write!(f, "path traversal escapes the workspace")
            }
            Self::SymlinkEscape => write!(f, "symlink resolves outside the workspace"),
        }
    }
}

impl std::error::Error for LinkError {}

#[derive(Debug, Default)]
pub struct FileLinkState {
    pub workspace_root_override: Option<PathBuf>,
    pub last_activated: Option<WorkspaceFileLink>,
    pub activation_history: Vec<WorkspaceFileLink>,
}

impl Global for FileLinkState {}

pub const MAX_LINK_HISTORY: usize = 32;

fn valid_workspace_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let normalized = akort_proto::normalize_folder_path(trimmed);
    let path = Path::new(&normalized);
    (path.is_absolute() && path.parent().is_some()).then(|| path.to_path_buf())
}

fn active_mission_id_for_session(session: &DesktopSession) -> Option<String> {
    let inline = session.inline_agent.as_ref().map(|t| t.mission_id.as_str());
    if let Some(id) = inline.filter(|id| !id.is_empty()) {
        return Some(id.to_owned());
    }
    if !session.active_mission_id.is_empty() {
        return Some(session.active_mission_id.clone());
    }
    let id = session.mission_id_for_agent(session.selected_agent_id.as_deref()?);
    (!id.is_empty()).then_some(id)
}

fn active_project_id_for_session(session: &DesktopSession) -> Option<String> {
    let mid = active_mission_id_for_session(session)?;
    let pid = &session.snapshot.missions.get(&mid)?.project_id;
    (!pid.is_empty()).then(|| pid.clone())
}

pub fn workspace_root_for_session(session: &DesktopSession, cx: &App) -> Option<PathBuf> {
    workspace_root_for_target(session, None, cx)
}

/// The folder that a conversation works in, or `None` with a warning when it has none.
pub fn workspace_root_for_target(
    session: &DesktopSession,
    target: Option<&crate::session::AgentTarget>,
    cx: &App,
) -> Option<PathBuf> {
    let root = bound_root(session, target, cx);
    if root.is_none() {
        let mission_id = target.map(|target| target.mission_id.clone());
        let mission_id = mission_id
            .filter(|id| !id.is_empty())
            .or_else(|| active_mission_id_for_session(session));
        warn_without_folder_once(mission_id.unwrap_or_default());
    }
    root
}

/// Every drawn message asks for its folder, so each mission is reported once.
fn warn_without_folder_once(mission_id: String) {
    static SEEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    let mut seen = SEEN.lock();
    if seen.len() == 1024 {
        seen.clear();
    }
    if !seen.contains(&mission_id) {
        tracing::warn!(
            code = "workspace_folder_missing",
            mission_id,
            "no folder is bound to this conversation, so its file links do not open"
        );
        seen.insert(mission_id);
    }
}

fn bound_root(
    session: &DesktopSession,
    target: Option<&crate::session::AgentTarget>,
    cx: &App,
) -> Option<PathBuf> {
    if let Some(root) = cx
        .try_global::<FileLinkState>()
        .and_then(|s| s.workspace_root_override.clone())
    {
        return Some(root);
    }
    let (active_mission_id, target_project_id) = match target {
        Some(_) => {
            let (pt, pid) = session.build_preview_target_for_agent(target);
            let pid = (!pid.is_empty()).then_some(pid);
            let mid = pt.mission_id;
            (
                mid.or_else(|| active_mission_id_for_session(session)),
                pid.or_else(|| active_project_id_for_session(session)),
            )
        }
        None => (
            active_mission_id_for_session(session),
            active_project_id_for_session(session),
        ),
    };
    if let Some(mid) = active_mission_id.as_deref() {
        let store_snap;
        let mission = match session.snapshot.missions.get(mid) {
            Some(m) => Some(m),
            None => {
                store_snap = session.store.snapshot();
                store_snap.missions.get(mid)
            }
        };
        if let Some(m) = mission
            && let Some(first) = m.target_folders.first()
            && target_project_id
                .as_deref()
                .is_none_or(|p| m.project_id.trim().is_empty() || m.project_id.trim() == p)
        {
            return valid_workspace_path(first);
        }
    }
    if let Some(project) = target_project_id
        .as_deref()
        .and_then(|pid| session.snapshot.projects.get(pid))
    {
        let workspace = project.workspace_ref.as_ref().map_or("", |w| w.id.trim());
        if let Some(root) = valid_workspace_path(workspace) {
            return Some(root);
        }
        let tracked = project
            .settings
            .as_ref()
            .and_then(|s| s.tracked_folders.first());
        if let (true, Some(first)) = (workspace.is_empty(), tracked) {
            return valid_workspace_path(&first.path);
        }
    }
    let inline_id = session.inline_agent.as_ref().map(|t| t.agent_id.as_str());
    let agent_id = target
        .map(|t| t.agent_id.as_str())
        .filter(|id| !id.is_empty())
        .or_else(|| inline_id.filter(|id| !id.is_empty()))
        .or(session.selected_agent_id.as_deref())?;
    let mis = active_mission_id.as_deref();
    session.snapshot.plan_nodes.values().find_map(|n| {
        let om = (n.owner == agent_id).then(|| session.mission_id_for_agent(&n.owner))?;
        mis.is_none_or(|m| om.is_empty() || om == m)
            .then_some(n.worktree_ref.as_ref()?)
            .and_then(|w| valid_workspace_path(&w.id))
    })
}

pub fn set_workspace_root_for_test(root: Option<PathBuf>, cx: &mut App) {
    cx.default_global::<FileLinkState>().workspace_root_override = root;
}

pub fn activate_workspace_link(link: WorkspaceFileLink, cx: &mut App) {
    let state = cx.default_global::<FileLinkState>();
    state.last_activated = Some(link.clone());
    while state.activation_history.len() >= MAX_LINK_HISTORY {
        state.activation_history.remove(0);
    }
    state.activation_history.push(link);
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SuffixSpec {
    line: Option<u32>,
    end_line: Option<u32>,
    column: Option<u32>,
}

fn parse_u32_positive(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u32 = raw.parse().ok()?;
    (value >= 1).then_some(value)
}

fn parse_hash_suffix(suffix: &str) -> Option<SuffixSpec> {
    let rest = suffix
        .strip_prefix('L')
        .or_else(|| suffix.strip_prefix('l'))?;
    let (range_part, column_part) = match rest.split_once('C') {
        Some((r, c)) => (r, Some(c)),
        None => (rest, None),
    };
    let (line_part, end_part) = match range_part.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (range_part, None),
    };
    let line = parse_u32_positive(line_part)?;
    let end_line = match end_part {
        Some(raw) => {
            let raw = raw
                .strip_prefix('L')
                .or_else(|| raw.strip_prefix('l'))
                .unwrap_or(raw);
            Some(parse_u32_positive(raw)?)
        }
        None => None,
    };
    let column = match column_part {
        Some(raw) => Some(parse_u32_positive(raw)?),
        None => None,
    };
    Some(SuffixSpec {
        line: Some(line),
        end_line,
        column,
    })
}

fn validate_colon_suffix(parts: &[&str]) -> Option<SuffixSpec> {
    match parts {
        [] => None,
        [one] => {
            if let Some((start, end)) = one.split_once('-') {
                let line = parse_u32_positive(start)?;
                let end_line = parse_u32_positive(end)?;
                Some(SuffixSpec {
                    line: Some(line),
                    end_line: Some(end_line),
                    column: None,
                })
            } else {
                Some(SuffixSpec {
                    line: Some(parse_u32_positive(one)?),
                    end_line: None,
                    column: None,
                })
            }
        }
        [line_part, col_or_end] => {
            if let Some(end) = col_or_end.strip_prefix('-') {
                Some(SuffixSpec {
                    line: Some(parse_u32_positive(line_part)?),
                    end_line: Some(parse_u32_positive(end)?),
                    column: None,
                })
            } else {
                Some(SuffixSpec {
                    line: Some(parse_u32_positive(line_part)?),
                    end_line: None,
                    column: Some(parse_u32_positive(col_or_end)?),
                })
            }
        }
        _ => None,
    }
}

fn split_suffix(raw: &str) -> (&str, SuffixSpec) {
    if let Some((base, hash)) = raw.rsplit_once('#')
        && let Some(spec) = parse_hash_suffix(hash)
    {
        return (base, spec);
    }
    let mut base = raw;
    let mut raw_parts: Vec<&str> = Vec::new();
    while let Some((head, tail)) = base.rsplit_once(':') {
        let numeric = !tail.is_empty()
            && tail.chars().all(|c| c.is_ascii_digit() || c == '-')
            && tail.split('-').all(|part| !part.is_empty());
        if !numeric || raw_parts.len() >= 2 {
            break;
        }
        raw_parts.push(tail);
        base = head;
    }
    if raw_parts.is_empty() {
        return (raw, SuffixSpec::default());
    }
    raw_parts.reverse();
    match validate_colon_suffix(&raw_parts) {
        Some(spec) => (base, spec),
        None => (raw, SuffixSpec::default()),
    }
}

fn check_disallowed_scheme(raw: &str) -> Result<(), LinkError> {
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("//") {
        return Err(LinkError::DisallowedScheme("//".to_owned()));
    }
    const SCHEMES: [&str; 13] = [
        "http://",
        "https://",
        "file://",
        "javascript:",
        "vbscript:",
        "data:",
        "akort://",
        "app://",
        "vscode://",
        "ipc://",
        "mailto:",
        "ws://",
        "wss://",
    ];
    for scheme in SCHEMES {
        if lower.starts_with(scheme) {
            return Err(LinkError::DisallowedScheme(
                scheme.trim_end_matches("//").to_owned(),
            ));
        }
    }
    if lower.starts_with("ftp://") {
        return Err(LinkError::DisallowedScheme("ftp".to_owned()));
    }
    Ok(())
}

fn is_windows_unc(raw: &str) -> bool {
    raw.starts_with("\\\\")
}

fn is_windows_drive(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn lexical_normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    Some(out)
}

fn normalize_against_root(root: &Path, raw_path: &str) -> Result<(PathBuf, String), LinkError> {
    let raw = Path::new(raw_path);
    let normalized_root = lexical_normalize(root).unwrap_or_else(|| root.to_path_buf());
    if raw.is_absolute() {
        let normalized = lexical_normalize(raw).ok_or(LinkError::AbsoluteOutsideWorkspace)?;
        if !normalized.starts_with(&normalized_root) {
            return Err(LinkError::AbsoluteOutsideWorkspace);
        }
        let rel = normalized
            .strip_prefix(&normalized_root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        return Ok((normalized, rel));
    }
    let mut stack: Vec<std::ffi::OsString> = normalized_root
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let base_len = stack.len();
    for component in raw.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.len() <= base_len {
                    return Err(LinkError::TraversalOutsideWorkspace);
                }
                stack.pop();
            }
            Component::Normal(seg) => stack.push(seg.to_os_string()),
            Component::RootDir => {}
            Component::Prefix(p) => stack.push(p.as_os_str().to_os_string()),
        }
    }
    let mut resolved = PathBuf::new();
    for seg in &stack {
        resolved.push(seg);
    }
    let rel_parts: Vec<String> = stack[base_len..]
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    Ok((resolved, rel_parts.join("/")))
}

fn check_symlink_escape(workspace_root: &Path, resolved: &Path) -> Result<(), LinkError> {
    if !workspace_root.exists() {
        return Ok(());
    }
    let canonical_root =
        std::fs::canonicalize(workspace_root).map_err(|_| LinkError::SymlinkEscape)?;
    let mut probe: &Path = resolved;
    let existing = loop {
        if probe.exists() {
            break probe;
        }
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent,
            _ => return Err(LinkError::SymlinkEscape),
        }
    };
    let canonical_target = std::fs::canonicalize(existing).map_err(|_| LinkError::SymlinkEscape)?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err(LinkError::SymlinkEscape);
    }
    Ok(())
}

pub fn validate_workspace_file_link_lexical(
    workspace_root: &Path,
    raw: &str,
) -> Result<WorkspaceFileLink, LinkError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LinkError::Empty);
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\t'))
    {
        return Err(LinkError::InvalidCharacters);
    }
    if is_windows_unc(trimmed) || is_windows_drive(trimmed) {
        return Err(LinkError::DisallowedScheme("windows path".to_owned()));
    }
    check_disallowed_scheme(trimmed)?;
    let (path_part, suffix) = split_suffix(trimmed);
    let path_part = path_part.trim();
    if path_part.is_empty() {
        return Err(LinkError::Empty);
    }
    if path_part.chars().any(|c| c.is_control()) {
        return Err(LinkError::InvalidCharacters);
    }
    if is_windows_unc(path_part) || is_windows_drive(path_part) {
        return Err(LinkError::DisallowedScheme("windows path".to_owned()));
    }
    check_disallowed_scheme(path_part)?;
    let (resolved_path, relative_path) = normalize_against_root(workspace_root, path_part)?;
    Ok(WorkspaceFileLink {
        display: trimmed.to_owned(),
        relative_path,
        resolved_path,
        line: suffix.line,
        end_line: suffix.end_line,
        column: suffix.column,
    })
}

pub fn resolve_workspace_file_link(
    workspace_root: &Path,
    raw: &str,
) -> Result<WorkspaceFileLink, LinkError> {
    let absolute_root = if workspace_root.is_absolute() {
        workspace_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(workspace_root))
            .unwrap_or_else(|_| workspace_root.to_path_buf())
    };
    let mut link = validate_workspace_file_link_lexical(&absolute_root, raw)?;
    if !absolute_root.is_absolute() {
        link.resolved_path = absolute_root.join(link.relative_path.as_str());
    }
    check_symlink_escape(&absolute_root, &link.resolved_path)?;
    Ok(link)
}

const KNOWN_EXTENSIONS: [&str; 25] = [
    ".rs",
    ".ts",
    ".tsx",
    ".js",
    ".jsx",
    ".py",
    ".go",
    ".md",
    ".toml",
    ".json",
    ".yaml",
    ".yml",
    ".proto",
    ".swift",
    ".kt",
    ".css",
    ".html",
    ".svg",
    ".sh",
    ".sql",
    ".txt",
    ".c",
    ".akd",
    ".akdesign",
    ".fig",
];

fn token_has_known_extension(path_part: &str) -> bool {
    let lower = path_part.to_ascii_lowercase();
    KNOWN_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

fn try_extract_candidate(token: &str) -> Option<()> {
    if token.contains("://") || token.starts_with("http:") || token.starts_with("https:") {
        return None;
    }
    let (path_part, suffix) = split_suffix(token);
    suffix.line?;
    let base = path_part.trim_matches(|c| matches!(c, '(' | '[' | '{' | '"' | '\''));
    if base.is_empty()
        || base.contains(char::is_whitespace)
        || base.contains('\\')
        || base.starts_with("//")
        || base.chars().any(|c| c.is_control() || c == '\0')
        || is_bare_design_ext(base)
        || (!base.contains('/') && !token_has_known_extension(base))
    {
        return None;
    }
    Some(())
}

pub fn extract_file_line_tokens(text: &str) -> Vec<(Range<usize>, String)> {
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut end = i;
        let raw = &text[start..end];
        let trim_start_offset = raw
            .find(|c: char| !matches!(c, '(' | '[' | '{' | '"' | '\'' | '`' | '<'))
            .unwrap_or(raw.len());
        while end > start {
            let last = text[start..end].chars().next_back().unwrap();
            if matches!(
                last,
                ',' | '.' | ';' | ')' | ']' | '}' | '"' | '\'' | '`' | '>' | ':'
            ) {
                end -= last.len_utf8();
            } else {
                break;
            }
        }
        let tok_start = start + trim_start_offset;
        if tok_start >= end {
            continue;
        }
        let token = &text[tok_start..end];
        if token.is_empty() {
            continue;
        }
        if try_extract_candidate(token).is_some() {
            results.push((tok_start..end, token.to_owned()));
        }
    }
    results
}

/// Whether the text can hold a design link at all; cheap, because every message is asked.
pub fn may_name_design(text: &str) -> bool {
    text.as_bytes().windows(4).any(|four| {
        four[0] == b'.'
            && (four[1..].eq_ignore_ascii_case(b"akd") || four[1..].eq_ignore_ascii_case(b"fig"))
    })
}

/// Extracts workspace-relative design path tokens even without a `:line` suffix.
pub fn extract_design_file_tokens(text: &str) -> Vec<(Range<usize>, String)> {
    extract_design_file_tokens_for_root(text, None)
}

/// Extracts design path tokens valid within `root` (including in-workspace absolute paths).
pub fn extract_design_file_tokens_for_root(
    text: &str,
    root: Option<&Path>,
) -> Vec<(Range<usize>, String)> {
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut end = i;
        let raw = &text[start..end];
        let trim_start_offset = raw
            .find(|c: char| !matches!(c, '(' | '[' | '{' | '"' | '\'' | '`' | '<'))
            .unwrap_or(raw.len());
        while end > start {
            let last = text[start..end].chars().next_back().unwrap();
            if matches!(
                last,
                ',' | '.' | ';' | ')' | ']' | '}' | '"' | '\'' | '`' | '>' | ':'
            ) {
                end -= last.len_utf8();
            } else {
                break;
            }
        }
        let tok_start = start + trim_start_offset;
        if tok_start >= end {
            continue;
        }
        let token = &text[tok_start..end];
        if normalize_design_rel_path_for_root(root, token).is_some() {
            results.push((tok_start..end, token.to_owned()));
        }
    }
    results
}

fn is_bare_design_ext(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    [".akd", ".akdesign", ".fig"]
        .iter()
        .any(|suffix| name.eq_ignore_ascii_case(suffix))
}

pub fn normalize_design_rel_path(token: &str) -> Option<String> {
    let trimmed = token.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return None;
    }
    let link = validate_workspace_file_link_lexical(Path::new("/akort-workspace"), trimmed).ok()?;
    if link.relative_path.is_empty() || design_file_kind(&link.relative_path).is_none() {
        return None;
    }
    Some(link.relative_path)
}

pub fn normalize_design_rel_path_for_root(root: Option<&Path>, token: &str) -> Option<String> {
    if let Some(root) = root {
        let trimmed = token.trim();
        if !trimmed.contains('\\')
            && !trimmed.contains("..")
            && let Ok(link) = validate_workspace_file_link_lexical(root, trimmed)
            && !link.relative_path.is_empty()
            && design_file_kind(&link.relative_path).is_some()
        {
            return Some(link.relative_path);
        }
    }
    normalize_design_rel_path(token)
}

#[cfg(test)]
mod design_tests;
#[cfg(test)]
mod tests;
