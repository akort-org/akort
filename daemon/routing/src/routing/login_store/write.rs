//! Writes a login into an account home; whatever fails, only what this call created is removed again.

use std::path::Path;

use super::super::accounts::AccountError;
use super::FoundLogin;

#[cfg(unix)]
pub use unix::{WrittenLogin, write_login};

/// Nothing is ever written on this platform.
#[cfg(not(unix))]
#[derive(Debug)]
pub struct WrittenLogin(std::convert::Infallible);

#[cfg(not(unix))]
impl WrittenLogin {
    pub fn rollback(self) {
        match self.0 {}
    }
}

#[cfg(not(unix))]
pub fn write_login(
    _: &Path,
    home: &Path,
    _: u32,
    _: &FoundLogin,
) -> Result<WrittenLogin, AccountError> {
    Err(AccountError::HomeContainment {
        home: home.to_path_buf(),
        reason: "cannot be verified as private on this platform",
    })
}

#[cfg(unix)]
mod unix {
    use std::fs::{File, Metadata};
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    use rustix::fs::{AtFlags, Mode, OFlags};
    use rustix::io::Errno;

    use super::super::folder::{CheckedDir, FolderRule, single_name};
    use super::super::{bad_import, plain_absolute};
    use super::{AccountError, FoundLogin, Path};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct EntryId {
        dev: u64,
        ino: u64,
    }

    impl From<&Metadata> for EntryId {
        fn from(meta: &Metadata) -> Self {
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
    }

    /// What one [`write_login`] created, removable until the account is stored.
    #[derive(Debug)]
    #[must_use = "a refused add must roll this back"]
    pub struct WrittenLogin {
        home: CheckedDir,
        /// `None`: the files lie in the home itself.
        folder: Option<CheckedDir>,
        created_folder: Option<&'static str>,
        files: Vec<(String, EntryId)>,
    }

    impl WrittenLogin {
        fn target(&self) -> &CheckedDir {
            self.folder.as_ref().unwrap_or(&self.home)
        }

        /// Removes the files, then the folder if this call made it; an entry replaced since then is left and logged.
        pub fn rollback(self) {
            for (name, id) in self.files.iter().rev() {
                remove(self.target(), name, Some(*id), AtFlags::empty());
            }
            if let Some(name) = self.created_folder {
                let id = self
                    .folder
                    .as_ref()
                    .and_then(|folder| folder.metadata().ok())
                    .map(|meta| EntryId::from(&meta));
                remove(&self.home, name, id, AtFlags::REMOVEDIR);
            }
        }

        fn open_folder(&mut self, name: &'static str) -> Result<(), AccountError> {
            let path = Path::new(name);
            single_name(path).map_err(bad_import)?;
            match rustix::fs::mkdirat(self.home.file(), path, Mode::RWXU) {
                Ok(()) => self.created_folder = Some(name),
                Err(Errno::EXIST) => {}
                Err(error) => return Err(bad_import(format!("cannot create {name}: {error}"))),
            }
            let folder = self
                .home
                .open_child(path)
                .map_err(bad_import)?
                .ok_or_else(|| bad_import(format!("{name} vanished while it was opened")))?;
            let folder = self.folder.insert(folder);
            if self.created_folder.is_some() {
                rustix::fs::fchmod(folder.file(), Mode::RWXU)
                    .map_err(|e| bad_import(format!("cannot make {name} private: {e}")))?;
            }
            private_folder(folder)
                .then_some(())
                .ok_or_else(|| bad_import(format!("{name} must be private to its owner (0700)")))
        }

        fn write_file(&mut self, name: &'static str, bytes: &[u8]) -> Result<(), AccountError> {
            let failed = |step: &str, error: &dyn std::fmt::Display| {
                bad_import(format!("cannot {step} {name}: {error}"))
            };
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let private = Mode::RUSR | Mode::WUSR;
            let temp = format!(".{name}.tmp.{}", uuid::Uuid::now_v7());
            let mut file: File =
                rustix::fs::openat(self.target().file(), temp.as_str(), flags, private)
                    .map_err(|e| failed("stage", &e))?
                    .into();
            let id = match file.metadata() {
                Ok(meta) => EntryId::from(&meta),
                Err(error) => {
                    remove(self.target(), &temp, None, AtFlags::empty());
                    return Err(failed("stage", &error));
                }
            };
            self.files.push((temp.clone(), id));
            rustix::fs::fchmod(&file, private).map_err(|e| failed("make private", &e))?;
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|e| failed("write", &e))?;
            let target = self.target().file();
            match rustix::fs::linkat(target, temp.as_str(), target, name, AtFlags::empty()) {
                Ok(()) => {}
                Err(Errno::EXIST) => return Err(already_there()),
                Err(error) => return Err(failed("publish", &error)),
            }
            let unlinked = rustix::fs::unlinkat(target, temp.as_str(), AtFlags::empty());
            self.files.push((name.to_owned(), id));
            unlinked.map_err(|e| failed("finalize", &e))?;
            self.files.retain(|(written, _)| *written != temp);
            Ok(())
        }

        fn write_all(&mut self, login: &FoundLogin) -> Result<(), AccountError> {
            if let Some(name) = login.layout.folder {
                self.open_folder(name)?;
            }
            for (name, _) in login.files.iter() {
                single_name(Path::new(name)).map_err(bad_import)?;
                match rustix::fs::statat(self.target().file(), name, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(Errno::NOENT) => {}
                    Ok(_) => return Err(already_there()),
                    Err(error) => {
                        return Err(bad_import(format!(
                            "cannot inspect isolated home for {name}: {error}"
                        )));
                    }
                }
            }
            for (name, bytes) in login.files.iter() {
                self.write_file(name, bytes)?;
            }
            for folder in self.folder.iter().chain([&self.home]) {
                rustix::fs::fsync(folder.file())
                    .map_err(|e| bad_import(format!("cannot sync isolated home: {e}")))?;
            }
            Ok(())
        }
    }

    fn already_there() -> AccountError {
        AccountError::Invalid {
            field: "home_path",
            reason: "isolated home already contains credentials".into(),
        }
    }

    fn private_folder(folder: &CheckedDir) -> bool {
        folder.metadata().is_ok_and(|meta| meta.mode() & 0o077 == 0)
    }

    /// With no `id` the entry was made a moment ago and could not be examined.
    #[allow(clippy::unnecessary_cast)]
    fn remove(dir: &CheckedDir, name: &str, id: Option<EntryId>, flags: AtFlags) {
        let same = match rustix::fs::statat(dir.file(), name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return,
            Err(error) => Err(error),
            Ok(stat) => {
                let found = EntryId {
                    dev: stat.st_dev as u64,
                    ino: stat.st_ino as u64,
                };
                Ok(id.is_none_or(|id| id == found))
            }
        };
        let path = dir.path().join(name);
        match same {
            Ok(true) => {
                if let Err(error) = rustix::fs::unlinkat(dir.file(), name, flags) {
                    tracing::warn!(code = "login_rollback_incomplete", path = %path.display(), %error,
                        "failed to remove a copied login entry");
                }
            }
            Ok(false) => {
                tracing::warn!(code = "login_rollback_incomplete", path = %path.display(),
                    "a copied login entry was replaced, so it was left in place");
            }
            Err(error) => {
                tracing::warn!(code = "login_rollback_incomplete", path = %path.display(), %error,
                    "a copied login entry could not be examined, so it was left in place");
            }
        }
    }

    fn open_home(state_dir: &Path, home: &Path, uid: u32) -> Result<CheckedDir, AccountError> {
        let escape = |reason| AccountError::HomeContainment {
            home: home.to_path_buf(),
            reason,
        };
        let plain: std::path::PathBuf = plain_absolute(home, "home_path")?.components().collect();
        let dir =
            CheckedDir::open_exact(&plain, uid, FolderRule::OwnedByUser).map_err(|error| {
                tracing::warn!(code = "login_home_refused", %error, "an isolated home was refused");
                escape("isolated home must be a real directory of its owner")
            })?;
        if !private_folder(&dir) {
            return Err(escape("isolated home failed ownership or 0700 mode check"));
        }
        let canon_home =
            std::fs::canonicalize(&plain).map_err(|_| escape("isolated home unresolved"))?;
        let accounts = std::fs::canonicalize(state_dir)
            .map_err(|_| escape("state_dir unresolved"))?
            .join("accounts");
        if !canon_home.starts_with(&accounts) || canon_home == accounts {
            return Err(escape("isolated home outside $STATE_DIR/accounts"));
        }
        let id = |meta: std::io::Result<Metadata>| meta.ok().map(|meta| EntryId::from(&meta));
        let opened = id(dir.metadata());
        if opened.is_none() || opened != id(std::fs::symlink_metadata(&canon_home)) {
            return Err(escape("isolated home changed during open"));
        }
        Ok(dir)
    }

    /// Copies `login` into the account home `home`, never over a file that is there; an error leaves nothing behind.
    pub fn write_login(
        state_dir: &Path,
        home: &Path,
        uid: u32,
        login: &FoundLogin,
    ) -> Result<WrittenLogin, AccountError> {
        let mut written = WrittenLogin {
            home: open_home(state_dir, home, uid)?,
            folder: None,
            created_folder: None,
            files: Vec::new(),
        };
        match written.write_all(login) {
            Ok(()) => Ok(written),
            Err(error) => {
                written.rollback();
                Err(error)
            }
        }
    }
}
