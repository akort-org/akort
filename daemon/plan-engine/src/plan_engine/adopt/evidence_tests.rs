use akort_proto::v1;

use super::{UncommittedPaths, refuse_uncommitted, uncommitted_paths};

fn refused(status: &[u8], is_cut: bool) -> UncommittedPaths {
    let rejection = refuse_uncommitted(status, is_cut).expect_err("uncommitted");
    assert_eq!(rejection.code(), Some(v1::IssueCode::GateBlocked));
    uncommitted_paths(rejection.issue())
        .expect("names the files")
        .expect("readable list")
}

#[test]
fn the_refusal_names_every_uncommitted_path() {
    refuse_uncommitted(b"", false).expect("a clean folder");
    let found = refused(
        b"D  Map.tsx\0A  Map.txt\0 M a.rs\0?? new \"file\".txt\0",
        false,
    );
    assert!(found.is_complete());
    assert_eq!(
        found.listed,
        ["Map.tsx", "Map.txt", "a.rs", "new \"file\".txt"]
    );
    let kept_on_disk = refused(b"D  a.rs\0?? a.rs\0", false);
    assert_eq!(
        (kept_on_disk.listed, kept_on_disk.total),
        (vec!["a.rs".to_owned()], Some(1))
    );
    refuse_uncommitted(b"??\0", false).expect_err("a record without a path");
    assert!(uncommitted_paths(crate::error::not_found().issue()).is_none());
}

#[test]
fn a_refusal_that_cannot_name_every_path_says_so() {
    let many = |files: usize| -> String { (0..files).map(|n| format!("?? f{n}\0")).collect() };
    assert!(refused(many(200).as_bytes(), false).is_complete());
    let found = refused(many(201).as_bytes(), false);
    assert_eq!((found.listed.len(), found.total), (200, Some(201)));
    assert!(!found.is_complete());

    let fits = format!("?? {}\0?? b\0", "a".repeat(16_000));
    assert!(refused(fits.as_bytes(), false).is_complete());
    let long = format!("?? {}\0?? b\0", "a".repeat(16_384));
    let found = refused(long.as_bytes(), false);
    assert_eq!((found.listed, found.total), (vec!["b".to_owned()], Some(2)));

    let quotes: String = (0..200)
        .map(|n| format!("?? {n}{}\0", "\"".repeat(60)))
        .collect();
    let found = refused(quotes.as_bytes(), false);
    assert!(!found.is_complete(), "the limit is on the encoded list");
    let encoded = serde_json::json!(found.listed).to_string().len();
    assert!((16_000..=16_384).contains(&encoded), "{encoded}");

    let found = refused(b"?? \xff\0?? b\0", false);
    assert_eq!((found.listed, found.total), (vec!["b".to_owned()], Some(2)));

    let found = refused(b"?? a\0?? half-a-na", true);
    assert!(!found.is_complete());
    assert_eq!((found.listed, found.total), (vec!["a".to_owned()], None));
    assert!(refused(b"?? half-a-na", true).listed.is_empty());
}

#[cfg(unix)]
fn host_git(repo: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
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

#[cfg(unix)]
#[test]
fn a_pinned_head_does_not_follow_the_live_branch() {
    let root = std::env::temp_dir().join(format!("akort-adopt-pin-{}", uuid::Uuid::now_v7()));
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).expect("dir");
    let repo = std::fs::canonicalize(&repo).expect("canon");
    host_git(&repo, &["init", "-q", "-b", "main"]);
    host_git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let read = host_git(&repo, &["rev-parse", "HEAD"]);
    let sealed = root.join("sealed.git");
    super::build_sealed_git_dir(&sealed, &repo.join(".git"), &repo.join(".git")).expect("sealed");
    let sealed_arg = format!("--git-dir={}", sealed.display());
    let sealed_head = || host_git(&repo, &[sealed_arg.as_str(), "rev-parse", "HEAD"]);

    host_git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
    let live = host_git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(sealed_head(), live, "the refs are the live ones");
    super::pin_sealed_head(&sealed, &read).expect("pin");
    assert_eq!(sealed_head(), read);
    super::pin_sealed_head(&sealed, "ref: refs/heads/main").expect_err("only a commit id");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn contained_git_reads_the_sealed_folder_at_the_pinned_commit() {
    use std::sync::Arc;

    use crate::containment::ContainmentPolicy;
    use crate::mesh::clock::SystemBootClock;
    use crate::mesh::git::{ContainedGit, GitSandbox};
    use crate::mesh::{MeshRuntime, lane_process};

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

    let sealed = root.join("data/ro/sealed.git");
    super::build_sealed_git_dir(&sealed, &repo.join(".git"), &repo.join(".git")).expect("sealed");
    super::pin_sealed_head(&sealed, &head).expect("pin");
    let (scratch, ro_dir) = (root.join("data/scratch"), root.join("data/ro"));
    let git = ContainedGit::user_read(&sandbox, &sealed, &scratch, &ro_dir).with_work_tree(&repo);
    let args = [
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--no-renames",
    ];
    let status = git.run(&args).await.expect("status");
    assert!(status.success());
    let mut found = refused(&status.stdout, false).listed;
    found.sort();
    assert_eq!(found, ["Map.tsx", "Map.txt", "new file.txt"]);
    let _ = std::fs::remove_dir_all(&root);
}
