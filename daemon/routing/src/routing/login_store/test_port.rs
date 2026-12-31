//! Made-up providers whose login files are plain words, so tests need no real login shape.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use akort_accounts::upstream_identity::{IdentityStrength, UpstreamIdentity};
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFile, LoginFiles, LoginLayout,
    LoginStyle, SideFile, SidePlace, UncopyableTrace,
};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, CatalogEntry, HomeContract, ProviderBadge, ProviderCapabilities,
    ProviderCatalog, ProviderMeta,
};
use akort_daemon_kernel::test_support::TempDir;
use akort_proto::v1::CapabilitySupport;
use parking_lot::Mutex;

use crate::routing::provider_port::AccountProviders;

pub const MAX: usize = 1024;

pub fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// A well-formed stored key; the vocabulary of kinds is fixed in the proto crate.
pub fn key(n: usize) -> String {
    format!("codex-key:{n:032x}")
}

pub struct TestPort {
    catalog: Arc<ProviderCatalog>,
    pub layout: LoginLayout,
    pub candidates: &'static [CandidateFolder],
    pub side: &'static [SideFile],
    derived: Mutex<Option<Derived>>,
}

/// The body of file `first`, empty when signed out, and the mark.
type Derived = Result<(String, [u8; 32]), &'static str>;

impl TestPort {
    /// What the provider makes of its folder from now on, instead of its plain files.
    pub fn derive(&self, login: Result<(&str, u8), &'static str>) {
        let login = login.map(|(body, mark)| (body.to_owned(), [mark; 32]));
        *self.derived.lock() = Some(login);
    }

    /// `two` has every login hook, keeps two files in folder `kept` and takes its home as a variable; `held` has only `traces` and takes it as an argument.
    pub fn new(
        candidates: Vec<CandidateFolder>,
        side: Vec<SideFile>,
        traces: Vec<UncopyableTrace>,
    ) -> Self {
        let traces: &'static [UncopyableTrace] = traces.leak();
        let entry = |key: &'static str, import: bool, home: HomeContract| CatalogEntry {
            meta: ProviderMeta {
                harness_key: key,
                account_key: key,
                label: key,
                account_label: key,
                subscription: None,
                terminal_command: None,
                badge: ProviderBadge {
                    letters: "Te",
                    fill: 0,
                    edge: 0,
                    text: 0,
                },
                family: AdapterFamily::NativeCli,
                turn_support: [CapabilitySupport::Unknown; 9],
                turn_notes: &[],
                seals_agent_bearer: true,
                uncopyable_traces: traces,
            },
            capabilities: ProviderCapabilities::from_hooks(import, true, import, false, true),
            home,
            endpoint: None,
            held: None,
            preferred_models: &[],
        };
        Self {
            catalog: Arc::new(
                ProviderCatalog::new(vec![
                    entry("two", true, HomeContract::Env("TWO_HOME")),
                    entry("held", false, HomeContract::Argument("--held-home")),
                ])
                .unwrap(),
            ),
            layout: LoginLayout {
                folder: &["kept"],
                files: &[
                    LoginFile {
                        name: "first",
                        max_bytes: MAX,
                    },
                    LoginFile {
                        name: "second",
                        max_bytes: MAX,
                    },
                ],
            },
            candidates: candidates.leak(),
            side: side.leak(),
            derived: Mutex::new(None),
        }
    }

    pub fn plain() -> Self {
        Self::new(Vec::new(), Vec::new(), Vec::new())
    }

    pub fn beside() -> SideFile {
        SideFile {
            place: SidePlace::BesideFolderNamed(".two"),
            name: ".two.side",
            max_bytes: 2 * MAX,
        }
    }
}

fn words(bytes: &[u8]) -> impl Iterator<Item = &str> {
    std::str::from_utf8(bytes).unwrap().split_whitespace()
}

impl AccountProviders for TestPort {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }

    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        (provider == "two").then(|| &*Box::leak(Box::new(self.layout.clone())))
    }

    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder] {
        assert_eq!(provider, "two", "no candidates without an import hook");
        self.candidates
    }

    fn check_login(&self, _: &str, files: &LoginFiles) -> Result<(), &'static str> {
        match files
            .iter()
            .any(|(_, bytes)| words(bytes).any(|w| w == "bad"))
        {
            true => Err("the login file has no usable token"),
            false => Ok(()),
        }
    }

    fn derived_login(
        &self,
        _: &str,
        _: std::os::fd::BorrowedFd<'_>,
    ) -> Result<Option<(LoginFiles, [u8; 32])>, &'static str> {
        let Some(login) = self.derived.lock().clone() else {
            return Ok(None);
        };
        let (body, mark) = login?;
        let file = (!body.is_empty()).then(|| ("first", body.into_bytes().into()));
        Ok(Some((LoginFiles::new(file.into_iter().collect()), mark)))
    }

    fn side_files(&self, _: &str) -> &'static [SideFile] {
        self.side
    }

    fn identify(
        &self,
        _: &str,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let all: Vec<&str> = side
            .into_iter()
            .chain(files.iter().map(|(_, bytes)| bytes))
            .flat_map(words)
            .collect();
        if all.contains(&"conflict") {
            return Err(LoginConflict("the files name two accounts"));
        }
        let keys = all.iter().filter_map(|word| word.strip_prefix("key="));
        Ok(keys
            .map(|key| UpstreamIdentity {
                key: key.to_owned(),
                strength: IdentityStrength::Account,
            })
            .collect())
    }

    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        (provider == "two").then_some(LoginStyle::OpensBrowser)
    }

    fn login_command(
        &self,
        provider: &str,
        home: &Path,
    ) -> Option<Result<LocalLoginCommand, String>> {
        (provider == "two").then(|| {
            Ok(LocalLoginCommand {
                binary: "two-cli".into(),
                args: vec!["login".into(), home.to_str().unwrap().into()],
            })
        })
    }

    fn login_blocker(&self, _: &str) -> Option<String> {
        None
    }

    fn keyless(&self, _: &str) -> Option<crate::routing::provider_port::KeylessEntry> {
        None
    }
}

/// A user's home and a state dir with one empty account home, all below one temp folder.
pub struct Fixture {
    _dir: TempDir,
    pub user: PathBuf,
    pub state: PathBuf,
    pub home: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let dir = TempDir::new("login");
        let root = std::fs::canonicalize(&dir.0).unwrap();
        let (user, state) = (root.join("user"), root.join("state"));
        let home = state.join("accounts/two/one");
        for folder in [&user, &home] {
            std::fs::create_dir_all(folder).unwrap();
        }
        chmod(&home, 0o700);
        Self {
            _dir: dir,
            user,
            state,
            home,
        }
    }

    pub fn put(&self, file: &str, body: impl AsRef<[u8]>) -> PathBuf {
        let path = self.user.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    }
}

pub fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

pub fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// Every entry below `root` with its mode, mtime and content.
pub fn snapshot(root: &Path) -> Vec<(PathBuf, u32, SystemTime, Vec<u8>)> {
    let mut entries = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let mut body = Vec::new();
        if meta.is_dir() {
            pending.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if meta.is_file() {
            body = std::fs::read(&path).unwrap();
        }
        entries.push((path, meta.mode(), meta.modified().unwrap(), body));
    }
    entries.sort();
    entries
}
