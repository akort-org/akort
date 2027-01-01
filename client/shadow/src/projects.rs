use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use akort_proto::{
    MAX_TRACKED_FOLDER_NAME_BYTES, MAX_TRACKED_FOLDER_PATH_BYTES, MAX_TRACKED_FOLDERS,
};

use super::wave4_plan::sha256_hex;
use super::world::{Row, World, ref_id, ref_rev, ts};
use super::{Committed, Rejection, Shared, check_revision, issue};
use crate::v1::event::Change;
use crate::{ClientError, v1};

mod seed;
#[cfg(test)]
mod tests;
pub(super) use seed::seed_tracked_folders;

type R<T> = Result<T, ClientError>;

const PROJECTS_KIND: &str = "projects";
const REPO_BINDING_KIND: &str = "repo_binding";
const DIR_BINDING_KIND: &str = "dir_binding";
const MAX_PROJECT_TEXT_BYTES: usize = 256;

const FAVICON_CANDIDATES: [&str; 10] = [
    "favicon.svg",
    "favicon.png",
    "favicon.ico",
    "brand/app-icon.svg",
    "public/favicon.svg",
    "public/favicon.png",
    "public/favicon.ico",
    "app/icon.svg",
    "app/icon.png",
    "app/icon.ico",
];

fn bounded_project_text(raw: &str) -> Result<String, Rejection> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_PROJECT_TEXT_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok(trimmed.to_owned())
}

fn bounded_project_id(raw: &str) -> Result<String, Rejection> {
    if raw.is_empty()
        || raw != raw.trim()
        || raw.len() > MAX_PROJECT_TEXT_BYTES
        || raw.chars().any(char::is_control)
    {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok(raw.to_owned())
}

pub(crate) fn strip_windows_verbatim(path: &Path) -> PathBuf {
    path.to_str().map_or_else(
        || path.to_path_buf(),
        |path| PathBuf::from(akort_proto::strip_windows_verbatim_drive(path)),
    )
}

fn verify_admitted_dir(given: &Path) -> Option<PathBuf> {
    if given.as_os_str().is_empty()
        || !given.is_absolute()
        || given
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return None;
    }
    let canonical = std::fs::canonicalize(given).ok()?;
    let canon_norm = strip_windows_verbatim(&canonical);
    let given_norm = strip_windows_verbatim(given);
    if canon_norm != given_norm {
        return None;
    }
    if !std::fs::symlink_metadata(&canon_norm).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    Some(canon_norm)
}

fn validate_workspace_ref(ws: &v1::Ref, existing: Option<&v1::Ref>) -> Result<(), Rejection> {
    if ws.id.trim().is_empty() {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    if matches!(ws.kind.as_str(), REPO_BINDING_KIND | DIR_BINDING_KIND) && existing != Some(ws) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok(())
}

fn admit_tracked_folders(
    folders: &[v1::TrackedFolder],
) -> Result<Vec<v1::TrackedFolder>, Rejection> {
    akort_proto::validate_tracked_folders(folders)
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    if folders.len() > MAX_TRACKED_FOLDERS {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let mut admitted = Vec::with_capacity(folders.len());
    let mut seen = HashSet::with_capacity(folders.len());
    for folder in folders {
        if folder.path.contains('\0') {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        let norm = akort_proto::normalize_folder_path(&folder.path);
        let canonical = verify_admitted_dir(Path::new(&norm))
            .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
        let path_str = canonical
            .to_str()
            .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?
            .to_owned();
        if path_str.len() > MAX_TRACKED_FOLDER_PATH_BYTES || path_str.contains('\0') {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        if !seen.insert(path_str.clone()) {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        let name = akort_proto::normalize_tracked_folder_name(&path_str, &folder.name);
        if name.is_empty()
            || name.len() > MAX_TRACKED_FOLDER_NAME_BYTES
            || name.chars().any(char::is_control)
        {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        admitted.push(v1::TrackedFolder {
            path: path_str,
            name,
        });
    }
    Ok(admitted)
}

fn resolve_project_root(w: &World, project_id: &str, project: &v1::Project) -> Option<PathBuf> {
    if let Some(root) = w.plan_w4.project_roots.get(project_id) {
        let norm = akort_proto::normalize_folder_path(root);
        if let Some(canonical) = verify_admitted_dir(Path::new(&norm)) {
            return Some(canonical);
        }
    }
    if let Some(first) = project
        .settings
        .as_ref()
        .and_then(|settings| settings.tracked_folders.first())
    {
        let norm = akort_proto::normalize_folder_path(&first.path);
        if let Some(canonical) = verify_admitted_dir(Path::new(&norm)) {
            return Some(canonical);
        }
    }
    None
}

fn resolve_target_project<'a>(
    w: &'a World,
    target: &'a v1::Target,
) -> R<(&'a str, &'a v1::Project)> {
    if !target.environment_id.is_empty() && target.environment_id != w.env_id {
        return Err(ClientError::NotFound(format!(
            "environment {}",
            target.environment_id
        )));
    }
    let project_id = target
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ClientError::InvalidArgument("target.project_id is required".into()))?;
    let project = w
        .projects
        .get(project_id)
        .ok_or_else(|| ClientError::NotFound(format!("project {project_id}")))?;
    Ok((project_id, project))
}

fn favicon_media_type(rel: &str) -> Option<&'static str> {
    let ext = Path::new(rel)
        .extension()
        .and_then(|s| s.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "ico" => Some("image/x-icon"),
        "webp" => Some("image/webp"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}

fn favicon_missing() -> v1::GetProjectFaviconResponse {
    v1::GetProjectFaviconResponse {
        found: false,
        ..Default::default()
    }
}

fn favicon_found(
    data: Vec<u8>,
    media_type: &str,
    resolved_path: String,
) -> v1::GetProjectFaviconResponse {
    v1::GetProjectFaviconResponse {
        found: true,
        sha256: sha256_hex(&data),
        data,
        media_type: media_type.to_owned(),
        resolved_path,
    }
}

fn invalid_arg(message: impl Into<String>) -> ClientError {
    ClientError::InvalidArgument(message.into())
}

#[cfg(unix)]
fn open_jailed_root(root: &Path) -> R<Option<std::os::fd::OwnedFd>> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    use rustix::io::Errno;

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    if !root.is_absolute() {
        return Err(invalid_arg("project root must be absolute"));
    }
    let mut dir = openat(CWD, "/", DIR_FLAGS, Mode::empty())
        .map_err(|errno| invalid_arg(format!("cannot open root: {errno}")))?;
    for component in root.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => match openat(&dir, name, DIR_FLAGS, Mode::empty()) {
                Ok(next) => dir = next,
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    return Err(invalid_arg(
                        "project root traverses a symlink or non-directory",
                    ));
                }
                Err(errno) => {
                    return Err(invalid_arg(format!(
                        "cannot open project root: {}",
                        std::io::Error::from(errno)
                    )));
                }
            },
            _ => return Err(invalid_arg("project root must be normalized")),
        }
    }
    Ok(Some(dir))
}

#[cfg(unix)]
fn read_jailed_favicon(root: &Path, rel: &str) -> R<Option<(Vec<u8>, &'static str)>> {
    use std::io::Read;
    use std::os::fd::OwnedFd;

    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    use rustix::io::Errno;

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NONBLOCK);

    akort_proto::validate_favicon_path(rel)?;
    let media_type =
        favicon_media_type(rel).ok_or_else(|| invalid_arg("unsupported favicon extension"))?;
    let Some(root_fd) = open_jailed_root(root)? else {
        return Ok(None);
    };
    let segments: Vec<&str> = rel.split('/').collect();
    let Some((leaf, parents)) = segments.split_last() else {
        return Err(invalid_arg("empty favicon path"));
    };
    let mut current: Option<OwnedFd> = None;
    for parent in parents {
        let dir = current.as_ref().unwrap_or(&root_fd);
        match openat(dir, *parent, DIR_FLAGS, Mode::empty()) {
            Ok(next) => current = Some(next),
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(invalid_arg(
                    "favicon path must not traverse a symlink or non-directory",
                ));
            }
            Err(errno) => {
                return Err(invalid_arg(format!(
                    "cannot open favicon directory: {}",
                    std::io::Error::from(errno)
                )));
            }
        }
    }
    let dir = current.as_ref().unwrap_or(&root_fd);
    let fd = match openat(dir, *leaf, FILE_FLAGS, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(invalid_arg("favicon file is a symlink")),
        Err(Errno::ISDIR) => return Err(invalid_arg("favicon path is a directory")),
        Err(errno) => {
            return Err(invalid_arg(format!(
                "cannot open favicon: {}",
                std::io::Error::from(errno)
            )));
        }
    };
    let stat = fstat(&fd).map_err(|errno| {
        invalid_arg(format!(
            "cannot stat favicon: {}",
            std::io::Error::from(errno)
        ))
    })?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(invalid_arg("favicon path must target a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take((akort_proto::MAX_FAVICON_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| invalid_arg(format!("cannot read favicon: {err}")))?;
    if bytes.len() > akort_proto::MAX_FAVICON_BYTES {
        return Err(invalid_arg(format!(
            "favicon exceeds {} bytes",
            akort_proto::MAX_FAVICON_BYTES
        )));
    }
    Ok(Some((bytes, media_type)))
}

#[cfg(windows)]
mod win_favicon {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Component, Path, PathBuf, Prefix};

    use windows_sys::Win32::Foundation::{
        ERROR_DIRECTORY, ERROR_PATH_NOT_FOUND, GENERIC_READ, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_NAME_OPENED, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
        GetFileInformationByHandle, GetFinalPathNameByHandleW, OPEN_EXISTING, VOLUME_NAME_DOS,
    };

    use super::{R, favicon_media_type, invalid_arg};

    fn is_not_found(err: &io::Error) -> bool {
        let codes = [ERROR_PATH_NOT_FOUND as i32, ERROR_DIRECTORY as i32];
        err.kind() == io::ErrorKind::NotFound
            || err.raw_os_error().is_some_and(|code| codes.contains(&code))
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    #[allow(unsafe_code)]
    fn create_pinned(path: &Path, access: u32) -> io::Result<File> {
        let wide = wide_path(path);
        // SAFETY: `wide` is NUL-terminated; `CreateFileW` opens `path` without following reparse points or allowing delete sharing.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a fresh valid Win32 handle owned exclusively by this `File`.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    #[allow(unsafe_code)]
    fn handle_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        // SAFETY: `BY_HANDLE_FILE_INFORMATION` is POD and valid when zeroed.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `file` is live and `info` is a valid out-pointer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    #[allow(unsafe_code)]
    fn final_path_by_handle(file: &File) -> io::Result<PathBuf> {
        let mut buf = vec![0u16; 512];
        loop {
            let capacity = u32::try_from(buf.len()).map_err(io::Error::other)?;
            // SAFETY: `file` is live and `buf` is writable for `capacity` UTF-16 code units.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buf.as_mut_ptr(),
                    capacity,
                    FILE_NAME_OPENED | VOLUME_NAME_DOS,
                )
            } as usize;
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            if len < buf.len() {
                buf.truncate(len);
                return Ok(PathBuf::from(OsString::from_wide(&buf)));
            }
            buf.resize(len, 0);
        }
    }

    fn handle_identity(file: &File) -> R<(u64, u64)> {
        let info = handle_info(file)
            .map_err(|err| invalid_arg(format!("cannot query handle identity: {err}")))?;
        let serial = u64::from(info.dwVolumeSerialNumber);
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if serial == 0 || index == 0 || index == u64::MAX {
            return Err(invalid_arg("filesystem identity unavailable"));
        }
        Ok((serial, index))
    }

    fn path_identity(path: &Path) -> R<(u64, u64)> {
        let file = create_pinned(path, 0)
            .map_err(|err| invalid_arg(format!("cannot verify path identity: {err}")))?;
        handle_identity(&file)
    }

    fn is_volume_root_canonical(canonical: &Path) -> bool {
        let Some(text) = canonical.to_str() else {
            return false;
        };
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            let rest = rest.strip_suffix('\\').unwrap_or(rest);
            let mut parts = rest.split('\\');
            let server = parts.next().unwrap_or_default();
            let share = parts.next().unwrap_or_default();
            !server.is_empty() && !share.is_empty() && parts.next().is_none()
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            bytes.len() == 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
        } else {
            false
        }
    }

    fn to_verbatim(absolute: &Path) -> R<(OsString, Vec<OsString>)> {
        let has_sep = |name: &OsStr| {
            name.encode_wide()
                .any(|u| u == u16::from(b'/') || u == u16::from(b'\\'))
        };
        let mut components = absolute.components().peekable();
        let (mut root, share_root) = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => (
                    OsString::from(format!(r"\\?\{}:", char::from(drive))),
                    false,
                ),
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    if server.is_empty() || share.is_empty() || has_sep(server) || has_sep(share) {
                        return Err(invalid_arg("unsupported UNC project root"));
                    }
                    let mut unc = OsString::from(r"\\?\UNC\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    (unc, true)
                }
                Prefix::DeviceNS(_) | Prefix::Verbatim(_) => {
                    return Err(invalid_arg("unsupported Windows project root prefix"));
                }
            },
            _ => return Err(invalid_arg("project root must be absolute")),
        };
        if components.next_if_eq(&Component::RootDir).is_none() && !share_root {
            return Err(invalid_arg("project root must be rooted"));
        }
        root.push(r"\");
        let mut names = Vec::new();
        for component in components {
            match component {
                Component::Normal(name) if has_sep(name) => {
                    return Err(invalid_arg("invalid path segment in project root"));
                }
                Component::Normal(name) => names.push(name.to_owned()),
                _ => return Err(invalid_arg("project root must be normalized")),
            }
        }
        Ok((root, names))
    }

    fn verbatim_child(parent: &Path, name: &OsStr) -> PathBuf {
        let mut child = parent.as_os_str().to_owned();
        if parent.as_os_str().encode_wide().last() != Some(u16::from(b'\\')) {
            child.push(r"\");
        }
        child.push(name);
        child.into()
    }

    fn validate_single_segment(segment: &str) -> R<()> {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains(['\0', '/', '\\', ':'])
        {
            return Err(invalid_arg("invalid favicon path segment"));
        }
        let mut components = Path::new(segment).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None) if name == segment => Ok(()),
            _ => Err(invalid_arg("invalid favicon path segment")),
        }
    }

    fn open_pinned_dir(path: &Path) -> R<Option<File>> {
        let dir = match create_pinned(path, FILE_TRAVERSE | FILE_READ_ATTRIBUTES) {
            Ok(dir) => dir,
            Err(err) if is_not_found(&err) => return Ok(None),
            Err(err) => return Err(invalid_arg(format!("cannot open directory: {err}"))),
        };
        let info = handle_info(&dir)
            .map_err(|err| invalid_arg(format!("cannot stat directory: {err}")))?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid_arg("path traverses a symlink or reparse point"));
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(invalid_arg("path traverses a non-directory"));
        }
        Ok(Some(dir))
    }

    fn open_root_chain(root: &Path) -> R<Option<(PathBuf, Vec<File>)>> {
        if !root.is_absolute()
            || root
                .components()
                .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        {
            return Err(invalid_arg("project root must be absolute and normalized"));
        }
        let absolute = std::path::absolute(root)
            .map_err(|err| invalid_arg(format!("invalid project root: {err}")))?;
        let (volume, names) = to_verbatim(&absolute)?;
        let Some(volume_dir) = open_pinned_dir(&PathBuf::from(volume))? else {
            return Ok(None);
        };
        let canon_volume = final_path_by_handle(&volume_dir)
            .map_err(|err| invalid_arg(format!("cannot resolve volume root: {err}")))?;
        if !is_volume_root_canonical(&canon_volume) {
            return Err(invalid_arg("project volume root is redirected"));
        }
        let mut current = canon_volume;
        let mut held = vec![volume_dir];
        for name in &names {
            current = verbatim_child(&current, name);
            let Some(dir) = open_pinned_dir(&current)? else {
                return Ok(None);
            };
            held.push(dir);
        }
        Ok(Some((current, held)))
    }

    fn verify_contained(held_dirs: &[File], root_index: usize, target: &File) -> R<()> {
        for dir in held_dirs {
            let info = handle_info(dir)
                .map_err(|err| invalid_arg(format!("cannot stat pinned directory: {err}")))?;
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(invalid_arg("pinned directory became a reparse point"));
            }
        }
        let root = held_dirs
            .get(root_index)
            .ok_or_else(|| invalid_arg("missing pinned project root"))?;
        let canon_root = final_path_by_handle(root)
            .map_err(|err| invalid_arg(format!("cannot resolve pinned root: {err}")))?;
        let canon_target = final_path_by_handle(target)
            .map_err(|err| invalid_arg(format!("cannot resolve favicon handle: {err}")))?;
        if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
            return Err(invalid_arg("favicon path escapes project root"));
        }
        if path_identity(&canon_target)? != handle_identity(target)?
            || path_identity(&canon_root)? != handle_identity(root)?
        {
            return Err(invalid_arg("favicon handle identity mismatch"));
        }
        Ok(())
    }

    pub(super) fn read_jailed_favicon(
        root: &Path,
        rel: &str,
    ) -> R<Option<(Vec<u8>, &'static str)>> {
        akort_proto::validate_favicon_path(rel)?;
        let media_type =
            favicon_media_type(rel).ok_or_else(|| invalid_arg("unsupported favicon extension"))?;
        let Some((mut current, held_root)) = open_root_chain(root)? else {
            return Ok(None);
        };
        let root_index = held_root.len().saturating_sub(1);
        let segments: Vec<&str> = rel.split('/').collect();
        let Some((leaf, parents)) = segments.split_last() else {
            return Err(invalid_arg("empty favicon path"));
        };
        let mut held_parents = Vec::new();
        for parent in parents {
            validate_single_segment(parent)?;
            let child = verbatim_child(&current, parent.as_ref());
            let Some(dir) = open_pinned_dir(&child)? else {
                return Ok(None);
            };
            held_parents.push(dir);
            current = child;
        }
        validate_single_segment(leaf)?;
        let leaf_path = verbatim_child(&current, leaf.as_ref());
        let file = match create_pinned(&leaf_path, GENERIC_READ) {
            Ok(file) => file,
            Err(err) if is_not_found(&err) => return Ok(None),
            Err(err) => return Err(invalid_arg(format!("cannot open favicon: {err}"))),
        };
        let info =
            handle_info(&file).map_err(|err| invalid_arg(format!("cannot stat favicon: {err}")))?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0
            || !file
                .metadata()
                .map_err(|err| invalid_arg(format!("cannot stat favicon: {err}")))?
                .is_file()
        {
            return Err(invalid_arg(
                "favicon path must target a regular non-symlink file",
            ));
        }
        verify_contained(&held_root, root_index, &file)?;
        let _keep_parents_open = held_parents;
        let mut bytes = Vec::new();
        (&file)
            .take((akort_proto::MAX_FAVICON_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|err| invalid_arg(format!("cannot read favicon: {err}")))?;
        if bytes.len() > akort_proto::MAX_FAVICON_BYTES {
            return Err(invalid_arg(format!(
                "favicon exceeds {} bytes",
                akort_proto::MAX_FAVICON_BYTES
            )));
        }
        Ok(Some((bytes, media_type)))
    }
}

#[cfg(windows)]
fn read_jailed_favicon(root: &Path, rel: &str) -> R<Option<(Vec<u8>, &'static str)>> {
    win_favicon::read_jailed_favicon(root, rel)
}

#[cfg(not(any(unix, windows)))]
fn read_jailed_favicon(_root: &Path, _rel: &str) -> R<Option<(Vec<u8>, &'static str)>> {
    Err(invalid_arg(
        "jailed favicon resolution is unsupported on this platform",
    ))
}

pub(crate) fn validate_mission_target_folders(
    w: &World,
    project_id: &str,
    raw_folders: &[String],
) -> Result<Vec<String>, Rejection> {
    akort_proto::validate_target_folders(raw_folders)
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    if raw_folders.is_empty() {
        return Ok(Vec::new());
    }
    let normalized: Vec<String> = raw_folders
        .iter()
        .map(|folder| akort_proto::normalize_folder_path(folder))
        .collect();
    let project = w
        .projects
        .get(project_id)
        .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
    let mut allowed = HashSet::new();
    if let Some(settings) = project.settings.as_ref() {
        for folder in &settings.tracked_folders {
            allowed.insert(akort_proto::normalize_folder_path(&folder.path));
        }
    }
    if let Some(root) = w.plan_w4.project_roots.get(project_id) {
        allowed.insert(akort_proto::normalize_folder_path(root));
    }
    if normalized.iter().any(|folder| !allowed.contains(folder)) {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    Ok(normalized)
}

impl Shared {
    pub(crate) fn get_project(&self, req: v1::GetProjectRequest) -> R<v1::GetProjectResponse> {
        let target = req.target.unwrap_or_default();
        let w = self.world.lock();
        let (_, project) = resolve_target_project(&w, &target)?;
        Ok(v1::GetProjectResponse {
            project: Some(project.clone()),
            at: Some(w.cursor(w.head)),
        })
    }

    pub(crate) fn list_project_records(
        &self,
        req: v1::ListProjectRecordsRequest,
    ) -> R<v1::ListProjectRecordsResponse> {
        let filter = match req.archive_filter {
            None => v1::ProjectArchiveFilter::All,
            Some(raw) => v1::ProjectArchiveFilter::try_from(raw)
                .map_err(|_| invalid_arg("archive_filter is unknown"))?,
        };
        let project_id = req
            .window
            .as_ref()
            .and_then(|win| win.target.as_ref())
            .and_then(|t| t.project_id.as_deref())
            .unwrap_or_default();
        let w = self.world.lock();
        let rows: Vec<Row<v1::Project>> = w
            .projects
            .values()
            .filter(|project| project_id.is_empty() || ref_id(&project.r#ref) == project_id)
            .filter(|project| {
                let archived = project.settings.as_ref().is_some_and(|s| s.archived);
                match filter {
                    v1::ProjectArchiveFilter::All => true,
                    v1::ProjectArchiveFilter::ActiveOnly => !archived,
                    v1::ProjectArchiveFilter::ArchivedOnly => archived,
                }
            })
            .map(|project| {
                let id = ref_id(&project.r#ref);
                Row::new(id, id, project.clone())
            })
            .collect();
        let filter_label = match filter {
            v1::ProjectArchiveFilter::All => "all",
            v1::ProjectArchiveFilter::ActiveOnly => "active",
            v1::ProjectArchiveFilter::ArchivedOnly => "archived",
        };
        let scope = if project_id.is_empty() {
            format!("project_records:{filter_label}")
        } else {
            format!("project_records:{filter_label}:{project_id}")
        };
        let paged = w.page(&scope, req.window.as_ref(), rows)?;
        Ok(v1::ListProjectRecordsResponse {
            rows: paged.rows,
            page: Some(paged.page),
            at: Some(paged.at),
        })
    }

    pub(crate) fn upsert_project(&self, req: v1::UpsertProjectRequest) -> R<v1::Receipt> {
        if req.workspace_ref.is_some() || req.settings.is_some() {
            self.require_owner("UpsertProjectRequest")?;
        }
        let admitted_folders = req
            .settings
            .as_ref()
            .map(|s| admit_tracked_folders(&s.tracked_folders));
        self.command("upsert_project", &req, req.meta.as_ref(), |w, ctx| {
            let admitted_folders = admitted_folders.transpose()?;
            let name = bounded_project_text(&req.name)?;
            let requested_id = match ctx.target.project_id.as_deref() {
                Some(raw) if !raw.is_empty() => Some(bounded_project_id(raw)?),
                _ => None,
            };
            let (project_id, next_rev, created_at, workspace_ref, existing_settings) =
                if let Some(ref pid) = requested_id
                    && let Some(existing) = w.projects.get(pid)
                {
                    let current_rev = ref_rev(&existing.r#ref);
                    check_revision(ctx.expected_revision, current_rev)?;
                    if let Some(ws) = req.workspace_ref.as_ref() {
                        validate_workspace_ref(ws, existing.workspace_ref.as_ref())?;
                    }
                    (
                        pid.clone(),
                        current_rev + 1,
                        existing.created_at,
                        req.workspace_ref
                            .clone()
                            .or_else(|| existing.workspace_ref.clone()),
                        existing.settings.clone(),
                    )
                } else {
                    check_revision(ctx.expected_revision, 0)?;
                    if let Some(ws) = req.workspace_ref.as_ref() {
                        validate_workspace_ref(ws, None)?;
                    }
                    let pid = requested_id.unwrap_or_else(|| w.next_project_id());
                    if w.projects.contains_key(&pid) {
                        return Err(issue(v1::IssueCode::InvalidArgument));
                    }
                    (pid, 1, ts(w.now), req.workspace_ref.clone(), None)
                };
            let mut settings = req
                .settings
                .clone()
                .or(existing_settings)
                .unwrap_or_default();
            if let Some(folders) = admitted_folders {
                settings.tracked_folders = folders;
            }
            akort_proto::validate_project_settings(&settings)
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            let project_ref = w.r(PROJECTS_KIND, &project_id, next_rev);
            let project = v1::Project {
                r#ref: Some(project_ref.clone()),
                name: name.clone(),
                workspace_ref,
                created_at,
                settings: Some(settings),
            };
            w.projects.insert(project_id.clone(), project.clone());
            w.labels.insert(project_id, name);
            w.emit(Change::Project(project));
            Ok(Committed::completed(project_ref))
        })
    }

    pub(crate) fn update_project(&self, req: v1::UpdateProjectRequest) -> R<v1::Receipt> {
        if req.set_tracked_folders
            || !req.tracked_folders.is_empty()
            || req.memory_max_mib.is_some()
            || req.memory_high_mib.is_some()
        {
            self.require_owner("UpdateProjectRequest")?;
        }
        let admitted_folders = req
            .set_tracked_folders
            .then(|| admit_tracked_folders(&req.tracked_folders));
        self.command("update_project", &req, req.meta.as_ref(), |w, ctx| {
            let admitted_folders = admitted_folders.transpose()?;
            let project_id = ctx
                .target
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?
                .to_owned();
            let existing = w
                .projects
                .get(&project_id)
                .cloned()
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            let current_rev = ref_rev(&existing.r#ref);
            check_revision(ctx.expected_revision, current_rev)?;
            let next_name = req.name.as_deref().map(bounded_project_text).transpose()?;
            if (!req.set_icon && req.icon.is_some())
                || (!req.set_tracked_folders && !req.tracked_folders.is_empty())
            {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            if let Some(icon) = req.icon.as_ref() {
                akort_proto::validate_project_icon(icon)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            }
            if let Some(favicon_path) = req.favicon_path.as_deref() {
                akort_proto::validate_favicon_path(favicon_path)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            }
            let mut project = existing;
            if let Some(name) = next_name {
                project.name = name;
            }
            let mut settings = project.settings.clone().unwrap_or_default();
            if let Some(archived) = req.archived {
                settings.archived = archived;
            }
            if req.set_icon {
                settings.icon = req.icon.clone();
            }
            if let Some(favicon_path) = req.favicon_path.as_deref() {
                settings.favicon_path = favicon_path.to_owned();
            }
            if let Some(folders) = admitted_folders {
                settings.tracked_folders = folders;
            }
            akort_proto::apply_memory_limit_update(
                &mut settings,
                req.memory_max_mib,
                req.memory_high_mib,
            );
            akort_proto::validate_project_settings(&settings)
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            project.settings = Some(settings);
            let project_ref = w.r(PROJECTS_KIND, &project_id, current_rev + 1);
            project.r#ref = Some(project_ref.clone());
            w.projects.insert(project_id.clone(), project.clone());
            w.labels.insert(project_id, project.name.clone());
            w.emit(Change::Project(project));
            Ok(Committed::completed(project_ref))
        })
    }

    /// The simulated host has no folders to open.
    pub(crate) fn open_folder(&self, _req: v1::OpenFolderRequest) -> R<v1::Receipt> {
        self.require_owner("OpenFolderRequest")?;
        Err(invalid_arg("the simulated host cannot open a folder"))
    }

    pub(crate) fn get_project_favicon(
        &self,
        req: v1::GetProjectFaviconRequest,
    ) -> R<v1::GetProjectFaviconResponse> {
        let target = req.target.unwrap_or_default();
        let (explicit_path, bound_root) = {
            let w = self.world.lock();
            let (project_id, project) = resolve_target_project(&w, &target)?;
            let explicit = project
                .settings
                .as_ref()
                .map(|s| s.favicon_path.clone())
                .unwrap_or_default();
            (explicit, resolve_project_root(&w, project_id, project))
        };
        if !explicit_path.is_empty() {
            akort_proto::validate_favicon_path(&explicit_path)?;
        }
        let Some(root) = bound_root else {
            return Ok(favicon_missing());
        };
        if !explicit_path.is_empty() {
            return Ok(match read_jailed_favicon(&root, &explicit_path)? {
                Some((data, media_type)) => favicon_found(data, media_type, explicit_path),
                None => favicon_missing(),
            });
        }
        for candidate in FAVICON_CANDIDATES {
            if let Ok(Some((data, media_type))) = read_jailed_favicon(&root, candidate) {
                return Ok(favicon_found(data, media_type, candidate.to_owned()));
            }
        }
        Ok(favicon_missing())
    }
}
