// SPDX-License-Identifier: AGPL-3.0-only

//! Deterministic workspace keys and deleted ephemeral worktree path resolution.

use std::collections::HashSet;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::fs::canonical_or_norm;
use super::{GitCheckoutKind, ResolvedWorkspace, inspect_git_checkout, is_standalone_git_repo_dir};
use crate::discovery::normalize_workspace_key;

const STANDARD_REPO_DIRS: [&str; 4] = ["projects", "code", "dev", "src"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EphemeralKind {
    Claude,
    DotWorktrees,
    T3,
    Codex,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DirIdentity {
    #[cfg(unix)]
    Unix(u64, u64),
    Path(String),
}

enum RepoMatch {
    Unique(String),
    None,
    Ambiguous,
}

impl RepoMatch {
    fn into_workspace(self) -> ResolvedWorkspace {
        match self {
            Self::Unique(p) => canonical_unless_scratch(p),
            Self::None | Self::Ambiguous => ResolvedWorkspace::UnresolvedEphemeral,
        }
    }
}

fn canonical_unless_scratch(path: String) -> ResolvedWorkspace {
    if is_agent_scratch_path(&path) {
        ResolvedWorkspace::AgentScratch
    } else {
        ResolvedWorkspace::Canonical(path)
    }
}

pub fn workspace_basename(path: &str) -> Option<&str> {
    let stripped =
        akort_proto::strip_windows_verbatim_drive(path.trim()).trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        return None;
    }
    let b = stripped.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return None;
    }
    let base = stripped.rsplit(['/', '\\']).next()?;
    (!base.is_empty() && !matches!(base, "." | "..")).then_some(base)
}

fn cwd_project_key_for_base(cwd: &str, base: &str) -> String {
    let slug: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "workspace" } else { slug };
    let digest = Sha256::digest(cwd.as_bytes());
    format!(
        "{slug}-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

pub fn deterministic_cwd_project_key(cwd: &str) -> (String, String) {
    let base = workspace_basename(cwd)
        .filter(|s| !s.is_empty())
        .unwrap_or(cwd);
    (cwd_project_key_for_base(cwd, base), base.to_owned())
}

fn split_normalized_path(norm: &str) -> Option<(&str, char, Vec<&str>)> {
    if let Some(rest) = norm.strip_prefix('/') {
        return Some((
            "/",
            '/',
            rest.split('/').filter(|s| !s.is_empty()).collect(),
        ));
    }
    let b = norm.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
        .then(|| {
            (
                &norm[..3],
                b[2] as char,
                norm[3..]
                    .split(['/', '\\'])
                    .filter(|s| !s.is_empty())
                    .collect(),
            )
        })
}

fn is_filesystem_root(path: &str) -> bool {
    split_normalized_path(path).is_some_and(|(_, _, segs)| segs.is_empty())
}

fn parse_ephemeral_path(norm: &str) -> Option<(EphemeralKind, String, char, Vec<&str>)> {
    let (root, sep, segs) = split_normalized_path(norm)?;
    for i in 0..segs.len() {
        let (kind, after_start) = match segs[i] {
            ".claude" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::Claude, i + 2),
            ".t3" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::T3, i + 2),
            ".codex" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::Codex, i + 2),
            ".worktrees" => (EphemeralKind::DotWorktrees, i + 1),
            _ => continue,
        };
        if after_start < segs.len() {
            let prefix = if i == 0 {
                root.to_owned()
            } else {
                format!("{root}{}", segs[..i].join(&sep.to_string()))
            };
            return Some((kind, prefix, sep, segs[after_start..].to_vec()));
        }
    }
    None
}

pub fn is_ephemeral_worktree_path(raw: &str) -> bool {
    normalize_workspace_key(raw)
        .as_deref()
        .is_some_and(|norm| parse_ephemeral_path(norm).is_some())
}

fn is_claude_uid_segment(seg: &str) -> bool {
    seg.strip_prefix("claude-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_agent_scratch_norm(norm: &str) -> bool {
    let Some((_, _, segs)) = split_normalized_path(norm) else {
        return false;
    };
    for i in 0..segs.len() {
        if segs[i] == ".t3" && segs.get(i + 1) == Some(&"scratch") {
            return true;
        }
        if i >= 1 && is_claude_uid_segment(segs[i]) && segs.get(i + 3) == Some(&"scratchpad") {
            return true;
        }
    }
    false
}

pub fn is_agent_scratch_path(raw: &str) -> bool {
    normalize_workspace_key(raw)
        .as_deref()
        .is_some_and(is_agent_scratch_norm)
}

fn dir_identity(norm: &str) -> DirIdentity {
    #[cfg(unix)]
    if let Ok(meta) = std::fs::metadata(norm)
        && meta.is_dir()
    {
        return DirIdentity::Unix(meta.dev(), meta.ino());
    }
    DirIdentity::Path(canonical_or_norm(Path::new(norm)))
}

fn find_matching_known_root(target: &str, known_roots: &[String]) -> Option<String> {
    known_roots
        .iter()
        .find(|r| r.as_str() == target)
        .or_else(|| {
            let id = dir_identity(target);
            known_roots.iter().find(|r| dir_identity(r) == id)
        })
        .cloned()
}

fn is_credible_repo(path: &str, known: &[String]) -> bool {
    find_matching_known_root(path, known).is_some() || is_standalone_git_repo_dir(Path::new(path))
}

fn dedup_repo_matches(entries: impl IntoIterator<Item = (DirIdentity, String)>) -> RepoMatch {
    let mut seen: Vec<(DirIdentity, String)> = Vec::new();
    for (id, spelling) in entries {
        if !seen.iter().any(|(existing, _)| *existing == id) {
            seen.push((id, spelling));
        }
    }
    match seen.len() {
        1 => RepoMatch::Unique(seen.swap_remove(0).1),
        n if n > 1 => RepoMatch::Ambiguous,
        _ => RepoMatch::None,
    }
}

fn match_repo_name(
    repo: &str,
    known_roots: &[String],
    home_hints: &[&str],
    sep: char,
) -> RepoMatch {
    let known_iter = known_roots
        .iter()
        .filter(|r| workspace_basename(r) == Some(repo))
        .map(|r| (dir_identity(r), r.clone()));
    if let m @ (RepoMatch::Unique(_) | RepoMatch::Ambiguous) = dedup_repo_matches(known_iter) {
        return m;
    }
    let std_iter = home_hints
        .iter()
        .copied()
        .filter(|h| !h.is_empty() && !is_filesystem_root(h))
        .flat_map(|h| {
            STANDARD_REPO_DIRS
                .into_iter()
                .map(move |d| format!("{h}{sep}{d}{sep}{repo}"))
        })
        .chain(std::iter::once(format!("/projects/{repo}")))
        .filter_map(|raw| normalize_workspace_key(&raw))
        .filter(|cand| is_standalone_git_repo_dir(Path::new(cand)))
        .map(|cand| (dir_identity(&cand), canonical_or_norm(Path::new(&cand))));
    dedup_repo_matches(std_iter)
}

pub(super) fn resolve_workspace_path_inner(
    raw: &str,
    known_roots: &[String],
    env_homes: &[String],
) -> ResolvedWorkspace {
    let Some(norm) = normalize_workspace_key(raw) else {
        return ResolvedWorkspace::Canonical(raw.trim().to_owned());
    };
    if is_agent_scratch_norm(&norm) {
        return ResolvedWorkspace::AgentScratch;
    }
    let known: Vec<String> = known_roots
        .iter()
        .filter_map(|r| normalize_workspace_key(r))
        .collect();
    let prefer = |t: &str| {
        find_matching_known_root(t, &known).unwrap_or_else(|| canonical_or_norm(Path::new(t)))
    };
    match inspect_git_checkout(Path::new(&norm)) {
        Ok(GitCheckoutKind::LinkedWorktree {
            main_repo_root: Some(main),
        }) => {
            if is_agent_scratch_path(&main) {
                return ResolvedWorkspace::AgentScratch;
            }
            return canonical_unless_scratch(prefer(&main));
        }
        Ok(
            GitCheckoutKind::LinkedWorktree {
                main_repo_root: None,
            }
            | GitCheckoutKind::DanglingLinkedWorktree,
        ) => return ResolvedWorkspace::LinkedWithoutParent,
        Ok(GitCheckoutKind::Standalone) => return ResolvedWorkspace::Canonical(norm),
        Err(err) => return ResolvedWorkspace::InspectionError(err),
        Ok(GitCheckoutKind::None) => {}
    }
    let Some((kind, prefix, sep, after)) = parse_ephemeral_path(&norm) else {
        return ResolvedWorkspace::Canonical(norm);
    };
    let valid_prefix = !prefix.is_empty() && !is_filesystem_root(&prefix);
    match kind {
        EphemeralKind::Claude if valid_prefix && is_credible_repo(&prefix, &known) => {
            canonical_unless_scratch(prefer(&prefix))
        }
        EphemeralKind::Claude => ResolvedWorkspace::UnresolvedEphemeral,
        EphemeralKind::DotWorktrees => {
            if valid_prefix && is_credible_repo(&prefix, &known) {
                return canonical_unless_scratch(prefer(&prefix));
            }
            if after.len() < 2 {
                return ResolvedWorkspace::UnresolvedEphemeral;
            }
            let repo = after[0];
            if valid_prefix
                && let Some(cand) = normalize_workspace_key(&format!("{prefix}{sep}{repo}"))
                && is_credible_repo(&cand, &known)
            {
                return canonical_unless_scratch(prefer(&cand));
            }
            let mut hints = vec![prefix.as_str()];
            hints.extend(
                env_homes
                    .iter()
                    .map(String::as_str)
                    .filter(|h| *h != prefix.as_str()),
            );
            match_repo_name(repo, &known, &hints, sep).into_workspace()
        }
        EphemeralKind::T3
            if after.len() >= 2 && after[1].starts_with("t3-") && after[1].len() > 3 =>
        {
            match_repo_name(after[0], &known, &[prefix.as_str()], sep).into_workspace()
        }
        EphemeralKind::T3 => ResolvedWorkspace::UnresolvedEphemeral,
        EphemeralKind::Codex => {
            let Some(&first) = after.first() else {
                return ResolvedWorkspace::UnresolvedEphemeral;
            };
            let m0 = match_repo_name(first, &known, &[prefix.as_str()], sep);
            let m1 = after.get(1).map_or(RepoMatch::None, |s| {
                match_repo_name(s, &known, &[prefix.as_str()], sep)
            });
            match (m0, m1) {
                (RepoMatch::Ambiguous, _)
                | (_, RepoMatch::Ambiguous)
                | (RepoMatch::None, RepoMatch::None) => ResolvedWorkspace::UnresolvedEphemeral,
                (RepoMatch::Unique(a), RepoMatch::Unique(b))
                    if dir_identity(&a) == dir_identity(&b) =>
                {
                    canonical_unless_scratch(a)
                }
                (RepoMatch::Unique(_), RepoMatch::Unique(_)) => {
                    ResolvedWorkspace::UnresolvedEphemeral
                }
                (RepoMatch::Unique(m), RepoMatch::None)
                | (RepoMatch::None, RepoMatch::Unique(m)) => canonical_unless_scratch(m),
            }
        }
    }
}

/// Seeds canonical known roots from live linked worktrees, standalone repos, and non-ephemeral paths.
pub fn collect_known_workspace_roots<'a>(roots: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for raw in roots {
        let Some(norm) = normalize_workspace_key(raw) else {
            continue;
        };
        if is_agent_scratch_norm(&norm) {
            continue;
        }
        let candidate = match inspect_git_checkout(Path::new(&norm)) {
            Ok(GitCheckoutKind::LinkedWorktree {
                main_repo_root: Some(main),
            }) => main,
            Ok(GitCheckoutKind::Standalone) => norm,
            Ok(GitCheckoutKind::None) if !is_ephemeral_worktree_path(&norm) => norm,
            _ => continue,
        };
        if is_agent_scratch_path(&candidate) {
            continue;
        }
        if seen.insert(candidate.clone()) {
            out.push(candidate);
        }
    }
    out
}

pub fn resolve_workspace_path(raw: &str, known_roots: &[String]) -> ResolvedWorkspace {
    let env_homes: Vec<String> = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter_map(|v| normalize_workspace_key(&v))
        .collect();
    resolve_workspace_path_inner(raw, known_roots, &env_homes)
}
