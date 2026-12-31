#![forbid(unsafe_code)]

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_akort-desktop");

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "akort-desktop-int-{label}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_desktop(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env("RUST_LOG", "error")
        .output()
        .expect("spawn akort-desktop")
}

/// Reserves a loopback port and releases it immediately so a gRPC dial fails fast with ECONNREFUSED.
fn closed_loopback_endpoint() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);
    format!("grpc://{addr}")
}

#[test]
fn help_documents_mode_and_mint_bridge_token() {
    let out = run_desktop(&["--help"]);
    assert!(
        out.status.success(),
        "expected exit 0 for --help, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--mode guided|dense"), "{stdout}");
    assert!(stdout.contains("mint-bridge-token"), "{stdout}");
}

#[test]
fn mint_bridge_token_help_exits_zero_with_options() {
    let out = run_desktop(&["mint-bridge-token", "--help"]);
    assert!(
        out.status.success(),
        "expected exit 0 for mint-bridge-token --help, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("mint-bridge-token"), "{stdout}");
    assert!(stdout.contains("--profile"), "{stdout}");
    assert!(stdout.contains("--ttl-secs"), "{stdout}");
    assert!(stdout.contains("--output"), "{stdout}");
}

#[test]
fn mode_guided_passes_cli_parsing_and_reaches_backend_connect() {
    let dir = TempDir::new("mode-guided");
    let endpoint = closed_loopback_endpoint();
    for mode_args in [&["--mode", "guided"][..], &["--mode=guided"][..]] {
        let mut args = vec![
            "--backend",
            &endpoint,
            "--state-dir",
            dir.path().to_str().unwrap(),
            "--size",
            "1440x900",
            "--view",
            "101-focused",
        ];
        args.extend_from_slice(mode_args);
        let out = run_desktop(&args);
        assert_eq!(
            out.status.code(),
            Some(3),
            "expected EXIT_BACKEND (3) for {mode_args:?}, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("backend unavailable"), "{stderr}");
    }
}

#[test]
fn mode_dense_passes_cli_parsing_and_reaches_backend_connect() {
    let dir = TempDir::new("mode-dense");
    let endpoint = closed_loopback_endpoint();
    for mode_args in [&["--mode", "dense"][..], &["--mode=dense"][..]] {
        let mut args = vec![
            "--backend",
            &endpoint,
            "--state-dir",
            dir.path().to_str().unwrap(),
            "--size",
            "2560x1440",
            "--view",
            "122-command-center-4k",
        ];
        args.extend_from_slice(mode_args);
        let out = run_desktop(&args);
        assert_eq!(
            out.status.code(),
            Some(3),
            "expected EXIT_BACKEND (3) for {mode_args:?}, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("backend unavailable"), "{stderr}");
    }
}

#[test]
fn invalid_mode_exits_with_usage_error() {
    let cases: &[(&[&str], &str)] = &[
        (&["--mode", "compact"], "unknown mode `compact`"),
        (&["--mode", ""], "unknown mode ``"),
        (&["--mode", "GUIDED"], "unknown mode `GUIDED`"),
        (&["--mode=bogus"], "unknown mode `bogus`"),
        (&["--mode"], "--mode needs a value"),
    ];
    for (bad_args, expected) in cases {
        let out = run_desktop(bad_args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected EXIT_USAGE (2) for {bad_args:?}, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "expected `{expected}` for {bad_args:?}, got: {stderr}"
        );
    }
}

#[test]
fn mint_bridge_token_rejects_invalid_cli_arguments_with_usage_error() {
    let cases: &[(&[&str], &str)] = &[
        (&["mint-bridge-token", "--profile", ""], "profile_id"),
        (
            &["mint-bridge-token", "--profile", "bad:profile"],
            "profile_id",
        ),
        (&["mint-bridge-token", "--ttl-secs", "0"], "ttl_secs"),
        (
            &["mint-bridge-token", "--ttl-secs", "not-a-number"],
            "--ttl-secs",
        ),
        (
            &["mint-bridge-token", "--output", "/tmp/session.token"],
            "session token",
        ),
        (
            &["mint-bridge-token", "--backend", "shadow"],
            "not `shadow`",
        ),
        (
            &["mint-bridge-token", "--mode", "dense"],
            "cannot be used with `mint-bridge-token`",
        ),
        (
            &["mint-bridge-token", "--view", "102-veteran"],
            "cannot be used with `mint-bridge-token`",
        ),
        (
            &["--profile", "default"],
            "only valid with `mint-bridge-token`",
        ),
    ];
    for (args, expected) in cases {
        let out = run_desktop(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected EXIT_USAGE (2) for {args:?}, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "expected `{expected}` for {args:?}, got: {stderr}"
        );
    }
}

#[test]
fn mint_bridge_token_valid_cli_reaches_backend_connect() {
    let dir = TempDir::new("mint-connect");
    let endpoint = closed_loopback_endpoint();
    let out = run_desktop(&[
        "mint-bridge-token",
        "--backend",
        &endpoint,
        "--state-dir",
        dir.path().to_str().unwrap(),
        "--profile",
        "work-profile",
        "--ttl-secs",
        "3600",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected EXIT_BACKEND (3), got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("backend unavailable"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn symlinked_device_storage_fails_closed_at_startup() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("symlink-device-storage");
    let outside = dir.path().join("outside.json");
    std::fs::write(&outside, b"{}").expect("write outside");
    symlink(&outside, dir.path().join("desktop-device.json")).expect("symlink");
    let endpoint = closed_loopback_endpoint();
    let out = run_desktop(&[
        "--backend",
        &endpoint,
        "--state-dir",
        dir.path().to_str().unwrap(),
        "--mode",
        "dense",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected EXIT_BACKEND (3), got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("symlink"), "{stderr}");
}

#[test]
fn a_quit_during_startup_ends_before_any_startup_work() {
    let dir = TempDir::new("startup-quit");
    let future_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_millis()
        + 3_600_000;
    std::fs::write(dir.path().join("desktop-quit"), future_ms.to_string()).expect("write marker");
    let state = dir.path().to_str().unwrap();
    let out = run_desktop(&["--state-dir", state]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .expect("list the state dir")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(left, ["desktop-quit"], "no akortd was started");
}

#[cfg(unix)]
#[test]
fn a_dead_socket_of_another_state_dir_starts_and_writes_nothing() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("foreign-socket");
    let (state, other) = (dir.path().join("a"), dir.path().join("b"));
    std::fs::create_dir(&other).expect("the other state dir");
    let akortd = dir.path().join("akortd");
    let spawned = dir.path().join("spawned");
    let body = format!("#!/bin/sh\ntouch {}\n", spawned.display());
    std::fs::write(&akortd, body).expect("write the script");
    std::fs::set_permissions(&akortd, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let install = dir.path().join("bin");
    std::fs::create_dir(&install).expect("the install dir");
    let desktop = install.join("akort-desktop");
    std::fs::copy(BIN, &desktop).expect("a desktop without an akortd beside it");
    let out = Command::new(desktop)
        .arg("--backend")
        .arg(format!("unix://{}", other.join("akortd.sock").display()))
        .arg("--state-dir")
        .arg(&state)
        .env("AKORTD_BIN", &akortd)
        .output()
        .expect("spawn akort-desktop");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("desktop_state_dir_mismatch"), "{stderr}");
    assert!(!spawned.exists() && !state.exists(), "{stderr}");
}
