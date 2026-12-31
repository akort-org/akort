use super::*;

pub(super) struct SocketGuard {
    path: PathBuf,
    armed: bool,
}

impl SocketGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub(super) fn unlink_now(&mut self) {
        if self.armed {
            self.armed = false;
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.unlink_now();
    }
}

pub(super) fn bind_socket(socket: &Path) -> io::Result<(UnixListener, SocketGuard)> {
    if let Some(parent) = socket.parent()
        && !parent.as_os_str().is_empty()
    {
        match std::fs::symlink_metadata(parent) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            Err(err) => return Err(err),
        }
        let parent_meta = std::fs::symlink_metadata(parent)?;
        if parent_meta.file_type().is_symlink() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("socket parent {} is a symlink", parent.display()),
            ));
        }
        if !parent_meta.file_type().is_dir() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("socket parent {} is not a directory", parent.display()),
            ));
        }
        let euid = rustix::process::geteuid().as_raw();
        if parent_meta.uid() != euid {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "socket parent {} is owned by uid {}, expected {euid}",
                    parent.display(),
                    parent_meta.uid()
                ),
            ));
        }
        if parent_meta.mode() & 0o777 != 0o700 {
            std::fs::set_permissions(parent, Permissions::from_mode(0o700))?;
        }
    }

    match std::fs::symlink_metadata(socket) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("socket path {} is a symlink", socket.display()),
                ));
            }
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", socket.display()),
                ));
            }
            match std::os::unix::net::UnixStream::connect(socket) {
                Ok(_) => {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("{} is already served by a live listener", socket.display()),
                    ));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    std::fs::remove_file(socket)?;
                }
                Err(err) => return Err(err),
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    // Restrict umask around bind so the socket is never group/world-accessible.
    let prev_umask = umask(Mode::from_bits_truncate(0o077));
    let bind_res = UnixListener::bind(socket);
    let _ = umask(prev_umask);
    let listener = bind_res?;
    let guard = SocketGuard::new(socket.to_path_buf());
    std::fs::set_permissions(socket, Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}
