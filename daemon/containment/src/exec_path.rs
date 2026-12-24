use std::path::{Path, PathBuf};

pub fn is_executable_file(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => format!("{} does not exist", path.display()),
        _ => format!("{} is not accessible: {err}", path.display()),
    })?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    #[cfg(unix)]
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 {
        return Err(format!("{} is not executable", path.display()));
    }
    Ok(())
}

pub fn canonical_executable_file(path: &Path) -> Result<PathBuf, String> {
    is_executable_file(path)?;
    std::fs::canonicalize(path)
        .map_err(|err| format!("{} could not be canonicalized: {err}", path.display()))
}
