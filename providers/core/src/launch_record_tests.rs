use akort_daemon_kernel::test_support::TempDir;
use akort_provider_types::launch_env::ENV_CHECKOUT_FENCE;

use super::*;

fn spec(cwd: &Path, extra: &[&Path], fence: Option<&str>) -> LaunchSpec {
    let mut spec = LaunchSpec {
        cwd: cwd.to_owned(),
        ..LaunchSpec::default()
    };
    spec.env.insert(
        ENV_CHECKOUT_RW_DIRS.into(),
        serde_json::to_string(extra).unwrap(),
    );
    if let Some(fence) = fence {
        spec.env.insert(ENV_CHECKOUT_FENCE.into(), fence.into());
    }
    spec
}

fn refusal(spec: &LaunchSpec) -> String {
    match LaunchRecord::capture(spec, true) {
        Err(PoolError::LaunchRefused(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_record_names_the_worktree_first_by_its_canonical_path_and_survives_json() {
    let root = TempDir::new("launch-record");
    let (work, git) = (root.0.join("work"), root.0.join("git"));
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&git).unwrap();
    let link = root.0.join("link");
    std::os::unix::fs::symlink(&work, &link).unwrap();
    let mut spec = spec(&link, &[&git], Some("agent-1:3"));
    let bare = LaunchRecord::capture(&spec, false).unwrap();
    assert_eq!(bare.account(), None);
    spec.account = Some(AccountStamp {
        generation: 7,
        credential_epoch: 2,
    });

    let record = LaunchRecord::capture(&spec, true).unwrap();
    let paths: Vec<_> = record.folders.iter().map(|f| f.path.clone()).collect();
    assert_eq!(
        paths,
        [work.canonicalize().unwrap(), git.canonicalize().unwrap()]
    );
    assert_eq!(record.account(), spec.account);
    assert!(record.attachments_readable);
    assert_eq!(
        bare.stale_mounts(&record),
        None,
        "account numbers and attachments are not mounts"
    );
    let json = serde_json::to_string(&record).unwrap();
    assert_eq!(serde_json::from_str::<LaunchRecord>(&json).unwrap(), record);
}

#[test]
fn another_fence_folder_or_a_recreated_folder_is_stale() {
    let root = TempDir::new("launch-record-stale");
    let (work, git) = (root.0.join("work"), root.0.join("git"));
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&git).unwrap();
    let started = LaunchRecord::capture(&spec(&work, &[&git], Some("a:1")), true).unwrap();
    let stale = |spec: &LaunchSpec| {
        started
            .stale_mounts(&LaunchRecord::capture(spec, true).unwrap())
            .unwrap_or_default()
    };
    assert!(stale(&spec(&work, &[&git], Some("a:2"))).contains("a:2"));
    assert!(stale(&spec(&work, &[&git], None)).contains("none"));
    assert!(stale(&spec(&work, &[], Some("a:1"))).contains("folders"));
    assert!(stale(&spec(&git, &[&work], Some("a:1"))).contains("git"));

    // Keeping the old folder alive under another name stops its inode from being reused.
    std::fs::rename(&work, root.0.join("old")).unwrap();
    std::fs::create_dir(&work).unwrap();
    assert!(stale(&spec(&work, &[&git], Some("a:1"))).contains("replaced"));
}

#[test]
fn an_unusable_folder_or_list_is_refused_by_name() {
    let root = TempDir::new("launch-record-refused");
    let file = root.0.join("file");
    std::fs::write(&file, "x").unwrap();
    let missing = root.0.join("missing");

    let reason = refusal(&spec(&missing, &[], None));
    assert!(reason.contains("worktree") && reason.contains("missing"));
    assert!(refusal(&spec(&file, &[], None)).contains("not a folder"));
    assert!(refusal(&LaunchSpec::default()).contains("absolute"));

    let reason = refusal(&spec(&root.0, &[&missing], None));
    assert!(reason.contains(ENV_CHECKOUT_RW_DIRS) && reason.contains("missing"));
    let mut broken = spec(&root.0, &[], None);
    broken
        .env
        .insert(ENV_CHECKOUT_RW_DIRS.into(), "not-json".into());
    assert!(refusal(&broken).contains(ENV_CHECKOUT_RW_DIRS));
}
