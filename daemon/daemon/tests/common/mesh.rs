//! Shared mesh scaffolding: a two-daemon fixture, a git repo builder, and fakes for the S0b-1 seam traits.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use akort_daemon::Io;
use akort_daemon::error::DaemonError;
use akort_daemon::mesh::{SecretVault, TokenEndpoint, TokenEndpointError, TokenGrant};
use akort_daemon::{AkortDaemon, DaemonConfig};
use parking_lot::Mutex;
use zeroize::Zeroizing;

use super::{TestDir, clock};

pub use akort_daemon::mesh::clock::FakeBootClock;

pub const ENV_A: &str = "env-mesh-a";
pub const ENV_B: &str = "env-mesh-b";
pub const FAKE_EPOCH_MS: i64 = 1_800_000_000_000;

/// One side of the fixture: a daemon in its own state dir, driven by its own fake boot clock.
pub struct MeshNode {
    pub env_id: String,
    pub dir: TestDir,
    pub boot: Arc<FakeBootClock>,
    pub daemon: Arc<AkortDaemon>,
}

impl MeshNode {
    fn open(dir: TestDir, env_id: &str, boot: Arc<FakeBootClock>) -> Self {
        let daemon = open_node(&dir, env_id, &boot);
        Self {
            env_id: env_id.to_owned(),
            dir,
            boot,
            daemon,
        }
    }

    /// Drops the daemon and reopens the same state dir, as a crash gate does.
    pub fn restart(&mut self) {
        let old = std::mem::replace(
            &mut self.daemon,
            open_node(&self.dir, &self.env_id, &self.boot),
        );
        old.shutdown();
    }
}

fn open_node(dir: &TestDir, env_id: &str, boot: &Arc<FakeBootClock>) -> Arc<AkortDaemon> {
    AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(env_id, env_id)
            .with_clock(clock())
            .with_mesh_clock(boot.clone()),
    )
    .expect("open mesh daemon")
}

/// Runs the pairing between the two nodes; the default is the stub until the T lanes land.
pub type PairHook = Box<dyn Fn(&MeshPair) -> Result<(), DaemonError> + Send + Sync>;

pub struct MeshPair {
    pub a: MeshNode,
    pub b: MeshNode,
    pub paired: bool,
}

impl MeshPair {
    pub fn builder() -> MeshPairBuilder {
        MeshPairBuilder::default()
    }

    pub fn nodes(&self) -> [&MeshNode; 2] {
        [&self.a, &self.b]
    }

    pub fn advance(&self, by: std::time::Duration) {
        self.a.boot.advance(by);
        self.b.boot.advance(by);
    }
}

/// Later lanes extend this: swap the ids, the start time, or the pairing hook.
pub struct MeshPairBuilder {
    env_a: String,
    env_b: String,
    start_ms: i64,
    pair_hook: PairHook,
}

impl Default for MeshPairBuilder {
    fn default() -> Self {
        Self {
            env_a: ENV_A.to_owned(),
            env_b: ENV_B.to_owned(),
            start_ms: FAKE_EPOCH_MS,
            pair_hook: Box::new(|_| {
                Err(DaemonError::Unsupported(
                    "mesh pairing is stubbed until the T lanes land".into(),
                ))
            }),
        }
    }
}

impl MeshPairBuilder {
    pub fn env_ids(mut self, a: &str, b: &str) -> Self {
        self.env_a = a.to_owned();
        self.env_b = b.to_owned();
        self
    }

    pub fn start_ms(mut self, start_ms: i64) -> Self {
        self.start_ms = start_ms;
        self
    }

    pub fn pairing(
        mut self,
        hook: impl Fn(&MeshPair) -> Result<(), DaemonError> + Send + Sync + 'static,
    ) -> Self {
        self.pair_hook = Box::new(hook);
        self
    }

    /// Opens both daemons without pairing them.
    pub fn open_unpaired(self) -> MeshPair {
        self.open_parts().0
    }

    /// Opens both daemons and runs the pairing hook; a stubbed hook leaves `paired == false`.
    pub fn open(self) -> MeshPair {
        let (mut pair, hook) = self.open_parts();
        pair.paired = hook(&pair).is_ok();
        pair
    }

    fn open_parts(self) -> (MeshPair, PairHook) {
        let node = |name: &str, env: &str| {
            MeshNode::open(
                TestDir::new(name),
                env,
                Arc::new(FakeBootClock::new(self.start_ms)),
            )
        };
        let pair = MeshPair {
            a: node("mesh-a", &self.env_a),
            b: node("mesh-b", &self.env_b),
            paired: false,
        };
        (pair, self.pair_hook)
    }
}

/// A temp git repo with deterministic identity and no host config.
pub struct GitRepo {
    dir: TestDir,
}

impl GitRepo {
    pub fn init() -> Self {
        let repo = Self {
            dir: TestDir::new("mesh-git"),
        };
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Akort Test",
                "-c",
                "user.email=test@akort.invalid",
            ])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(self.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("git stdout is utf-8")
            .trim_end()
            .to_owned()
    }

    pub fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, content).expect("write file");
        path
    }

    /// Writes `rel`, stages it, commits, and returns the new commit sha.
    pub fn commit_file(&self, rel: &str, content: &str, message: &str) -> String {
        self.write(rel, content);
        self.git(&["add", "--", rel]);
        self.git(&["commit", "--quiet", "-m", message]);
        self.head()
    }

    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn rev_parse(&self, rev: &str) -> String {
        self.git(&["rev-parse", rev])
    }

    pub fn branch(&self, name: &str) {
        self.git(&["branch", name]);
    }

    pub fn checkout_new(&self, name: &str) {
        self.git(&["checkout", "--quiet", "-b", name]);
    }

    pub fn checkout(&self, name: &str) {
        self.git(&["checkout", "--quiet", name]);
    }

    /// Leaves a staged change, a further unstaged edit to the same file, and an untracked file.
    pub fn wip_index(&self, rel: &str) {
        self.write(rel, "staged\n");
        self.git(&["add", "--", rel]);
        self.write(rel, "staged\nunstaged\n");
        self.write("untracked.txt", "untracked\n");
    }

    pub fn status(&self) -> String {
        self.git(&["status", "--porcelain=v2", "--untracked-files=all"])
    }

    /// Three commits on `main`, a side branch off the first, and a WIP index: the common negotiation shape.
    pub fn standard() -> Self {
        let repo = Self::init();
        repo.commit_file("README.md", "one\n", "first");
        repo.branch("side");
        repo.commit_file("src/lib.rs", "pub fn a() {}\n", "second");
        repo.commit_file("src/lib.rs", "pub fn a() {}\npub fn b() {}\n", "third");
        repo.wip_index("src/wip.rs");
        repo
    }
}

/// In-memory vault with confirmed delete: `get` after `delete` is `None`.
#[derive(Default)]
pub struct MemoryVault {
    secrets: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryVault {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn contains(&self, key: &str) -> bool {
        self.secrets.lock().contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.secrets.lock().len()
    }
}

impl SecretVault for MemoryVault {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.secrets.lock().insert(key.to_owned(), secret.to_vec());
            Ok(())
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async move { Ok(self.secrets.lock().get(key).cloned().map(Zeroizing::new)) })
    }

    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            self.secrets.lock().remove(key);
            Ok(())
        })
    }
}

/// Scripted token endpoint: each `refresh` pops the next queued outcome and records the call.
#[derive(Default)]
pub struct FakeTokenEndpoint {
    script: Mutex<VecDeque<Result<TokenGrant, TokenEndpointError>>>,
    calls: Mutex<Vec<(String, Vec<u8>)>>,
}

impl FakeTokenEndpoint {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn grant(&self, access: &str, refresh: Option<&str>, expires_at_ms: i64) {
        self.script.lock().push_back(Ok(TokenGrant {
            access_token: Zeroizing::new(access.as_bytes().to_vec()),
            refresh_token: refresh.map(|token| Zeroizing::new(token.as_bytes().to_vec())),
            expires_at_ms,
        }));
    }

    pub fn reject(&self) {
        self.script
            .lock()
            .push_back(Err(TokenEndpointError::InvalidGrant));
    }

    pub fn unavailable(&self, why: &str) {
        self.script
            .lock()
            .push_back(Err(TokenEndpointError::Unavailable(why.to_owned())));
    }

    pub fn calls(&self) -> Vec<(String, Vec<u8>)> {
        self.calls.lock().clone()
    }
}

impl TokenEndpoint for FakeTokenEndpoint {
    fn refresh<'a>(
        &'a self,
        account_key: &'a str,
        refresh_token: &'a [u8],
    ) -> Io<'a, Result<TokenGrant, TokenEndpointError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .push((account_key.to_owned(), refresh_token.to_vec()));
            self.script.lock().pop_front().unwrap_or_else(|| {
                Err(TokenEndpointError::Unavailable(
                    "no scripted response".into(),
                ))
            })
        })
    }
}
