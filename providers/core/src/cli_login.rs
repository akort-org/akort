//! Finds the CLI a provider signs in with; shared by every provider that has one.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use akort_daemon_containment::exec_path::is_executable_file;
use akort_daemon_kernel::login_files::LocalLoginCommand;

use crate::provider::{BrowserLogin, ProviderUnavailable};

/// The browser login of a provider whose own CLI signs in; an unusable configured binary is refused, never replaced.
#[derive(Debug, Clone)]
pub struct CliLogin {
    /// The `--adapter-bin` key, also the command name in the advice to the owner.
    pub harness_key: &'static str,
    /// What the owner would install.
    pub product: &'static str,
    pub args: &'static [&'static str],
    /// A bare name is looked up on `search_path`.
    pub binary: PathBuf,
    pub search_path: Option<OsString>,
}

impl CliLogin {
    fn resolve(&self) -> Result<PathBuf, ProviderUnavailable> {
        let Self {
            harness_key: key,
            product,
            ..
        } = self;
        let unavailable = |problem: String| {
            ProviderUnavailable(format!(
                "{problem}. Install {product}, or start akortd with --adapter-bin {key}=/path/to/{key}."
            ))
        };
        let shown = self.binary.display();
        if self.binary.components().count() != 1 || self.binary.is_absolute() {
            let binary = std::path::absolute(&self.binary)
                .map_err(|error| unavailable(format!("{shown} is not a usable path: {error}")))?;
            is_executable_file(&binary).map_err(unavailable)?;
            return Ok(binary);
        }
        let Some(search_path) = &self.search_path else {
            return Err(unavailable(format!(
                "akortd has no PATH to look for \"{shown}\" on"
            )));
        };
        let name = match self.binary.extension() {
            None => self.binary.with_extension(std::env::consts::EXE_EXTENSION),
            Some(_) => self.binary.clone(),
        };
        // The sign-in runs in another folder, where a relative entry would mean something else.
        std::env::split_paths(search_path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(&name))
            .find(|candidate| is_executable_file(candidate).is_ok())
            .ok_or_else(|| {
                unavailable(format!(
                    "No executable \"{shown}\" is on the PATH of akortd"
                ))
            })
    }
}

impl BrowserLogin for CliLogin {
    fn command(&self, _home: &Path) -> Result<LocalLoginCommand, ProviderUnavailable> {
        Ok(LocalLoginCommand {
            binary: self.resolve()?,
            args: self.args.iter().map(|&arg| arg.to_owned()).collect(),
        })
    }

    fn available(&self) -> Result<(), ProviderUnavailable> {
        self.resolve().map(drop)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let name = format!("akort-cli-login-{}", uuid::Uuid::now_v7());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn put(path: &Path, mode: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn login(binary: impl Into<PathBuf>, search_path: Option<OsString>) -> CliLogin {
        CliLogin {
            harness_key: "tool",
            product: "The Tool",
            args: &["auth", "login"],
            binary: binary.into(),
            search_path,
        }
    }

    #[test]
    fn the_sign_in_runs_the_first_executable_on_the_path() {
        let dir = TempDir::new();
        let [plain, first, second] = ["plain", "first", "second"].map(|name| dir.0.join(name));
        put(&plain.join("tool"), 0o600);
        put(&first.join("tool"), 0o700);
        put(&second.join("tool"), 0o700);
        let paths = std::env::join_paths([&plain, &first, &second]).unwrap();
        let login = login("tool", Some(paths));
        assert!(login.available().is_ok());
        let command = login.command(&dir.0).unwrap();
        assert_eq!(command.binary, first.join("tool"));
        assert_eq!(command.args, ["auth", "login"]);
    }

    #[test]
    fn an_explicit_binary_wins_and_a_broken_one_is_never_replaced() {
        let dir = TempDir::new();
        let own = dir.0.join("own/tool");
        put(&dir.0.join("bin/tool"), 0o700);
        put(&own, 0o700);
        let login = login(&own, Some(dir.0.join("bin").into()));
        assert_eq!(login.command(&dir.0).unwrap().binary, own);
        put(&own, 0o600);
        let refused = login.available().unwrap_err().to_string();
        assert!(refused.contains("is not executable"), "{refused}");
        assert_eq!(login.command(&dir.0).unwrap_err().to_string(), refused);
    }

    #[test]
    fn a_missing_binary_is_reported_with_what_to_do() {
        let dir = TempDir::new();
        for search_path in [None, Some(dir.0.clone().into()), Some("relative".into())] {
            let refused = login("tool", search_path).available().unwrap_err();
            let refused = refused.to_string();
            assert!(refused.contains("Install The Tool"), "{refused}");
            assert!(refused.contains("--adapter-bin tool="), "{refused}");
        }
    }
}
