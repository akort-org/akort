//! Folders and archives that staging refuses, up to the reason the owner reads in the update status.

use std::os::unix::fs::PermissionsExt;

use super::serving::Serving;
use super::*;

fn set_mode(dir: &Path, mode: u32) {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn read_only_folder(fx: &Fixture) -> Option<PathBuf> {
    set_mode(fx.bin_dir(), 0o555);
    None
}

fn symlinked_member(fx: &Fixture) -> Option<PathBuf> {
    let desktop = fx.bin_dir().join("akort-desktop");
    let elsewhere = fx.root.0.join("elsewhere");
    std::fs::rename(&desktop, &elsewhere).expect("move");
    std::os::unix::fs::symlink(&elsewhere, &desktop).expect("symlink");
    None
}

fn missing_member(fx: &Fixture) -> Option<PathBuf> {
    let bundle = Bundle::candidate().without("akort-shim");
    Some(release_tar_gz(&fx.root.0, &bundle))
}

fn duplicate_member(fx: &Fixture) -> Option<PathBuf> {
    let good = release_tar_gz(&fx.root.0, &Bundle::candidate());
    let dist = good.parent().expect("dist");
    let name = good.file_name().and_then(|name| name.to_str());
    let stage = name
        .and_then(|name| name.strip_suffix(".tar.gz"))
        .expect("the packed folder");
    let again = dist.join(stage).join("again");
    std::fs::create_dir(&again).expect("folder");
    std::fs::copy(
        dist.join(stage).join("akort-shim"),
        again.join("akort-shim"),
    )
    .expect("copy");
    let archive = dist.join("duplicate.tar.gz");
    let status = std::process::Command::new("tar")
        .arg("-C")
        .arg(dist)
        .arg("-czf")
        .arg(&archive)
        .arg(stage)
        .status()
        .expect("run tar");
    assert!(status.success(), "tar: {status}");
    Some(archive)
}

/// Spoils the folder, or returns an archive to offer in place of the signed one.
type Spoil = fn(&Fixture) -> Option<PathBuf>;

#[tokio::test]
async fn a_refused_folder_or_archive_disturbs_nothing_and_gives_its_reason_in_the_status() {
    let _serial = SERIAL.lock().await;
    let (signing, public) = test_keypair();
    let server = start_release_server(&signing).await;
    for (label, spoil, reason) in [
        (
            "read-only",
            read_only_folder as Spoil,
            "is not writable. Update it with the tool that installed it.",
        ),
        (
            "symlink",
            symlinked_member,
            "akort-desktop is not a regular file",
        ),
        ("missing", missing_member, "has no akort-shim"),
        ("duplicate", duplicate_member, "more than one akort-shim"),
    ] {
        let fx = Fixture::new(label, "unused");
        let serving = Serving::open(&fx);
        let archive = spoil(&fx);
        if label == "read-only" && std::fs::write(fx.bin_dir().join("probe"), b"").is_ok() {
            eprintln!("skipped the read-only folder: this user (root?) can write to it anyway");
            shutdown(serving.daemon);
            continue;
        }
        let fence = InstallFence::enter(&fx.binary).expect("boot");
        let installed = contents(fx.bin_dir());
        let hooks = Arc::new(LiveHooks::new(&fx, None, Preflight::Pass).with_fence(fence.clone()));
        let running = hooks.clone();
        let _overrides = install_runtime_overrides(
            &fx.state_dir,
            UpdaterRuntimeOverrides {
                activation_hook: Some(Arc::new(move |plan| {
                    let plan = match &archive {
                        Some(archive) => ActivationPlan {
                            staged_sha256: sha256_file_hex(archive)?,
                            artifact_path: archive.clone(),
                            ..plan
                        },
                        None => plan,
                    };
                    run_apart(&plan, &running)
                })),
                ..overrides(&public)
            },
        );
        serving.apply(&server).await;

        dispatch_pending_activation(&serving.daemon)
            .await
            .expect_err("refused");
        assert_eq!(contents(fx.bin_dir()), installed, "{label}");
        set_mode(fx.bin_dir(), 0o755);
        serving.assert_failed(reason).await;
        serving.assert_undisturbed(&hooks).await;
        assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists(), "{label}");
        assert!(!fence.holds_exclusive());
        shutdown(serving.daemon);
    }
}
