// SPDX-License-Identifier: AGPL-3.0-only
//! What a real akortd does and logs about local endpoints and `--route-endpoint` when it starts.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_daemon_kernel::state::{AccountEndpoint, SecretRef};
use akort_daemon_routing::routing::accounts::{
    MOVE_AGENT_ID, MOVE_REASON, SecretScheme, SourceBinding, account_secret_ref, register_source,
    sync_routable_account_in_tx,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_proto::v1;

use crate::common;

const LIMIT: Duration = Duration::from_secs(60);
const RECONCILED: &str = "route endpoints match";
const ACCOUNT: &str = "gpu-flagged";
const FLAG_URL: &str = "https://private-gpu.example/v1";
const FLAG_SECRET: &str = "PRIVATE_GPU_KEY";

struct ShortDir(PathBuf);

impl ShortDir {
    fn new() -> Self {
        // A Unix socket path must stay under 108 bytes, which a long TMPDIR leaves no room for.
        let temp = std::env::temp_dir();
        let short = temp.as_os_str().len() <= 40;
        let base = if short { temp } else { "/tmp".into() };
        let path = base.join(format!("akortd-route-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir(&path).expect("test dir");
        Self(path)
    }
}

impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Akortd(Child);

impl Drop for Akortd {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The state, home and log of one akortd.
struct Host {
    dir: ShortDir,
    state: PathBuf,
    home: PathBuf,
}

impl Host {
    fn new() -> Self {
        let dir = ShortDir::new();
        let (state, home) = (dir.0.join("state"), dir.0.join("home"));
        fs::create_dir(&home).expect("home");
        Self { dir, state, home }
    }

    /// The daemon as a library, on the same state; no akortd may run beside it.
    fn open(&self) -> Arc<AkortDaemon> {
        let config = akort_daemon_runtime::daemon::DaemonConfig::new(&self.state)
            .with_user_home(Some(self.home.clone()))
            .with_account_providers(akort_daemon_harness::test_support::account_port());
        AkortDaemon::open(config).expect("open daemon")
    }

    fn start(&self, flags: &[String]) -> (Akortd, PathBuf) {
        let log = self.dir.0.join("akortd.log");
        (start(&self.state, &self.home, &log, flags), log)
    }

    /// Starts akortd, waits until it reconciled its flags, stops it and returns its log.
    fn run(&self, flags: &[String]) -> String {
        let (mut akortd, path) = self.start(flags);
        reconciled(&mut akortd, &path)
    }

    /// Starts akortd, waits until it refuses to run and returns its log.
    fn refused(&self, flags: &[String]) -> String {
        let (mut akortd, path) = self.start(flags);
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = akortd.0.try_wait().expect("poll akortd") {
                break status;
            }
            let log = fs::read_to_string(&path).expect("log");
            assert!(Instant::now() < deadline, "akortd kept running: {log}");
            std::thread::sleep(Duration::from_millis(20));
        };
        let log = fs::read_to_string(&path).expect("log");
        assert!(!status.success(), "{log}");
        assert!(!log.contains(RECONCILED), "{log}");
        log
    }
}

fn flag() -> [String; 2] {
    let value = format!("{ACCOUNT}={FLAG_URL};secret=env:{FLAG_SECRET}");
    ["--route-endpoint".into(), value]
}

fn assert_private(log: &str) {
    assert!(!log.contains("private-gpu"), "{log}");
    assert!(!log.contains(FLAG_SECRET), "{log}");
}

/// Waits until akortd has matched its endpoints to its flags; an earlier exit fails.
fn reconciled(akortd: &mut Akortd, path: &Path) -> String {
    let deadline = Instant::now() + LIMIT;
    loop {
        let log = fs::read_to_string(path).expect("log");
        if log.contains(RECONCILED) {
            return log;
        }
        let exited = akortd.0.try_wait().expect("poll akortd");
        assert!(exited.is_none() && Instant::now() < deadline, "{log}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start(state: &Path, home: &Path, log: &Path, flags: &[String]) -> Akortd {
    let child = Command::new(env!("CARGO_BIN_EXE_akortd"))
        .env_clear()
        .env("RUST_LOG", "info")
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .arg("--state-dir")
        .arg(state)
        .args(["--update-check-interval-secs", "0"])
        .args(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(log).expect("log"))
        .spawn()
        .expect("spawn akortd");
    Akortd(child)
}

async fn submit(daemon: &AkortDaemon, source: v1::AccountSource) -> v1::Receipt {
    let request = v1::AddAccountSourceRequest {
        meta: common::meta(common::target(daemon.environment_id()), 0),
        source: Some(source),
        ..Default::default()
    };
    let added = daemon.submit(&common::owner(), request).await;
    added.expect("add")
}

fn keyed_endpoint(id: &str, url: &str) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: "local_v1".into(),
        enabled: true,
        base_url: Some(url.into()),
        secret_ref: Some(account_secret_ref(SecretScheme::Vault, "local_v1", id)),
        upstream_identity: id.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        generation: 1,
        ..Default::default()
    }
}

fn codex_account(daemon: &AkortDaemon, id: &str) -> v1::AccountSource {
    let home = daemon.state_dir().join("accounts/codex").join(id);
    v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "codex".into(),
        base_url: None,
        secret_ref: None,
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        home_path: Some(home.to_string_lossy().into_owned()),
        ..keyed_endpoint(id, "")
    }
}

fn stored_endpoint(daemon: &AkortDaemon, id: &str) -> Option<AccountEndpoint> {
    daemon.read(|state| {
        let meta = state.internal.accounts.get(id).expect("account");
        meta.endpoint.clone()
    })
}

#[tokio::test]
async fn a_start_without_flags_is_quiet_and_names_a_keyed_row_but_not_its_address() {
    let host = Host::new();
    let daemon = host.open();
    let keyed = keyed_endpoint("gpu-keyed", "https://private-gpu.example");
    common::assert_accepted(&submit(&daemon, keyed).await);
    common::shutdown(daemon);
    let log = host.run(&[]);
    assert!(!log.contains("provider_endpoints_missing"), "{log}");
    assert!(log.contains("local_endpoint_key_unsupported"), "{log}");
    assert!(!log.contains("private-gpu.example"), "{log}");
}

#[tokio::test]
async fn a_flag_without_an_account_is_named_and_routes_the_account_once_it_is_added() {
    let host = Host::new();
    let log = host.run(&flag());
    let mut lines = log.lines();
    let warned = lines.find(|line| line.contains("route_endpoint_without_account"));
    assert!(warned.is_some_and(|line| line.contains(ACCOUNT)), "{log}");
    assert_private(&log);

    let daemon = host.open();
    let refused = submit(&daemon, codex_account(&daemon, ACCOUNT)).await;
    common::assert_rejected(&refused, v1::IssueCode::InvalidArgument);
    let rows = common::count(&daemon, "SELECT COUNT(*) FROM account_sources");
    assert_eq!(rows, 0, "a refused add leaves no row");
    let own = keyed_endpoint(ACCOUNT, "https://own-gpu.example/v1");
    common::assert_accepted(&submit(&daemon, own).await);
    let routed = AccountEndpoint {
        url: FLAG_URL.into(),
        secret: Some(SecretRef::Env(FLAG_SECRET.into())),
    };
    assert_eq!(stored_endpoint(&daemon, ACCOUNT), Some(routed.clone()));
    common::shutdown(daemon);

    let log = host.run(&flag());
    assert!(!log.contains("route_endpoint_without_account"), "{log}");
    assert_private(&log);
    let daemon = host.open();
    assert_eq!(stored_endpoint(&daemon, ACCOUNT), Some(routed));
    common::shutdown(daemon);
}

#[tokio::test]
async fn a_flag_for_another_providers_account_stops_the_start() {
    let host = Host::new();
    let daemon = host.open();
    let codex = codex_account(&daemon, ACCOUNT);
    common::assert_accepted(&submit(&daemon, codex).await);
    common::shutdown(daemon);

    let log = host.refused(&flag());
    let mut lines = log.lines();
    assert!(
        lines.any(|line| line.contains(ACCOUNT) && line.contains("codex")),
        "{log}"
    );
    assert_private(&log);
    let daemon = host.open();
    assert_eq!(stored_endpoint(&daemon, ACCOUNT), None);
    common::shutdown(daemon);
}

/// One `--route-endpoint` in its spaced and in its `=` spelling.
fn spellings(value: &str) -> [Vec<String>; 2] {
    let spaced = vec!["--route-endpoint".into(), value.into()];
    [spaced, vec![format!("--route-endpoint={value}")]]
}

#[tokio::test]
async fn a_flag_routes_an_account_whose_id_is_no_slug() {
    let host = Host::new();
    let daemon = host.open();
    let ids = ["GPU-West", "gpu.west"];
    for id in ids {
        let own = keyed_endpoint(id, "https://own-gpu.example/v1");
        common::assert_accepted(&submit(&daemon, own).await);
    }
    common::shutdown(daemon);
    for spelling in [0, 1] {
        let url = |id: &str| format!("https://private-gpu.example/{id}/{spelling}");
        let flags = ids.map(|id| spellings(&format!("{id}={}", url(id)))[spelling].clone());
        let log = host.run(&flags.concat());
        assert!(!log.contains("route_endpoint_without_account"), "{log}");
        assert_private(&log);
        let daemon = host.open();
        for id in ids {
            let routed = AccountEndpoint {
                url: url(id),
                secret: None,
            };
            assert_eq!(stored_endpoint(&daemon, id), Some(routed));
        }
        common::shutdown(daemon);
    }
}

#[test]
fn a_pasted_url_never_reaches_the_log() {
    let private = |log: &str| {
        for leaked in ["hunter2", "owner:", "gpu.example", "other.example"] {
            assert!(!log.contains(leaked), "{log}");
        }
    };
    let host = Host::new();
    for refused in [
        "https://owner:hunter2@gpu.example/v1?x=https://other.example/v1",
        "acct=https://owner:hunter2@gpu.example/v1",
        "acct=https://gpu.example/v1;secret=hunter2",
        "=https://owner:hunter2@gpu.example/v1",
        "https://owner:hunter2@gpu.example/v1",
    ] {
        for flags in spellings(refused) {
            private(&host.refused(&flags));
        }
    }
    for passes_for_an_id in [
        "owner:hunter2@gpu.example?x=https://other.example/v1",
        "hunter2@gpu.example?x=https://other.example/v1",
    ] {
        for flags in spellings(passes_for_an_id) {
            let log = host.run(&flags);
            let mut lines = log.lines();
            let warned = lines.find(|line| line.contains("route_endpoint_without_account"));
            let redacted = warned.is_some_and(|line| line.contains("<id not shown>"));
            assert!(redacted, "{log}");
            private(&log);
        }
    }
    // A bare host is a valid dotted id, so it is shown; its address is not.
    for flags in spellings("gpu.example=https://other.example/v1") {
        let log = host.run(&flags);
        assert!(log.contains("route_endpoint_without_account"), "{log}");
        assert!(!log.contains("other.example"), "{log}");
    }
}

/// Checks the flag directly: the daemon's writer thread would log past this test's subscriber.
#[test]
fn an_add_refused_for_a_flag_never_logs_a_pasted_url_as_its_id() {
    use akort_daemon_routing::routing::accounts::endpoint::ensure_flag_fits;

    let dir = ShortDir::new();
    let path = dir.0.join("refused.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(File::create(&path).expect("log")))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    // A parallel test may have cached this callsite as off.
    tracing::callsite::rebuild_interest_cache();

    let pasted = "owner:hunter2@gpu.example?x";
    let flag = AccountEndpoint {
        url: FLAG_URL.into(),
        secret: Some(SecretRef::Env(FLAG_SECRET.into())),
    };
    let mut state = akort_daemon_kernel::state::DaemonState::default();
    state.internal.route_endpoints.insert(pasted.into(), flag);
    let now = chrono::Utc::now();
    let refused = akort_daemon_kernel::storage::run_detached(&mut state, "env", now, |tx| {
        Ok(ensure_flag_fits(tx, pasted, "codex"))
    });
    let error = refused.expect("storage").expect("accepted").unwrap_err();
    let log = fs::read_to_string(&path).expect("log");
    assert!(log.contains("route_endpoint_wrong_provider"), "{log}");
    assert!(log.contains("<id not shown>"), "{log}");
    for text in [log, error.to_string()] {
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!text.contains("gpu.example"), "{text}");
        assert_private(&text);
    }
}

/// An interrupted move with both accounts on is rolled back at boot, which turns its target off in SQL only.
#[tokio::test]
async fn an_account_that_boot_recovery_turns_off_gets_no_endpoint_from_its_flag() {
    const OLD: &str = "gpu-old";
    let host = Host::new();
    let daemon = host.open();
    let own = keyed_endpoint(ACCOUNT, "https://own-gpu.example/v1");
    common::assert_accepted(&submit(&daemon, own).await);
    common::shutdown(daemon);
    host.run(&flag());

    let daemon = host.open();
    assert!(
        stored_endpoint(&daemon, ACCOUNT).is_some(),
        "routed before the move"
    );
    let interrupted = daemon.host(|tx| {
        let own = SourceBinding::KeyedEndpoint("https://old-gpu.example/v1");
        let old = register_source(tx, "local_v1", OLD, OLD, 0, own);
        sync_routable_account_in_tx(tx, &old.expect("move source"));
        tx.sql
            .execute(
                "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                   to_account_id, reason, outcome, started_at_ms)
                 VALUES ('move-1', ?1, 'local_v1', ?2, ?3, ?4, 'pending', 1)",
                [MOVE_AGENT_ID, OLD, ACCOUNT, MOVE_REASON],
            )
            .expect("pending move");
        Ok(())
    });
    interrupted.await.expect("host").expect("interrupted move");
    common::shutdown(daemon);

    let log = host.run(&flag());
    assert_private(&log);
    let daemon = host.open();
    let pending = "SELECT COUNT(*) FROM rotation_attempts WHERE outcome = 'pending'";
    assert_eq!(common::count(&daemon, pending), 0, "{log}");
    let off = format!(
        "SELECT COUNT(*) FROM account_sources WHERE account_id = '{ACCOUNT}' AND enabled = 0"
    );
    assert_eq!(common::count(&daemon, &off), 1, "{log}");
    assert_eq!(stored_endpoint(&daemon, ACCOUNT), None);
    let recorded = daemon.read(|state| state.internal.route_endpoints.contains_key(ACCOUNT));
    assert!(
        recorded,
        "the flag is kept for when the account is on again"
    );
    common::shutdown(daemon);
}
