use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RunArgs {
    pub(super) socket: PathBuf,
    pub(super) bind_token: String,
    pub(super) label: String,
    pub(super) stdio: StdioMode,
    pub(super) orphan_timeout: Option<Duration>,
    pub(super) ring_bytes: usize,
    stderr_log: Option<PathBuf>,
    pub(super) program: OsString,
    pub(super) program_args: Vec<OsString>,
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

pub(super) fn parse_args(args: &[OsString]) -> Result<Option<RunArgs>, String> {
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

    let sep = sep_index.ok_or_else(|| "missing `-- <program> [args...]` separator".to_string())?;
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
