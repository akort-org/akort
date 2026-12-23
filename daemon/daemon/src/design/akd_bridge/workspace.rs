// SPDX-License-Identifier: AGPL-3.0-only
#[cfg(unix)]
use std::collections::BTreeMap;
use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::{DirBuilder, File, OpenOptions};
#[cfg(unix)]
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use akort_proto::v1::{self, render_design_preview_request::Source};
#[cfg(unix)]
use sha2::{Digest, Sha256};
use tonic::Status;

use super::exec::PrivateTempDir;
use super::scope::PreviewScope;
use crate::authz::{ActorKind, ReadScope};
use crate::daemon::{Actor, AkortDaemon};

const MAX_INLINE_BYTES: usize = 512 * 1024;
#[cfg(unix)]
const MAX_WORKSPACE_BYTES: usize = 4 * 1024 * 1024;
#[cfg(unix)]
const MAX_CACHE_FILES: usize = 256;
#[cfg(unix)]
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_DEP_DEPTH: usize = 16;

#[cfg_attr(not(unix), allow(dead_code))]
pub(super) enum SourceKind {
    Inline,
    WorkspaceAkDesign {
        canon_root: PathBuf,
        rel_path: String,
        dep_digest: Option<String>,
        snapshot: PrivateTempDir,
        snapshot_files: usize,
        snapshot_bytes: usize,
    },
    WorkspaceFig {
        canon_root: PathBuf,
        rel_path: String,
    },
}

pub(super) struct PreparedSource {
    pub(super) kind: SourceKind,
    pub(super) bytes: Vec<u8>,
    pub(super) title: String,
    pub(super) cacheable: bool,
    pub(super) unavailable_reason: Option<String>,
}

fn inv(msg: impl Into<String>) -> Status {
    Status::invalid_argument(msg)
}

fn non_empty(raw: &str, fallback: &str) -> String {
    if raw.trim().is_empty() {
        fallback.to_owned()
    } else {
        raw.to_owned()
    }
}

#[cfg(unix)]
fn is_relevant_dep_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "akdesign.toml"
        || [
            ".akd",
            ".akdesign",
            ".json",
            ".png",
            ".svg",
            ".jpg",
            ".jpeg",
            ".webp",
            ".ttf",
            ".otf",
            ".woff",
            ".woff2",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

#[cfg(unix)]
fn is_skipped_dir(name: &str) -> bool {
    matches!(name, ".git" | "target" | "node_modules")
}

#[cfg(unix)]
fn normalize_absolute_root(root: &Path) -> Result<PathBuf, Status> {
    if !root.is_absolute() {
        return Err(Status::failed_precondition("workspace root not normalized"));
    }
    use std::os::unix::ffi::OsStrExt;
    let raw = root.as_os_str().as_bytes();
    if raw.contains(&0)
        || raw
            .split(|&b| b == b'/')
            .any(|seg| seg == b"." || seg == b"..")
    {
        return Err(Status::failed_precondition("workspace root not normalized"));
    }
    let mut normalized = PathBuf::new();
    for comp in root.components() {
        match comp {
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::Normal(name) => normalized.push(name),
            _ => return Err(Status::failed_precondition("workspace root not normalized")),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(Status::failed_precondition("workspace root not normalized"));
    }
    Ok(normalized)
}

#[cfg(unix)]
fn write_snapshot_file(snapshot_dir: &Path, rel: &str, bytes: &[u8]) -> Result<(), Status> {
    let mut target = snapshot_dir.to_path_buf();
    let segs: Vec<&str> = rel.split('/').collect();
    let Some((leaf, parents)) = segs.split_last() else {
        return Err(Status::internal("empty snapshot relative path"));
    };
    for seg in parents {
        if matches!(*seg, "" | "." | "..") || seg.contains(['\\', '\0']) {
            return Err(Status::internal("invalid snapshot parent segment"));
        }
        target.push(seg);
        if !target.exists() {
            let mut b = DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
            b.create(&target)
                .map_err(|e| Status::internal(format!("snapshot mkdir: {e}")))?;
        }
    }
    if matches!(*leaf, "" | "." | "..") || leaf.contains(['\\', '\0']) {
        return Err(Status::internal("invalid snapshot leaf segment"));
    }
    target.push(leaf);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts
        .open(&target)
        .map_err(|e| Status::internal(format!("snapshot create: {e}")))?;
    file.write_all(bytes)
        .map_err(|e| Status::internal(format!("snapshot write: {e}")))
}

pub(super) async fn prepare_source(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: &PreviewScope,
    req: &v1::RenderDesignPreviewRequest,
    max_snapshot_files: usize,
    max_snapshot_bytes: usize,
) -> Result<PreparedSource, Status> {
    let source = req
        .source
        .as_ref()
        .ok_or_else(|| inv("source is required"))?;
    match source {
        Source::InlineSource(src) => {
            if src.is_empty() || src.len() > MAX_INLINE_BYTES || src.as_bytes().contains(&0) {
                return Err(inv("inline_source must be 1..=524288 bytes without NUL"));
            }
            Ok(PreparedSource {
                kind: SourceKind::Inline,
                bytes: src.as_bytes().to_vec(),
                title: non_empty(&req.title, "Inline Design"),
                cacheable: true,
                unavailable_reason: None,
            })
        }
        Source::WorkspacePath(rel) => {
            let (segs, is_fig) = validate_rel_path(rel)?;
            let pid = match scope
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(pid) => pid,
                None if matches!(actor.kind, ActorKind::Agent { .. }) => {
                    return Err(Status::permission_denied("mission has no bound project"));
                }
                None => return Err(inv("project_id is required")),
            };
            let pid_owned = pid.to_owned();
            let mid_owned = scope.mission_id.clone();
            let workspaces = daemon.workspaces().cloned();
            let state_dir = daemon.state_dir().to_path_buf();
            let read_scope = ReadScope::Artifacts {
                artifact_id: None,
                mission_id: mid_owned.clone(),
            };
            let root = daemon
                .read_state_and_sql_authorized(actor, read_scope, move |state, sql| {
                    Ok(
                        crate::harness::workspace::resolve_mission_or_project_workspace(
                            state,
                            Some(sql),
                            workspaces.as_deref(),
                            Some(state_dir.as_path()),
                            &pid_owned,
                            mid_owned.as_deref(),
                        ),
                    )
                })
                .await?
                .map_err(|err| Status::failed_precondition(err.to_string()))?
                .cwd;
            let segs: Vec<String> = segs.into_iter().map(str::to_owned).collect();
            let rel_owned = rel.clone();
            let title = non_empty(
                &req.title,
                Path::new(rel)
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .unwrap_or("Design Preview"),
            );
            tokio::task::spawn_blocking(move || {
                read_jailed_workspace_source(
                    &root,
                    &segs,
                    rel_owned,
                    is_fig,
                    title,
                    max_snapshot_files,
                    max_snapshot_bytes,
                )
            })
            .await
            .map_err(|_| Status::internal("workspace read worker aborted"))?
        }
    }
}

fn validate_rel_path(rel: &str) -> Result<(Vec<&str>, bool), Status> {
    if rel.is_empty()
        || rel.len() > 1024
        || rel.contains(['\0', '\\'])
        || rel.chars().any(char::is_control)
        || rel.starts_with(['-', '/'])
        || Path::new(rel).is_absolute()
    {
        return Err(inv("workspace_path must be a clean relative path"));
    }
    let segs: Vec<&str> = rel.split('/').collect();
    for s in &segs {
        let mut c = Path::new(s).components();
        if matches!(*s, "" | "." | "..")
            || s.contains(':')
            || !matches!((c.next(), c.next()), (Some(Component::Normal(_)), None))
        {
            return Err(inv("invalid workspace_path segment"));
        }
    }
    let leaf = segs
        .last()
        .copied()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if (leaf.ends_with(".akd") && leaf.len() > ".akd".len())
        || (leaf.ends_with(".akdesign") && leaf.len() > ".akdesign".len())
    {
        Ok((segs, false))
    } else if leaf.ends_with(".fig") && leaf.len() > ".fig".len() {
        Ok((segs, true))
    } else {
        Err(inv("workspace_path must end with .akd, .akdesign, or .fig"))
    }
}

#[cfg(unix)]
fn verify_root_fd(root_fd: &std::os::fd::OwnedFd, canon_root: &Path) -> Result<(), Status> {
    use rustix::fs::{FileType, fstat};
    use std::os::unix::fs::MetadataExt;

    let stat = fstat(root_fd)
        .map_err(|_| Status::failed_precondition("workspace root descriptor invalid"))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(Status::failed_precondition(
            "workspace root is not a directory",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let proc_link = PathBuf::from(format!("/proc/self/fd/{}", root_fd.as_raw_fd()));
        if let Ok(actual) = std::fs::read_link(&proc_link)
            && actual != canon_root
        {
            return Err(Status::failed_precondition(
                "workspace root moved during open",
            ));
        }
    }
    let path_meta = std::fs::symlink_metadata(canon_root)
        .map_err(|_| Status::failed_precondition("workspace root inaccessible"))?;
    if path_meta.file_type().is_symlink()
        || path_meta.dev() != stat.st_dev as u64
        || path_meta.ino() != stat.st_ino as u64
    {
        return Err(Status::failed_precondition(
            "workspace root identity changed",
        ));
    }
    Ok(())
}

#[cfg(unix)]
enum SnapshotOutcome {
    Complete {
        dep_digest: Option<String>,
        snapshot_files: usize,
        snapshot_bytes: usize,
    },
    Incomplete(String),
}

#[cfg(unix)]
fn finalize_dep_digest(hashes: BTreeMap<String, [u8; 32]>) -> String {
    let mut h = Sha256::new();
    h.update(b"akd-ws-deps-v1\0");
    for (rel, digest) in hashes {
        h.update((rel.len() as u64).to_le_bytes());
        h.update(rel.as_bytes());
        h.update(digest);
    }
    hex::encode(h.finalize())
}

#[cfg(unix)]
fn read_jailed_workspace_source(
    root: &Path,
    segs: &[String],
    rel_path: String,
    is_fig: bool,
    title: String,
    max_snapshot_files: usize,
    max_snapshot_bytes: usize,
) -> Result<PreparedSource, Status> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
    use rustix::io::Errno;

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NONBLOCK);

    let canon_root = normalize_absolute_root(root)?;
    let mut root_fd = openat(CWD, "/", DIR_FLAGS, Mode::empty())
        .map_err(|_| Status::failed_precondition("root traversal failed"))?;
    for comp in canon_root.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(name) => {
                root_fd =
                    openat(&root_fd, name, DIR_FLAGS, Mode::empty()).map_err(|e| match e {
                        Errno::LOOP | Errno::NOTDIR => {
                            Status::failed_precondition("workspace root crosses symlink")
                        }
                        _ => Status::failed_precondition("workspace root inaccessible"),
                    })?;
            }
            _ => return Err(Status::failed_precondition("workspace root not normalized")),
        }
    }
    verify_root_fd(&root_fd, &canon_root)?;

    let (leaf, parents) = segs
        .split_last()
        .ok_or_else(|| inv("empty workspace_path"))?;
    let mut cur_dir: Option<std::os::fd::OwnedFd> = None;
    for seg in parents {
        let parent = cur_dir.as_ref().unwrap_or(&root_fd);
        let next = openat(parent, seg.as_str(), DIR_FLAGS, Mode::empty()).map_err(|e| match e {
            Errno::NOENT => Status::not_found("workspace design file not found"),
            Errno::LOOP => inv("workspace_path crosses symlink"),
            Errno::NOTDIR => inv("workspace_path parent is not a directory"),
            other => inv(format!("workspace_path unreadable: {other}")),
        })?;
        cur_dir = Some(next);
    }
    let parent = cur_dir.as_ref().unwrap_or(&root_fd);
    let file_fd =
        openat(parent, leaf.as_str(), FILE_FLAGS, Mode::empty()).map_err(|e| match e {
            Errno::NOENT => Status::not_found("workspace design file not found"),
            Errno::LOOP => inv("workspace_path crosses symlink"),
            Errno::ISDIR => inv("workspace_path is a directory"),
            other => inv(format!("workspace_path unreadable: {other}")),
        })?;
    let stat = fstat(&file_fd).map_err(|e| inv(format!("stat failed: {e}")))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(inv("design must be a regular file"));
    }
    if stat.st_size < 0 || stat.st_size as u64 > MAX_WORKSPACE_BYTES as u64 {
        return Err(inv("design must be a regular file <= 4 MiB"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(stat.st_size).unwrap_or(0));
    File::from(file_fd)
        .take(MAX_WORKSPACE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Status::internal(e.to_string()))?;
    if bytes.len() > MAX_WORKSPACE_BYTES {
        return Err(inv("design exceeds 4 MiB limit"));
    }
    if is_fig {
        return Ok(PreparedSource {
            kind: SourceKind::WorkspaceFig {
                canon_root,
                rel_path,
            },
            bytes,
            title,
            cacheable: true,
            unavailable_reason: None,
        });
    }
    let snapshot = PrivateTempDir::new("ws")?;
    write_snapshot_file(snapshot.path(), &rel_path, &bytes)?;
    match stage_workspace_snapshot_and_digest_unix(
        &root_fd,
        snapshot.path(),
        &rel_path,
        &bytes,
        max_snapshot_files,
        max_snapshot_bytes,
    )? {
        SnapshotOutcome::Complete {
            dep_digest,
            snapshot_files,
            snapshot_bytes,
        } => {
            let cacheable = dep_digest.is_some();
            Ok(PreparedSource {
                kind: SourceKind::WorkspaceAkDesign {
                    canon_root,
                    rel_path,
                    dep_digest,
                    snapshot,
                    snapshot_files,
                    snapshot_bytes,
                },
                bytes,
                title,
                cacheable,
                unavailable_reason: None,
            })
        }
        SnapshotOutcome::Incomplete(reason) => Ok(PreparedSource {
            kind: SourceKind::WorkspaceAkDesign {
                canon_root,
                rel_path,
                dep_digest: None,
                snapshot,
                snapshot_files: 0,
                snapshot_bytes: 0,
            },
            bytes,
            title,
            cacheable: false,
            unavailable_reason: Some(reason),
        }),
    }
}

#[cfg(unix)]
fn stage_workspace_snapshot_and_digest_unix(
    root_fd: &std::os::fd::OwnedFd,
    snapshot_dir: &Path,
    entry_rel_path: &str,
    entry_bytes: &[u8],
    max_snapshot_files: usize,
    max_snapshot_bytes: usize,
) -> Result<SnapshotOutcome, Status> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, openat, statat};

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NONBLOCK);

    if max_snapshot_files == 0 || entry_bytes.len() > max_snapshot_bytes {
        return Ok(SnapshotOutcome::Incomplete(format!(
            "workspace design snapshot incomplete: entry file exceeds snapshot budget ({max_snapshot_files} files / {max_snapshot_bytes} bytes)"
        )));
    }
    let Ok(start) = openat(root_fd, ".", DIR_FLAGS, Mode::empty()) else {
        return Ok(SnapshotOutcome::Incomplete(
            "workspace design snapshot incomplete: failed to open workspace root".into(),
        ));
    };
    let mut stack = vec![(start, String::new(), 0usize)];
    let mut hashes: BTreeMap<String, [u8; 32]> = BTreeMap::new();
    let (mut file_count, mut total_bytes) = (1usize, entry_bytes.len());
    let mut dep_complete = file_count <= MAX_CACHE_FILES && total_bytes <= MAX_CACHE_BYTES;
    if dep_complete {
        hashes.insert(
            entry_rel_path.to_owned(),
            Sha256::digest(entry_bytes).into(),
        );
    }

    while let Some((dir, prefix, depth)) = stack.pop() {
        let Ok(entries) = Dir::read_from(&dir) else {
            return Ok(SnapshotOutcome::Incomplete(format!(
                "workspace design snapshot incomplete: failed to read directory `{}`",
                if prefix.is_empty() { "." } else { &prefix }
            )));
        };
        let mut names = Vec::new();
        for item in entries {
            let Ok(entry) = item else {
                return Ok(SnapshotOutcome::Incomplete(format!(
                    "workspace design snapshot incomplete: failed reading entry in `{}`",
                    if prefix.is_empty() { "." } else { &prefix }
                )));
            };
            let Ok(name) = entry.file_name().to_str() else {
                return Ok(SnapshotOutcome::Incomplete(format!(
                    "workspace design snapshot incomplete: non-UTF-8 entry in `{}`",
                    if prefix.is_empty() { "." } else { &prefix }
                )));
            };
            if name != "." && name != ".." {
                names.push(name.to_owned());
            }
        }
        names.sort();
        names.dedup();
        for name in names {
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let Ok(st) = statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) else {
                return Ok(SnapshotOutcome::Incomplete(format!(
                    "workspace design snapshot incomplete: failed to stat `{rel}`"
                )));
            };
            let kind = FileType::from_raw_mode(st.st_mode);
            match kind {
                FileType::Directory => {
                    if is_skipped_dir(&name) {
                        continue;
                    }
                    if depth + 1 >= MAX_DEP_DEPTH {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: directory `{rel}` exceeds depth limit ({MAX_DEP_DEPTH})"
                        )));
                    }
                    match openat(&dir, name.as_str(), DIR_FLAGS, Mode::empty()) {
                        Ok(child) => stack.push((child, rel, depth + 1)),
                        Err(_) => {
                            return Ok(SnapshotOutcome::Incomplete(format!(
                                "workspace design snapshot incomplete: unreadable directory `{rel}`"
                            )));
                        }
                    }
                }
                FileType::Symlink => {
                    if !is_skipped_dir(&name) {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: symlink `{rel}` cannot be safely snapshotted"
                        )));
                    }
                }
                FileType::RegularFile if is_relevant_dep_file(&name) => {
                    if rel == entry_rel_path {
                        continue;
                    }
                    if file_count >= max_snapshot_files {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: file count exceeds snapshot budget ({max_snapshot_files} files) at `{rel}`"
                        )));
                    }
                    let Ok(fd) = openat(&dir, name.as_str(), FILE_FLAGS, Mode::empty()) else {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: unreadable design input `{rel}`"
                        )));
                    };
                    let Ok(fst) = fstat(&fd) else {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: failed to stat design input `{rel}`"
                        )));
                    };
                    if FileType::from_raw_mode(fst.st_mode) != FileType::RegularFile {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: non-regular design input `{rel}`"
                        )));
                    }
                    let rem = max_snapshot_bytes.saturating_sub(total_bytes);
                    if fst.st_size < 0 || fst.st_size as u64 > rem as u64 {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: inputs exceed snapshot budget ({max_snapshot_bytes} bytes) at `{rel}`"
                        )));
                    }
                    let mut buf = Vec::with_capacity(usize::try_from(fst.st_size).unwrap_or(0));
                    if File::from(fd)
                        .take(rem as u64 + 1)
                        .read_to_end(&mut buf)
                        .is_err()
                        || buf.len() > rem
                    {
                        return Ok(SnapshotOutcome::Incomplete(format!(
                            "workspace design snapshot incomplete: failed reading `{rel}` within snapshot budget"
                        )));
                    }
                    file_count += 1;
                    total_bytes += buf.len();
                    write_snapshot_file(snapshot_dir, &rel, &buf)?;
                    if dep_complete
                        && file_count <= MAX_CACHE_FILES
                        && total_bytes <= MAX_CACHE_BYTES
                    {
                        hashes.insert(rel, Sha256::digest(&buf).into());
                    } else {
                        dep_complete = false;
                    }
                }
                _ if is_relevant_dep_file(&name) => {
                    return Ok(SnapshotOutcome::Incomplete(format!(
                        "workspace design snapshot incomplete: non-regular design input `{rel}`"
                    )));
                }
                _ => {}
            }
        }
    }
    if !dep_complete {
        return Ok(SnapshotOutcome::Complete {
            dep_digest: None,
            snapshot_files: file_count,
            snapshot_bytes: total_bytes,
        });
    }
    Ok(SnapshotOutcome::Complete {
        dep_digest: Some(finalize_dep_digest(hashes)),
        snapshot_files: file_count,
        snapshot_bytes: total_bytes,
    })
}

#[cfg(not(unix))]
fn read_jailed_workspace_source(
    _root: &Path,
    _segs: &[String],
    _rel_path: String,
    _is_fig: bool,
    title: String,
    _max_snapshot_files: usize,
    _max_snapshot_bytes: usize,
) -> Result<PreparedSource, Status> {
    Ok(PreparedSource {
        kind: SourceKind::Inline,
        bytes: Vec::new(),
        title,
        cacheable: false,
        unavailable_reason: Some(
            "workspace .akd/.akdesign/.fig preview requires descriptor-jailed snapshot containment (Unix only); use inline previews on this platform".into(),
        ),
    })
}
