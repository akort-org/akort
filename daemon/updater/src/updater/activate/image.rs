//! Boot step 3: whether this process still runs the installed `akortd`.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::install_fence::Backoff;
use crate::error::DaemonError;

/// Makes `akortd` print [`own_image_id`] and exit; answered before logging, locks and other arguments.
pub const IMAGE_ID_ARG: &str = "--image-id";
/// Counts the re-executions [`check_installed_image`] asked for in a row.
pub const IMAGE_REEXEC_ENV: &str = "AKORT_IMAGE_REEXEC";

const IMAGE_ID_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_IMAGE_REEXECS: u32 = 3;
const MAX_IMAGE_ID_BYTES: u64 = 256;

/// The compiled-in id of this image: `<version> <source commit>`, or `unknown` for a build without a commit.
pub fn own_image_id() -> String {
    let commit = option_env!("AKORT_SOURCE_SHA")
        .filter(|sha| !sha.is_empty())
        .unwrap_or("unknown");
    format!("{} {commit}", env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageCheck {
    /// This process runs the installed image.
    Current,
    /// Execute the installed akortd with the same arguments and `IMAGE_REEXEC_ENV` set to `count`.
    Reexecute { count: u32 },
}

/// Compares this process with the installed `akortd`, which it runs with [`IMAGE_ID_ARG`] for up to 10 s.
///
/// Call it while the in-use lock is held. `reexecs` is the value of [`IMAGE_REEXEC_ENV`]. Refuses to start when the
/// installed file gives no id, or still differs after 3 re-executions.
pub fn check_installed_image(
    installed: &Path,
    own_id: &str,
    reexecs: Option<&OsStr>,
) -> Result<ImageCheck, DaemonError> {
    check_installed_image_within(installed, own_id, reexecs, IMAGE_ID_TIMEOUT)
}

pub(super) fn check_installed_image_within(
    installed: &Path,
    own_id: &str,
    reexecs: Option<&OsStr>,
    limit: Duration,
) -> Result<ImageCheck, DaemonError> {
    let reexecs = match reexecs {
        None => 0,
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse::<u32>().ok())
            .ok_or_else(|| {
                DaemonError::Invalid(format!("{IMAGE_REEXEC_ENV}={value:?} is not a count"))
            })?,
    };
    let installed_id = installed_image_id(installed, limit).map_err(|reason| {
        DaemonError::Invalid(format!(
            "{} does not say which Akort version it is: {reason}. Reinstall Akort.",
            installed.display()
        ))
    })?;
    if installed_id == own_id {
        return Ok(ImageCheck::Current);
    }
    if reexecs >= MAX_IMAGE_REEXECS {
        return Err(DaemonError::Invalid(format!(
            "{} is {installed_id}, but running it {reexecs} times started {own_id}. Reinstall Akort.",
            installed.display()
        )));
    }
    tracing::warn!(
        code = "installed_image_differs",
        installed = %installed.display(),
        installed_id,
        own_id,
        "the installed akortd was replaced while this one started; running the installed one"
    );
    Ok(ImageCheck::Reexecute { count: reexecs + 1 })
}

fn installed_image_id(installed: &Path, limit: Duration) -> Result<String, String> {
    let mut child = Command::new(installed)
        .arg(IMAGE_ID_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("it does not run: {error}"))?;
    let started = Instant::now();
    let stdout = child.stdout.take();
    let (sender, output) = std::sync::mpsc::channel();
    // Read on its own thread: a process that inherited the pipe could keep it open past the limit.
    std::thread::spawn(move || {
        let mut text = String::new();
        let read = stdout.map(|out| out.take(MAX_IMAGE_ID_BYTES).read_to_string(&mut text));
        let _ = sender.send(matches!(read, Some(Ok(_))).then_some(text));
    });
    let mut wait = Backoff::new(limit);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if wait.pause() => {}
            Ok(None) => break Err(format!("no answer within {} s", limit.as_secs())),
            Err(error) => break Err(error.to_string()),
        }
    };
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let status = status?;
    if !status.success() {
        return Err(format!("it exited with {status}"));
    }
    let text = output
        .recv_timeout(limit.saturating_sub(started.elapsed()))
        .ok()
        .flatten()
        .ok_or("its answer is not readable")?;
    match text.trim() {
        "" => Err("its answer is empty".into()),
        id => Ok(id.to_owned()),
    }
}

/// The install path behind `current_exe()`, which Linux reports as `<path> (deleted)` once the file was replaced.
pub fn installed_path(exe: PathBuf) -> PathBuf {
    let original = exe
        .as_os_str()
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
        .map(PathBuf::from);
    match original {
        Some(path) if path.is_file() => path,
        _ => exe,
    }
}
