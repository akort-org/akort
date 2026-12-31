use std::process::Command;
use std::sync::Arc;

use crate::containment::ContainmentPolicy;
use crate::mesh::clock::SystemBootClock;
use crate::mesh::git::GitSandbox;
use crate::mesh::{MeshRuntime, lane_process};

fn host_git(repo: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(repo)
        .args(args)
        .output()
        .expect("host git");
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn adopt_evidence_runs_contained_git_and_keeps_both_rename_paths() {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = std::path::PathBuf::from(format!("/tmp/akad-{}", &id[id.len() - 8..]));
    for dir in ["state", "data/ro", "data/repo", "data/scratch"] {
        std::fs::create_dir_all(root.join(dir)).expect("dir");
    }
    let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
    let sandbox = GitSandbox::new(
        ContainmentPolicy::new(),
        &root.join("state"),
        lane_process::test_launcher(&runtime, crate::SHIM_ENTRY),
        runtime.clock().clone(),
    )
    .expect("sandbox");
    let repo = root.join("data/repo");
    host_git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Map.tsx"), "ui\n").expect("tsx");
    host_git(&repo, &["add", "-A"]);
    host_git(&repo, &["commit", "-q", "-m", "one"]);
    let head = host_git(&repo, &["rev-parse", "HEAD"]);
    host_git(&repo, &["mv", "Map.tsx", "Map.txt"]);
    std::fs::write(repo.join("new file.txt"), "x").expect("untracked");
    let read = |worktree: std::path::PathBuf| {
        let (sandbox, root) = (sandbox.clone(), root.clone());
        async move {
            super::read_adopt_evidence(
                &sandbox,
                &worktree,
                &root.join("data/scratch"),
                &root.join("data/ro"),
            )
            .await
        }
    };
    let evidence = read(repo.clone()).await.expect("evidence");
    assert_eq!(evidence.head_sha, head);
    assert_eq!(
        evidence.dirty_paths,
        ["Map.tsx", "Map.txt", "new file.txt"].map(String::from)
    );
    assert!(read(repo.join("missing")).await.is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn adopt_tree_fingerprint_aborts_during_enumeration_over_cap() {
    assert_eq!(super::MAX_ADOPT_TREE_ENTRIES, 65_536);
    let dir = std::env::temp_dir().join(format!("akort-tree-cap-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("dir");
    let canon = std::fs::canonicalize(&dir).expect("canon");
    for i in 0..256 {
        std::fs::write(canon.join(format!("f-{i:04}.txt")), b"x").expect("write");
    }
    let mut visited = 0usize;
    let err = super::worktree_tree_fingerprint_with_cap(&canon, 64, &mut visited)
        .expect_err("must abort over cap");
    assert_eq!(
        err.issue().code,
        Some(akort_proto::v1::IssueCode::InvalidArgument as i32)
    );
    assert_eq!(
        visited, 65,
        "must abort immediately on entry cap+1 during enumeration before reading or sorting remaining entries"
    );
    let _ = std::fs::remove_dir_all(&canon);
}

#[tokio::test]
async fn adopt_fence_failed_setup_cleans_up_weak_slot() {
    let dir = std::env::temp_dir().join(format!("akort-fence-fail-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("dir");
    let canon = std::fs::canonicalize(&dir).expect("canon");
    let missing_git = canon.join("does-not-exist-git");
    let err = super::acquire_adopt_workspace_fence_with_git(&canon, Some(&missing_git), None)
        .await
        .expect_err("watch setup on missing git_dir must fail");
    assert_eq!(
        err.issue().code,
        Some(akort_proto::v1::IssueCode::Unsupported as i32)
    );
    assert!(
        !super::adopt_fence_slot_present(&canon),
        "failed fence setup must immediately drop slot and remove weak map entry"
    );
    let _ = std::fs::remove_dir_all(&canon);
}
