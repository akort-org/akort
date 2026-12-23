#[cfg(unix)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use akort_proto::onboarding::normalize_workspace_key;

use super::model::ImportSourceKind;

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

pub(super) fn canonical_home_dir(home: &Path) -> PathBuf {
    std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf())
}

pub(super) fn detect_local_sources_under(home: &Path) -> Vec<DetectedImportSource> {
    let home = canonical_home_dir(home);
    let mut found = Vec::new();
    let t3_dir = home.join(".t3").join("userdata");
    if t3_dir.join("statev2.sqlite").exists() {
        found.push(DetectedImportSource {
            kind: ImportSourceKind::T3Code,
            full_path: t3_dir.to_string_lossy().into_owned(),
            display_path: "~/.t3/userdata".to_owned(),
        });
    }
    for (sub, kind, display) in [
        (".claude", ImportSourceKind::ClaudeCode, "~/.claude"),
        (".codex", ImportSourceKind::Codex, "~/.codex"),
    ] {
        let dir = home.join(sub);
        if dir.is_dir() {
            found.push(DetectedImportSource {
                kind,
                full_path: dir.to_string_lossy().into_owned(),
                display_path: display.to_owned(),
            });
        }
    }
    found
}

pub fn detect_local_sources() -> Vec<DetectedImportSource> {
    std::env::var_os("HOME")
        .map(|home| detect_local_sources_under(Path::new(&home)))
        .unwrap_or_default()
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

    for root in roots {
        if visited >= MAX_SCAN_ENTRIES {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(root) else {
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
        let Ok(entries) = std::fs::read_dir(&canon_root) else {
            continue;
        };
        for entry in entries.flatten() {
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
            if name.starts_with('.') || !path.join(".git").exists() {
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
    }
}

#[cfg(test)]
pub(super) fn detect_local_git_repos_in_roots(roots: &[PathBuf]) -> Vec<DetectedLocalRepo> {
    detect_local_git_repos_with_aliases_in_roots(roots).repos
}

pub(super) fn detect_local_git_repos_with_aliases() -> LocalRepoScan {
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = canonical_home_dir(Path::new(&home));
        for sub in ["projects", "code", "dev", "src"] {
            roots.push(home.join(sub));
        }
    }
    roots.push(PathBuf::from("/projects"));
    detect_local_git_repos_with_aliases_in_roots(&roots)
}

pub fn detect_local_git_repos() -> Vec<DetectedLocalRepo> {
    detect_local_git_repos_with_aliases().repos
}

pub fn shorten_home_path(path: &str) -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return path.to_owned();
    };
    let raw_home = PathBuf::from(&home).to_string_lossy().into_owned();
    let canon_home = canonical_home_dir(Path::new(&home))
        .to_string_lossy()
        .into_owned();
    for prefix in [canon_home, raw_home] {
        let trimmed = prefix.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            continue;
        }
        if path == trimmed {
            return "~".to_owned();
        }
        if let Some(rest) = path.strip_prefix(trimmed)
            && (rest.starts_with('/') || rest.starts_with('\\'))
        {
            return format!("~{rest}");
        }
    }
    path.to_owned()
}

pub(super) fn looks_like_folder_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    trimmed == "~"
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || trimmed.starts_with('/')
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
}
