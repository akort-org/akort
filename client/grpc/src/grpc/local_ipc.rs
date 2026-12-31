//! Unix domain socket and Windows named pipe connectors and SID checks.

#[cfg(windows)]
use std::future::Future;
use std::path::PathBuf;

use tonic::transport::{Channel, Endpoint};

use crate::ClientError;

pub(crate) fn unix_socket_path(endpoint: &str) -> Result<Option<PathBuf>, ClientError> {
    let trimmed = endpoint.trim();
    let Some(raw) = trimmed.strip_prefix("unix://") else {
        return Ok(None);
    };
    if raw.is_empty() || raw.starts_with('@') || raw.contains('\0') {
        return Err(ClientError::InvalidArgument(format!(
            "invalid unix socket endpoint: {endpoint}"
        )));
    }
    Ok(Some(PathBuf::from(raw)))
}

#[cfg(unix)]
pub(super) fn connect_unix_lazy(socket_path: PathBuf) -> Result<Channel, ClientError> {
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("unix endpoint: {error}")))?;
    Ok(endpoint.connect_with_connector_lazy(tower::service_fn(
        move |_uri: tonic::transport::Uri| {
            let path = socket_path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        },
    )))
}

#[cfg(not(unix))]
pub(super) fn connect_unix_lazy(_socket_path: PathBuf) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "unix domain sockets are only supported on unix targets".into(),
    ))
}

#[cfg(unix)]
pub(super) async fn connect_unix(socket_path: PathBuf) -> Result<Channel, ClientError> {
    let display = socket_path.display().to_string();
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("unix endpoint: {error}")))?;
    endpoint
        .connect_with_connector(tower::service_fn(move |_uri: tonic::transport::Uri| {
            let path = socket_path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .map_err(|error| ClientError::Transport(format!("unix://{display}: {error}")))
}

#[cfg(not(unix))]
pub(super) async fn connect_unix(_socket_path: PathBuf) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "unix domain sockets are only supported on unix targets".into(),
    ))
}

const LOCAL_PIPE_PREFIX: &str = r"\\.\pipe\";
pub(super) const MAX_PIPE_NAME_LEN: usize = 256;

/// Parses `npipe://<name>`, `pipe://<name>` or `\\.\pipe\<name>` into `\\.\pipe\<name>`; `None` for other schemes.
/// Fails closed on remote (`\\host\pipe\…`) or malformed names.
pub(crate) fn named_pipe_name(endpoint: &str) -> Result<Option<String>, ClientError> {
    let trimmed = endpoint.trim();
    let invalid =
        || ClientError::InvalidArgument(format!("invalid named pipe endpoint: {trimmed}"));
    let raw = if let Some(rest) = strip_prefix_ascii_ci(trimmed, "npipe://")
        .or_else(|| strip_prefix_ascii_ci(trimmed, "pipe://"))
    {
        match local_pipe_suffix(rest) {
            Some(suffix) => suffix,
            None if rest.starts_with(r"\\") || rest.starts_with("//") => return Err(invalid()),
            None => rest.strip_prefix('/').unwrap_or(rest),
        }
    } else if trimmed.starts_with(r"\\") {
        local_pipe_suffix(trimmed).ok_or_else(invalid)?
    } else {
        return Ok(None);
    };
    let valid = !raw.is_empty()
        && !raw.contains("..")
        && !raw
            .chars()
            .any(|c| c == '\\' || c == '/' || c.is_control() || c.is_whitespace())
        && LOCAL_PIPE_PREFIX.len() + raw.len() <= MAX_PIPE_NAME_LEN;
    if !valid {
        return Err(invalid());
    }
    if let Some(sid) = strip_prefix_ascii_ci(raw, "akortd-") {
        validate_windows_sid(sid).map_err(|_| invalid())?;
    }
    Ok(Some(format!("{LOCAL_PIPE_PREFIX}{raw}")))
}

fn local_pipe_suffix(name: &str) -> Option<&str> {
    strip_prefix_ascii_ci(name, LOCAL_PIPE_PREFIX)
        .or_else(|| strip_prefix_ascii_ci(name, "//./pipe/"))
}

fn strip_prefix_ascii_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// MS-DTYP §2.4.2.1 SID `S-1-<authority>-<sub>{1,15}`: authority is a canonical `u32` or `0x` + 12 hex digits >= 2^32.
pub(super) fn validate_windows_sid(sid: &str) -> Result<&str, ClientError> {
    fn canonical_u32(part: &str) -> bool {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
            && part.parse::<u32>().is_ok()
    }
    let valid = sid.strip_prefix("S-1-").is_some_and(|rest| {
        let mut parts = rest.split('-');
        let authority = parts.next().unwrap_or_default();
        let authority_ok = match authority.strip_prefix("0x") {
            Some(hex) => {
                hex.len() == 12
                    && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    && u64::from_str_radix(hex, 16).is_ok_and(|value| value > u64::from(u32::MAX))
            }
            None => canonical_u32(authority),
        };
        let subs: Vec<&str> = parts.collect();
        authority_ok && (1..=15).contains(&subs.len()) && subs.iter().all(|sub| canonical_u32(sub))
    });
    if valid {
        Ok(sid)
    } else {
        Err(ClientError::InvalidArgument(format!(
            "invalid Windows SID: {sid}"
        )))
    }
}

/// The per-user daemon pipe `\\.\pipe\akortd-<SID>` for a string SID such as `S-1-5-21-…`.
pub(crate) fn windows_pipe_name_for_sid(sid: &str) -> Result<String, ClientError> {
    Ok(format!(
        r"{LOCAL_PIPE_PREFIX}akortd-{}",
        validate_windows_sid(sid)?
    ))
}

/// Owner credentials only ever go to the current user's pipe: an `akortd-<SID>` name must name `current_sid`.
#[cfg(any(windows, test))]
pub(super) fn check_pipe_names_current_user(
    pipe_name: &str,
    current_sid: &str,
) -> Result<(), ClientError> {
    let Some(name) = strip_prefix_ascii_ci(pipe_name, LOCAL_PIPE_PREFIX) else {
        return Err(ClientError::InvalidArgument(format!(
            "invalid named pipe endpoint: {pipe_name}"
        )));
    };
    if let Some(sid) = strip_prefix_ascii_ci(name, "akortd-") {
        validate_windows_sid(sid)?;
        if sid != current_sid {
            return Err(ClientError::InvalidArgument(format!(
                "named pipe {pipe_name} belongs to {sid}, not the current user {current_sid}"
            )));
        }
    }
    Ok(())
}

/// The current user's daemon pipe, from the process token's user SID.
#[cfg(windows)]
pub(crate) fn default_named_pipe_name() -> Result<String, ClientError> {
    windows_pipe_name_for_sid(&current_user_sid()?)
}

#[cfg(windows)]
fn current_user_sid() -> Result<String, ClientError> {
    win32::current_user_sid().map_err(|error| ClientError::Transport(error.to_string()))
}

/// The only unsafe in akort-client: minimal Win32 token, SID and pipe-server queries with no safe std equivalent.
#[cfg(windows)]
mod win32 {
    use std::io;

    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful open call and is closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }

    struct LocalString(*mut u16);

    impl Drop for LocalString {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: `self.0` was allocated by `ConvertSidToStringSidW` and is freed only here.
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    fn failed(call: &str) -> io::Error {
        let error = io::Error::last_os_error();
        io::Error::new(error.kind(), format!("{call}: {error}"))
    }

    pub(super) fn current_user_sid() -> io::Result<String> {
        token_user_sid(&current_process_token()?)
    }

    /// Rejects the pipe unless the process serving it runs as `expected_sid`.
    pub(super) fn verify_pipe_server_owner(
        client: &NamedPipeClient,
        expected_sid: &str,
    ) -> io::Result<()> {
        let owner = pipe_server_pid(client)
            .and_then(|pid| token_user_sid(&process_token(pid)?))
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("cannot verify the named pipe server owner: {error}"),
                )
            })?;
        if owner != expected_sid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("named pipe server runs as {owner}, expected {expected_sid}"),
            ));
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    fn pipe_server_pid(client: &NamedPipeClient) -> io::Result<u32> {
        use std::os::windows::io::AsRawHandle;
        let mut pid = 0u32;
        // SAFETY: the handle is a live pipe client handle borrowed for this call; `pid` is a valid out pointer.
        if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) } == 0 {
            return Err(failed("GetNamedPipeServerProcessId"));
        }
        Ok(pid)
    }

    #[allow(unsafe_code)]
    fn current_process_token() -> io::Result<HandleGuard> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `token` is a valid out pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(failed("OpenProcessToken"));
        }
        Ok(HandleGuard(token))
    }

    #[allow(unsafe_code)]
    fn process_token(pid: u32) -> io::Result<HandleGuard> {
        // SAFETY: plain Win32 call; a null return is checked below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(failed("OpenProcess"));
        }
        let process = HandleGuard(process);
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: `process` is a live process handle; `token` is a valid out pointer.
        if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
            return Err(failed("OpenProcessToken"));
        }
        Ok(HandleGuard(token))
    }

    #[allow(unsafe_code)]
    fn token_user_sid(token: &HandleGuard) -> io::Result<String> {
        let mut needed = 0u32;
        // SAFETY: a null buffer of length 0 only queries the required size into `needed`.
        unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(failed("GetTokenInformation"));
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
        // SAFETY: `buffer` is 8-byte aligned and at least `needed` bytes long.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(failed("GetTokenInformation"));
        }
        // SAFETY: the call succeeded, so `buffer` starts with an initialized `TOKEN_USER` whose SID points into it.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut wide: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is valid while `buffer` lives; `wide` is a valid out pointer.
        if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
            return Err(failed("ConvertSidToStringSidW"));
        }
        let wide = LocalString(wide);
        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
        let len = (0..)
            .take_while(|&i| unsafe { *wide.0.add(i) } != 0)
            .count();
        // SAFETY: `len` code units before the terminator are initialized.
        let units = unsafe { std::slice::from_raw_parts(wide.0, len) };
        String::from_utf16(units).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ConvertSidToStringSidW: non-UTF-16 SID",
            )
        })
    }
}

#[cfg(windows)]
async fn open_named_pipe(
    name: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    const BUSY_RETRIES: u32 = 20;
    let mut retries = 0;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && retries < BUSY_RETRIES =>
            {
                retries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}

/// Every dial and reconnect verifies the pipe server runs as the current user before tonic sends credentials.
#[cfg(windows)]
fn named_pipe_connector(
    pipe_name: String,
) -> Result<
    impl tower::Service<
        tonic::transport::Uri,
        Response = hyper_util::rt::TokioIo<tokio::net::windows::named_pipe::NamedPipeClient>,
        Error = std::io::Error,
        Future = impl Future<
            Output = std::io::Result<
                hyper_util::rt::TokioIo<tokio::net::windows::named_pipe::NamedPipeClient>,
            >,
        > + Send,
    > + Clone,
    ClientError,
> {
    let expected_sid = current_user_sid()?;
    check_pipe_names_current_user(&pipe_name, &expected_sid)?;
    Ok(tower::service_fn(move |_uri: tonic::transport::Uri| {
        let name = pipe_name.clone();
        let expected_sid = expected_sid.clone();
        async move {
            let client = open_named_pipe(&name).await?;
            win32::verify_pipe_server_owner(&client, &expected_sid)?;
            Ok(hyper_util::rt::TokioIo::new(client))
        }
    }))
}

#[cfg(windows)]
pub(super) fn connect_named_pipe_lazy(pipe_name: String) -> Result<Channel, ClientError> {
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("named pipe endpoint: {error}")))?;
    Ok(endpoint.connect_with_connector_lazy(named_pipe_connector(pipe_name)?))
}

#[cfg(windows)]
pub(super) async fn connect_named_pipe(pipe_name: String) -> Result<Channel, ClientError> {
    let display = pipe_name.clone();
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("named pipe endpoint: {error}")))?;
    endpoint
        .connect_with_connector(named_pipe_connector(pipe_name)?)
        .await
        .map_err(|error| ClientError::Transport(format!("{display}: {error}")))
}

#[cfg(not(windows))]
pub(super) fn connect_named_pipe_lazy(_pipe_name: String) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "Windows named pipes are only supported on Windows".into(),
    ))
}

#[cfg(not(windows))]
pub(super) async fn connect_named_pipe(_pipe_name: String) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "Windows named pipes are only supported on Windows".into(),
    ))
}
