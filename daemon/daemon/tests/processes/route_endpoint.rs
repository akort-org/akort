// SPDX-License-Identifier: AGPL-3.0-only
//! What a real akortd logs about local endpoints when it starts without `--route-endpoint`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use akort_daemon::routing::accounts::{SecretScheme, account_secret_ref};
use akort_daemon::v1;

use crate::common;

const LIMIT: Duration = Duration::from_secs(60);
const RECONCILED: &str = "route endpoints match";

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

fn start(state: &Path, home: &Path, log: &Path) -> Akortd {
    let child = Command::new(env!("CARGO_BIN_EXE_akortd"))
        .env_clear()
        .env("RUST_LOG", "info")
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .arg("--state-dir")
        .arg(state)
        .args(["--update-check-interval-secs", "0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(log).expect("log"))
        .spawn()
        .expect("spawn akortd");
    Akortd(child)
}

async fn add_keyed_endpoint(state: &Path) {
    let config = akort_daemon::DaemonConfig::new(state)
        .with_account_providers(akort_daemon::harness::providers::account_port());
    let daemon = akort_daemon::AkortDaemon::open(config).expect("open daemon");
    let source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: "gpu-keyed".into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: "local_v1".into(),
        enabled: true,
        base_url: Some("https://private-gpu.example".into()),
        secret_ref: Some(account_secret_ref(
            SecretScheme::Vault,
            "local_v1",
            "gpu-keyed",
        )),
        upstream_identity: "gpu-keyed".into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        generation: 1,
        ..Default::default()
    };
    let request = v1::AddAccountSourceRequest {
        meta: common::meta(common::target(daemon.environment_id()), 0),
        source: Some(source),
        ..Default::default()
    };
    let added = daemon.submit(&common::owner(), request).await;
    common::assert_accepted(&added.expect("add"));
    daemon.shutdown();
}

#[tokio::test]
async fn a_start_without_flags_is_quiet_and_names_a_keyed_row_but_not_its_address() {
    let dir = ShortDir::new();
    let (state, home) = (dir.0.join("state"), dir.0.join("home"));
    fs::create_dir(&home).expect("home");
    add_keyed_endpoint(&state).await;
    let path = dir.0.join("akortd.log");
    let mut akortd = start(&state, &home, &path);
    let deadline = Instant::now() + LIMIT;
    let log = loop {
        let log = fs::read_to_string(&path).expect("log");
        if log.contains(RECONCILED) {
            break log;
        }
        let exited = akortd.0.try_wait().expect("poll akortd");
        assert!(exited.is_none() && Instant::now() < deadline, "{log}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!log.contains("provider_endpoints_missing"), "{log}");
    assert!(log.contains("local_endpoint_key_unsupported"), "{log}");
    assert!(!log.contains("private-gpu.example"), "{log}");
}
