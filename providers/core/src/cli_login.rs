//! Finds the CLI a provider signs in with; shared by every provider that has one.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use akort_daemon_containment::exec_path::is_executable_file;
use akort_daemon_kernel::login_files::{LocalLoginCommand, LoginStyle};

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
        if self.binary.as_os_str().is_empty() {
            return Err(unavailable("The configured command is empty".to_owned()));
        }
        if !is_bare_name(&self.binary) {
            let binary = std::path::absolute(&self.binary)
                .map_err(|error| unavailable(format!("{shown} is not a usable path: {error}")))?;
            check_runnable(&binary).map_err(unavailable)?;
            return Ok(binary);
        }
        let Some(search_path) = &self.search_path else {
            return Err(unavailable(format!(
                "akortd has no PATH to look for \"{shown}\" on"
            )));
        };
        let name = executable_name(&self.binary);
        // The sign-in runs in another folder, where a relative entry would mean something else.
        std::env::split_paths(search_path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(&name))
            .find(|candidate| check_runnable(candidate).is_ok())
            .ok_or_else(|| {
                unavailable(format!(
                    "No executable \"{shown}\" is on the PATH of akortd"
                ))
            })
    }
}

pub(crate) fn is_bare_name(binary: &Path) -> bool {
    let mut parts = binary.components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    )
}

pub(crate) fn executable_name(binary: &Path) -> PathBuf {
    match binary.extension() {
        None => binary.with_extension(std::env::consts::EXE_EXTENSION),
        Some(_) => binary.to_path_buf(),
    }
}

/// Mode bits alone do not tell whether this user may run the file, or whether its mount allows it.
pub(crate) fn check_runnable(path: &Path) -> Result<(), String> {
    is_executable_file(path)?;
    #[cfg(unix)]
    rustix::fs::access(path, rustix::fs::Access::EXEC_OK)
        .map_err(|error| format!("{} cannot be run by akortd: {error}", path.display()))?;
    Ok(())
}

impl BrowserLogin for CliLogin {
    fn style(&self) -> LoginStyle {
        LoginStyle::OpensBrowser
    }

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
        assert_eq!(login.style(), LoginStyle::OpensBrowser);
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
    fn a_file_this_user_may_not_run_is_skipped_or_refused_by_name() {
        if rustix::process::geteuid().is_root() {
            eprintln!("skipped: root may run a file with any execute bit");
            return;
        }
        let dir = TempDir::new();
        let (denied, usable) = (dir.0.join("denied/tool"), dir.0.join("usable/tool"));
        put(&denied, 0o611);
        put(&usable, 0o700);
        assert!(is_executable_file(&denied).is_ok());
        let paths = std::env::join_paths([denied.parent(), usable.parent()].map(Option::unwrap));
        let on_path = login("tool", Some(paths.unwrap()));
        assert_eq!(on_path.command(&dir.0).unwrap().binary, usable);
        let refused = login(&denied, None).available().unwrap_err().to_string();
        let named = format!("{} cannot be run by akortd", denied.display());
        assert!(refused.starts_with(&named), "{refused}");
    }

    #[test]
    fn an_empty_or_dot_binary_is_never_looked_up_on_the_path() {
        let refused = |binary: &str| {
            let refused = login(binary, Some("/nowhere".into())).available();
            refused.unwrap_err().to_string()
        };
        assert!(refused("").starts_with("The configured command is empty"));
        for binary in [".", "..", "./"] {
            let refused = refused(binary);
            assert!(refused.contains("is not a regular file"), "{refused}");
        }
    }

    #[test]
    fn an_executable_behind_a_relative_path_entry_is_refused() {
        let dir = TempDir::new();
        put(&dir.0.join("tool"), 0o700);
        let to_root: PathBuf = std::env::current_dir()
            .unwrap()
            .components()
            .skip(1)
            .map(|_| "..")
            .collect();
        let target = std::fs::canonicalize(&dir.0).unwrap();
        let relative = to_root.join(target.strip_prefix("/").unwrap());
        assert!(relative.is_relative());
        assert!(check_runnable(&relative.join("tool")).is_ok());
        let refused = login("tool", Some(relative.into()))
            .available()
            .unwrap_err();
        assert!(
            refused.to_string().starts_with("No executable"),
            "{refused}"
        );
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
