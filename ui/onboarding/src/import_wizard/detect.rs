#[cfg(unix)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use akort_host_fs::discovery::normalize_workspace_key;
use akort_host_fs::worktree::is_linked_git_worktree_dir;
use akort_proto::strip_windows_verbatim_drive;

use super::model::ImportSourceKind;
pub use akort_ui_kit::format::shorten_home_path;
pub(super) use akort_ui_kit::format::{canonical_home_dir, user_home_dir};

const MAX_SCAN_ENTRIES: usize = 4096;
const MAX_LOCAL_REPOS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedImportSource {
    pub kind: ImportSourceKind,
    pub full_path: String,
    pub display_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedLocalRepo {
    pub canonical_path: String,
    pub display_name: String,
    pub modified_at_ms: Option<i64>,
}

/// The import sources of this machine, and the kinds that could not be checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SourceScan {
    pub found: Vec<DetectedImportSource>,
    pub failed: Vec<ImportSourceKind>,
}

/// `Ok(None)` when the path is absent; any other failure is logged and returned.
fn present<T>(path: &Path, read: io::Result<T>) -> io::Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "workspace discovery could not read a path");
            Err(error)
        }
    }
}

pub(super) fn scan_local_sources_under(home: &Path) -> SourceScan {
    let home = canonical_home_dir(home);
    let t3_dir = home.join(".t3").join("userdata");
    let t3_db = t3_dir.join("statev2.sqlite");
    let (claude_dir, codex_dir) = (home.join(".claude"), home.join(".codex"));
    let mut scan = SourceScan::default();
    for (kind, dir, marker, display) in [
        (ImportSourceKind::T3Code, &t3_dir, &t3_db, "~/.t3/userdata"),
        (
            ImportSourceKind::ClaudeCode,
            &claude_dir,
            &claude_dir,
            "~/.claude",
        ),
        (ImportSourceKind::Codex, &codex_dir, &codex_dir, "~/.codex"),
    ] {
        match present(marker, std::fs::metadata(marker)) {
            Ok(Some(meta)) if meta.is_dir() || marker != dir => {
                scan.found.push(DetectedImportSource {
                    kind,
                    full_path: dir.to_string_lossy().into_owned(),
                    display_path: display.to_owned(),
                });
            }
            Ok(_) => {}
            Err(_) => scan.failed.push(kind),
        }
    }
    scan
}

pub(super) fn scan_local_sources() -> SourceScan {
    let Some(home) = user_home_dir() else {
        tracing::warn!("workspace discovery found no home folder to look for import sources in");
        return SourceScan {
            found: Vec::new(),
            failed: vec![
                ImportSourceKind::T3Code,
                ImportSourceKind::ClaudeCode,
                ImportSourceKind::Codex,
            ],
        };
    };
    scan_local_sources_under(&home)
}

#[cfg(test)]
pub(super) fn detect_local_sources_under(home: &Path) -> Vec<DetectedImportSource> {
    scan_local_sources_under(home).found
}

pub fn detect_local_sources() -> Vec<DetectedImportSource> {
    scan_local_sources().found
}

/// A folder that cannot be checked may be a repo, so it leaves the scan incomplete. One this user may not enter, such as `lost+found`, is only logged: no import could use it.
fn has_git_entry(dir: &Path, is_incomplete: &mut bool) -> bool {
    let git = dir.join(".git");
    let found = present(&git, std::fs::metadata(&git));
    *is_incomplete |= found
        .as_ref()
        .is_err_and(|error| error.kind() != io::ErrorKind::PermissionDenied);
    matches!(found, Ok(Some(_)))
}

fn system_time_ms(ts: SystemTime) -> Option<i64> {
    ts.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

fn git_repo_recency_ms(dir: &Path) -> Option<i64> {
    let git_dir = dir.join(".git");
    let candidates = [
        git_dir.join("index"),
        git_dir.join("logs").join("HEAD"),
        git_dir.join("FETCH_HEAD"),
        git_dir.join("HEAD"),
        git_dir,
        dir.to_path_buf(),
    ];
    candidates
        .into_iter()
        .filter_map(|p| std::fs::symlink_metadata(p).ok()?.modified().ok())
        .filter_map(system_time_ms)
        .max()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct LocalRepoScan {
    pub repos: Vec<DetectedLocalRepo>,
    pub root_aliases: Vec<(String, String)>,
    /// A root exists but could not be read in full, so repos may be missing.
    pub is_incomplete: bool,
}

pub(super) fn detect_local_git_repos_with_aliases_in_roots(roots: &[PathBuf]) -> LocalRepoScan {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;

    let mut seen_roots = HashSet::new();
    #[cfg(unix)]
    let mut seen_root_inodes: HashMap<(u64, u64), String> = HashMap::new();
    #[cfg(unix)]
    let mut root_aliases = Vec::new();
    #[cfg(not(unix))]
    let root_aliases = Vec::new();
    let mut seen_repos = HashSet::new();
    let mut repos = Vec::new();
    let mut visited = 0usize;
    let mut is_incomplete = false;

    for root in roots {
        if visited >= MAX_SCAN_ENTRIES {
            break;
        }
        let Ok(meta) = present(root, std::fs::symlink_metadata(root)) else {
            is_incomplete = true;
            continue;
        };
        let Some(meta) = meta else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if !seen_roots.insert(canon_root.clone()) {
            continue;
        }
        #[cfg(unix)]
        let norm_root = normalize_workspace_key(&canon_root.to_string_lossy())
            .unwrap_or_else(|| canon_root.to_string_lossy().into_owned());
        #[cfg(unix)]
        if let Ok(canon_meta) = std::fs::metadata(&canon_root) {
            let inode = (canon_meta.dev(), canon_meta.ino());
            if let Some(primary) = seen_root_inodes.get(&inode) {
                if *primary != norm_root {
                    root_aliases.push((norm_root, primary.clone()));
                }
                continue;
            }
            seen_root_inodes.insert(inode, norm_root);
        }
        let Ok(entries) = present(&canon_root, std::fs::read_dir(&canon_root)) else {
            is_incomplete = true;
            continue;
        };
        for entry in entries.into_iter().flatten() {
            let Ok(entry) = present(&canon_root, entry) else {
                is_incomplete = true;
                continue;
            };
            let Some(entry) = entry else {
                continue;
            };
            if visited >= MAX_SCAN_ENTRIES {
                break;
            }
            visited += 1;
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if name.starts_with('.')
                || !has_git_entry(&path, &mut is_incomplete)
                || is_linked_git_worktree_dir(&path)
            {
                continue;
            }
            let Some(canonical_path) = normalize_workspace_key(&path.to_string_lossy()) else {
                continue;
            };
            if seen_repos.insert(canonical_path.clone()) {
                repos.push(DetectedLocalRepo {
                    canonical_path,
                    display_name: name,
                    modified_at_ms: git_repo_recency_ms(&path),
                });
            }
        }
    }
    repos.sort_by(|a, b| {
        b.modified_at_ms.cmp(&a.modified_at_ms).then_with(|| {
            a.display_name
                .to_ascii_lowercase()
                .cmp(&b.display_name.to_ascii_lowercase())
        })
    });
    repos.truncate(MAX_LOCAL_REPOS);
    LocalRepoScan {
        repos,
        root_aliases,
        is_incomplete,
    }
}

#[cfg(test)]
pub(super) fn detect_local_git_repos_in_roots(roots: &[PathBuf]) -> Vec<DetectedLocalRepo> {
    detect_local_git_repos_with_aliases_in_roots(roots).repos
}

pub(super) fn detect_local_git_repos_with_aliases() -> LocalRepoScan {
    let mut roots = Vec::new();
    let home = user_home_dir();
    let has_home = home.is_some();
    if let Some(home) = home {
        let home = canonical_home_dir(&home);
        for sub in ["projects", "code", "dev", "src"] {
            roots.push(home.join(sub));
        }
    }
    roots.push(PathBuf::from("/projects"));
    let mut scan = detect_local_git_repos_with_aliases_in_roots(&roots);
    scan.is_incomplete |= !has_home;
    scan
}

pub fn detect_local_git_repos() -> Vec<DetectedLocalRepo> {
    detect_local_git_repos_with_aliases().repos
}

pub(super) fn looks_like_folder_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "~"
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || akort_proto::is_absolute_folder_path(strip_windows_verbatim_drive(trimmed))
}
