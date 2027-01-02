use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::git_dirs::{
    MAX_GIT_INDEX_BYTES, MAX_GIT_META_BYTES, MAX_GIT_PACKED_REFS_BYTES, SEALED_GIT_CONFIG,
    read_optional_regular_under_dir, read_regular_file_bounded,
    read_regular_file_bounded_with_mtime, require_real_dir, validate_symref_rel_path,
};
use crate::error::{Rejection, invalid, issue, unsupported};

/// Cap on the paths one [`parse_adopt_status`] call returns.
const MAX_ADOPT_DIRTY_PATHS: usize = 4096;

/// Blocker kind of an adoption refused for uncommitted files; [`uncommitted_paths`] reads it back.
pub const UNCOMMITTED_PATHS: &str = "uncommitted_paths";
/// How many paths one refusal names, and how many bytes their encoded list may take.
pub const MAX_UNCOMMITTED_LISTED: usize = 200;
pub const MAX_UNCOMMITTED_LISTED_BYTES: usize = 16 * 1024;

/// Builds a sealed scratch `GIT_DIR` with a static trusted `config` (zero repo config bytes read),
/// bounded non-blocking copies of `HEAD`/`index`/`packed-refs`, empty `info/`, and read-only links to `objects`/`refs`.
#[doc(hidden)]
pub fn build_sealed_git_dir(
    sealed_dir: &std::path::Path,
    git_dir: &std::path::Path,
    common_dir: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    if sealed_dir.exists() {
        std::fs::remove_dir_all(sealed_dir).map_err(|_| unsupported())?;
    }
    std::fs::create_dir_all(sealed_dir.join("info")).map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("config"), SEALED_GIT_CONFIG).map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("info/attributes"), b"").map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("info/exclude"), b"").map_err(|_| unsupported())?;

    let head_bytes = read_regular_file_bounded(&git_dir.join("HEAD"), MAX_GIT_META_BYTES)?;
    if let Ok(head_str) = std::str::from_utf8(&head_bytes)
        && let Some(symref) = head_str.trim().strip_prefix("ref:")
    {
        let rel = validate_symref_rel_path(symref.trim())?;
        let _ = read_optional_regular_under_dir(common_dir, rel, MAX_GIT_META_BYTES)?;
    }
    std::fs::write(sealed_dir.join("HEAD"), &head_bytes).map_err(|_| unsupported())?;

    match std::fs::symlink_metadata(git_dir.join("index")) {
        Ok(meta) if meta.file_type().is_file() => {
            let (index_bytes, mtime) =
                read_regular_file_bounded_with_mtime(&git_dir.join("index"), MAX_GIT_INDEX_BYTES)?;
            let target = sealed_dir.join("index");
            let mut file = std::fs::File::create(&target).map_err(|_| unsupported())?;
            std::io::Write::write_all(&mut file, &index_bytes).map_err(|_| unsupported())?;
            // Git trusts the index's cached file times only when they are older than the index itself.
            file.set_modified(mtime).map_err(|_| unsupported())?;
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }

    match std::fs::symlink_metadata(common_dir.join("packed-refs")) {
        Ok(meta) if meta.file_type().is_file() => {
            let packed = read_regular_file_bounded(
                &common_dir.join("packed-refs"),
                MAX_GIT_PACKED_REFS_BYTES,
            )?;
            std::fs::write(sealed_dir.join("packed-refs"), &packed).map_err(|_| unsupported())?;
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }

    let objects = common_dir.join("objects");
    let refs = common_dir.join("refs");
    require_real_dir(&objects)?;
    require_real_dir(&refs)?;
    link_sealed_git_dir(&objects, &sealed_dir.join("objects"))?;
    link_sealed_git_dir(&refs, &sealed_dir.join("refs"))
}

/// Points the sealed `HEAD` at `sha`, so that later commands do not follow the live branch.
#[doc(hidden)]
pub fn pin_sealed_head(sealed_dir: &std::path::Path, sha: &str) -> Result<(), Rejection> {
    akort_proto::validate_git_sha("head_sha", sha).map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("HEAD"), format!("{sha}\n")).map_err(|_| unsupported())
}

/// The uncommitted files named by a refused adoption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncommittedPaths {
    pub listed: Vec<String>,
    /// How many there are; `None` when git reported more than Akort reads.
    pub total: Option<u64>,
}

impl UncommittedPaths {
    /// False when the refusal could not name every file.
    pub fn is_complete(&self) -> bool {
        self.total == Some(self.listed.len() as u64)
    }
}

/// Refuses on any record of `git status --porcelain=v1 -z --no-renames`; `is_cut` says that git had more to report.
/// Each file counts once. A path that is not UTF-8, or is over the caps, is counted but not named.
#[doc(hidden)]
pub fn refuse_uncommitted(status: &[u8], is_cut: bool) -> Result<(), Rejection> {
    // Every record ends with NUL: what follows the last one is empty, or half a record.
    let records = status.rsplitn(2, |byte| *byte == 0).nth(1);
    let mut paths = BTreeSet::new();
    for record in records
        .into_iter()
        .flat_map(|all| all.split(|byte| *byte == 0))
    {
        let path = record.get(3..).filter(|path| !path.is_empty());
        // A file removed from the index but not from disk has two records.
        paths.insert(path.ok_or_else(unsupported)?);
    }
    if paths.is_empty() && !is_cut {
        return Ok(());
    }
    let total = paths.len() as u64;
    let (mut listed, mut encoded_bytes) = (Vec::new(), "[]".len());
    for path in paths
        .iter()
        .filter_map(|path| std::str::from_utf8(path).ok())
    {
        if listed.len() == MAX_UNCOMMITTED_LISTED {
            break;
        }
        let bytes = serde_json::json!(path).to_string().len() + ",".len();
        if encoded_bytes + bytes <= MAX_UNCOMMITTED_LISTED_BYTES {
            encoded_bytes += bytes;
            listed.push(path);
        }
    }
    let refused = issue(IssueCode::GateBlocked).with_blockers(v1::Ref {
        kind: UNCOMMITTED_PATHS.to_owned(),
        id: serde_json::json!(listed).to_string(),
        ..Default::default()
    });
    Err(if is_cut {
        refused
    } else {
        refused.with_count(total)
    })
}

/// The files an adoption was refused for; `None` for every other issue.
pub fn uncommitted_paths(issue: &v1::Issue) -> Option<serde_json::Result<UncommittedPaths>> {
    let blockers = issue.blockers.as_ref()?;
    (blockers.kind == UNCOMMITTED_PATHS).then(|| {
        Ok(UncommittedPaths {
            listed: serde_json::from_str(&blockers.id)?,
            total: issue.blocker_count,
        })
    })
}

#[cfg(unix)]
fn link_sealed_git_dir(
    target: &std::path::Path,
    link: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    std::os::unix::fs::symlink(target, link).map_err(|_| unsupported())
}

#[cfg(not(unix))]
fn link_sealed_git_dir(
    _target: &std::path::Path,
    _link: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    Err(unsupported())
}

#[doc(hidden)]
pub struct AdoptSandboxDir(std::path::PathBuf);

impl AdoptSandboxDir {
    #[doc(hidden)]
    pub fn new() -> std::io::Result<Self> {
        let raw = std::env::temp_dir().join(format!("akort-adopt-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(raw.join("scratch"))?;
        std::fs::create_dir_all(raw.join("ro/home"))?;
        std::fs::create_dir_all(raw.join("ro/xdg"))?;
        let canon = std::fs::canonicalize(&raw)?;
        Ok(Self(canon))
    }

    #[doc(hidden)]
    pub fn scratch(&self) -> std::path::PathBuf {
        self.0.join("scratch")
    }

    #[doc(hidden)]
    pub fn ro_dir(&self) -> std::path::PathBuf {
        self.0.join("ro")
    }

    #[doc(hidden)]
    pub fn sealed_git_dir(&self) -> std::path::PathBuf {
        self.0.join("ro/sealed.git")
    }
}

impl Drop for AdoptSandboxDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[doc(hidden)]
pub struct ProcessGroupGuard {
    #[doc(hidden)]
    pub contained: crate::containment::ContainedChild,
    #[doc(hidden)]
    pub exited: bool,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if !self.exited {
            self.contained.kill_process_group();
        }
    }
}

#[doc(hidden)]
pub fn adopt_git_argv(args: &[&str]) -> Vec<std::ffi::OsString> {
    let extra_overrides = [
        "core.quotePath=false",
        "core.autocrlf=false",
        "status.submoduleSummary=false",
        "extensions.worktreeConfig=false",
    ];
    let mut argv = Vec::with_capacity(
        (crate::mesh::git::CONFIG_OVERRIDES.len() + extra_overrides.len()) * 2 + args.len() + 1,
    );
    argv.push("--no-replace-objects".into());
    for setting in crate::mesh::git::CONFIG_OVERRIDES
        .iter()
        .chain(extra_overrides.iter())
    {
        argv.push("-c".into());
        argv.push((*setting).into());
    }
    argv.extend(args.iter().map(std::ffi::OsString::from));
    argv
}

/// Paths from `git status --porcelain=v1 -z`; a rename or copy contributes both its source and destination.
pub fn parse_adopt_status(status: &[u8]) -> Result<Vec<String>, crate::error::Rejection> {
    let utf8 = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| unsupported())
    };
    let mut dirty = BTreeSet::new();
    let mut entries = status.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            return Err(unsupported());
        }
        dirty.insert(utf8(&entry[3..])?);
        if matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C') {
            dirty.insert(utf8(entries.next().ok_or_else(unsupported)?)?);
        }
        if dirty.len() > MAX_ADOPT_DIRTY_PATHS {
            return Err(invalid());
        }
    }
    Ok(dirty.into_iter().collect())
}
