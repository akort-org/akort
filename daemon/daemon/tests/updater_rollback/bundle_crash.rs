//! Crashes around the five renames and the commit marker, each followed by a real boot over a real database.

use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;

use akort_daemon_updater::updater::activate::{CommitDecision, settle_bundle_with_faults};

use super::archives::refused_by;
use super::*;

/// Both install locks, as a booting akortd takes them to settle an interrupted update.
fn own(fx: &Fixture) -> Arc<InstallFence> {
    let fence = InstallFence::for_binary(&fx.binary).expect("fence");
    fence.begin_update().expect("the crashed process is gone");
    fence
}

/// A boot that dies at `point` while it rolls the binaries back.
fn crash_rolling_back(fx: &Fixture, point: ActivationFaultPoint) {
    let fence = own(fx);
    let error = settle_bundle_with_faults(&fence, CommitDecision::NotCommitted, &|at| {
        if at == point {
            FaultAction::Crash
        } else {
            FaultAction::Continue
        }
    })
    .expect_err("crashed");
    assert!(error.to_string().contains("as if crashed"), "{error}");
}

async fn crash_updating(fx: &Fixture, point: ActivationFaultPoint) {
    let hooks = LiveHooks::new(fx, None, Preflight::Pass).with_fault(point, FaultAction::Crash);
    let error = run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    assert!(error.to_string().contains("as if crashed"), "{error}");
}

fn assert_booted_rolled_back(fx: &Fixture, before: &[Rows]) {
    let (_fence, recovery) = boot(fx, "1.0.0");
    assert!(
        matches!(
            recovery,
            BootRecovery::RolledBack {
                relaunch_required: false,
                ..
            }
        ),
        "{recovery:?}"
    );
    fx.assert_all_old();
    fx.assert_settled();
    assert_predecessor_restored(fx, before);
    assert!(!is_activation_locked(&fx.state_dir));
}

#[tokio::test]
async fn a_crash_after_any_forward_rename_boots_into_all_five_old_and_resumes_every_agent() {
    let _serial = SERIAL.lock().await;
    for renamed in 0..BUNDLE_BINARIES.len() {
        let fx = Fixture::new("crash-forward", "upd-crash-forward");
        let before = seed_predecessor(&fx.db(), "upd-crash-forward");
        crash_updating(&fx, ActivationFaultPoint::AfterMemberSwap(renamed)).await;
        fx.assert_only_new(0..renamed + 1);
        fx.assert_swapping_with_old_saved();

        assert_booted_rolled_back(&fx, &before);
        let restarted = open_daemon(&fx.state_dir, None);
        let hooks = BootHooks::new(restarted.clone());
        resume_pending_handoff_after_rollback(&fx.state_dir, &hooks)
            .await
            .expect("resume");
        assert_eq!(hooks.resumed(), [AGENT_1, AGENT_2], "rename {renamed}");
        drop(hooks);
        shutdown(restarted);
    }
}

#[tokio::test]
async fn a_rollback_that_crashes_after_any_rename_and_again_at_the_next_boot_ends_all_old() {
    let _serial = SERIAL.lock().await;
    let count = BUNDLE_BINARIES.len();
    for restored in 0..count {
        let fx = Fixture::new("crash-back", "upd-crash-back");
        let before = seed_predecessor(&fx.db(), "upd-crash-back");
        let hooks = LiveHooks::new(&fx, None, Preflight::Pass)
            .with_fault(
                ActivationFaultPoint::AfterSwap,
                FaultAction::Fail("roll back".into()),
            )
            .with_fault(
                ActivationFaultPoint::AfterMemberRestore(restored),
                FaultAction::Crash,
            );
        run_activation(&fx.plan, &hooks).await.expect_err("crashed");
        drop(hooks);
        fx.assert_only_new(restored + 1..count);
        assert_eq!(fx.journal().phase, BundlePhase::Restoring);

        let next = restored + 1;
        crash_rolling_back(
            &fx,
            if next < count {
                ActivationFaultPoint::AfterMemberRestore(next)
            } else {
                ActivationFaultPoint::BeforeDone
            },
        );
        fx.assert_only_new((next + 1).min(count)..count);
        assert_eq!(fx.journal().phase, BundlePhase::Restoring);

        assert_booted_rolled_back(&fx, &before);
    }
}

/// Identifies each installed file, which any replacement or rewrite changes.
fn identities(fx: &Fixture) -> [(u64, i64, i64); 5] {
    BUNDLE_BINARIES.map(|name| {
        let meta = std::fs::metadata(fx.bin_dir().join(name)).expect("installed");
        (meta.ino(), meta.mtime(), meta.mtime_nsec())
    })
}

#[tokio::test]
async fn a_boot_after_a_crash_in_staged_or_around_done_replaces_no_installed_file() {
    let _serial = SERIAL.lock().await;
    for (settling, phase) in [
        (None, BundlePhase::Staged),
        (
            Some(ActivationFaultPoint::BeforeDone),
            BundlePhase::Restoring,
        ),
        (Some(ActivationFaultPoint::AfterDone), BundlePhase::Done),
        (
            Some(ActivationFaultPoint::BeforeJournalDelete),
            BundlePhase::Done,
        ),
    ] {
        let fx = Fixture::new("crash-settled", "upd-crash-settled");
        let before = seed_predecessor(&fx.db(), "upd-crash-settled");
        match settling {
            None => crash_updating(&fx, ActivationFaultPoint::AfterSnapshot).await,
            Some(point) => {
                crash_updating(&fx, ActivationFaultPoint::AfterSwap).await;
                crash_rolling_back(&fx, point);
            }
        }
        assert_eq!(fx.journal().phase, phase, "{settling:?}");
        fx.assert_all_old();
        let installed = identities(&fx);

        assert_booted_rolled_back(&fx, &before);
        assert_eq!(identities(&fx), installed, "{settling:?}");
    }
}

#[tokio::test]
async fn a_start_refuses_and_names_any_binary_someone_else_changed_and_leaves_both_sides_alone() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("foreign", "upd-foreign");
    let before = seed_predecessor(&fx.db(), "upd-foreign");
    crash_updating(&fx, ActivationFaultPoint::AfterSwap).await;

    for name in BUNDLE_BINARIES {
        let path = fx.bin_dir().join(name);
        let new = std::fs::read(&path).expect("read");
        write_executable(&path, b"#!/bin/sh\n# someone else's build\nexit 0\n");
        let installed = contents(fx.bin_dir());

        let refused = InstallFence::enter(&fx.binary)
            .err()
            .expect("the start is refused");
        assert!(
            matches!(&refused, DaemonError::QuarantineRejected(why) if why.contains(&path.display().to_string())),
            "{name}: {refused}"
        );
        assert_eq!(contents(fx.bin_dir()), installed, "{name}");
        assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());
        assert!(fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
        write_executable(&path, &new);
    }
    assert_booted_rolled_back(&fx, &before);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecondWrite {
    Succeeds,
    FailsThenRestart,
    FailsThenMachineCrashLosesTheRename,
}

#[tokio::test]
async fn a_half_written_commit_marker_never_leaves_binaries_and_database_on_different_sides() {
    let _serial = SERIAL.lock().await;
    for case in [
        SecondWrite::Succeeds,
        SecondWrite::FailsThenRestart,
        SecondWrite::FailsThenMachineCrashLosesTheRename,
    ] {
        let fx = Fixture::new("half-commit", "upd-half");
        let before = seed_predecessor(&fx.db(), "upd-half");
        let mut hooks = LiveHooks::new(&fx, None, Preflight::PassLeavingWal).with_fault(
            ActivationFaultPoint::CommitMarkerSync,
            FaultAction::Fail("folder sync".into()),
        );
        if case != SecondWrite::Succeeds {
            hooks = hooks.with_fault(
                ActivationFaultPoint::CommitDecisionWrite,
                FaultAction::Fail("second write".into()),
            );
        }
        let ran = run_activation(&fx.plan, &hooks).await;
        assert_eq!(ran.is_ok(), case == SecondWrite::Succeeds, "{ran:?}");
        assert_eq!(
            hooks.calls().last().map(String::as_str),
            Some(match case {
                SecondWrite::Succeeds => "launch",
                _ => "resume_after_rollback:true",
            })
        );
        drop(hooks);
        fx.assert_all_new();
        fx.assert_swapping_with_old_saved();
        assert!(fx.state_dir.join(UPDATE_LOCK_FILE).exists());
        assert!(fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
        assert_eq!(schema_of(&fx.db()), LATER_SCHEMA_VERSION);

        if case == SecondWrite::FailsThenMachineCrashLosesTheRename {
            rewrite_lock(&fx.state_dir, |state| {
                state.activation_committed = false;
                state.phase = UpdateLockPhase::Draining;
            });
            assert_booted_rolled_back(&fx, &before);
            continue;
        }
        let (_fence, recovery) = boot(&fx, "2.0.0");
        assert!(
            matches!(recovery, BootRecovery::ForwardPending(_)),
            "{case:?}: {recovery:?}"
        );
        fx.assert_all_new();
        fx.assert_settled();
        assert_eq!(schema_of(&fx.db()), LATER_SCHEMA_VERSION);
        assert_eq!(
            meta(&fx.db(), CANDIDATE_WRITE_KEY).as_deref(),
            Some("1"),
            "{case:?}: the new database is kept"
        );
    }
}

const GONE_FLAG: &str = "--a-flag-that-went=/srv/secret-name";

/// The real akortd in the fixture's folder. Its name is how Linux reports a replaced `akortd`, so it takes the script at
/// `akortd` for itself, and the 800 MB are neither staged nor hashed.
fn real_akortd_as_installed(fx: &Fixture) -> PathBuf {
    let path = fx.bin_dir().join("akortd (deleted)");
    if std::fs::hard_link(AKORTD, &path).is_err() {
        std::fs::copy(AKORTD, &path).expect("copy akortd from another file system");
    }
    path
}

/// A predecessor that answers `--image-id` and writes down what it is started with.
fn recording_predecessor() -> Bundle {
    let script = "#!/bin/sh\n[ \"$1\" = --image-id ] && { echo '1.0.0 old'; exit 0; }\nprintf '%s\\0' \"$@\" >\"${0%/*}/../started.args\"\n";
    Bundle::predecessor().with(DAEMON_BINARY_NAME, script)
}

#[tokio::test]
async fn an_update_killed_before_its_trial_is_undone_by_a_new_akortd_that_refuses_an_argument() {
    let _serial = SERIAL.lock().await;
    let (old, new) = (recording_predecessor(), Bundle::candidate());
    let fx = Fixture::with_bundles("crash-refused", "upd-crash-refused", old, new);
    let before = seed_predecessor(&fx.db(), "upd-crash-refused");
    crash_updating(&fx, ActivationFaultPoint::AfterSwap).await;
    fx.assert_all_new();
    let akortd = real_akortd_as_installed(&fx);
    let state_dir = fx.state_dir.to_str().expect("utf8");
    let start = [GONE_FLAG, "--state-dir", state_dir];
    let started = fx.root.0.join("started.args");

    let own = [PREFLIGHT_UPDATE_ID_ARG, "upd-crash-refused"];
    let trial = [&["--update-preflight"][..], &start, &own].concat();
    let trial: Vec<&OsStr> = trial.into_iter().map(OsStr::new).collect();
    let (code, stderr) = refused_by(&akortd, &trial).await;
    assert_eq!(code, Some(2), "{stderr}");
    fx.assert_all_new();
    fx.assert_swapping_with_old_saved();
    assert!(!started.exists(), "a trial settles nothing");

    let (code, stderr) = refused_by(&akortd, &[OsStr::new("--help")]).await;
    assert_eq!(code, Some(2), "{stderr}");
    fx.assert_all_new();
    fx.assert_swapping_with_old_saved();
    assert!(!started.exists(), "a question for help settles nothing");

    let (code, stderr) = refused_by(&akortd, &start.map(OsStr::new)).await;
    assert_eq!(code, Some(0), "the old akortd ran: {stderr}");
    let got = std::fs::read_to_string(&started).expect("the old akortd was started");
    assert_eq!(got.split_terminator('\0').collect::<Vec<_>>(), start);
    std::fs::remove_file(&akortd).expect("remove the real akortd");
    fx.assert_all_old();
    fx.assert_settled();
    assert_booted_rolled_back(&fx, &before);
}

#[tokio::test]
async fn a_refused_argument_without_an_interrupted_update_changes_no_file() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::with_bundles(
        "only-refused",
        "upd-only-refused",
        recording_predecessor(),
        Bundle::candidate(),
    );
    seed_predecessor(&fx.db(), "upd-only-refused");
    let akortd = real_akortd_as_installed(&fx);
    let files = || [fx.bin_dir(), &fx.state_dir, &fx.root.0].map(listing);
    let before = files();
    let start = [
        OsStr::new(GONE_FLAG),
        "--state-dir".as_ref(),
        fx.state_dir.as_os_str(),
    ];
    let (code, stderr) = refused_by(&akortd, &start).await;
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.starts_with("unknown argument"), "{stderr}");
    assert_eq!(files(), before, "not even a lock file");
    fx.assert_all_old();
}
