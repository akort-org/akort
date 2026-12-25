//! The named-pipe transport a detached host is reached by; only unix hosts have one.

use std::io;
use std::path::Path;

use akort_providers::pool::PoolError;

#[cfg(unix)]
pub type Sender = tokio::net::unix::pipe::Sender;
#[cfg(unix)]
pub type Receiver = tokio::net::unix::pipe::Receiver;
#[cfg(not(unix))]
pub type Sender = tokio::io::Sink;
#[cfg(not(unix))]
pub type Receiver = tokio::io::Empty;

#[cfg(unix)]
pub fn supported() -> Result<(), PoolError> {
    Ok(())
}

#[cfg(not(unix))]
pub fn supported() -> Result<(), PoolError> {
    Err(PoolError::Unsupported(
        "acp: shared FIFO transport requires a unix host",
    ))
}

#[cfg(all(unix, not(target_vendor = "apple")))]
pub fn create(path: &Path) -> io::Result<()> {
    rustix::fs::mknodat(
        rustix::fs::CWD,
        path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .map_err(io::Error::from)
}

#[cfg(target_vendor = "apple")]
pub fn create(path: &Path) -> io::Result<()> {
    let status = std::process::Command::new("/usr/bin/mkfifo")
        .arg("-m")
        .arg("0600")
        .arg("--")
        .arg(path)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "mkfifo failed with status {status}"
        )))
    }
}

#[cfg(unix)]
pub fn open_sender(path: &Path) -> io::Result<Sender> {
    tokio::net::unix::pipe::OpenOptions::new().open_sender(path)
}

#[cfg(unix)]
pub fn open_receiver(path: &Path) -> io::Result<Receiver> {
    tokio::net::unix::pipe::OpenOptions::new().open_receiver(path)
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "FIFOs require a unix host")
}

#[cfg(not(unix))]
pub fn create(_path: &Path) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(unix))]
pub fn open_sender(_path: &Path) -> io::Result<Sender> {
    Err(unsupported())
}

#[cfg(not(unix))]
pub fn open_receiver(_path: &Path) -> io::Result<Receiver> {
    Err(unsupported())
}
