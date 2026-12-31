//! "Quit Akort" against a whole update activation of `serve_with_tray`; only the re-exec itself is left out.

use std::path::Path;
use std::time::Instant;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::LATEST_SCHEMA_VERSION;
use akort_daemon_updater::updater::activate::{BUNDLE_BINARIES, DAEMON_BINARY_NAME, InstallFence};
use akort_daemon_updater::updater::control::{UpdaterRuntimeOverrides, install_runtime_overrides};
use akort_daemon_updater::updater::manifest::{
    KNOWN_TARGETS, ReleaseManifest, TargetArtifact, canonical_unsigned_bytes,
};
use akort_host_fs::desktop_state::{QUIT_FILE, quit_after};
use akort_proto::v1;
use akort_tray::{TrayActions, TrayCommand, TrayPort};
use axum::routing::get;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use sha2::Digest;

use super::*;

/// Only ever elapses when the test is about to fail.
const LIMIT: Duration = Duration::from_secs(120);
const VERSION: &str = "1.8.0";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Quit {
    Never,
    /// While the candidate is checked, which waits for the marker of this very Quit.
    WhileUpdating,
    /// When the daemon and the icon are gone and only the re-exec is left.
    AfterTheIcon,
}

/// The candidate whose preflight announces itself and, if asked to, ends only after a Quit.
fn candidate(dir: &Path, waits: bool) -> String {
    let wait = format!(
        "while [ -d '{0}' ] && [ ! -e '{0}/state/{QUIT_FILE}' ]; do sleep 0.02; done\n",
        dir.display()
    );
    let held = dir.join("held");
    let wait = if waits { wait } else { String::new() };
    format!("#!/bin/sh\n: >'{}'\n{wait}exit 0\n", held.display())
}

type Binaries = [(&'static str, String); 5];

/// The five binaries of a release whose `akortd` is the given script.
fn binaries(version: &str, akortd: &str) -> Binaries {
    BUNDLE_BINARIES.map(|name| match name {
        DAEMON_BINARY_NAME => (name, akortd.to_owned()),
        _ => (name, format!("#!/bin/sh\n# {name} {version}\nexit 1\n")),
    })
}

fn write_binaries(dir: &Path, binaries: &Binaries) {
    std::fs::create_dir_all(dir).expect("binaries folder");
    for (name, script) in binaries {
        std::fs::write(dir.join(name), script).expect("a binary");
    }
}

/// The `.tar.gz` a release publishes for these binaries.
fn release_archive(dir: &Path, binaries: &Binaries) -> Vec<u8> {
    let dist = dir.join("dist");
    write_binaries(&dist.join("akort"), binaries);
    let archive = dir.join("release.tar.gz");
    let status = std::process::Command::new("tar")
        .arg("-C")
        .arg(&dist)
        .arg("-czf")
        .arg(&archive)
        .arg("akort")
        .status()
        .expect("run tar");
    assert!(status.success(), "tar: {status}");
    std::fs::read(&archive).expect("the archive")
}

fn manifest(signing: &SigningKey, url: &str, artifact: &[u8]) -> Vec<u8> {
    let artifact = TargetArtifact {
        url: url.to_owned(),
        sha256: hex::encode(sha2::Sha256::digest(artifact)),
        size_bytes: artifact.len() as u64,
    };
    let targets = KNOWN_TARGETS.iter();
    let mut manifest = ReleaseManifest {
        version: VERSION.into(),
        source_sha: "c".repeat(40),
        min_schema_version: LATEST_SCHEMA_VERSION as u32,
        targets: targets
            .map(|target| ((*target).to_owned(), artifact.clone()))
            .collect(),
        changelog: "an update".into(),
        ed25519_sig: None,
    };
    let canonical = canonical_unsigned_bytes(&manifest).expect("canonical");
    manifest.ed25519_sig = Some(URL_SAFE_NO_PAD.encode(signing.sign(&canonical).to_bytes()));
    serde_json::to_vec(&manifest).expect("manifest")
}

/// Leaves an accepted `ApplyUpdate` in the state dir, which the next start activates.
async fn apply_an_update(state_dir: &Path, signing: &SigningKey, artifact: Vec<u8>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let signed = manifest(signing, &format!("{base}/artifact"), &artifact);
    let app = axum::Router::new()
        .route("/manifest", get(|| async { signed }))
        .route("/artifact", get(|| async { artifact }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let daemon = AkortDaemon::open(DaemonConfig::new(state_dir)).expect("open");
    let owner = Actor::owner();
    let meta = || {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: owner.device.clone(),
        })
    };
    let check = v1::CheckForUpdateRequest {
        meta: meta(),
        manifest_url: Some(format!("{base}/manifest")),
    };
    let checked = daemon.submit(&owner, check).await.expect("check");
    assert_eq!(checked.phase, Some(v1::ReceiptPhase::Completed as i32));
    let stage = v1::StageUpdateRequest {
        meta: meta(),
        version: VERSION.into(),
    };
    let staged = daemon.submit(&owner, stage).await.expect("stage");
    assert_eq!(staged.phase, Some(v1::ReceiptPhase::Completed as i32));
    let apply = v1::ApplyUpdateRequest {
        meta: meta(),
        version: VERSION.into(),
        apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
        drain_mode: Some(v1::UpdateDrainMode::HibernateNow as i32),
        grace_secs: Some(15),
    };
    let applied = daemon.submit(&owner, apply).await.expect("apply");
    assert_eq!(applied.phase, Some(v1::ReceiptPhase::Accepted as i32));
    daemon.shutdown();
    server.abort();
}

/// The place of the icon: runs the daemon on a thread of its own and clicks at the given moment.
fn icon(
    quit: Quit,
    held: &Path,
    port: TrayPort,
    worker: Box<dyn FnOnce() -> Hosted + Send>,
) -> Hosted {
    let daemon = std::thread::spawn(worker);
    let deadline = Instant::now() + LIMIT;
    while !held.exists() {
        let ended = daemon.is_finished();
        assert!(!ended && Instant::now() < deadline, "no update: {ended}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let view = port.view.borrow().clone();
    assert_eq!(view.status, "Akort · Updating…");
    assert_eq!(view.actions, TrayActions::QuitOnly);
    if quit == Quit::WhileUpdating {
        port.commands.send(TrayCommand::Quit).expect("a daemon");
    }
    let hosted = daemon.join().expect("the daemon does not panic");
    if quit == Quit::AfterTheIcon {
        port.commands.send(TrayCommand::Quit).expect("the queue");
    }
    hosted
}

fn update(quit: Quit) {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let dir = TempDir(std::env::temp_dir().join(format!("akortd-quit-{}", &id[20..])));
    let state_dir = dir.0.join("state");
    akort_daemon_kernel::ipc::ensure_private_dir(&state_dir).expect("state dir");
    let install_dir = dir.0.join("bin");
    let install_path = install_dir.join(DAEMON_BINARY_NAME);
    write_binaries(&install_dir, &binaries("1.0.0", "#!/bin/sh\nexit 1\n"));
    let signing = SigningKey::from_bytes(&[73; 32]);
    let _overrides = install_runtime_overrides(
        &state_dir,
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes())),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );
    let released = binaries(VERSION, &candidate(&dir.0, quit == Quit::WhileUpdating));
    let artifact = release_archive(&dir.0, &released);
    tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(apply_an_update(&state_dir, &signing, artifact));

    let flags = ["--tray", "--update-check-interval-secs", "0", "--state-dir"];
    let flags = flags.map(str::to_owned).into_iter();
    let state = state_dir.to_str().expect("utf8").to_owned();
    let args = parse(flags.chain([state]), |_| None).expect("args");
    let providers = production(&provider_settings(&args)).expect("providers");
    let resources = resources::probe(&args).expect("a usable state folder");
    let held = dir.0.join("held");
    let (done, finished) = std::sync::mpsc::channel();
    let installed = Installed {
        path: install_path.clone(),
        fence: InstallFence::enter(&install_path).expect("a free install folder"),
    };
    std::thread::spawn(move || {
        let icon = |port, worker| icon(quit, &held, port, worker);
        done.send(serve_with_tray(args, providers, resources, installed, icon).0)
    });
    let outcome = finished.recv_timeout(LIMIT * 2).expect("akortd ends");
    let expected = (quit == Quit::Never).then(|| install_path.clone());
    assert_eq!(outcome.expect("a clean stop"), expected, "{quit:?}");
    assert_eq!(
        quit_after(&state_dir, 0),
        (quit != Quit::Never, None),
        "{quit:?}"
    );
    for (name, script) in &released {
        let installed = std::fs::read_to_string(install_dir.join(name)).expect("installed");
        assert_eq!(&installed, script, "{name}: the update itself is complete");
    }
}

#[test]
fn an_update_restarts_akortd() {
    update(Quit::Never);
}

#[test]
fn a_quit_during_an_update_prevents_the_restart() {
    update(Quit::WhileUpdating);
}

#[test]
fn a_quit_after_the_icon_is_gone_prevents_the_restart() {
    update(Quit::AfterTheIcon);
}
