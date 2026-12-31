//! A build without a release key, or for a host that releases ship nothing for, contacts no server.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::DATABASE_FILE;
use akort_daemon_supervisor::update_check::run_auto_check_once;
use akort_daemon_updater::updater::control::{
    UpdaterRuntimeOverrides, install_runtime_overrides, should_run_auto_check,
};
use akort_proto::v1;
use parking_lot::Mutex;

use super::support::*;

const VERSION: &str = "1.9.0";
const UNSUPPORTED: &str = "This build does not update itself.";

fn overrides(public_key: Option<&str>, target: Option<&str>) -> UpdaterRuntimeOverrides {
    UpdaterRuntimeOverrides {
        public_key_b64url: public_key.map(str::to_owned),
        current_version: Some("1.0.0".into()),
        current_target: target.map(str::to_owned),
        allow_http_loopback: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_test_build_trusts_no_release_and_asks_no_server() {
    let dir = TempDir::new("no-key");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let release = start_release(&test_keypair(42).0, VERSION).await;
    let _overrides = install_runtime_overrides(daemon.state_dir(), overrides(None, None));
    let check = v1::CheckForUpdateRequest {
        meta: cmd_meta(&owner, daemon.environment_id()),
        manifest_url: Some(release.manifest_url()),
    };
    let receipt = daemon.submit(&owner, check).await.expect("receipt");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(release.state.manifest_hits.load(Ordering::SeqCst), 0);
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    let error = status.last_error.expect("an error");
    assert!(error.contains("not provisioned"), "{error}");
    daemon.shutdown();
}

#[tokio::test]
async fn an_unsupported_host_refuses_check_download_and_apply() {
    let dir = TempDir::new("unsupported");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, public_key) = test_keypair(43);
    let release = start_release(&signing_key, VERSION).await;
    let supported = overrides(Some(&public_key), None);
    let supported = install_runtime_overrides(daemon.state_dir(), supported);
    check_and_stage(&daemon, &owner, &release, VERSION).await;
    drop(supported);
    let hits = || {
        let state = &release.state;
        let manifests = state.manifest_hits.load(Ordering::SeqCst);
        (manifests, state.artifact_hits.load(Ordering::SeqCst))
    };
    let before = hits();

    let windows = overrides(Some(&public_key), Some("windows-x86_64"));
    let _windows = install_runtime_overrides(daemon.state_dir(), windows);
    let meta = || cmd_meta(&owner, daemon.environment_id());
    let check = v1::CheckForUpdateRequest {
        meta: meta(),
        manifest_url: Some(release.manifest_url()),
    };
    let download = v1::StageUpdateRequest {
        meta: meta(),
        version: VERSION.into(),
    };
    let apply = v1::ApplyUpdateRequest {
        meta: meta(),
        version: VERSION.into(),
        apply_target: None,
        drain_mode: None,
        grace_secs: None,
    };
    for receipt in [
        daemon.submit(&owner, check).await,
        daemon.submit(&owner, download).await,
        daemon.submit(&owner, apply).await,
    ] {
        assert_refused(receipt.expect("receipt"), UNSUPPORTED);
    }
    assert_eq!(hits(), before, "no request leaves the machine");
    daemon.shutdown();
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// The logs come once per process, so no other test in this binary may ask for a background check.
#[tokio::test(flavor = "current_thread")]
async fn a_background_check_that_cannot_run_says_so_once() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _logs = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();

    let dir = TempDir::new("background");
    let daemon = open_daemon(&dir);
    let (_, public_key) = test_keypair(44);
    let sql = rusqlite::Connection::open(daemon.state_dir().join(DATABASE_FILE)).expect("db");
    let due = || should_run_auto_check(daemon.state_dir(), &sql, 60, 1_000_000).expect("decision");
    let logged = |code: &str| {
        let logs = String::from_utf8(captured.0.lock().clone()).expect("utf-8");
        logs.matches(code).count()
    };

    let windows = Some("windows-x86_64");
    for (key, target, code) in [
        (
            Some(public_key.as_str()),
            windows,
            "update_target_unsupported",
        ),
        (None, None, "update_key_missing"),
    ] {
        let _overrides = install_runtime_overrides(daemon.state_dir(), overrides(key, target));
        assert_eq!(logged(code), 0);
        for _ in 0..3 {
            assert!(!due(), "{code}");
        }
        assert_eq!(logged(code), 1, "{code}");
        let skipped = run_auto_check_once(&daemon, 60).await.expect("decision");
        assert_eq!(skipped, None, "{code}");
    }

    let usable = overrides(Some(&public_key), None);
    let _usable = install_runtime_overrides(daemon.state_dir(), usable);
    assert!(
        due(),
        "the same host checks once it has a key and a release"
    );
    daemon.shutdown();
}
