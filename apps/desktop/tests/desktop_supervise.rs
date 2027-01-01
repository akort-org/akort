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

/// With a real window on a virtual display of its own.
#[cfg(target_os = "linux")]
mod real_window {
    use std::path::Path;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    const LIMIT: Duration = Duration::from_secs(60);
    const DISPLAY: &str = "AKORT_TEST_DISPLAY";
    const LAVAPIPE: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";

    /// Ends its process with the test, also with a failed one.
    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The X server cannot signal a test, so it looks again until `LIMIT`; `process` must not end meanwhile.
    fn wait_until(what: &str, process: &mut Running, is_so: impl Fn(Duration) -> bool) {
        let deadline = Instant::now() + LIMIT;
        while !is_so(deadline.saturating_duration_since(Instant::now())) {
            let ended = process.0.try_wait().expect("read how the process does");
            assert_eq!(ended, None, "it ended before {what}");
            assert!(Instant::now() < deadline, "gave up waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Numbered by hand: `-displayfd` can take `:0` from the person at this machine.
    fn virtual_display() -> (Running, String) {
        let number: u32 = std::env::var(DISPLAY)
            .ok()
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("{DISPLAY} must hold a free X display number, such as 187"));
        let socket = format!("/tmp/.X11-unix/X{number}");
        let socket = Path::new(&socket);
        assert!(!socket.exists(), "{DISPLAY}: :{number} is in use");
        let name = format!(":{number}");
        let server = Command::new("Xvfb")
            .args([name.as_str(), "-screen", "0", "1440x900x24"])
            .args(["-nolisten", "tcp"])
            .stdout(Stdio::null())
            .spawn()
            .expect("start Xvfb");
        let mut server = Running(server);
        wait_until("Xvfb serves", &mut server, |_| socket.exists());
        (server, name)
    }

    /// Whether `desktop` itself has a window that the X server reports as viewable.
    fn shows_its_window(display: &str, desktop: u32, left: Duration) -> bool {
        let limit = left.as_secs().max(1).to_string();
        let searched = Command::new("timeout")
            .args([
                limit.as_str(),
                "xdotool",
                "search",
                "--onlyvisible",
                "--all",
            ])
            .args(["--pid", &desktop.to_string(), "--name", "^Akort$"])
            .env("DISPLAY", display)
            .output()
            .expect("run xdotool");
        let errors = String::from_utf8_lossy(&searched.stderr);
        match searched.status.code() {
            Some(0) => true,
            Some(1) => false,
            _ => panic!("xdotool: {}: {errors}", searched.status),
        }
    }

    #[test]
    #[ignore = "needs Xvfb, xdotool and a free display number in AKORT_TEST_DISPLAY"]
    fn the_window_exists_while_the_daemon_is_held_back() {
        let dir = TempDir::new("window-first");
        let guard =
            std::fs::File::create(dir.path().join("akortd.update.flock")).expect("the update lock");
        guard.lock().expect("hold akortd back like a live update");
        let (_server, display) = virtual_display();
        let mut command = Command::new(BIN);
        command
            .arg("--state-dir")
            .arg(dir.path())
            .env("DISPLAY", &display)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET");
        if Path::new(LAVAPIPE).exists() {
            command
                .env("VK_ICD_FILENAMES", LAVAPIPE)
                .env("VK_DRIVER_FILES", LAVAPIPE);
        } else {
            eprintln!("no {LAVAPIPE}; using the default Vulkan driver");
        }
        let mut desktop = Running(command.spawn().expect("spawn akort-desktop"));
        let id = desktop.0.id();
        wait_until("its window shows", &mut desktop, |left| {
            shows_its_window(&display, id, left)
        });
        let socket = dir.path().join("akortd.sock");
        assert!(!socket.exists(), "no akortd serves yet");

        let future_ms = u64::MAX.to_string();
        std::fs::write(dir.path().join("desktop-quit"), future_ms).expect("write marker");
        let deadline = Instant::now() + LIMIT;
        let ended = loop {
            if let Some(ended) = desktop.0.try_wait().expect("read how the desktop does") {
                break ended;
            }
            assert!(Instant::now() < deadline, "the desktop did not quit");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(ended.code(), Some(0));
        assert!(!socket.exists(), "no akortd was started");
    }
}
