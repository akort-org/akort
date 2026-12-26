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
        SignalKind, StdioMode, StreamKind,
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

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RunArgs {
        socket: PathBuf,
        bind_token: String,
        label: String,
        stdio: StdioMode,
        orphan_timeout: Option<Duration>,
        ring_bytes: usize,
        stderr_log: Option<PathBuf>,
        program: OsString,
        program_args: Vec<OsString>,
    }

    struct ShimLogger {
        file: Option<File>,
    }

    impl ShimLogger {
        fn open(path: Option<&Path>) -> io::Result<Self> {
            let Some(path) = path else {
                return Ok(Self { file: None });
            };
            if let Ok(meta) = std::fs::symlink_metadata(path)
                && meta.file_type().is_symlink()
            {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("refusing symlink stderr log {}", path.display()),
                ));
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(path)?;
            std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
            Ok(Self { file: Some(file) })
        }

        fn log(&mut self, message: &str) {
            if let Some(file) = self.file.as_mut() {
                let _ = writeln!(file, "akort-shim: {message}");
            } else {
                eprintln!("akort-shim: {message}");
            }
        }
    }

    struct SocketGuard {
        path: PathBuf,
        armed: bool,
    }

    impl SocketGuard {
        fn new(path: PathBuf) -> Self {
            Self { path, armed: true }
        }

        fn unlink_now(&mut self) {
            if self.armed {
                self.armed = false;
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    impl Drop for SocketGuard {
        fn drop(&mut self) {
            self.unlink_now();
        }
    }

    pub fn main() -> ExitCode {
        // Record inherited non-CLOEXEC fds before opening logs, sockets, or Tokio.
        let passthrough_fds = scan_passthrough_fds();

        let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
        let args = match parse_args(&raw_args) {
            Ok(Some(args)) => args,
            Ok(None) => return ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("akort-shim: {err}");
                return ExitCode::from(2);
            }
        };

        let mut logger = match ShimLogger::open(args.stderr_log.as_deref()) {
            Ok(logger) => logger,
            Err(err) => {
                eprintln!("akort-shim: failed to open stderr log: {err}");
                return ExitCode::from(1);
            }
        };

        // Single-threaded runtime runs on the main thread so bwrap --die-with-parent binds to shim.
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                logger.log(&format!("failed to build tokio runtime: {err}"));
                return ExitCode::from(1);
            }
        };

        rt.block_on(async move {
            match run_supervisor(args, passthrough_fds, &mut logger).await {
                Ok(code) => ExitCode::from(code),
                Err(err) => {
                    logger.log(&err);
                    ExitCode::from(1)
                }
            }
        })
    }

    fn scan_passthrough_fds() -> Vec<RawFd> {
        let fd_dir = if cfg!(target_os = "linux") {
            Path::new("/proc/self/fd")
        } else {
            Path::new("/dev/fd")
        };
        let Ok(entries) = std::fs::read_dir(fd_dir) else {
            return Vec::new();
        };
        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && let Ok(fd) = name.parse::<RawFd>()
                && fd > 2
            {
                candidates.push(fd);
            }
        }

        let mut passthrough = Vec::new();
        for fd in candidates {
            if let Ok(flags) = fcntl(fd, FcntlArg::F_GETFD)
                && !FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC)
            {
                passthrough.push(fd);
            }
        }
        passthrough.sort_unstable();
        passthrough.dedup();
        passthrough
    }

    fn parse_args(args: &[OsString]) -> Result<Option<RunArgs>, String> {
        let Some(first) = args.first() else {
            return Err("missing subcommand (expected `run`)".to_string());
        };
        if first == "-h" || first == "--help" {
            eprintln!(
                "usage: akort-shim run --socket <path> --bind-token <tok> --label <lbl> --stdio pipe|inherit [--orphan-timeout-secs <n>] [--ring-bytes <n>] [--stderr-log <path>] -- <program> [args...]"
            );
            return Ok(None);
        }
        if first != "run" {
            return Err(format!(
                "unknown subcommand {:?} (expected `run`)",
                first.to_string_lossy()
            ));
        }

        let mut socket: Option<PathBuf> = None;
        let mut bind_token: Option<String> = None;
        let mut label: Option<String> = None;
        let mut stdio: Option<StdioMode> = None;
        let mut orphan_timeout: Option<Duration> = None;
        let mut ring_bytes: usize = DEFAULT_RING_BYTES;
        let mut stderr_log: Option<PathBuf> = None;

        let mut i = 1;
        let mut sep_index: Option<usize> = None;
        while i < args.len() {
            let flag = args[i].to_string_lossy();
            if flag == "--" {
                sep_index = Some(i);
                break;
            }
            let next_val = |idx: usize, name: &str| -> Result<&OsString, String> {
                args.get(idx)
                    .ok_or_else(|| format!("missing value for {name}"))
            };
            match flag.as_ref() {
                "--socket" => {
                    let val = next_val(i + 1, "--socket")?;
                    socket = Some(PathBuf::from(val));
                    i += 2;
                }
                "--bind-token" => {
                    let val = next_val(i + 1, "--bind-token")?;
                    bind_token = Some(
                        val.to_str()
                            .ok_or_else(|| "--bind-token must be valid UTF-8".to_string())?
                            .to_string(),
                    );
                    i += 2;
                }
                "--label" => {
                    let val = next_val(i + 1, "--label")?;
                    label = Some(
                        val.to_str()
                            .ok_or_else(|| "--label must be valid UTF-8".to_string())?
                            .to_string(),
                    );
                    i += 2;
                }
                "--stdio" => {
                    let val = next_val(i + 1, "--stdio")?;
                    let mode_str = val
                        .to_str()
                        .ok_or_else(|| "--stdio must be valid UTF-8".to_string())?;
                    stdio = Some(
                        StdioMode::from_str(mode_str)
                            .map_err(|err| format!("invalid --stdio: {err}"))?,
                    );
                    i += 2;
                }
                "--orphan-timeout-secs" => {
                    let val = next_val(i + 1, "--orphan-timeout-secs")?;
                    let secs_str = val
                        .to_str()
                        .ok_or_else(|| "--orphan-timeout-secs must be valid UTF-8".to_string())?;
                    let secs = secs_str
                        .parse::<u64>()
                        .map_err(|err| format!("invalid --orphan-timeout-secs: {err}"))?;
                    // 0 explicitly means immediate zero-wait orphan reaping; omitted means no timeout.
                    orphan_timeout = Some(Duration::from_secs(secs));
                    i += 2;
                }
                "--ring-bytes" => {
                    let val = next_val(i + 1, "--ring-bytes")?;
                    let bytes_str = val
                        .to_str()
                        .ok_or_else(|| "--ring-bytes must be valid UTF-8".to_string())?;
                    ring_bytes = bytes_str
                        .parse::<usize>()
                        .map_err(|err| format!("invalid --ring-bytes: {err}"))?;
                    i += 2;
                }
                "--stderr-log" => {
                    let val = next_val(i + 1, "--stderr-log")?;
                    stderr_log = Some(PathBuf::from(val));
                    i += 2;
                }
                other => return Err(format!("unknown flag {other:?}")),
            }
        }

        let sep =
            sep_index.ok_or_else(|| "missing `-- <program> [args...]` separator".to_string())?;
        let child_argv = &args[sep + 1..];
        let Some((program, rest)) = child_argv.split_first() else {
            return Err("missing child program after `--`".to_string());
        };

        let socket = socket.ok_or_else(|| "missing required --socket".to_string())?;
        let sock_len = socket.as_os_str().as_encoded_bytes().len();
        if sock_len == 0 || sock_len > MAX_SUN_PATH_BYTES {
            return Err(format!(
                "invalid socket path length {sock_len} (max {MAX_SUN_PATH_BYTES})"
            ));
        }
        let bind_token = bind_token.ok_or_else(|| "missing required --bind-token".to_string())?;
        let label = label.ok_or_else(|| "missing required --label".to_string())?;
        let stdio = stdio.ok_or_else(|| "missing required --stdio".to_string())?;

        Ok(Some(RunArgs {
            socket,
            bind_token,
            label,
            stdio,
            orphan_timeout,
            ring_bytes,
            stderr_log,
            program: program.clone(),
            program_args: rest.to_vec(),
        }))
    }

    fn bind_socket(socket: &Path) -> io::Result<(UnixListener, SocketGuard)> {
        if let Some(parent) = socket.parent()
            && !parent.as_os_str().is_empty()
        {
            match std::fs::symlink_metadata(parent) {
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)?;
                }
                Err(err) => return Err(err),
            }
            let parent_meta = std::fs::symlink_metadata(parent)?;
            if parent_meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("socket parent {} is a symlink", parent.display()),
                ));
            }
            if !parent_meta.file_type().is_dir() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("socket parent {} is not a directory", parent.display()),
                ));
            }
            let euid = rustix::process::geteuid().as_raw();
            if parent_meta.uid() != euid {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "socket parent {} is owned by uid {}, expected {euid}",
                        parent.display(),
                        parent_meta.uid()
                    ),
                ));
            }
            if parent_meta.mode() & 0o777 != 0o700 {
                std::fs::set_permissions(parent, Permissions::from_mode(0o700))?;
            }
        }

        match std::fs::symlink_metadata(socket) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        format!("socket path {} is a symlink", socket.display()),
                    ));
                }
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("{} exists and is not a socket", socket.display()),
                    ));
                }
                match std::os::unix::net::UnixStream::connect(socket) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            ErrorKind::AlreadyExists,
                            format!("{} is already served by a live listener", socket.display()),
                        ));
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            ErrorKind::ConnectionRefused | ErrorKind::NotFound
                        ) =>
                    {
                        std::fs::remove_file(socket)?;
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        // Restrict umask around bind so the socket is never group/world-accessible.
        let prev_umask = umask(Mode::from_bits_truncate(0o077));
        let bind_res = UnixListener::bind(socket);
        let _ = umask(prev_umask);
        let listener = bind_res?;
        let guard = SocketGuard::new(socket.to_path_buf());
        std::fs::set_permissions(socket, Permissions::from_mode(0o600))?;
        Ok((listener, guard))
    }

    struct LineReader<R> {
        reader: R,
        buf: Vec<u8>,
        eof: bool,
    }

    impl<R: AsyncRead + Unpin> LineReader<R> {
        fn new(reader: R) -> Self {
            Self {
                reader,
                buf: Vec::new(),
                eof: false,
            }
        }

        fn try_take_frame(&mut self) -> Option<(Vec<u8>, bool)> {
            let search_len = self.buf.len().min(MAX_LINE_CHUNK_BYTES);
            if let Some(pos) = self.buf[..search_len].iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                return Some((line, false));
            }
            if self.buf.len() > MAX_LINE_CHUNK_BYTES {
                let chunk: Vec<u8> = self.buf.drain(..MAX_LINE_CHUNK_BYTES).collect();
                return Some((chunk, true));
            }
            if self.eof && !self.buf.is_empty() {
                let tail = std::mem::take(&mut self.buf);
                return Some((tail, false));
            }
            None
        }

        async fn next_chunk(&mut self) -> io::Result<Option<(Vec<u8>, bool)>> {
            loop {
                if let Some(chunk) = self.try_take_frame() {
                    return Ok(Some(chunk));
                }
                if self.eof {
                    return Ok(None);
                }
                let mut tmp = [0u8; 8192];
                let n = self.reader.read(&mut tmp).await?;
                if n == 0 {
                    self.eof = true;
                } else {
                    self.buf.extend_from_slice(&tmp[..n]);
                }
            }
        }
    }

    #[derive(Debug, Clone)]
    enum BufferedFrame {
        Out {
            seq: u64,
            stream: StreamKind,
            more: bool,
            bytes: Vec<u8>,
        },
        Exited {
            seq: u64,
            exit: ExitStatusInfo,
        },
    }

    impl BufferedFrame {
        fn seq(&self) -> u64 {
            match self {
                Self::Out { seq, .. } | Self::Exited { seq, .. } => *seq,
            }
        }

        fn byte_len(&self) -> usize {
            match self {
                Self::Out { bytes, .. } => bytes.len(),
                Self::Exited { .. } => 0,
            }
        }

        fn to_shim_frame(&self) -> ShimFrame {
            match self {
                Self::Out {
                    seq,
                    stream,
                    more,
                    bytes,
                } => ShimFrame::Out {
                    seq: *seq,
                    stream: *stream,
                    more: *more,
                    bytes: bytes.clone(),
                },
                Self::Exited { seq, exit } => ShimFrame::Exited {
                    seq: *seq,
                    exit: *exit,
                },
            }
        }
    }

    struct RingState {
        ring: VecDeque<BufferedFrame>,
        ring_bytes_used: usize,
        ring_limit: usize,
        acked_seq: u64,
        next_seq: u64,
        exited_seq: Option<u64>,
        exited: Option<ExitStatusInfo>,
        stdin_tags: VecDeque<String>,
    }

    impl RingState {
        fn new(ring_limit: usize) -> Self {
            Self {
                ring: VecDeque::new(),
                ring_bytes_used: 0,
                ring_limit,
                acked_seq: 0,
                next_seq: 1,
                exited_seq: None,
                exited: None,
                stdin_tags: VecDeque::new(),
            }
        }

        fn can_read_child_output(&self) -> bool {
            self.ring.is_empty() || self.ring_bytes_used < self.ring_limit
        }

        fn push_out(&mut self, stream: StreamKind, more: bool, bytes: Vec<u8>) -> BufferedFrame {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.ring_bytes_used = self.ring_bytes_used.saturating_add(bytes.len());
            let frame = BufferedFrame::Out {
                seq,
                stream,
                more,
                bytes,
            };
            self.ring.push_back(frame.clone());
            frame
        }

        fn push_exited(&mut self, exit: ExitStatusInfo) -> BufferedFrame {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.exited_seq = Some(seq);
            self.exited = Some(exit);
            let frame = BufferedFrame::Exited { seq, exit };
            self.ring.push_back(frame.clone());
            frame
        }

        fn ack(&mut self, seq: u64) -> bool {
            let max_assigned = self.next_seq.saturating_sub(1);
            let effective = seq.min(max_assigned);
            if effective > self.acked_seq {
                self.acked_seq = effective;
                while let Some(front) = self.ring.front() {
                    if front.seq() <= self.acked_seq {
                        let popped = self.ring.pop_front().expect("front exists");
                        self.ring_bytes_used =
                            self.ring_bytes_used.saturating_sub(popped.byte_len());
                    } else {
                        break;
                    }
                }
            }
            self.exited_seq
                .is_some_and(|exited_seq| self.acked_seq >= exited_seq)
        }

        fn has_stdin_tag(&self, tag: &str) -> bool {
            self.stdin_tags.iter().any(|existing| existing == tag)
        }

        fn record_stdin_tag(&mut self, tag: String) {
            if self.has_stdin_tag(&tag) {
                return;
            }
            if self.stdin_tags.len() >= MAX_STDIN_TAGS {
                self.stdin_tags.pop_front();
            }
            self.stdin_tags.push_back(tag);
        }

        fn remove_stdin_tag(&mut self, tag: &str) {
            if let Some(pos) = self.stdin_tags.iter().position(|existing| existing == tag) {
                self.stdin_tags.remove(pos);
            }
        }
    }

    struct AttachedClient {
        id: u64,
        out_tx: mpsc::UnboundedSender<ShimFrame>,
        reader_handle: JoinHandle<()>,
        writer_handle: JoinHandle<()>,
    }

    impl AttachedClient {
        fn send(&self, frame: ShimFrame) {
            let _ = self.out_tx.send(frame);
        }

        fn abort_now(self) {
            self.reader_handle.abort();
            self.writer_handle.abort();
        }

        async fn flush_and_close(self, final_frame: ShimFrame) {
            self.reader_handle.abort();
            let _ = self.out_tx.send(final_frame);
            drop(self.out_tx);
            let _ = timeout(BEST_EFFORT_FLUSH_TIMEOUT, self.writer_handle).await;
        }
    }

    enum ClientEvent {
        Frame { client_id: u64, frame: ClientFrame },
        Disconnected { client_id: u64 },
    }

    enum StdinCommand {
        Write {
            client_id: u64,
            tag: String,
            bytes: Vec<u8>,
        },
    }

    enum StdinResult {
        Written {
            client_id: u64,
            tag: String,
        },
        Failed {
            client_id: u64,
            tag: String,
            reason: String,
        },
    }

    fn spawn_stdin_worker(
        mut stdin: ChildStdin,
        mut cmd_rx: mpsc::UnboundedReceiver<StdinCommand>,
        res_tx: mpsc::UnboundedSender<StdinResult>,
    ) {
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    StdinCommand::Write {
                        client_id,
                        tag,
                        bytes,
                    } => {
                        let outcome = match stdin.write_all(&bytes).await {
                            Ok(()) => stdin.flush().await,
                            Err(err) => Err(err),
                        };
                        match outcome {
                            Ok(()) => {
                                let _ = res_tx.send(StdinResult::Written { client_id, tag });
                            }
                            Err(err) => {
                                let _ = res_tx.send(StdinResult::Failed {
                                    client_id,
                                    tag,
                                    reason: err.to_string(),
                                });
                                return;
                            }
                        }
                    }
                }
            }
        });
    }

    fn spawn_attached_client(
        client_id: u64,
        stream: UnixStream,
        event_tx: mpsc::Sender<ClientEvent>,
    ) -> AttachedClient {
        let (mut read_half, mut write_half) = stream.into_split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ShimFrame>();

        let read_events = event_tx.clone();
        let reader_handle = tokio::spawn(async move {
            loop {
                match proto::read_client_frame(&mut read_half).await {
                    Ok(Some(frame)) => {
                        if read_events
                            .send(ClientEvent::Frame { client_id, frame })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        let _ = read_events
                            .send(ClientEvent::Disconnected { client_id })
                            .await;
                        break;
                    }
                }
            }
        });

        let writer_handle = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if proto::write_shim_frame(&mut write_half, &frame)
                    .await
                    .is_err()
                {
                    let _ = event_tx.send(ClientEvent::Disconnected { client_id }).await;
                    break;
                }
            }
        });

        AttachedClient {
            id: client_id,
            out_tx,
            reader_handle,
            writer_handle,
        }
    }

    async fn run_supervisor(
        args: RunArgs,
        passthrough_fds: Vec<RawFd>,
        logger: &mut ShimLogger,
    ) -> Result<u8, String> {
        let mut sig_hup = unix_signal(TokioSignalKind::hangup())
            .map_err(|err| format!("failed to install SIGHUP handler: {err}"))?;
        let mut sig_term = unix_signal(TokioSignalKind::terminate())
            .map_err(|err| format!("failed to install SIGTERM handler: {err}"))?;
        let mut sig_int = unix_signal(TokioSignalKind::interrupt())
            .map_err(|err| format!("failed to install SIGINT handler: {err}"))?;

        let (listener, mut socket_guard) = bind_socket(&args.socket)
            .map_err(|err| format!("failed to bind {}: {err}", args.socket.display()))?;

        let mut cmd = Command::new(&args.program);
        cmd.args(&args.program_args);
        match args.stdio {
            StdioMode::Pipe => {
                cmd.stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
            }
            StdioMode::Inherit => {
                cmd.stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit());
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn {:?}: {err}", args.program))?;
        let child_pid = child.id();

        // Close shim copies immediately so containment status pipes observe EOF on child close.
        for fd in passthrough_fds {
            let _ = close(fd);
        }

        let shim_pid = std::process::id();
        let mut state = RingState::new(args.ring_bytes);

        let (mut stdin_tx, mut stdin_res_rx, mut stdin_closed) = if args.stdio == StdioMode::Pipe {
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<StdinCommand>();
            let (res_tx, res_rx) = mpsc::unbounded_channel::<StdinResult>();
            if let Some(child_stdin) = child.stdin.take() {
                spawn_stdin_worker(child_stdin, cmd_rx, res_tx);
                (Some(cmd_tx), res_rx, false)
            } else {
                (None, res_rx, true)
            }
        } else {
            let (_res_tx, res_rx) = mpsc::unbounded_channel::<StdinResult>();
            (None, res_rx, true)
        };

        let mut stdout_reader = child.stdout.take().map(LineReader::new);
        let mut stderr_reader = child.stderr.take().map(LineReader::new);
        let mut stdout_done = stdout_reader.is_none();
        let mut stderr_done = stderr_reader.is_none();
        let mut child_exit_status: Option<ExitStatusInfo> = None;

        let (incoming_tx, mut incoming_rx) = mpsc::channel::<(ClientFrame, UnixStream)>(64);
        let (client_event_tx, mut client_event_rx) = mpsc::channel::<ClientEvent>(128);

        let mut attached: Option<AttachedClient> = None;
        let mut next_client_id: u64 = 1;

        let orphan_sleep = sleep(Duration::ZERO);
        tokio::pin!(orphan_sleep);
        let mut orphan_armed = false;
        if let Some(dur) = args.orphan_timeout {
            orphan_sleep.as_mut().reset(Instant::now() + dur);
            orphan_armed = true;
        }

        loop {
            tokio::select! {
                _ = sig_hup.recv() => {}

                _ = sig_term.recv() => {
                    return run_shutdown(
                        &mut child,
                        child_pid,
                        shim_pid,
                        &mut child_exit_status,
                        &mut state,
                        &mut attached,
                        None,
                        &mut socket_guard,
                    )
                    .await;
                }

                _ = sig_int.recv() => {
                    return run_shutdown(
                        &mut child,
                        child_pid,
                        shim_pid,
                        &mut child_exit_status,
                        &mut state,
                        &mut attached,
                        None,
                        &mut socket_guard,
                    )
                    .await;
                }

                _ = &mut orphan_sleep, if orphan_armed => {
                    return run_shutdown(
                        &mut child,
                        child_pid,
                        shim_pid,
                        &mut child_exit_status,
                        &mut state,
                        &mut attached,
                        None,
                        &mut socket_guard,
                    )
                    .await;
                }

                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((mut stream, _)) => {
                            let tx = incoming_tx.clone();
                            tokio::spawn(async move {
                                if let Ok(Ok(Some(first))) = timeout(
                                    HANDSHAKE_TIMEOUT,
                                    proto::read_client_frame(&mut stream),
                                ).await {
                                    let _ = tx.send((first, stream)).await;
                                }
                            });
                        }
                        Err(err) => {
                            logger.log(&format!("accept error: {err}"));
                        }
                    }
                }

                Some((first_frame, mut stream)) = incoming_rx.recv() => {
                    match first_frame {
                        ClientFrame::Inspect => {
                            let status = ShimFrame::Status {
                                version: PROTOCOL_VERSION,
                                mode: args.stdio,
                                shim_pid,
                                child_pid,
                                child_alive: child_exit_status.is_none(),
                                attached: attached.is_some(),
                                bind_token: args.bind_token.clone(),
                                label: args.label.clone(),
                                exited: child_exit_status,
                            };
                            tokio::spawn(async move {
                                let _ = timeout(
                                    HANDSHAKE_TIMEOUT,
                                    proto::write_shim_frame(&mut stream, &status),
                                ).await;
                            });
                        }
                        ClientFrame::AdminShutdown => {
                            return run_shutdown(
                                &mut child,
                                child_pid,
                                shim_pid,
                                &mut child_exit_status,
                                &mut state,
                                &mut attached,
                                Some(stream),
                                &mut socket_guard,
                            )
                            .await;
                        }
                        ClientFrame::Hello { version, bind_token } => {
                            if version != PROTOCOL_VERSION {
                                let refused = ShimFrame::Refused {
                                    reason: format!(
                                        "unsupported protocol version {version} (expected {PROTOCOL_VERSION})"
                                    ),
                                };
                                tokio::spawn(async move {
                                    let _ = timeout(
                                        HANDSHAKE_TIMEOUT,
                                        proto::write_shim_frame(&mut stream, &refused),
                                    ).await;
                                });
                            } else if !ct_eq_token(&bind_token, &args.bind_token) {
                                let refused = ShimFrame::Refused {
                                    reason: "invalid bind token".to_string(),
                                };
                                tokio::spawn(async move {
                                    let _ = timeout(
                                        HANDSHAKE_TIMEOUT,
                                        proto::write_shim_frame(&mut stream, &refused),
                                    ).await;
                                });
                            } else {
                                if let Some(prev) = attached.take() {
                                    prev.abort_now();
                                }
                                let cid = next_client_id;
                                next_client_id += 1;
                                let client = spawn_attached_client(
                                    cid,
                                    stream,
                                    client_event_tx.clone(),
                                );
                                client.send(ShimFrame::Welcome {
                                    version: PROTOCOL_VERSION,
                                    mode: args.stdio,
                                    shim_pid,
                                    child_pid,
                                    bind_token: args.bind_token.clone(),
                                    label: args.label.clone(),
                                    acked_seq: state.acked_seq,
                                    next_seq: state.next_seq,
                                    stdin_tags: state.stdin_tags.iter().cloned().collect(),
                                    exited: state.exited,
                                });
                                for frame in &state.ring {
                                    if frame.seq() > state.acked_seq {
                                        client.send(frame.to_shim_frame());
                                    }
                                }
                                attached = Some(client);
                                orphan_armed = false;
                            }
                        }
                        _ => {
                            let refused = ShimFrame::Refused {
                                reason: "expected Hello, Inspect, or AdminShutdown".to_string(),
                            };
                            tokio::spawn(async move {
                                let _ = timeout(
                                    HANDSHAKE_TIMEOUT,
                                    proto::write_shim_frame(&mut stream, &refused),
                                ).await;
                            });
                        }
                    }
                }

                Some(event) = client_event_rx.recv() => {
                    match event {
                        ClientEvent::Disconnected { client_id } => {
                            if attached.as_ref().is_some_and(|c| c.id == client_id) {
                                if let Some(old) = attached.take() {
                                    old.abort_now();
                                }
                                if let Some(dur) = args.orphan_timeout {
                                    orphan_sleep.as_mut().reset(Instant::now() + dur);
                                    orphan_armed = true;
                                }
                            }
                        }
                        ClientEvent::Frame { client_id, frame } => {
                            if !attached.as_ref().is_some_and(|c| c.id == client_id) {
                                continue;
                            }
                            match frame {
                                ClientFrame::Ack { seq } => {
                                    if state.ack(seq) {
                                        let exit = child_exit_status.unwrap_or(ExitStatusInfo {
                                            code: Some(0),
                                            signal: None,
                                        });
                                        socket_guard.unlink_now();
                                        if let Some(old) = attached.take() {
                                            old.abort_now();
                                        }
                                        return Ok(process_exit_code(exit));
                                    }
                                }
                                ClientFrame::Stdin { tag, bytes } => {
                                    if state.has_stdin_tag(&tag) {
                                        if let Some(client) = attached.as_ref() {
                                            client.send(ShimFrame::StdinAck {
                                                tag,
                                                duplicate: true,
                                            });
                                        }
                                    } else if stdin_closed || stdin_tx.is_none() {
                                        let reason = if args.stdio == StdioMode::Inherit {
                                            "stdin not piped in inherit mode"
                                        } else {
                                            STDIN_CLOSED
                                        };
                                        if let Some(client) = attached.as_ref() {
                                            client.send(ShimFrame::StdinError {
                                                tag,
                                                reason: reason.to_string(),
                                            });
                                        }
                                    } else if let Some(tx) = stdin_tx.as_ref() {
                                        state.record_stdin_tag(tag.clone());
                                        if tx
                                            .send(StdinCommand::Write {
                                                client_id,
                                                tag: tag.clone(),
                                                bytes,
                                            })
                                            .is_err()
                                        {
                                            stdin_closed = true;
                                            stdin_tx = None;
                                            state.remove_stdin_tag(&tag);
                                            if let Some(client) = attached.as_ref() {
                                                client.send(ShimFrame::StdinError {
                                                    tag,
                                                    reason: STDIN_CLOSED.to_string(),
                                                });
                                            }
                                        }
                                    }
                                }
                                ClientFrame::CloseStdin => {
                                    stdin_closed = true;
                                    stdin_tx = None;
                                }
                                ClientFrame::Signal { kind } => {
                                    if child_exit_status.is_none()
                                        && let Some(pid) = child_pid
                                    {
                                        let _ = send_signal_to_pid(pid, to_nix_signal(kind));
                                    }
                                }
                                ClientFrame::Shutdown | ClientFrame::AdminShutdown => {
                                    return run_shutdown(
                                        &mut child,
                                        child_pid,
                                        shim_pid,
                                        &mut child_exit_status,
                                        &mut state,
                                        &mut attached,
                                        None,
                                        &mut socket_guard,
                                    )
                                    .await;
                                }
                                ClientFrame::Inspect => {
                                    if let Some(client) = attached.as_ref() {
                                        client.send(ShimFrame::Status {
                                            version: PROTOCOL_VERSION,
                                            mode: args.stdio,
                                            shim_pid,
                                            child_pid,
                                            child_alive: child_exit_status.is_none(),
                                            attached: true,
                                            bind_token: args.bind_token.clone(),
                                            label: args.label.clone(),
                                            exited: child_exit_status,
                                        });
                                    }
                                }
                                ClientFrame::Hello { .. } => {}
                            }
                        }
                    }
                }

                Some(res) = stdin_res_rx.recv() => {
                    match res {
                        StdinResult::Written { client_id, tag } => {
                            if let Some(client) = attached.as_ref()
                                && client.id == client_id
                            {
                                client.send(ShimFrame::StdinAck {
                                    tag,
                                    duplicate: false,
                                });
                            }
                        }
                        StdinResult::Failed {
                            client_id,
                            tag,
                            reason,
                        } => {
                            stdin_closed = true;
                            stdin_tx = None;
                            state.remove_stdin_tag(&tag);
                            if let Some(client) = attached.as_ref()
                                && client.id == client_id
                            {
                                client.send(ShimFrame::StdinError { tag, reason });
                            }
                        }
                    }
                }

                chunk = read_stream_opt(&mut stdout_reader), if !stdout_done && state.can_read_child_output() => {
                    match chunk {
                        Ok(Some((bytes, more))) => {
                            let frame = state.push_out(StreamKind::Stdout, more, bytes);
                            if let Some(client) = attached.as_ref() {
                                client.send(frame.to_shim_frame());
                            }
                        }
                        Ok(None) | Err(_) => {
                            stdout_done = true;
                            stdout_reader = None;
                            if let Some(exit) = child_exit_status
                                && stderr_done
                                && state.exited_seq.is_none()
                            {
                                emit_exited(&mut state, exit, attached.as_ref());
                            }
                        }
                    }
                }

                chunk = read_stream_opt(&mut stderr_reader), if !stderr_done && state.can_read_child_output() => {
                    match chunk {
                        Ok(Some((bytes, more))) => {
                            let frame = state.push_out(StreamKind::Stderr, more, bytes);
                            if let Some(client) = attached.as_ref() {
                                client.send(frame.to_shim_frame());
                            }
                        }
                        Ok(None) | Err(_) => {
                            stderr_done = true;
                            stderr_reader = None;
                            if let Some(exit) = child_exit_status
                                && stdout_done
                                && state.exited_seq.is_none()
                            {
                                emit_exited(&mut state, exit, attached.as_ref());
                            }
                        }
                    }
                }

                wait_res = child.wait(), if child_exit_status.is_none() => {
                    let exit = match wait_res {
                        Ok(status) => exit_status_info(status),
                        Err(_) => ExitStatusInfo {
                            code: Some(1),
                            signal: None,
                        },
                    };
                    child_exit_status = Some(exit);
                    stdin_closed = true;
                    stdin_tx = None;

                    if args.stdio == StdioMode::Inherit {
                        socket_guard.unlink_now();
                        if let Some(client) = attached.take() {
                            let frame = state.push_exited(exit);
                            client.flush_and_close(frame.to_shim_frame()).await;
                        }
                        return Ok(process_exit_code(exit));
                    }

                    if stdout_done && stderr_done && state.exited_seq.is_none() {
                        emit_exited(&mut state, exit, attached.as_ref());
                    }
                }
            }
        }
    }

    async fn read_stream_opt<R: AsyncRead + Unpin>(
        reader: &mut Option<LineReader<R>>,
    ) -> io::Result<Option<(Vec<u8>, bool)>> {
        match reader {
            Some(r) => r.next_chunk().await,
            None => Ok(None),
        }
    }

    fn emit_exited(state: &mut RingState, exit: ExitStatusInfo, attached: Option<&AttachedClient>) {
        let frame = state.push_exited(exit);
        if let Some(client) = attached {
            client.send(frame.to_shim_frame());
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_shutdown(
        child: &mut Child,
        child_pid: Option<u32>,
        shim_pid: u32,
        child_exit_status: &mut Option<ExitStatusInfo>,
        state: &mut RingState,
        attached: &mut Option<AttachedClient>,
        admin_stream: Option<UnixStream>,
        socket_guard: &mut SocketGuard,
    ) -> Result<u8, String> {
        let exit = if let Some(already) = *child_exit_status {
            already
        } else {
            let status = terminate_child_tree(child, child_pid, shim_pid).await;
            let info = status.map(exit_status_info).unwrap_or(ExitStatusInfo {
                code: None,
                signal: Some(Signal::SIGKILL as i32),
            });
            *child_exit_status = Some(info);
            info
        };

        // Unlink socket before finishing AdminShutdown reply so callers observe clean teardown.
        socket_guard.unlink_now();

        let exited_frame = if let Some(seq) = state.exited_seq {
            ShimFrame::Exited { seq, exit }
        } else {
            state.push_exited(exit).to_shim_frame()
        };

        if let Some(client) = attached.take() {
            client.flush_and_close(exited_frame.clone()).await;
        }
        if let Some(mut stream) = admin_stream {
            let _ = timeout(
                BEST_EFFORT_FLUSH_TIMEOUT,
                proto::write_shim_frame(&mut stream, &exited_frame),
            )
            .await;
        }

        Ok(process_exit_code(exit))
    }

    async fn terminate_child_tree(
        child: &mut Child,
        child_pid: Option<u32>,
        shim_pid: u32,
    ) -> Option<ExitStatus> {
        let Some(root_pid) = child_pid else {
            return child.wait().await.ok();
        };

        let initial_tree = collect_child_tree(root_pid, shim_pid);
        for &(pid, _) in &initial_tree {
            let _ = send_signal_to_pid(pid, Signal::SIGTERM);
        }

        let status = match timeout(SHUTDOWN_GRACE, child.wait()).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(_)) => None,
            Err(_) => {
                let mut kill_targets = collect_child_tree(root_pid, shim_pid);
                kill_targets.extend(still_matching_pids(&initial_tree));
                kill_targets.sort_unstable();
                kill_targets.dedup();
                for (pid, _) in kill_targets {
                    let _ = send_signal_to_pid(pid, Signal::SIGKILL);
                }
                child.wait().await.ok()
            }
        };

        // Reap any surviving descendants (e.g. background grandchildren that outlived the shell).
        for (pid, _) in still_matching_pids(&initial_tree) {
            if pid != root_pid {
                let _ = send_signal_to_pid(pid, Signal::SIGKILL);
            }
        }
        status
    }

    fn send_signal_to_pid(pid: u32, sig: Signal) -> nix::Result<()> {
        let Ok(raw) = i32::try_from(pid) else {
            return Ok(());
        };
        if raw <= 0 {
            return Ok(());
        }
        kill(Pid::from_raw(raw), sig)
    }

    fn to_nix_signal(kind: SignalKind) -> Signal {
        match kind {
            SignalKind::Term => Signal::SIGTERM,
            SignalKind::Int => Signal::SIGINT,
            SignalKind::Kill => Signal::SIGKILL,
        }
    }

    fn exit_status_info(status: ExitStatus) -> ExitStatusInfo {
        ExitStatusInfo {
            code: status.code(),
            signal: status.signal(),
        }
    }

    fn process_exit_code(exit: ExitStatusInfo) -> u8 {
        if let Some(code) = exit.code {
            (code & 0xff) as u8
        } else if let Some(sig) = exit.signal {
            (128i32.saturating_add(sig) & 0xff) as u8
        } else {
            1
        }
    }

    #[cfg(target_os = "linux")]
    fn read_proc_stat(pid: u32) -> Option<(u32, u32, u64)> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close_paren = raw.rfind(')')?;
        let mut fields = raw[close_paren + 1..].split_whitespace();
        let _state = fields.next()?;
        let ppid = fields.next()?.parse::<u32>().ok()?;
        let pgrp = fields.next()?.parse::<u32>().ok()?;
        // Field 22 (start_time) is 18 fields after pgrp (field 5).
        let start_time = fields.nth(16)?.parse::<u64>().ok()?;
        Some((ppid, pgrp, start_time))
    }

    #[cfg(target_os = "linux")]
    fn collect_child_tree(root_pid: u32, shim_pid: u32) -> Vec<(u32, u64)> {
        let mut children_by_ppid: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
        let mut pgrp_members: Vec<(u32, u64)> = Vec::new();
        let mut root_start = 0u64;
        let shim_is_pgrp_leader = getpgrp() == getpid();

        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let Ok(pid) = name.parse::<u32>() else {
                    continue;
                };
                if pid == shim_pid {
                    continue;
                }
                if let Some((ppid, pgrp, start_time)) = read_proc_stat(pid) {
                    if pid == root_pid {
                        root_start = start_time;
                    }
                    children_by_ppid
                        .entry(ppid)
                        .or_default()
                        .push((pid, start_time));
                    if shim_is_pgrp_leader && pgrp == shim_pid {
                        pgrp_members.push((pid, start_time));
                    }
                }
            }
        }

        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        let mut out = Vec::new();

        if root_pid != shim_pid && seen.insert(root_pid) {
            queue.push_back((root_pid, root_start));
        }
        for (pid, start) in pgrp_members {
            if seen.insert(pid) {
                queue.push_back((pid, start));
            }
        }

        while let Some((pid, start)) = queue.pop_front() {
            out.push((pid, start));
            if let Some(kids) = children_by_ppid.get(&pid) {
                for &(kid_pid, kid_start) in kids {
                    if seen.insert(kid_pid) {
                        queue.push_back((kid_pid, kid_start));
                    }
                }
            }
        }
        out
    }

    #[cfg(target_os = "linux")]
    fn still_matching_pids(snapshot: &[(u32, u64)]) -> Vec<(u32, u64)> {
        snapshot
            .iter()
            .copied()
            .filter(|&(pid, start)| {
                start != 0 && read_proc_stat(pid).is_some_and(|(_, _, cur)| cur == start)
            })
            .collect()
    }

    #[cfg(not(target_os = "linux"))]
    fn collect_child_tree(root_pid: u32, shim_pid: u32) -> Vec<(u32, u64)> {
        if root_pid != shim_pid {
            vec![(root_pid, 0)]
        } else {
            Vec::new()
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn still_matching_pids(_snapshot: &[(u32, u64)]) -> Vec<(u32, u64)> {
        Vec::new()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_args_distinguishes_orphan_zero_from_omitted() {
            let base = [
                "run",
                "--socket",
                "/tmp/akort-test.sock",
                "--bind-token",
                "tok",
                "--label",
                "lbl",
                "--stdio",
                "pipe",
            ];

            let mut omitted: Vec<OsString> = base.iter().map(OsString::from).collect();
            omitted.extend(["--", "echo", "hi"].into_iter().map(OsString::from));
            let parsed = parse_args(&omitted).expect("parse omitted").unwrap();
            assert_eq!(parsed.orphan_timeout, None);
            assert_eq!(parsed.ring_bytes, DEFAULT_RING_BYTES);

            let mut zero: Vec<OsString> = base.iter().map(OsString::from).collect();
            zero.extend(
                [
                    "--orphan-timeout-secs",
                    "0",
                    "--ring-bytes",
                    "4096",
                    "--",
                    "echo",
                ]
                .into_iter()
                .map(OsString::from),
            );
            let parsed_zero = parse_args(&zero).expect("parse zero").unwrap();
            assert_eq!(parsed_zero.orphan_timeout, Some(Duration::ZERO));
            assert_eq!(parsed_zero.ring_bytes, 4096);
        }

        #[tokio::test]
        async fn line_reader_splits_over_1mib_lines_with_more_flag() {
            let mut input = vec![b'a'; MAX_LINE_CHUNK_BYTES + 123];
            input.push(b'\n');
            input.extend_from_slice(b"short\n");
            let mut reader = LineReader::new(std::io::Cursor::new(input));

            let (c1, m1) = reader.next_chunk().await.unwrap().unwrap();
            assert_eq!(c1.len(), MAX_LINE_CHUNK_BYTES);
            assert!(m1);

            let (c2, m2) = reader.next_chunk().await.unwrap().unwrap();
            assert_eq!(c2.len(), 124);
            assert_eq!(c2.last(), Some(&b'\n'));
            assert!(!m2);

            let (c3, m3) = reader.next_chunk().await.unwrap().unwrap();
            assert_eq!(c3, b"short\n");
            assert!(!m3);

            assert!(reader.next_chunk().await.unwrap().is_none());
        }

        #[test]
        fn ring_state_backpressure_admits_one_frame_when_empty_and_caps_stdin_tags() {
            let mut state = RingState::new(4);
            assert!(state.can_read_child_output());
            let f1 = state.push_out(StreamKind::Stdout, false, b"0123456789".to_vec());
            assert_eq!(f1.seq(), 1);
            assert!(!state.can_read_child_output());
            assert!(!state.ack(1));
            assert!(state.can_read_child_output());
            assert_eq!(state.ring_bytes_used, 0);

            for i in 0..300 {
                state.record_stdin_tag(format!("tag-{i}"));
            }
            assert_eq!(state.stdin_tags.len(), MAX_STDIN_TAGS);
            assert!(!state.has_stdin_tag("tag-0"));
            assert!(state.has_stdin_tag("tag-299"));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn read_proc_stat_parses_ppid_pgrp_and_start_time() {
            let pid = std::process::id();
            let (ppid, pgrp, start_time) =
                read_proc_stat(pid).expect("read_proc_stat for current process");
            assert!(ppid > 0);
            assert_eq!(pgrp, getpgrp().as_raw() as u32);
            assert!(start_time > 0);
        }
    }
}
