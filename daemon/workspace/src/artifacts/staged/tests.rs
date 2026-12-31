// SPDX-License-Identifier: AGPL-3.0-only

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use super::*;
use crate::artifacts::{MAX_FETCH_ARTIFACT_BYTES, read_artifact_blob, write_artifact_blob};
use crate::error::{Rejection, revision_conflict};
use crate::harness::session_store::test_support::TempDir;
use crate::state::DaemonState;
use crate::storage::run_detached;

const DESIGN: &[u8] = b"design bundle";

fn folder(state: &TempDir) -> PathBuf {
    state.0.join("artifacts").join("sha256")
}

/// What lies in the store, by kind and sorted.
fn files(state: &TempDir) -> Vec<&'static str> {
    let mut kinds: Vec<_> = std::fs::read_dir(folder(state))
        .expect("store folder")
        .map(|entry| {
            let name = entry.expect("entry").file_name();
            let name = name.to_str().expect("utf-8 name");
            if name.starts_with(CLAIM_PREFIX) {
                "claim"
            } else if name.starts_with(STAGE_PREFIX) {
                "data"
            } else if name.starts_with(TEMP_PREFIX) {
                "temp"
            } else {
                "blob"
            }
        })
        .collect();
    kinds.sort_unstable();
    kinds
}

fn stage(state: &TempDir) -> StagedBlob {
    stage_artifact_blob(&state.0, DESIGN).expect("stage")
}

/// One transaction that ends with `decision` after `body`.
fn transact(body: impl FnOnce(&mut Tx), decision: Result<(), Rejection>) -> Result<(), Rejection> {
    run_detached(
        &mut DaemonState::default(),
        "env",
        chrono::Utc::now(),
        |tx| {
            body(tx);
            decision
        },
    )
    .expect("ledger")
}

fn publish_then_roll_back(blob: StagedBlob) {
    let refused = transact(
        |tx| blob.publish(tx).expect("publish"),
        Err(revision_conflict(1)),
    );
    assert!(refused.is_err());
}

fn settle(state: &TempDir, rows: &[&str]) -> ClaimReport {
    settle_claims(&state.0, |digest| rows.contains(&digest)).expect("settle")
}

#[test]
fn an_unpublished_blob_leaves_nothing() {
    let state = TempDir::new("staged-dropped");
    let blob = stage(&state);
    assert_eq!(files(&state), ["claim", "data"]);
    drop(blob);
    assert!(files(&state).is_empty());

    let blob = stage(&state);
    let refused = transact(move |_| drop(blob), Err(revision_conflict(1)));
    assert!(refused.is_err());
    assert!(files(&state).is_empty(), "refused before it was published");
}

#[test]
fn bytes_the_store_cannot_take_are_refused_before_a_folder_is_made() {
    let state = TempDir::new("staged-refused");
    let oversize = vec![0; usize::try_from(MAX_FETCH_ARTIFACT_BYTES).expect("cap") + 1];
    let error = stage_artifact_blob(&state.0, &oversize).expect_err("too large");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!state.0.join("artifacts").exists());
    let error = stage_artifact_blob(Path::new(""), DESIGN).expect_err("no state folder");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn an_accepted_blob_loses_its_claim_at_the_commit() {
    let state = TempDir::new("staged-accepted");
    let blob = stage(&state);
    let digest = blob.sha256().to_owned();
    let accepted = transact(
        |tx| {
            blob.publish(tx).expect("publish");
            assert_eq!(files(&state), ["blob", "claim"], "claimed until the commit");
        },
        Ok(()),
    );
    assert!(accepted.is_ok());
    assert_eq!(files(&state), ["blob"]);
    assert_eq!(read_artifact_blob(&state.0, &digest).expect("read"), DESIGN);
    assert_eq!(settle(&state, &[]), ClaimReport::default());
    assert_eq!(files(&state), ["blob"], "only a claim makes a blob suspect");
}

#[test]
fn a_blob_whose_transaction_fails_is_settled_by_its_rows() {
    for has_row in [false, true] {
        let state = TempDir::new("staged-failed");
        let blob = stage(&state);
        let digest = blob.sha256().to_owned();
        publish_then_roll_back(blob);
        assert_eq!(files(&state), ["blob", "claim"]);

        let named = [digest.as_str()];
        let rows = if has_row { &named[..] } else { &[] };
        let report = settle(&state, rows);
        assert_eq!(
            (report.confirmed, report.reclaimed),
            (usize::from(has_row), usize::from(!has_row))
        );
        assert_eq!(files(&state), vec!["blob"; usize::from(has_row)]);
        assert_eq!(settle(&state, rows), ClaimReport::default());
    }
}

#[test]
fn a_panic_on_the_writer_keeps_the_claim() {
    let state = TempDir::new("staged-panic");
    let blob = stage(&state);
    let result = catch_unwind(AssertUnwindSafe(|| {
        transact(
            |tx| {
                blob.publish(tx).expect("publish");
                panic!("the writer dies");
            },
            Ok(()),
        )
    }));
    assert!(result.is_err());
    assert_eq!(files(&state), ["blob", "claim"]);
}

#[test]
fn a_start_after_a_kill_leaves_only_blobs_with_a_row() {
    let state = TempDir::new("staged-killed-early");
    std::mem::forget(stage(&state));
    assert_eq!(files(&state), ["claim", "data"], "killed after staging");
    let report = settle(&state, &[]);
    assert_eq!((report.reclaimed, report.leftovers), (1, 1));
    assert!(files(&state).is_empty());

    let state = TempDir::new("staged-killed-renamed");
    publish_then_roll_back(stage(&state));
    assert_eq!(files(&state), ["blob", "claim"], "killed after the rename");
    assert_eq!(settle(&state, &[]).reclaimed, 1);
    assert!(files(&state).is_empty());

    let state = TempDir::new("staged-killed-committed");
    let blob = stage(&state);
    let (digest, claim) = (blob.sha256().to_owned(), blob.claim.name.clone());
    assert!(transact(|tx| blob.publish(tx).expect("publish"), Ok(())).is_ok());
    std::fs::write(folder(&state).join(claim), b"").expect("the claim was not deleted yet");
    assert_eq!(settle(&state, &[&digest]).confirmed, 1);
    assert_eq!(files(&state), ["blob"]);
    assert_eq!(read_artifact_blob(&state.0, &digest).expect("read"), DESIGN);
}

#[test]
fn a_blob_that_gets_no_final_name_is_cleaned_up_at_the_next_start() {
    let state = TempDir::new("staged-rename-fails");
    let blob = stage(&state);
    let in_the_way = folder(&state).join(blob.sha256());
    std::fs::create_dir(&in_the_way).expect("folder in the way");
    let refused = transact(
        |tx| {
            blob.publish(tx).expect_err("a folder has the final name");
        },
        Err(revision_conflict(1)),
    );
    assert!(refused.is_err());
    std::fs::remove_dir(&in_the_way).expect("still an empty folder");
    assert_eq!(files(&state), ["claim", "data"]);

    std::fs::create_dir(&in_the_way).expect("folder in the way");
    let report = settle(&state, &[]);
    assert_eq!((report.reclaimed, report.unsettled), (1, 0));
    std::fs::remove_dir(&in_the_way).expect("not ours to delete");
    assert!(files(&state).is_empty());
}

#[test]
fn a_start_clears_unfinished_files_and_nothing_else() {
    let state = TempDir::new("staged-leftovers");
    let digest = write_artifact_blob(&state.0, DESIGN).expect("blob");
    for name in [
        format!("{STAGE_PREFIX}00-{digest}"),
        format!("{TEMP_PREFIX}1-00"),
        format!("{CLAIM_PREFIX}not-a-digest"),
        "notes".to_owned(),
    ] {
        std::fs::write(folder(&state).join(name), b"x").expect("plant");
    }
    let report = settle(&state, &[]);
    assert_eq!(
        report,
        ClaimReport {
            leftovers: 2,
            ..ClaimReport::default()
        }
    );
    assert_eq!(files(&state), ["blob", "blob", "claim"]);
}

#[test]
fn settling_an_unused_store_creates_nothing() {
    let state = TempDir::new("staged-unused");
    assert_eq!(settle(&state, &[]), ClaimReport::default());
    assert!(!state.0.join("artifacts").exists());
}

#[cfg(unix)]
#[test]
fn a_linked_store_is_neither_staged_into_nor_settled() {
    let state = TempDir::new("staged-linked");
    let outside = TempDir::new("staged-linked-outside");
    drop(stage(&outside));
    let claim = folder(&outside).join(format!("{CLAIM_PREFIX}00-{}", "a".repeat(64)));
    std::fs::write(&claim, b"").expect("plant");
    std::os::unix::fs::symlink(outside.0.join("artifacts"), state.0.join("artifacts"))
        .expect("link");
    let error = stage_artifact_blob(&state.0, DESIGN).expect_err("linked store");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    let error = settle_claims(&state.0, |_| false).expect_err("linked store");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(claim.exists());
}

#[cfg(unix)]
#[test]
fn every_folder_and_file_is_synced_before_the_commit() {
    use crate::artifacts::store_dir::recorder;

    let state = TempDir::new("staged-durable");
    recorder::take();
    for new_folders in [true, false] {
        let blob = stage(&state);
        let (digest, claim) = (blob.sha256().to_owned(), blob.claim.name.clone());
        let data = blob.data.name.clone();
        let mut before_commit = Vec::new();
        let accepted = transact(
            |tx| {
                blob.publish(tx).expect("publish");
                before_commit = recorder::take();
            },
            Ok(()),
        );
        assert!(accepted.is_ok());
        let expected = [
            (new_folders, "create artifacts".to_owned()),
            (true, "sync state".to_owned()),
            (new_folders, "create sha256".to_owned()),
            (true, "sync artifacts".to_owned()),
            (true, "sync sha256".to_owned()),
            (true, format!("write and sync {claim}")),
            (true, format!("write and sync {data}")),
            (true, "sync sha256".to_owned()),
            (true, format!("rename {data} to {digest}")),
            (true, "sync sha256".to_owned()),
        ];
        let expected: Vec<_> = expected
            .into_iter()
            .filter_map(|(happens, operation)| happens.then_some(operation))
            .collect();
        assert_eq!(before_commit, expected, "new folders: {new_folders}");
    }

    write_artifact_blob(&state.0, b"an upload").expect("write");
    let direct = recorder::take();
    assert_eq!(
        direct[..3],
        ["sync state", "sync artifacts", "sync sha256"],
        "a direct write opens the store the same way"
    );
    assert_eq!(direct.last().map(String::as_str), Some("sync sha256"));
}
