use std::os::unix::fs::PermissionsExt;

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("akort-cli-path-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_executable(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn launchd_path_on_macos_is_extended_with_existing_dirs_and_login_shell() {
    let dir = TempDir::new();
    let home = dir.0.join("home");
    let present = [
        home.join(".local/bin"),
        home.join(".claude/local"),
        home.join(".opencode/bin"),
        home.join(".bun/bin"),
    ];
    for folder in &present {
        std::fs::create_dir_all(folder).unwrap();
    }
    let absent = [home.join(".volta/bin"), home.join(".npm-global/bin")];
    let shell_extra = dir.0.join("shell/bin");
    std::fs::create_dir_all(&shell_extra).unwrap();
    let shell_path = std::env::join_paths([
        shell_extra.as_path(),
        Path::new("/usr/bin"),
        Path::new("relative/ignored"),
    ])
    .unwrap();

    let resolved = resolve_cli_path(
        true,
        Some(OsStr::new(LAUNCHD_DEFAULT_PATH)),
        Some(&home),
        || Some(shell_path),
    );
    let entries: Vec<PathBuf> = std::env::split_paths(resolved.path.as_deref().unwrap()).collect();

    for base in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        assert!(entries.contains(&PathBuf::from(base)), "missing {base}");
    }
    for folder in &present {
        assert!(entries.contains(folder), "missing {}", folder.display());
        assert!(resolved.added.contains(folder));
    }
    for folder in &absent {
        assert!(!entries.contains(folder), "unexpected {}", folder.display());
    }
    assert!(entries.contains(&shell_extra));
    assert!(resolved.added.contains(&shell_extra));
    assert!(!entries.contains(&PathBuf::from("relative/ignored")));
    assert_eq!(
        entries
            .iter()
            .filter(|entry| *entry == Path::new("/usr/bin"))
            .count(),
        1
    );
}

#[test]
fn normal_path_and_non_macos_are_unchanged_without_probing_shell() {
    let dir = TempDir::new();
    let normal = OsStr::new("/custom/bin:/usr/bin:/bin");

    let on_macos_normal = resolve_cli_path(true, Some(normal), Some(&dir.0), || {
        panic!("login shell must not be probed for a non-launchd PATH");
    });
    assert_eq!(on_macos_normal.path.as_deref(), Some(normal));
    assert!(on_macos_normal.added.is_empty());

    let on_linux_launchd = resolve_cli_path(
        false,
        Some(OsStr::new(LAUNCHD_DEFAULT_PATH)),
        Some(&dir.0),
        || panic!("login shell must not be probed on Linux"),
    );
    assert_eq!(
        on_linux_launchd.path.as_deref(),
        Some(OsStr::new(LAUNCHD_DEFAULT_PATH))
    );
    assert!(on_linux_launchd.added.is_empty());

    let on_macos_none = resolve_cli_path(true, None, Some(&dir.0), || {
        panic!("login shell must not be probed when PATH is unset");
    });
    assert_eq!(on_macos_none.path, None);
    assert!(on_macos_none.added.is_empty());
}

#[test]
fn login_shell_probe_extracts_path_despite_noisy_profile() {
    let dir = TempDir::new();
    let shell = dir.0.join("fake-shell.sh");
    write_executable(
        &shell,
        "#!/bin/sh\necho 'welcome banner'\nPATH='/fake/shell/bin:/usr/bin:/bin'\nexport PATH\nshift 2\nexec /bin/sh -c \"$@\"\n",
    );
    let found = probe_login_shell_path(&shell, LOGIN_SHELL_TIMEOUT);
    assert_eq!(found, Some(OsString::from("/fake/shell/bin:/usr/bin:/bin")));
}

#[test]
fn hung_login_shell_is_killed_and_reaped_at_timeout() {
    let dir = TempDir::new();
    let shell = dir.0.join("hung-shell.sh");
    let pid_file = dir.0.join("child.pid");
    write_executable(
        &shell,
        &format!(
            "#!/bin/sh\nsleep 60 &\nprintf '%s' \"$!\" > '{}'\nwait\n",
            pid_file.display()
        ),
    );
    let started = Instant::now();
    let found = probe_login_shell_path(&shell, LOGIN_SHELL_TIMEOUT);
    let elapsed = started.elapsed();

    assert_eq!(found, None);
    assert!(
        elapsed >= Duration::from_millis(2800) && elapsed < Duration::from_secs(6),
        "expected ~3 s timeout, took {elapsed:?}"
    );
    if let Ok(raw) = std::fs::read_to_string(&pid_file)
        && let Ok(pid_num) = raw.trim().parse::<i32>()
        && let Some(pid) = rustix::process::Pid::from_raw(pid_num)
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        while rustix::process::test_kill_process(pid).is_ok() {
            assert!(
                Instant::now() < deadline,
                "descendant process {pid_num} survived kill_group"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn resolve_launch_binary_finds_executable_and_refuses_missing_with_cli_and_path() {
    let dir = TempDir::new();
    let bin_dir = dir.0.join("bin");
    let empty_dir = dir.0.join("empty");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let claude = bin_dir.join("claude");
    write_executable(&claude, "#!/bin/sh\nexit 0\n");

    let search = std::env::join_paths([&empty_dir, &bin_dir]).unwrap();
    let (resolved, child_path) =
        resolve_launch_binary("claude", Path::new("claude"), Some(&search)).unwrap();
    assert_eq!(resolved, claude);
    assert_eq!(
        child_path.as_deref(),
        Some(search.to_string_lossy().as_ref())
    );

    let missing = resolve_launch_binary("claude", Path::new("claude"), Some(empty_dir.as_os_str()))
        .unwrap_err();
    assert!(missing.contains("claude"), "{missing}");
    assert!(
        missing.contains(&empty_dir.display().to_string()),
        "{missing}"
    );
}

/// Profiles start agents and other daemons, which leave the shell's group and may inherit its stdout.
#[test]
fn a_program_that_keeps_stdout_open_never_holds_up_the_probe() {
    let dir = TempDir::new();
    let shell = dir.0.join("daemon-shell.sh");
    let holder = "#!/bin/sh\npython3 -c 'import os,time; os.setsid(); time.sleep(20)' &\n";
    write_executable(
        &shell,
        &format!(
            "{holder}PATH='/fake/bin:/usr/bin:/bin'\nexport PATH\nshift 2\n/bin/sh -c \"$@\"\n"
        ),
    );
    let started = Instant::now();
    let found = probe_login_shell_path(&shell, LOGIN_SHELL_TIMEOUT);
    assert_eq!(found, Some(OsString::from("/fake/bin:/usr/bin:/bin")));

    write_executable(&shell, &format!("{holder}sleep 0.5\nexit 0\n"));
    let silent = probe_login_shell_path(&shell, Duration::from_secs(1));
    assert_eq!(silent, None);
    assert!(started.elapsed() < Duration::from_secs(10));
}
