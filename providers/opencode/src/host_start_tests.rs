use serde_json::json;

use super::*;
use crate::home_tests::TestEnv;

#[test]
fn t37_a_bad_checkout_folder_refuses_the_launch_and_names_the_variable() {
    let env = TestEnv::new("opencode-t37");
    std::fs::create_dir_all(&env.state).unwrap();
    let mounts = |value: String| {
        let env_vars = BTreeMap::from([(ENV_CHECKOUT_RW_DIRS.to_owned(), value)]);
        checkout_mounts(&env_vars, &env.state)
    };
    let list = |path: &Path| json!([path]).to_string();
    for bad in [
        "not json".to_owned(),
        "{}".to_owned(),
        json!(["relative"]).to_string(),
        list(&env.root.join("missing")),
        list(&env.state),
        list(&env.root),
    ] {
        let refused = mounts(bad.clone());
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains(ENV_CHECKOUT_RW_DIRS)),
            "{bad}: {refused:?}"
        );
    }
    assert_eq!(mounts(list(&env.user)), Ok(vec![env.user.clone()]));
    assert_eq!(checkout_mounts(&BTreeMap::new(), &env.state), Ok(vec![]));
}

#[test]
fn a_shared_host_shows_attachments_only_without_a_sandbox() {
    let stamp = AccountStamp {
        generation: 3,
        credential_epoch: 1,
    };
    let start = HostStart::shared(Some(stamp), true);
    let text = serde_json::to_string(&start).unwrap();
    let read: HostStart = serde_json::from_str(&text).unwrap();
    assert!(read.attachments_readable());
    assert_eq!(read.account(), Some(stamp));
    let start = HostStart::shared(None, false);
    assert!(!start.attachments_readable());
    assert_eq!(start.account(), None);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn t36_git_works_in_a_linked_worktree_inside_the_real_sandbox() {
    use std::process::Stdio;

    const BOUND: Duration = Duration::from_secs(30);
    let policy = ContainmentPolicy::new();
    if let Err(reason) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!(
            "no sandbox on this host: {reason}"
        ));
        return;
    }
    let env = TestEnv::new("opencode-t36");
    let (main, linked) = (env.root.join("main"), env.root.join("linked"));
    std::fs::create_dir_all(&env.state).unwrap();
    std::fs::create_dir(&main).unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .arg("-C")
            .arg(&main)
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}: {done:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    git(&["worktree", "add", "-q", linked.to_str().unwrap()]);

    let runtime_home = home::prepare_agent_runtime_home(&env.state, "a1", "acct", &[]).unwrap();
    let serve = ProcessServe::with_config(env.cfg(BTreeMap::new()), Arc::new(ProcfsHost));
    let sandbox = serve
        .sandbox(
            &AgentServe {
                agent_id: "a1",
                instance_id: "inst-git",
                worktree: &linked,
                workdir: &env.root,
                runtime_home: &runtime_home,
                port: 1,
                password: "pw",
                env: &BTreeMap::new(),
                mcp_endpoint: None,
                checkout_dirs: &[main.join(".git")],
            },
            &[],
            None,
        )
        .unwrap();
    let script = "set -e; cd \"$1\"; git status; echo new > file; git add file; \
        git -c user.name=t -c user.email=t@example.invalid commit -q -m second; git log --oneline > log";
    let args = ["-c", script, "sh", linked.to_str().unwrap()];
    let errors = env.root.join("errors");
    let io = SpawnIo {
        stdin: Stdio::null(),
        stdout: Stdio::null(),
        stderr: std::fs::File::create(&errors).unwrap().into(),
    };
    let launched = spawn_contained(&policy, &sandbox, Path::new("/bin/sh"), &args, io).unwrap();
    let ready = tokio::time::timeout(BOUND, launched.ready_async()).await;
    let mut launched = ready.expect("the sandbox starts").unwrap();
    let ended = tokio::time::timeout(BOUND, launched.child.wait()).await;
    let status = ended.expect("git ends").unwrap();
    let errors = std::fs::read_to_string(errors).unwrap();
    assert!(status.success(), "{status:?}: {errors}");
    let log = std::fs::read_to_string(linked.join("log")).unwrap();
    assert!(log.contains("second") && log.contains("first"), "{log}");
}
