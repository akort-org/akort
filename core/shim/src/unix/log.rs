use super::*;

pub(super) struct ShimLogger {
    file: Option<File>,
}

impl ShimLogger {
    pub(super) fn open(path: Option<&Path>) -> io::Result<Self> {
        let Some(path) = path else {
            return Ok(Self { file: None });
        };
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("refusing symlink stderr log {}", path.display()),
            ));
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(Self { file: Some(file) })
    }

    pub(super) fn log(&mut self, message: &str) {
        if let Some(file) = self.file.as_mut() {
            let _ = writeln!(file, "akort-shim: {message}");
        } else {
            // `eprintln!` panics once the daemon that held the other end is gone.
            let _ = writeln!(io::stderr(), "akort-shim: {message}");
        }
    }
}
