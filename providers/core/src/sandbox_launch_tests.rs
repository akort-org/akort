use std::path::PathBuf;

use super::*;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("akort-sandbox-launch-{}", uuid::Uuid::now_v7()));
        for name in ["work", "bin", "state/agent-sockets/agent-1"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        Self(std::fs::canonicalize(dir).unwrap())
    }

    fn program(&self, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = self.0.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn sandbox(&self) -> WorkerSandboxSpec {
        WorkerSandboxSpec::new(
            "agent-1",
            self.0.join("work"),
            self.0.join("state/agent-sockets/agent-1"),
        )
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_program_is_visible_only_when_its_name_and_its_file_are_mounted() {
    let dir = Dir::new();
    let policy = ContainmentPolicy::new();
    let sandbox = dir.sandbox();
    let hidden = dir.program("bin/claude");
    let seen = |sandbox: &WorkerSandboxSpec, path: &Path| {
        hidden_program(&policy, sandbox, path).unwrap().is_none()
    };

    assert!(seen(&sandbox, Path::new("/bin/sh")));
    assert!(seen(&sandbox, &dir.program("work/claude")));
    assert!(!seen(&sandbox, &hidden));
    assert!(seen(
        &sandbox.clone().with_allowed_ro_path(&hidden),
        &hidden
    ));
    assert!(seen(&sandbox.clone().with_cli_program(&hidden), &hidden));
    let link = dir.0.join("claude");
    std::os::unix::fs::symlink("/bin/sh", &link).unwrap();
    assert!(!seen(&sandbox, &link), "the name itself is not there");
    assert!(seen(&sandbox.clone().with_cli_program(&link), &link));
    let inside = dir.0.join("work/linked");
    std::os::unix::fs::symlink(&hidden, &inside).unwrap();
    assert!(!seen(&sandbox, &inside), "the link leads out");
}

#[test]
fn a_cli_the_sandbox_will_not_mount_is_refused_with_the_reason() {
    let dir = Dir::new();
    let policy = ContainmentPolicy::new();
    if let Err(error) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!("bubblewrap unavailable: {error}"));
        return;
    }
    let hidden = dir.program("bin/claude");
    let sandbox = dir.sandbox().with_cli_program(&hidden);
    assert_eq!(
        refuse_hidden_program("claude", &policy, &sandbox, &hidden),
        Ok(())
    );
    let in_state = dir.program("state/claude");
    let sandbox = dir.sandbox().with_cli_program(&in_state);
    let refused = refuse_hidden_program("claude", &policy, &sandbox, &in_state);
    assert!(
        matches!(&refused, Err(PoolError::NeverRan(reason)) if reason.to_string().contains("overlaps daemon state dir")),
        "{refused:?}"
    );
}

#[test]
fn a_hidden_program_is_refused_with_its_path_and_a_remedy() {
    let dir = Dir::new();
    let policy = ContainmentPolicy::new();
    if let Err(error) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!("bubblewrap unavailable: {error}"));
        return;
    }
    let hidden = dir.program("bin/claude");
    let on_path = |path: String| dir.sandbox().with_extra_env("PATH", path);
    let bin = dir.0.join("bin").display().to_string();
    for (sandbox, program) in [
        (dir.sandbox(), hidden.as_path()),
        (on_path(bin.clone()), Path::new("claude")),
    ] {
        let refused = refuse_hidden_program("claude", &policy, &sandbox, program);
        let Err(PoolError::NeverRan(reason @ NotRun::Hidden { .. })) = refused else {
            panic!("{refused:?}");
        };
        let reason = reason.to_string();
        assert!(
            reason.contains(&hidden.display().to_string()) && reason.contains("Install it"),
            "{reason}"
        );
    }
    let work = dir.program("work/claude");
    let both = format!("{bin}:{}", work.parent().unwrap().display());
    assert_eq!(
        refuse_hidden_program("claude", &policy, &on_path(both), Path::new("claude")),
        Ok(())
    );
    let missing = policy.with_bwrap_binary("/nonexistent/bwrap");
    assert_eq!(
        refuse_hidden_program("claude", &missing, &dir.sandbox(), &hidden),
        Ok(()),
        "without a sandbox the launch path decides"
    );
}

#[test]
fn a_failed_launch_is_a_refusal_or_proof_that_nothing_ran() {
    let died = ContainmentError::LaunchRefused {
        reason: "worker exited before signalling readiness".into(),
    };
    assert!(matches!(
        contained_launch_error("codex", died),
        PoolError::NeverRan(reason) if reason.to_string().contains("before signalling readiness")
    ));
    assert!(matches!(
        contained_launch_error("codex", ContainmentError::Io(NotFound.into())),
        PoolError::LaunchRefused(_)
    ));
}

#[test]
fn only_the_launchers_shell_counts_as_a_failed_exec() {
    assert!(is_launcher_complaint(
        "--: line 1: /x/claude: No such file or directory"
    ));
    assert!(is_launcher_complaint("--: 1: exec: /x/claude: not found"));
    assert!(!is_launcher_complaint("Error: bad key sk-secret"));
    assert!(!is_launcher_complaint("bwrap: sk-secret"));
    assert!(is_exec_failure(126) && is_exec_failure(127));
    assert!(!is_exec_failure(0) && !is_exec_failure(1));
}
