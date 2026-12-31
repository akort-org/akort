#![forbid(unsafe_code)]

#[cfg(not(unix))]
fn main() {
    eprintln!("akort-shim: unsupported on this platform");
    std::process::exit(2);
}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    unix::main()
}

#[cfg(unix)]
mod unix {
    use std::collections::VecDeque;
    #[cfg(target_os = "linux")]
    use std::collections::{HashMap, HashSet};
    use std::ffi::OsString;
    use std::fs::{DirBuilder, File, OpenOptions, Permissions};
    use std::io::{self, ErrorKind, Write};
    use std::os::fd::RawFd;
    use std::os::unix::fs::{
        DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
    };
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{ExitCode, ExitStatus, Stdio};
    use std::str::FromStr;
    use std::time::Duration;

    use akort_shim::proto::{self, ClientFrame, ShimFrame, ct_eq_token};
    use akort_shim::{
        DEFAULT_RING_BYTES, ExitStatusInfo, MAX_SUN_PATH_BYTES, PROTOCOL_VERSION, STDIN_CLOSED,
        SignalKind, StdinFailure, StdioMode, StreamKind,
    };
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use nix::sys::signal::{Signal, kill};
    use nix::sys::stat::{Mode, umask};
    use nix::unistd::{Pid, close};
    #[cfg(target_os = "linux")]
    use nix::unistd::{getpgrp, getpid};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::process::{Child, ChildStdin, Command};
    use tokio::signal::unix::{SignalKind as TokioSignalKind, signal as unix_signal};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;
    use tokio::time::{Instant, sleep, timeout};

    const MAX_LINE_CHUNK_BYTES: usize = 1024 * 1024;
    const MAX_STDIN_TAGS: usize = 256;
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
    const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
    const BEST_EFFORT_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

    mod args;
    mod client;
    mod exit;
    mod log;
    mod ring;
    mod socket;
    mod stdin;
    #[cfg(test)]
    mod stdin_tests;
    mod supervisor;
    #[cfg(test)]
    mod tests;

    use args::RunArgs;
    pub use args::main;
    #[cfg(test)]
    use args::parse_args;
    use client::{AttachedClient, ClientEvent, spawn_attached_client};
    #[cfg(all(test, target_os = "linux"))]
    use exit::read_proc_stat;
    use exit::{
        exit_status_info, process_exit_code, run_shutdown, send_signal_to_pid, to_nix_signal,
    };
    use log::ShimLogger;
    use ring::{LineReader, RingState};
    use socket::{SocketGuard, bind_socket};
    use stdin::StdinPort;
    #[cfg(test)]
    use stdin::{StdinResult, StdinWrite};
    use supervisor::run_supervisor;
}
