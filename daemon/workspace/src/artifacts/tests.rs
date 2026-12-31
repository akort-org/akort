// SPDX-License-Identifier: AGPL-3.0-only

use std::os::fd::AsFd;
use std::path::Path;

use sha2::{Digest, Sha256};
use tonic::Code;

use super::{
    open_root_nofollow_from, read_store_blob, read_store_blob_bytes_from, write_artifact_blob,
};
use crate::harness::session_store::test_support::TempDir;

fn read_store_blob_from(
    base: std::os::fd::BorrowedFd<'_>,
    store_root: &Path,
    store_segments: &[&str],
    digest_hex: &str,
) -> Result<Vec<u8>, tonic::Status> {
    Ok(read_store_blob_bytes_from(
        base,
        store_root,
        store_segments,
        digest_hex,
    )?)
}

#[test]
fn relative_store_root_opens_with_nofollow_and_blocks_parent_traversal_and_symlinks() {
    // CWD-relative directory opens cleanly without requiring an absolute path.
    assert!(open_root_nofollow_from(rustix::fs::CWD, Path::new("src")).is_ok());
    assert!(open_root_nofollow_from(rustix::fs::CWD, Path::new("./src")).is_ok());
    assert_eq!(
        tonic::Status::from(
            open_root_nofollow_from(rustix::fs::CWD, Path::new("../akort-daemon")).unwrap_err()
        )
        .code(),
        Code::PermissionDenied
    );

    let base = TempDir::new("artifact-rel-root");
    let manifests = base.0.join("rel/manifests/sha256");
    std::fs::create_dir_all(&manifests).expect("create relative manifest store");
    let payload = b"relative-root manifest payload".to_vec();
    let sha = hex::encode(Sha256::digest(&payload));
    std::fs::write(manifests.join(&sha), &payload).expect("write manifest");

    let base_dir = std::fs::File::open(&base.0).expect("open temp base");
    let read = read_store_blob_from(
        base_dir.as_fd(),
        Path::new("rel/manifests"),
        &["sha256"],
        &sha,
    )
    .expect("relative store root must read verified blob");
    assert_eq!(read, payload);

    // Parent traversal in a relative root is refused.
    let parent_err = read_store_blob_from(
        base_dir.as_fd(),
        Path::new("rel/../rel/manifests"),
        &["sha256"],
        &sha,
    )
    .unwrap_err();
    assert_eq!(parent_err.code(), Code::PermissionDenied);

    // Symlink inside a relative root path is refused without following.
    std::os::unix::fs::symlink(base.0.join("rel"), base.0.join("sym-rel"))
        .expect("create relative symlink");
    let sym_err = read_store_blob_from(
        base_dir.as_fd(),
        Path::new("sym-rel/manifests"),
        &["sha256"],
        &sha,
    )
    .unwrap_err();
    assert_eq!(sym_err.code(), Code::PermissionDenied);
}

#[test]
fn store_blob_round_trips_and_rewrites_identical_content() {
    let state = TempDir::new("artifact-store-write");
    let payload = b"design snapshot".to_vec();
    let hex = write_artifact_blob(&state.0, &payload).expect("first write");
    assert_eq!(
        write_artifact_blob(&state.0, &payload).expect("same content"),
        hex
    );
    let read = read_store_blob(&state.0, &["artifacts", "sha256"], &hex).expect("read back");
    assert_eq!(read, payload);
    let leftovers = std::fs::read_dir(state.0.join("artifacts/sha256"))
        .expect("store dir")
        .filter(|entry| {
            entry
                .as_ref()
                .is_ok_and(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        })
        .count();
    assert_eq!(leftovers, 0, "no temp files survive a successful write");
}

#[test]
fn store_blob_refuses_a_symlinked_store_without_writing_through_it() {
    let state = TempDir::new("artifact-store-symlink");
    let outside = TempDir::new("artifact-store-outside");
    std::os::unix::fs::symlink(&outside.0, state.0.join("artifacts")).expect("symlink");
    let err = write_artifact_blob(&state.0, b"payload").expect_err("symlinked store");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(
        !outside.0.join("sha256").exists(),
        "nothing may be created inside the symlink target"
    );
    assert_eq!(std::fs::read_dir(&outside.0).expect("outside").count(), 0);
}

#[test]
fn store_blob_rejects_an_empty_state_dir_without_touching_cwd() {
    let before = Path::new("artifacts").exists();
    let err = write_artifact_blob(Path::new(""), b"payload").expect_err("empty state dir");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(Path::new("artifacts").exists(), before);
}
