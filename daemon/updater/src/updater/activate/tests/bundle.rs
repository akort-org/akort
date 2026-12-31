//! `settle_bundle` against every row of its table, and the journal it reads.

use super::super::staging::{StagedKind, is_staged_name};
use super::*;

/// The install folder as a crash at `point` leaves it, with both locks taken for settling.
async fn crashed_at(label: &str, point: ActivationFaultPoint) -> (Fixture, Arc<InstallFence>) {
    let fx = fixture(label);
    crash_at(&fx, point).await;
    let fence = own(&fx);
    (fx, fence)
}

fn own(fx: &Fixture) -> Arc<InstallFence> {
    InstallFence::own_within(&fx.binary, Duration::from_secs(5)).expect("free install locks")
}

fn assert_settled(fx: &Fixture) {
    assert_eq!(fx.extra_files(), Vec::<String>::new());
}

fn crash_settling(fence: &InstallFence, decision: CommitDecision, point: ActivationFaultPoint) {
    let error = settle_bundle_with_faults(fence, decision, &|at| {
        if at == point {
            FaultAction::Crash
        } else {
            FaultAction::Continue
        }
    })
    .expect_err("crashed");
    assert!(error.to_string().contains("as if crashed"), "{error}");
}

#[tokio::test]
async fn a_staged_bundle_is_deleted_whatever_the_decision() {
    for decision in [CommitDecision::NotCommitted, CommitDecision::Committed] {
        let (fx, fence) = crashed_at("settle-staged", ActivationFaultPoint::AfterSnapshot).await;
        settle_bundle(&fence, decision).expect("settle");
        fx.assert_all_old();
        assert_settled(&fx);
    }
}

#[tokio::test]
async fn an_uncommitted_swap_is_undone_from_every_rename() {
    for renamed in 0..BUNDLE_BINARIES.len() {
        let point = ActivationFaultPoint::AfterMemberSwap(renamed);
        let (fx, fence) = crashed_at("settle-swap", point).await;
        assert_eq!(
            fx.installed(BUNDLE_BINARIES[renamed]),
            Some(new_binary(BUNDLE_BINARIES[renamed]))
        );
        settle_bundle(&fence, CommitDecision::NotCommitted).expect("settle");
        fx.assert_all_old();
        assert_settled(&fx);
    }
}

#[tokio::test]
async fn settling_again_continues_a_rollback_that_crashed_twice() {
    for restored in 0..BUNDLE_BINARIES.len() - 1 {
        let (fx, fence) = crashed_at("settle-twice", ActivationFaultPoint::AfterSwap).await;
        for member in [restored, restored + 1] {
            crash_settling(
                &fence,
                CommitDecision::NotCommitted,
                ActivationFaultPoint::AfterMemberRestore(member),
            );
            assert_eq!(fx.journal().phase, BundlePhase::Restoring);
        }
        settle_bundle(&fence, CommitDecision::NotCommitted).expect("settle");
        fx.assert_all_old();
        assert_settled(&fx);
    }
}

#[tokio::test]
async fn a_committed_swap_keeps_the_new_binaries() {
    let (fx, fence) = crashed_at("settle-commit", ActivationFaultPoint::AfterCommit).await;
    settle_bundle(&fence, CommitDecision::Committed).expect("settle");
    fx.assert_all_new();
    assert_settled(&fx);
}

#[tokio::test]
async fn a_committed_swap_with_an_old_binary_is_refused() {
    let point = ActivationFaultPoint::AfterMemberSwap(3);
    let (fx, fence) = crashed_at("settle-partial", point).await;
    let error = settle_bundle(&fence, CommitDecision::Committed).expect_err("akortd is old");
    assert!(
        error.to_string().contains(&fx.binary.display().to_string()),
        "{error}"
    );
    assert_eq!(fx.journal().phase, BundlePhase::Swapping);
}

#[tokio::test]
async fn a_bundle_that_is_being_restored_is_never_kept_as_committed() {
    let (fx, fence) = crashed_at("settle-contradiction", ActivationFaultPoint::AfterSwap).await;
    crash_settling(
        &fence,
        CommitDecision::NotCommitted,
        ActivationFaultPoint::AfterMemberRestore(0),
    );
    settle_bundle(&fence, CommitDecision::Committed).expect_err("contradiction");
    assert_eq!(fx.journal().phase, BundlePhase::Restoring);
}

#[tokio::test]
async fn a_crash_around_done_only_leaves_files_to_delete() {
    for (point, phase) in [
        (ActivationFaultPoint::BeforeDone, BundlePhase::Swapping),
        (ActivationFaultPoint::AfterDone, BundlePhase::Done),
        (ActivationFaultPoint::BeforeJournalDelete, BundlePhase::Done),
    ] {
        let (fx, fence) = crashed_at("settle-done", ActivationFaultPoint::AfterCommit).await;
        crash_settling(&fence, CommitDecision::Committed, point);
        assert_eq!(fx.journal().phase, phase, "{point:?}");
        fx.assert_all_new();
        settle_bundle(&fence, CommitDecision::Committed).expect("settle");
        fx.assert_all_new();
        assert_settled(&fx);
    }
}

#[tokio::test]
async fn a_binary_changed_by_someone_else_is_refused_before_any_restore() {
    let (fx, fence) = crashed_at("settle-foreign", ActivationFaultPoint::AfterSwap).await;
    let foreign = fx.bin_dir().join(BUNDLE_BINARIES[2]);
    std::fs::write(&foreign, b"#!/bin/sh\necho someone else\n").expect("foreign");
    let error = settle_bundle(&fence, CommitDecision::NotCommitted).expect_err("refused");
    assert!(
        error.to_string().contains(&foreign.display().to_string()),
        "{error}"
    );
    assert_eq!(
        fx.installed(BUNDLE_BINARIES[0]),
        Some(new_binary(BUNDLE_BINARIES[0])),
        "nothing was restored"
    );
}

#[tokio::test]
async fn a_binary_missing_from_the_folder_is_put_back() {
    let (fx, fence) = crashed_at("settle-missing", ActivationFaultPoint::AfterSwap).await;
    std::fs::remove_file(fx.bin_dir().join(BUNDLE_BINARIES[1])).expect("remove");
    settle_bundle(&fence, CommitDecision::NotCommitted).expect("settle");
    fx.assert_all_old();
    assert_settled(&fx);
}

#[tokio::test]
async fn a_binary_that_was_not_installed_before_is_removed_on_rollback() {
    let fx = fixture("settle-new-member");
    let shim = BUNDLE_BINARIES[3];
    std::fs::remove_file(fx.bin_dir().join(shim)).expect("not installed");
    crash_at(&fx, ActivationFaultPoint::AfterSwap).await;
    assert_eq!(fx.journal().members[3].prev_sha256, None);
    assert_eq!(fx.installed(shim), Some(new_binary(shim)));
    settle_bundle(&own(&fx), CommitDecision::NotCommitted).expect("settle");
    assert_eq!(fx.installed(shim), None);
    assert_eq!(std::fs::read(&fx.binary).expect("akortd"), OLD_BINARY);
    assert_settled(&fx);
}

#[tokio::test]
async fn settling_needs_the_exclusive_locks() {
    let fx = fixture("settle-unlocked");
    crash_at(&fx, ActivationFaultPoint::AfterSwap).await;
    let fence = InstallFence::for_binary(&fx.binary).expect("fence");
    settle_bundle(&fence, CommitDecision::NotCommitted).expect_err("no lock is held");
    fx.assert_all_new();
}

#[tokio::test]
async fn a_journal_that_names_a_path_or_another_schema_is_refused() {
    let fx = fixture("journal-paths");
    crash_at(&fx, ActivationFaultPoint::AfterSwap).await;
    let path = fx.bin_dir().join(INSTALL_JOURNAL_FILE);
    let genuine: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    let escape = |name: &serde_json::Value| format!("../{}", name.as_str().expect("name"));
    let mut candidate = genuine.clone();
    candidate["members"][0]["candidate"] = escape(&genuine["members"][0]["candidate"]).into();
    let mut prev = genuine.clone();
    prev["members"][4]["prev"] = "/etc/passwd".into();
    let mut name = genuine.clone();
    name["members"][4]["name"] = "sub/akortd".into();
    let mut short = genuine.clone();
    short["members"].as_array_mut().expect("members").pop();
    let mut schema = genuine.clone();
    schema["schema_version"] = 2.into();
    let mut unknown = genuine.clone();
    unknown["extra"] = 1.into();
    for (case, body) in [candidate, prev, name, short, schema, unknown]
        .iter()
        .enumerate()
    {
        std::fs::write(&path, body.to_string()).expect("write");
        assert!(
            matches!(
                read_install_journal(fx.bin_dir()),
                Err(DaemonError::QuarantineRejected(_))
            ),
            "case {case}"
        );
        InstallFence::enter_within(&fx.binary, Duration::ZERO)
            .err()
            .expect("a boot refuses it too");
    }
}

#[test]
fn a_staged_name_is_one_exact_file_name() {
    let nonce = uuid::Uuid::now_v7();
    let good = format!(".akortd.candidate.{nonce}");
    assert!(is_staged_name(&good, "akortd", StagedKind::Candidate));
    for (file, binary, kind) in [
        (good.clone(), "akortd", StagedKind::Prev),
        (good.clone(), "akort-shim", StagedKind::Candidate),
        (format!("../{good}"), "akortd", StagedKind::Candidate),
        (format!("{good}/x"), "akortd", StagedKind::Candidate),
        (
            ".akortd.candidate.x".into(),
            "akortd",
            StagedKind::Candidate,
        ),
        (
            format!(".akortd.candidate.{}", nonce.simple()),
            "akortd",
            StagedKind::Candidate,
        ),
    ] {
        assert!(!is_staged_name(&file, binary, kind), "{file}");
    }
}

#[test]
fn a_sweep_deletes_only_staged_files_of_known_binaries() {
    let fx = fixture("sweep");
    let nonce = uuid::Uuid::now_v7();
    let leftovers = [
        format!(".akort-shim.candidate.{nonce}"),
        format!(".{DAEMON_BINARY_NAME}.artifact.{nonce}"),
        format!(".{DAEMON_BINARY_NAME}.prev.{nonce}.restore"),
    ];
    let kept = [
        format!(".other.candidate.{nonce}"),
        format!(".{DAEMON_BINARY_NAME}.candidate.not-a-uuid"),
        format!("{DAEMON_BINARY_NAME}.prev"),
    ];
    for name in leftovers.iter().chain(&kept) {
        std::fs::write(fx.bin_dir().join(name), b"x").expect("write");
    }
    let folder = format!(".{DAEMON_BINARY_NAME}.prev.{nonce}");
    std::fs::create_dir(fx.bin_dir().join(&folder)).expect("a folder with a staged name");
    sweep_leftovers(fx.bin_dir()).expect("sweep");
    let mut expected: Vec<String> = kept.into_iter().chain([folder]).collect();
    // The shim name differs on Windows, where its leftover is not a known one.
    if !BUNDLE_BINARIES.contains(&"akort-shim") {
        expected.push(leftovers[0].clone());
    }
    expected.sort();
    assert_eq!(fx.extra_files(), expected);
    fx.assert_all_old();

    std::fs::write(fx.bin_dir().join(INSTALL_JOURNAL_FILE), b"{}").expect("journal");
    sweep_leftovers(fx.bin_dir()).expect_err("never with a journal");
}
