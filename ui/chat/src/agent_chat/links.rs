//! Workspace-scoped `file:line` link resolution and token extraction.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use gpui::{App, Context, Global};

use crate::v1;
use akort_ui_session::session::DesktopSession;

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
    pub project_roots: HashMap<(String, String), PathBuf>,
    checked_project_keys: HashSet<(String, String)>,
    in_flight_project_keys: HashSet<(String, String)>,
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

fn session_environment_id(session: &DesktopSession) -> &str {
    if !session.snapshot.environment_id.is_empty() {
        session.snapshot.environment_id.as_str()
    } else {
        session.store.scope().environment_id.as_str()
    }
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

pub fn cache_project_roots(env_id: &str, projects: &[v1::Project], cx: &mut App) {
    let state = cx.default_global::<FileLinkState>();
    state.project_roots.retain(|(env, _), _| env != env_id);
    for project in projects {
        let Some(project_id) = project
            .r#ref
            .as_ref()
            .map(|r| r.id.as_str())
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let key = (env_id.to_owned(), project_id.to_owned());
        state.checked_project_keys.insert(key.clone());
        if let Some(path) = project
            .workspace_ref
            .as_ref()
            .and_then(|workspace| valid_workspace_path(&workspace.id))
        {
            state.project_roots.insert(key, path);
        }
    }
}

pub fn ensure_project_roots_loaded(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let env_id = session_environment_id(session).to_owned();
    let Some(project_id) = active_project_id_for_session(session) else {
        return;
    };
    if env_id.is_empty() {
        return;
    }
    let key = (env_id.clone(), project_id);
    {
        let state = cx.default_global::<FileLinkState>();
        if state.checked_project_keys.contains(&key) || state.in_flight_project_keys.contains(&key)
        {
            return;
        }
        state.in_flight_project_keys.insert(key.clone());
    }
    let rpc = session
        .store
        .client()
        .list_projects(v1::ListProjectsRequest { window: None });
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        let _ = this.update(cx, |_, cx| {
            let state = cx.default_global::<FileLinkState>();
            state.in_flight_project_keys.remove(&key);
            state.checked_project_keys.insert(key.clone());
            if let Ok(Ok(response)) = outcome {
                cache_project_roots(&env_id, &response.rows, cx);
                cx.notify();
            }
        });
    })
    .detach();
}

pub fn workspace_root(cx: &App) -> PathBuf {
    cx.try_global::<FileLinkState>()
        .and_then(|state| state.workspace_root_override.clone())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub fn workspace_root_for_session(session: &DesktopSession, cx: &App) -> Option<PathBuf> {
    workspace_root_for_target(session, None, cx)
}

pub fn workspace_root_for_target(
    session: &DesktopSession,
    target: Option<&akort_ui_session::session::AgentTarget>,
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
    if let Some(pid) = target_project_id.as_deref() {
        let env_id = session_environment_id(session);
        if let Some(root) = cx
            .try_global::<FileLinkState>()
            .and_then(|s| s.project_roots.get(&(env_id.to_owned(), pid.to_owned())))
        {
            return Some(root.clone());
        }
        let proj = session.snapshot.projects.get(pid).cloned().or_else(|| {
            (!session.projects_hydrated)
                .then(|| session.all_projects())?
                .into_iter()
                .find(|p| p.r#ref.as_ref().is_some_and(|r| r.id == pid))
        });
        if let Some(p) = proj
            && p.workspace_ref
                .as_ref()
                .is_none_or(|w| w.id.trim().is_empty())
            && let Some(first) = p.settings.as_ref().and_then(|s| s.tracked_folders.first())
        {
            return valid_workspace_path(&first.path);
        }
    }
    let inline_id = session.inline_agent.as_ref().map(|t| t.agent_id.as_str());
    let agent_id = target
        .map(|t| t.agent_id.as_str())
        .filter(|id| !id.is_empty())
        .or_else(|| inline_id.filter(|id| !id.is_empty()))
        .or(session.selected_agent_id.as_deref());
    if let Some(agent_id) = agent_id {
        let mis = active_mission_id.as_deref();
        if let Some(path) = session.snapshot.plan_nodes.values().find_map(|n| {
            let om = (n.owner == agent_id).then(|| session.mission_id_for_agent(&n.owner))?;
            mis.is_none_or(|m| om.is_empty() || om == m)
                .then_some(n.worktree_ref.as_ref()?)
                .and_then(|w| valid_workspace_path(&w.id))
        }) {
            return Some(path);
        }
    }
    let cwd = std::env::current_dir().ok()?;
    cwd.parent().is_some().then_some(cwd)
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

/// Extracts workspace-relative `.akdesign` artifact path tokens even without a `:line` suffix.
pub fn extract_design_file_tokens(text: &str) -> Vec<(Range<usize>, String)> {
    extract_design_file_tokens_for_root(text, None)
}

/// Extracts `.akdesign` artifact path tokens valid within `root` (including in-workspace absolute paths).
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
    name.eq_ignore_ascii_case(".akd") || name.eq_ignore_ascii_case(".akdesign")
}

fn is_valid_normalized_design_rel(relative_path: &str) -> bool {
    if is_bare_design_ext(relative_path) {
        return false;
    }
    let lower = relative_path.to_ascii_lowercase();
    lower.ends_with(".akd") || lower.ends_with(".akdesign")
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
    if link.relative_path.is_empty() || !is_valid_normalized_design_rel(&link.relative_path) {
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
            && is_valid_normalized_design_rel(&link.relative_path)
        {
            return Some(link.relative_path);
        }
    }
    normalize_design_rel_path(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from("/workspace/project")
    }

    #[test]
    fn resolves_relative_and_absolute_paths_with_suffixes() {
        let link = resolve_workspace_file_link(&root(), "src/lib.rs:12").expect("valid link");
        assert_eq!(link.relative_path, "src/lib.rs");
        assert_eq!(link.resolved_path, root().join("src/lib.rs"));
        assert_eq!(
            (link.line, link.end_line, link.column),
            (Some(12), None, None)
        );

        let col = resolve_workspace_file_link(&root(), "src/lib.rs:12:7").expect("col link");
        assert_eq!(
            (col.line, col.column, col.end_line),
            (Some(12), Some(7), None)
        );

        let range = resolve_workspace_file_link(&root(), "src/lib.rs:12-18").expect("range link");
        assert_eq!((range.line, range.end_line), (Some(12), Some(18)));

        let hash = resolve_workspace_file_link(&root(), "src/lib.rs#L12-L18").expect("#L link");
        assert_eq!((hash.line, hash.end_line), (Some(12), Some(18)));

        let abs = resolve_workspace_file_link(&root(), "/workspace/project/src/main.rs:3")
            .expect("absolute inside workspace");
        assert_eq!(abs.relative_path, "src/main.rs");
        assert_eq!(abs.line, Some(3));

        let normalized = resolve_workspace_file_link(&root(), "./src/../src/api.rs:4")
            .expect("lexically normalized");
        assert_eq!(normalized.relative_path, "src/api.rs");
    }

    #[test]
    fn rejects_empty_schemes_invalid_and_windows_paths() {
        assert_eq!(
            resolve_workspace_file_link(&root(), "  "),
            Err(LinkError::Empty)
        );
        assert_eq!(
            resolve_workspace_file_link(&root(), "src/lib.rs\0:1"),
            Err(LinkError::InvalidCharacters)
        );
        assert!(matches!(
            resolve_workspace_file_link(&root(), "https://example.com/a.rs:1"),
            Err(LinkError::DisallowedScheme(_))
        ));
        assert!(matches!(
            resolve_workspace_file_link(&root(), "file:///etc/passwd:1"),
            Err(LinkError::DisallowedScheme(_))
        ));
        assert!(matches!(
            resolve_workspace_file_link(&root(), "javascript:alert(1)"),
            Err(LinkError::DisallowedScheme(_))
        ));
        assert!(matches!(
            resolve_workspace_file_link(&root(), "C:\\repo\\a.rs:1"),
            Err(LinkError::DisallowedScheme(_))
        ));
        assert!(matches!(
            resolve_workspace_file_link(&root(), "\\\\server\\share\\a.rs:1"),
            Err(LinkError::DisallowedScheme(_))
        ));
    }

    #[test]
    fn rejects_traversal_and_absolute_outside_workspace() {
        assert_eq!(
            resolve_workspace_file_link(&root(), "../outside.rs:1"),
            Err(LinkError::TraversalOutsideWorkspace)
        );
        assert_eq!(
            resolve_workspace_file_link(&root(), "src/../../outside.rs:1"),
            Err(LinkError::TraversalOutsideWorkspace)
        );
        assert_eq!(
            resolve_workspace_file_link(&root(), "/etc/passwd:1"),
            Err(LinkError::AbsoluteOutsideWorkspace)
        );
        assert_eq!(
            resolve_workspace_file_link(&root(), "/workspace/project/../other/a.rs:1"),
            Err(LinkError::AbsoluteOutsideWorkspace)
        );
    }

    #[test]
    fn rejects_symlink_escape_when_root_exists() {
        let base = std::env::temp_dir().join(format!(
            "akort-link-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let workspace = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(workspace.join("src/ok.rs"), "fn main() {}").unwrap();
        std::fs::write(outside.join("secret.rs"), "secret").unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("escape")).unwrap();

        let ok = resolve_workspace_file_link(&workspace, "src/ok.rs:1").expect("inside ok");
        assert_eq!(ok.resolved_path, workspace.join("src/ok.rs"));
        let missing = resolve_workspace_file_link(&workspace, "src/new_file.rs:1")
            .expect("missing file under existing ancestor ok");
        assert_eq!(missing.relative_path, "src/new_file.rs");

        assert_eq!(
            resolve_workspace_file_link(&workspace, "escape/secret.rs:1"),
            Err(LinkError::SymlinkEscape)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn extracts_file_line_tokens_and_skips_urls_and_times() {
        let text = "Patched src/map/renderer.rs:42 and crates/x/lib.rs:12:7 then README.md#L3-L9 at 10:23 view https://example.com/a.rs:1 (see src/a.rs:2).";
        let tokens: Vec<String> = extract_file_line_tokens(text)
            .into_iter()
            .map(|(_, token)| token)
            .collect();
        assert_eq!(
            tokens,
            vec![
                "src/map/renderer.rs:42",
                "crates/x/lib.rs:12:7",
                "README.md#L3-L9",
                "src/a.rs:2",
            ]
        );
        assert!(extract_file_line_tokens("meeting at 10:23").is_empty());
    }

    #[test]
    fn link_error_display_is_non_empty() {
        for err in [
            LinkError::Empty,
            LinkError::DisallowedScheme("https".to_owned()),
            LinkError::InvalidCharacters,
            LinkError::AbsoluteOutsideWorkspace,
            LinkError::TraversalOutsideWorkspace,
            LinkError::SymlinkEscape,
        ] {
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn activation_history_is_bounded_and_lexical_validation_avoids_filesystem() {
        let nonexistent = PathBuf::from("/nonexistent/akort/workspace");
        let lexical =
            validate_workspace_file_link_lexical(&nonexistent, "src/lib.rs:4").expect("lexical");
        assert_eq!(lexical.relative_path, "src/lib.rs");
        assert_eq!(lexical.resolved_path, nonexistent.join("src/lib.rs"));
        assert_eq!(
            validate_workspace_file_link_lexical(&nonexistent, "../outside.rs:1"),
            Err(LinkError::TraversalOutsideWorkspace)
        );
    }

    #[gpui::test]
    fn workspace_root_state_override_and_activation(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            set_workspace_root_for_test(Some(PathBuf::from("/tmp/ws")), cx);
            assert_eq!(workspace_root(cx), PathBuf::from("/tmp/ws"));
            let link = resolve_workspace_file_link(&PathBuf::from("/tmp/ws"), "a.rs:2").unwrap();
            activate_workspace_link(link.clone(), cx);
            let state = cx.try_global::<FileLinkState>().expect("state created");
            assert_eq!(state.last_activated.as_ref(), Some(&link));
            assert_eq!(state.activation_history.len(), 1);
            for i in 0..(MAX_LINK_HISTORY + 8) {
                let link =
                    resolve_workspace_file_link(&PathBuf::from("/tmp/ws"), &format!("a{i}.rs:2"))
                        .unwrap();
                activate_workspace_link(link, cx);
            }
            let state = cx.try_global::<FileLinkState>().expect("state created");
            assert_eq!(state.activation_history.len(), MAX_LINK_HISTORY);
            set_workspace_root_for_test(None, cx);
            assert_ne!(workspace_root(cx), PathBuf::from("/tmp/ws"));
        });
    }

    #[test]
    fn extracts_absolute_in_workspace_design_tokens_and_rejects_outside_paths() {
        let ws = root();
        let text = "Inspect /workspace/project/design/hero.akdesign and /workspace/project/design/modal.akdesign:12 (not /etc/outside.akdesign or /workspace/project2/sneaky.akdesign or /workspace/project/../other/x.akdesign).";
        let tokens: Vec<String> = extract_design_file_tokens_for_root(text, Some(&ws))
            .into_iter()
            .map(|(_, tok)| tok)
            .collect();
        assert_eq!(
            tokens,
            vec![
                "/workspace/project/design/hero.akdesign",
                "/workspace/project/design/modal.akdesign:12",
            ]
        );
        let normalized: Vec<String> = tokens
            .iter()
            .filter_map(|tok| normalize_design_rel_path_for_root(Some(&ws), tok))
            .collect();
        assert_eq!(
            normalized,
            vec!["design/hero.akdesign", "design/modal.akdesign"]
        );
        assert!(extract_design_file_tokens(text).is_empty());
        assert_eq!(
            normalize_design_rel_path_for_root(Some(&ws), "/etc/outside.akdesign"),
            None
        );
    }
}
