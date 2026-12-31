use std::sync::Arc;

use super::*;

pub(in super::super) fn fake_tools() -> Arc<Tools> {
    let tool = |name: &str| Path::new("/t").join(name);
    Arc::new(Tools {
        systemd_run: tool("systemd-run"),
        systemctl: tool("systemctl"),
        sh: tool("sh"),
        sed: tool("sed"),
        grep: tool("grep"),
        mkdir: tool("mkdir"),
        cat: tool("cat"),
        sleep: tool("sleep"),
        runtime_dir: "/run/user/7".into(),
    })
}

#[test]
fn a_delegated_root_turns_limits_off() {
    let unavailable = run(Path::new("/"), true).err().unwrap();
    assert_eq!(unavailable.step, "delegation");
    assert_eq!(unavailable.detail, "--cgroup-delegated is in use");
}

#[cfg(not(target_os = "linux"))]
#[test]
fn other_platforms_have_no_limits() {
    assert_eq!(run(Path::new("/"), false).err().unwrap().step, "platform");
}

#[test]
fn old_or_unknown_systemd_is_refused() {
    assert_eq!(
        check_systemd_version("systemd 254 (254.5-1-arch)\n+PAM"),
        Ok(())
    );
    assert_eq!(check_systemd_version("systemd 257.1\n"), Ok(()));
    let old = check_systemd_version("systemd 253 (253.4)\n").unwrap_err();
    assert_eq!(old, "systemd 253 is too old, it needs 254");
    assert!(check_systemd_version("").is_err());
    assert!(check_systemd_version("systemd next\n").is_err());
}

#[test]
fn the_pool_leaves_room_for_everything_else() {
    const GIB: u64 = 1 << 30;
    assert_eq!(pool_bytes(64 * GIB), 56 * GIB);
    assert_eq!(pool_bytes(16 * GIB), 12 * GIB);
    assert_eq!(pool_bytes(2 * GIB), 0);
    let meminfo = "MemTotal:       64881234 kB\nMemFree:  1 kB\n";
    assert_eq!(parse_ram(meminfo), Some(64_881_234 * 1024));
    assert_eq!(parse_ram("MemFree: 1 kB\n"), None);
}

#[test]
fn only_plain_paths_go_into_the_script() {
    assert!(is_script_safe(Path::new(
        "/nix/store/0a-gnused-4.9/bin/sed"
    )));
    for path in ["sed", "/a b/sed", "/a$b/sed", "/a;b/sed", "/a'b/sed"] {
        assert!(!is_script_safe(Path::new(path)), "{path}");
    }
}

#[cfg(target_os = "linux")]
pub(in super::super) use with_systemd::real_host;

#[cfg(target_os = "linux")]
mod with_systemd {
    use std::time::{Duration, Instant};

    use uuid::Uuid;

    use super::super::super::slices::Names;
    use super::super::host;
    use super::*;

    /// The tools and the user manager's group, or `None` with a skip line where limits cannot work.
    /// `AKORT_REQUIRE_CGROUPS=1` turns the skip into a failure.
    pub(in super::super::super) fn real_host() -> Option<(Arc<Tools>, PathBuf)> {
        match run(&std::env::temp_dir(), false) {
            Ok(support) => {
                let manager = support.tools.manager_group(Duration::from_secs(5)).unwrap();
                Some((support.tools, manager))
            }
            Err(unavailable) => {
                let required = std::env::var_os("AKORT_REQUIRE_CGROUPS").is_some_and(|v| v == "1");
                assert!(!required, "AKORT_REQUIRE_CGROUPS=1: {unavailable}");
                eprintln!("skipped: {unavailable}");
                None
            }
        }
    }

    #[test]
    fn a_missing_tool_is_named() {
        let error = host::find_tool(&["/usr/bin".into()], "akort-no-such-tool").unwrap_err();
        assert!(error.contains("akort-no-such-tool"));
    }

    #[test]
    fn the_probe_passes_in_time_and_leaves_nothing() {
        let started = Instant::now();
        let Some((tools, manager)) = real_host() else {
            return;
        };
        assert!(started.elapsed() < Duration::from_secs(6));
        let names = Names::new(Path::new(&format!("/test/{}", Uuid::now_v7())));
        host::exercise(&tools, &names, &manager, Instant::now()).unwrap();
        assert_nothing_left(&names, &tools, &manager);
    }

    #[test]
    fn a_failing_step_is_named_and_leaves_nothing() {
        let Some((tools, manager)) = real_host() else {
            return;
        };
        let broken = |change: fn(&mut Tools)| {
            let mut tools = (*tools).clone();
            change(&mut tools);
            Arc::new(tools)
        };
        let cases: [(&str, Arc<Tools>); 3] = [
            (
                "limits",
                broken(|tools| tools.systemctl = "/bin/false".into()),
            ),
            (
                "scope",
                broken(|tools| tools.systemd_run = "/bin/false".into()),
            ),
            ("scope", broken(|tools| tools.mkdir = "/bin/false".into())),
        ];
        for (step, broken) in cases {
            let names = Names::new(Path::new(&format!("/test/{}", Uuid::now_v7())));
            let failed = host::exercise(&broken, &names, &manager, Instant::now()).unwrap_err();
            assert_eq!(failed.step, step, "{failed}");
            assert_nothing_left(&names, &tools, &manager);
        }
    }

    fn assert_nothing_left(names: &Names, tools: &Tools, manager: &Path) {
        let manager = manager.strip_prefix("/").unwrap();
        let root = Path::new(CGROUP_ROOT).join(manager).join(names.root());
        assert!(!root.exists(), "{} is left", root.display());
        let settings = tools.runtime_dir.join("systemd/user.control");
        let own = format!("{}.d", names.own("probe"));
        assert!(!settings.join(own).exists(), "the slice settings are left");
    }
}
