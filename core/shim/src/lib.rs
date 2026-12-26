#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use rand::RngCore;

pub mod client;

pub use proto::{ClientFrame, ShimFrame, ct_eq_token};

pub const PROTOCOL_VERSION: u32 = 1;
pub const SHIMS_DIR: &str = "shims";
pub const BINARY_NAME: &str = "akort-shim";
/// The `StdinError` reason of a frame the shim refused without writing any of it.
pub const STDIN_CLOSED: &str = "stdin closed";
pub const ENV_SHIM_BIN: &str = "AKORT_SHIM_BIN";
pub const DEFAULT_ORPHAN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const DEFAULT_RING_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_FRAME: usize = 2 * 1024 * 1024;
// macOS `sockaddr_un.sun_path` is 104 bytes including the trailing NUL.
pub const MAX_SUN_PATH_BYTES: usize = 103;

const SHIM_URI_PREFIX: &str = "akort-shim:";
const SHIM_ID_HEX_LEN: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum ShimError {
    #[error("invalid shim id: {0}")]
    InvalidShimId(String),
    #[error("invalid shim uri: {0}")]
    InvalidShimUri(String),
    #[error("socket path exceeds {MAX_SUN_PATH_BYTES} bytes ({len} bytes): {path:?}")]
    SocketPathTooLong { path: PathBuf, len: usize },
    #[error("invalid stdio mode: {0}")]
    InvalidStdioMode(String),
    #[error("frame exceeds maximum size of {MAX_FRAME} bytes ({len} bytes)")]
    FrameTooLarge { len: usize },
    #[error("unknown frame tag: 0x{0:02x}")]
    UnknownFrameTag(u8),
    #[error("malformed frame: {0}")]
    MalformedFrame(String),
    #[error("unexpected frame: {0}")]
    UnexpectedFrame(String),
    #[error("shim refused attach: {0}")]
    Refused(String),
    #[error("shim connection closed unexpectedly")]
    UnexpectedEof,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShimId(String);

impl ShimId {
    pub fn new() -> Self {
        let mut bytes = [0u8; SHIM_ID_HEX_LEN / 2];
        rand::rng().fill_bytes(&mut bytes);
        Self(hex::encode(bytes))
    }

    pub fn parse(input: &str) -> Result<Self, ShimError> {
        if input.len() != SHIM_ID_HEX_LEN
            || !input
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(ShimError::InvalidShimId(input.to_string()));
        }
        Ok(Self(input.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ShimId {
    fn default() -> Self {
        Self::new()
    }
}

impl AsRef<str> for ShimId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ShimId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ShimId {
    type Err = ShimError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

pub fn shim_uri(id: &ShimId) -> String {
    format!("{SHIM_URI_PREFIX}{}", id.as_str())
}

pub fn parse_shim_uri(uri: &str) -> Result<ShimId, ShimError> {
    let Some(rest) = uri.strip_prefix(SHIM_URI_PREFIX) else {
        return Err(ShimError::InvalidShimUri(uri.to_string()));
    };
    ShimId::parse(rest).map_err(|_| ShimError::InvalidShimUri(uri.to_string()))
}

pub fn socket_path(state_dir: &Path, id: &ShimId) -> Result<PathBuf, ShimError> {
    let path = state_dir
        .join(SHIMS_DIR)
        .join(format!("{}.sock", id.as_str()));
    let len = path.as_os_str().as_encoded_bytes().len();
    if len > MAX_SUN_PATH_BYTES {
        return Err(ShimError::SocketPathTooLong { path, len });
    }
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StdioMode {
    Pipe,
    Inherit,
}

impl StdioMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pipe => "pipe",
            Self::Inherit => "inherit",
        }
    }
}

impl fmt::Display for StdioMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StdioMode {
    type Err = ShimError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pipe" => Ok(Self::Pipe),
            "inherit" => Ok(Self::Inherit),
            other => Err(ShimError::InvalidStdioMode(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimCommand {
    pub binary: PathBuf,
    pub socket: PathBuf,
    pub bind_token: String,
    pub label: String,
    pub stdio: StdioMode,
    pub orphan_timeout: Option<Duration>,
    pub ring_bytes: usize,
    pub stderr_log: Option<PathBuf>,
}

impl ShimCommand {
    pub fn argv(&self) -> Vec<OsString> {
        let mut argv = Vec::with_capacity(17);
        argv.push(self.binary.as_os_str().to_os_string());
        argv.push(OsString::from("run"));
        argv.push(OsString::from("--socket"));
        argv.push(self.socket.as_os_str().to_os_string());
        argv.push(OsString::from("--bind-token"));
        argv.push(OsString::from(&self.bind_token));
        argv.push(OsString::from("--label"));
        argv.push(OsString::from(&self.label));
        argv.push(OsString::from("--stdio"));
        argv.push(OsString::from(self.stdio.as_str()));
        if let Some(timeout) = self.orphan_timeout {
            argv.push(OsString::from("--orphan-timeout-secs"));
            argv.push(OsString::from(timeout.as_secs().to_string()));
        }
        argv.push(OsString::from("--ring-bytes"));
        argv.push(OsString::from(self.ring_bytes.to_string()));
        if let Some(stderr_log) = &self.stderr_log {
            argv.push(OsString::from("--stderr-log"));
            argv.push(stderr_log.as_os_str().to_os_string());
        }
        argv.push(OsString::from("--"));
        argv
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalKind {
    Term,
    Int,
    Kill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExitStatusInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusInfo {
    pub version: u32,
    pub mode: StdioMode,
    pub shim_pid: u32,
    pub child_pid: Option<u32>,
    pub child_alive: bool,
    pub attached: bool,
    pub bind_token: String,
    pub label: String,
    pub exited: Option<ExitStatusInfo>,
}

impl From<StatusInfo> for ShimFrame {
    fn from(info: StatusInfo) -> Self {
        Self::Status {
            version: info.version,
            mode: info.mode,
            shim_pid: info.shim_pid,
            child_pid: info.child_pid,
            child_alive: info.child_alive,
            attached: info.attached,
            bind_token: info.bind_token,
            label: info.label,
            exited: info.exited,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeInfo {
    pub version: u32,
    pub mode: StdioMode,
    pub shim_pid: u32,
    pub child_pid: Option<u32>,
    pub bind_token: String,
    pub label: String,
    pub acked_seq: u64,
    pub next_seq: u64,
    pub stdin_tags: Vec<String>,
    pub exited: Option<ExitStatusInfo>,
}

impl From<WelcomeInfo> for ShimFrame {
    fn from(info: WelcomeInfo) -> Self {
        Self::Welcome {
            version: info.version,
            mode: info.mode,
            shim_pid: info.shim_pid,
            child_pid: info.child_pid,
            bind_token: info.bind_token,
            label: info.label,
            acked_seq: info.acked_seq,
            next_seq: info.next_seq,
            stdin_tags: info.stdin_tags,
            exited: info.exited,
        }
    }
}

pub mod proto {
    use subtle::ConstantTimeEq;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    use crate::{ExitStatusInfo, MAX_FRAME, ShimError, SignalKind, StdioMode, StreamKind};

    const TAG_CLIENT_INSPECT: u8 = 0x01;
    const TAG_CLIENT_ADMIN_SHUTDOWN: u8 = 0x02;
    const TAG_CLIENT_HELLO: u8 = 0x03;
    const TAG_CLIENT_STDIN: u8 = 0x04;
    const TAG_CLIENT_CLOSE_STDIN: u8 = 0x05;
    const TAG_CLIENT_SIGNAL: u8 = 0x06;
    const TAG_CLIENT_ACK: u8 = 0x07;
    const TAG_CLIENT_SHUTDOWN: u8 = 0x08;

    const TAG_SHIM_STATUS: u8 = 0x81;
    const TAG_SHIM_WELCOME: u8 = 0x82;
    const TAG_SHIM_OUT: u8 = 0x83;
    const TAG_SHIM_EXITED: u8 = 0x84;
    const TAG_SHIM_STDIN_ACK: u8 = 0x85;
    const TAG_SHIM_STDIN_ERROR: u8 = 0x86;
    const TAG_SHIM_REFUSED: u8 = 0x87;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ClientFrame {
        Inspect,
        AdminShutdown,
        Hello { version: u32, bind_token: String },
        Stdin { tag: String, bytes: Vec<u8> },
        CloseStdin,
        Signal { kind: SignalKind },
        Ack { seq: u64 },
        Shutdown,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ShimFrame {
        Status {
            version: u32,
            mode: StdioMode,
            shim_pid: u32,
            child_pid: Option<u32>,
            child_alive: bool,
            attached: bool,
            bind_token: String,
            label: String,
            exited: Option<ExitStatusInfo>,
        },
        Welcome {
            version: u32,
            mode: StdioMode,
            shim_pid: u32,
            child_pid: Option<u32>,
            bind_token: String,
            label: String,
            acked_seq: u64,
            next_seq: u64,
            stdin_tags: Vec<String>,
            exited: Option<ExitStatusInfo>,
        },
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
        StdinAck {
            tag: String,
            duplicate: bool,
        },
        StdinError {
            tag: String,
            reason: String,
        },
        Refused {
            reason: String,
        },
    }

    pub fn ct_eq_token(a: &str, b: &str) -> bool {
        bool::from(a.as_bytes().ct_eq(b.as_bytes()))
    }

    pub fn encode_client_frame(frame: &ClientFrame) -> Result<Vec<u8>, ShimError> {
        let mut enc = Encoder::new();
        match frame {
            ClientFrame::Inspect => enc.put_u8(TAG_CLIENT_INSPECT),
            ClientFrame::AdminShutdown => enc.put_u8(TAG_CLIENT_ADMIN_SHUTDOWN),
            ClientFrame::Hello {
                version,
                bind_token,
            } => {
                enc.put_u8(TAG_CLIENT_HELLO);
                enc.put_u32(*version);
                enc.put_str(bind_token)?;
            }
            ClientFrame::Stdin { tag, bytes } => {
                enc.put_u8(TAG_CLIENT_STDIN);
                enc.put_str(tag)?;
                enc.put_bytes(bytes)?;
            }
            ClientFrame::CloseStdin => enc.put_u8(TAG_CLIENT_CLOSE_STDIN),
            ClientFrame::Signal { kind } => {
                enc.put_u8(TAG_CLIENT_SIGNAL);
                enc.put_signal(*kind);
            }
            ClientFrame::Ack { seq } => {
                enc.put_u8(TAG_CLIENT_ACK);
                enc.put_u64(*seq);
            }
            ClientFrame::Shutdown => enc.put_u8(TAG_CLIENT_SHUTDOWN),
        }
        enc.finish()
    }

    pub fn decode_client_frame(payload: &[u8]) -> Result<ClientFrame, ShimError> {
        let mut dec = Decoder::new(payload)?;
        let tag = dec.get_u8()?;
        let frame = match tag {
            TAG_CLIENT_INSPECT => ClientFrame::Inspect,
            TAG_CLIENT_ADMIN_SHUTDOWN => ClientFrame::AdminShutdown,
            TAG_CLIENT_HELLO => ClientFrame::Hello {
                version: dec.get_u32()?,
                bind_token: dec.get_string()?,
            },
            TAG_CLIENT_STDIN => ClientFrame::Stdin {
                tag: dec.get_string()?,
                bytes: dec.get_bytes()?,
            },
            TAG_CLIENT_CLOSE_STDIN => ClientFrame::CloseStdin,
            TAG_CLIENT_SIGNAL => ClientFrame::Signal {
                kind: dec.get_signal()?,
            },
            TAG_CLIENT_ACK => ClientFrame::Ack {
                seq: dec.get_u64()?,
            },
            TAG_CLIENT_SHUTDOWN => ClientFrame::Shutdown,
            other => return Err(ShimError::UnknownFrameTag(other)),
        };
        dec.finish()?;
        Ok(frame)
    }

    pub fn encode_shim_frame(frame: &ShimFrame) -> Result<Vec<u8>, ShimError> {
        let mut enc = Encoder::new();
        match frame {
            ShimFrame::Status {
                version,
                mode,
                shim_pid,
                child_pid,
                child_alive,
                attached,
                bind_token,
                label,
                exited,
            } => {
                enc.put_u8(TAG_SHIM_STATUS);
                enc.put_u32(*version);
                enc.put_stdio_mode(*mode);
                enc.put_u32(*shim_pid);
                enc.put_opt_u32(*child_pid);
                enc.put_bool(*child_alive);
                enc.put_bool(*attached);
                enc.put_str(bind_token)?;
                enc.put_str(label)?;
                enc.put_opt_exit(*exited);
            }
            ShimFrame::Welcome {
                version,
                mode,
                shim_pid,
                child_pid,
                bind_token,
                label,
                acked_seq,
                next_seq,
                stdin_tags,
                exited,
            } => {
                enc.put_u8(TAG_SHIM_WELCOME);
                enc.put_u32(*version);
                enc.put_stdio_mode(*mode);
                enc.put_u32(*shim_pid);
                enc.put_opt_u32(*child_pid);
                enc.put_str(bind_token)?;
                enc.put_str(label)?;
                enc.put_u64(*acked_seq);
                enc.put_u64(*next_seq);
                enc.put_strings(stdin_tags)?;
                enc.put_opt_exit(*exited);
            }
            ShimFrame::Out {
                seq,
                stream,
                more,
                bytes,
            } => {
                enc.put_u8(TAG_SHIM_OUT);
                enc.put_u64(*seq);
                enc.put_stream(*stream);
                enc.put_bool(*more);
                enc.put_bytes(bytes)?;
            }
            ShimFrame::Exited { seq, exit } => {
                enc.put_u8(TAG_SHIM_EXITED);
                enc.put_u64(*seq);
                enc.put_exit(*exit);
            }
            ShimFrame::StdinAck { tag, duplicate } => {
                enc.put_u8(TAG_SHIM_STDIN_ACK);
                enc.put_str(tag)?;
                enc.put_bool(*duplicate);
            }
            ShimFrame::StdinError { tag, reason } => {
                enc.put_u8(TAG_SHIM_STDIN_ERROR);
                enc.put_str(tag)?;
                enc.put_str(reason)?;
            }
            ShimFrame::Refused { reason } => {
                enc.put_u8(TAG_SHIM_REFUSED);
                enc.put_str(reason)?;
            }
        }
        enc.finish()
    }

    pub fn decode_shim_frame(payload: &[u8]) -> Result<ShimFrame, ShimError> {
        let mut dec = Decoder::new(payload)?;
        let tag = dec.get_u8()?;
        let frame = match tag {
            TAG_SHIM_STATUS => ShimFrame::Status {
                version: dec.get_u32()?,
                mode: dec.get_stdio_mode()?,
                shim_pid: dec.get_u32()?,
                child_pid: dec.get_opt_u32()?,
                child_alive: dec.get_bool()?,
                attached: dec.get_bool()?,
                bind_token: dec.get_string()?,
                label: dec.get_string()?,
                exited: dec.get_opt_exit()?,
            },
            TAG_SHIM_WELCOME => ShimFrame::Welcome {
                version: dec.get_u32()?,
                mode: dec.get_stdio_mode()?,
                shim_pid: dec.get_u32()?,
                child_pid: dec.get_opt_u32()?,
                bind_token: dec.get_string()?,
                label: dec.get_string()?,
                acked_seq: dec.get_u64()?,
                next_seq: dec.get_u64()?,
                stdin_tags: dec.get_strings()?,
                exited: dec.get_opt_exit()?,
            },
            TAG_SHIM_OUT => ShimFrame::Out {
                seq: dec.get_u64()?,
                stream: dec.get_stream()?,
                more: dec.get_bool()?,
                bytes: dec.get_bytes()?,
            },
            TAG_SHIM_EXITED => ShimFrame::Exited {
                seq: dec.get_u64()?,
                exit: dec.get_exit()?,
            },
            TAG_SHIM_STDIN_ACK => ShimFrame::StdinAck {
                tag: dec.get_string()?,
                duplicate: dec.get_bool()?,
            },
            TAG_SHIM_STDIN_ERROR => ShimFrame::StdinError {
                tag: dec.get_string()?,
                reason: dec.get_string()?,
            },
            TAG_SHIM_REFUSED => ShimFrame::Refused {
                reason: dec.get_string()?,
            },
            other => return Err(ShimError::UnknownFrameTag(other)),
        };
        dec.finish()?;
        Ok(frame)
    }

    pub async fn read_client_frame<R: AsyncRead + Unpin>(
        reader: &mut R,
    ) -> Result<Option<ClientFrame>, ShimError> {
        let Some(payload) = read_payload(reader).await? else {
            return Ok(None);
        };
        decode_client_frame(&payload).map(Some)
    }

    pub async fn write_client_frame<W: AsyncWrite + Unpin>(
        writer: &mut W,
        frame: &ClientFrame,
    ) -> Result<(), ShimError> {
        let payload = encode_client_frame(frame)?;
        write_payload(writer, &payload).await
    }

    pub async fn read_shim_frame<R: AsyncRead + Unpin>(
        reader: &mut R,
    ) -> Result<Option<ShimFrame>, ShimError> {
        let Some(payload) = read_payload(reader).await? else {
            return Ok(None);
        };
        decode_shim_frame(&payload).map(Some)
    }

    pub async fn write_shim_frame<W: AsyncWrite + Unpin>(
        writer: &mut W,
        frame: &ShimFrame,
    ) -> Result<(), ShimError> {
        let payload = encode_shim_frame(frame)?;
        write_payload(writer, &payload).await
    }

    async fn read_payload<R: AsyncRead + Unpin>(
        reader: &mut R,
    ) -> Result<Option<Vec<u8>>, ShimError> {
        let mut len_buf = [0u8; 4];
        let mut filled = 0;
        while filled < len_buf.len() {
            let n = reader.read(&mut len_buf[filled..]).await?;
            if n == 0 {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(ShimError::UnexpectedEof);
            }
            filled += n;
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 {
            return Err(ShimError::MalformedFrame("empty frame".to_string()));
        }
        if len > MAX_FRAME {
            return Err(ShimError::FrameTooLarge { len });
        }
        let mut buf = vec![0u8; len];
        match reader.read_exact(&mut buf).await {
            Ok(_) => Ok(Some(buf)),
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(ShimError::UnexpectedEof)
            }
            Err(err) => Err(ShimError::Io(err)),
        }
    }

    async fn write_payload<W: AsyncWrite + Unpin>(
        writer: &mut W,
        payload: &[u8],
    ) -> Result<(), ShimError> {
        if payload.len() > MAX_FRAME {
            return Err(ShimError::FrameTooLarge { len: payload.len() });
        }
        let len = u32::try_from(payload.len())
            .map_err(|_| ShimError::FrameTooLarge { len: payload.len() })?;
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&len.to_le_bytes());
        framed.extend_from_slice(payload);
        writer.write_all(&framed).await?;
        writer.flush().await?;
        Ok(())
    }

    struct Encoder {
        buf: Vec<u8>,
    }

    impl Encoder {
        fn new() -> Self {
            Self {
                buf: Vec::with_capacity(64),
            }
        }

        fn ensure_budget(&self, extra: usize) -> Result<(), ShimError> {
            let len = self.buf.len().saturating_add(extra);
            if len > MAX_FRAME {
                return Err(ShimError::FrameTooLarge { len });
            }
            Ok(())
        }

        fn put_u8(&mut self, value: u8) {
            self.buf.push(value);
        }

        fn put_bool(&mut self, value: bool) {
            self.buf.push(u8::from(value));
        }

        fn put_u32(&mut self, value: u32) {
            self.buf.extend_from_slice(&value.to_le_bytes());
        }

        fn put_i32(&mut self, value: i32) {
            self.buf.extend_from_slice(&value.to_le_bytes());
        }

        fn put_u64(&mut self, value: u64) {
            self.buf.extend_from_slice(&value.to_le_bytes());
        }

        fn put_opt_u32(&mut self, value: Option<u32>) {
            match value {
                None => self.put_u8(0),
                Some(v) => {
                    self.put_u8(1);
                    self.put_u32(v);
                }
            }
        }

        fn put_opt_i32(&mut self, value: Option<i32>) {
            match value {
                None => self.put_u8(0),
                Some(v) => {
                    self.put_u8(1);
                    self.put_i32(v);
                }
            }
        }

        fn put_exit(&mut self, exit: ExitStatusInfo) {
            self.put_opt_i32(exit.code);
            self.put_opt_i32(exit.signal);
        }

        fn put_opt_exit(&mut self, exit: Option<ExitStatusInfo>) {
            match exit {
                None => self.put_u8(0),
                Some(info) => {
                    self.put_u8(1);
                    self.put_exit(info);
                }
            }
        }

        fn put_stdio_mode(&mut self, mode: StdioMode) {
            self.put_u8(match mode {
                StdioMode::Pipe => 0,
                StdioMode::Inherit => 1,
            });
        }

        fn put_stream(&mut self, stream: StreamKind) {
            self.put_u8(match stream {
                StreamKind::Stdout => 0,
                StreamKind::Stderr => 1,
            });
        }

        fn put_signal(&mut self, kind: SignalKind) {
            self.put_u8(match kind {
                SignalKind::Term => 0,
                SignalKind::Int => 1,
                SignalKind::Kill => 2,
            });
        }

        fn put_bytes(&mut self, bytes: &[u8]) -> Result<(), ShimError> {
            self.ensure_budget(4usize.saturating_add(bytes.len()))?;
            let len = u32::try_from(bytes.len())
                .map_err(|_| ShimError::FrameTooLarge { len: bytes.len() })?;
            self.put_u32(len);
            self.buf.extend_from_slice(bytes);
            Ok(())
        }

        fn put_str(&mut self, value: &str) -> Result<(), ShimError> {
            self.put_bytes(value.as_bytes())
        }

        fn put_strings(&mut self, values: &[String]) -> Result<(), ShimError> {
            let count = u32::try_from(values.len())
                .map_err(|_| ShimError::FrameTooLarge { len: values.len() })?;
            self.ensure_budget(4)?;
            self.put_u32(count);
            for value in values {
                self.put_str(value)?;
            }
            Ok(())
        }

        fn finish(self) -> Result<Vec<u8>, ShimError> {
            if self.buf.len() > MAX_FRAME {
                return Err(ShimError::FrameTooLarge {
                    len: self.buf.len(),
                });
            }
            Ok(self.buf)
        }
    }

    struct Decoder<'a> {
        input: &'a [u8],
    }

    impl<'a> Decoder<'a> {
        fn new(payload: &'a [u8]) -> Result<Self, ShimError> {
            if payload.is_empty() {
                return Err(ShimError::MalformedFrame("empty frame".to_string()));
            }
            if payload.len() > MAX_FRAME {
                return Err(ShimError::FrameTooLarge { len: payload.len() });
            }
            Ok(Self { input: payload })
        }

        fn take(&mut self, n: usize) -> Result<&'a [u8], ShimError> {
            if self.input.len() < n {
                return Err(ShimError::MalformedFrame("truncated frame".to_string()));
            }
            let (head, tail) = self.input.split_at(n);
            self.input = tail;
            Ok(head)
        }

        fn get_u8(&mut self) -> Result<u8, ShimError> {
            Ok(self.take(1)?[0])
        }

        fn get_bool(&mut self) -> Result<bool, ShimError> {
            match self.get_u8()? {
                0 => Ok(false),
                1 => Ok(true),
                other => Err(ShimError::MalformedFrame(format!(
                    "invalid bool discriminant: {other}"
                ))),
            }
        }

        fn get_u32(&mut self) -> Result<u32, ShimError> {
            let bytes: [u8; 4] = self.take(4)?.try_into().expect("slice length is 4");
            Ok(u32::from_le_bytes(bytes))
        }

        fn get_i32(&mut self) -> Result<i32, ShimError> {
            let bytes: [u8; 4] = self.take(4)?.try_into().expect("slice length is 4");
            Ok(i32::from_le_bytes(bytes))
        }

        fn get_u64(&mut self) -> Result<u64, ShimError> {
            let bytes: [u8; 8] = self.take(8)?.try_into().expect("slice length is 8");
            Ok(u64::from_le_bytes(bytes))
        }

        fn get_opt_u32(&mut self) -> Result<Option<u32>, ShimError> {
            match self.get_u8()? {
                0 => Ok(None),
                1 => Ok(Some(self.get_u32()?)),
                other => Err(ShimError::MalformedFrame(format!(
                    "invalid option discriminant: {other}"
                ))),
            }
        }

        fn get_opt_i32(&mut self) -> Result<Option<i32>, ShimError> {
            match self.get_u8()? {
                0 => Ok(None),
                1 => Ok(Some(self.get_i32()?)),
                other => Err(ShimError::MalformedFrame(format!(
                    "invalid option discriminant: {other}"
                ))),
            }
        }

        fn get_exit(&mut self) -> Result<ExitStatusInfo, ShimError> {
            Ok(ExitStatusInfo {
                code: self.get_opt_i32()?,
                signal: self.get_opt_i32()?,
            })
        }

        fn get_opt_exit(&mut self) -> Result<Option<ExitStatusInfo>, ShimError> {
            match self.get_u8()? {
                0 => Ok(None),
                1 => Ok(Some(self.get_exit()?)),
                other => Err(ShimError::MalformedFrame(format!(
                    "invalid option discriminant: {other}"
                ))),
            }
        }

        fn get_stdio_mode(&mut self) -> Result<StdioMode, ShimError> {
            match self.get_u8()? {
                0 => Ok(StdioMode::Pipe),
                1 => Ok(StdioMode::Inherit),
                other => Err(ShimError::MalformedFrame(format!(
                    "invalid stdio mode discriminant: {other}"
                ))),
            }
        }

        fn get_stream(&mut self) -> Result<StreamKind, ShimError> {
            match self.get_u8()? {
                0 => Ok(StreamKind::Stdout),
                1 => Ok(StreamKind::Stderr),
                other => Err(ShimError::MalformedFrame(format!(
                    "invalid stream kind discriminant: {other}"
                ))),
            }
        }

        fn get_signal(&mut self) -> Result<SignalKind, ShimError> {
            match self.get_u8()? {
                0 => Ok(SignalKind::Term),
                1 => Ok(SignalKind::Int),
                2 => Ok(SignalKind::Kill),
                other => Err(ShimError::MalformedFrame(format!(
                    "invalid signal kind discriminant: {other}"
                ))),
            }
        }

        fn get_bytes(&mut self) -> Result<Vec<u8>, ShimError> {
            let len = self.get_u32()? as usize;
            Ok(self.take(len)?.to_vec())
        }

        fn get_string(&mut self) -> Result<String, ShimError> {
            let len = self.get_u32()? as usize;
            let raw = self.take(len)?;
            std::str::from_utf8(raw)
                .map(str::to_string)
                .map_err(|err| ShimError::MalformedFrame(format!("invalid utf-8: {err}")))
        }

        fn get_strings(&mut self) -> Result<Vec<String>, ShimError> {
            let count = self.get_u32()? as usize;
            // Each length-prefixed string consumes at least 4 bytes; bound allocation before reading.
            if count > self.input.len() / 4 {
                return Err(ShimError::MalformedFrame(
                    "truncated string list".to_string(),
                ));
            }
            let mut out = Vec::with_capacity(count);
            for _ in 0..count {
                out.push(self.get_string()?);
            }
            Ok(out)
        }

        fn finish(self) -> Result<(), ShimError> {
            if !self.input.is_empty() {
                return Err(ShimError::MalformedFrame(format!(
                    "{} trailing byte(s) after frame body",
                    self.input.len()
                )));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        decode_client_frame, decode_shim_frame, encode_client_frame, encode_shim_frame,
        read_client_frame, read_shim_frame, write_client_frame, write_shim_frame,
    };

    #[tokio::test]
    async fn frame_round_trips_every_tag() {
        let client_frames = vec![
            ClientFrame::Inspect,
            ClientFrame::AdminShutdown,
            ClientFrame::Hello {
                version: PROTOCOL_VERSION,
                bind_token: "tok-0123456789abcdef".to_string(),
            },
            ClientFrame::Stdin {
                tag: "turn-42".to_string(),
                bytes: b"{\"jsonrpc\":\"2.0\"}\n".to_vec(),
            },
            ClientFrame::CloseStdin,
            ClientFrame::Signal {
                kind: SignalKind::Term,
            },
            ClientFrame::Signal {
                kind: SignalKind::Int,
            },
            ClientFrame::Signal {
                kind: SignalKind::Kill,
            },
            ClientFrame::Ack { seq: 99_001 },
            ClientFrame::Shutdown,
        ];

        for frame in &client_frames {
            let encoded = encode_client_frame(frame).expect("encode client frame");
            let decoded = decode_client_frame(&encoded).expect("decode client frame");
            assert_eq!(&decoded, frame);

            let (mut writer, mut reader) = tokio::io::duplex(4096);
            write_client_frame(&mut writer, frame)
                .await
                .expect("write client frame");
            drop(writer);
            let streamed = read_client_frame(&mut reader)
                .await
                .expect("read client frame");
            assert_eq!(streamed.as_ref(), Some(frame));
            assert_eq!(
                read_client_frame(&mut reader)
                    .await
                    .expect("clean eof after client frame"),
                None
            );
        }

        let shim_frames = vec![
            ShimFrame::Status {
                version: PROTOCOL_VERSION,
                mode: StdioMode::Pipe,
                shim_pid: 1234,
                child_pid: Some(5678),
                child_alive: true,
                attached: false,
                bind_token: "bind-tok".to_string(),
                label: "agent:alpha".to_string(),
                exited: None,
            },
            ShimFrame::Status {
                version: PROTOCOL_VERSION,
                mode: StdioMode::Inherit,
                shim_pid: 1234,
                child_pid: None,
                child_alive: false,
                attached: true,
                bind_token: String::new(),
                label: String::new(),
                exited: Some(ExitStatusInfo {
                    code: None,
                    signal: Some(15),
                }),
            },
            ShimFrame::Welcome {
                version: PROTOCOL_VERSION,
                mode: StdioMode::Pipe,
                shim_pid: 42,
                child_pid: Some(43),
                bind_token: "bind-tok".to_string(),
                label: "worker-1".to_string(),
                acked_seq: 10,
                next_seq: 25,
                stdin_tags: vec!["tag-1".to_string(), "tag-2".to_string()],
                exited: Some(ExitStatusInfo {
                    code: Some(0),
                    signal: None,
                }),
            },
            ShimFrame::Out {
                seq: 11,
                stream: StreamKind::Stdout,
                more: true,
                bytes: b"hello".to_vec(),
            },
            ShimFrame::Out {
                seq: 12,
                stream: StreamKind::Stderr,
                more: false,
                bytes: Vec::new(),
            },
            ShimFrame::Exited {
                seq: 13,
                exit: ExitStatusInfo {
                    code: Some(137),
                    signal: Some(9),
                },
            },
            ShimFrame::StdinAck {
                tag: "tag-1".to_string(),
                duplicate: true,
            },
            ShimFrame::StdinError {
                tag: "tag-2".to_string(),
                reason: "stdin closed".to_string(),
            },
            ShimFrame::Refused {
                reason: "invalid bind token".to_string(),
            },
        ];

        for frame in &shim_frames {
            let encoded = encode_shim_frame(frame).expect("encode shim frame");
            let decoded = decode_shim_frame(&encoded).expect("decode shim frame");
            assert_eq!(&decoded, frame);

            let (mut writer, mut reader) = tokio::io::duplex(4096);
            write_shim_frame(&mut writer, frame)
                .await
                .expect("write shim frame");
            drop(writer);
            let streamed = read_shim_frame(&mut reader).await.expect("read shim frame");
            assert_eq!(streamed.as_ref(), Some(frame));
            assert_eq!(
                read_shim_frame(&mut reader)
                    .await
                    .expect("clean eof after shim frame"),
                None
            );
        }
    }

    #[tokio::test]
    async fn decode_rejects_oversized_and_unknown_tags() {
        let oversized = vec![0x01u8; MAX_FRAME + 1];
        assert!(matches!(
            decode_client_frame(&oversized),
            Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
        ));
        assert!(matches!(
            decode_shim_frame(&oversized),
            Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
        ));

        let too_big_frame = ClientFrame::Stdin {
            tag: "big".to_string(),
            bytes: vec![0u8; MAX_FRAME],
        };
        assert!(matches!(
            encode_client_frame(&too_big_frame),
            Err(ShimError::FrameTooLarge { .. })
        ));

        let oversized_hdr = ((MAX_FRAME as u32) + 1).to_le_bytes();
        let mut cursor = std::io::Cursor::new(oversized_hdr);
        assert!(matches!(
            read_client_frame(&mut cursor).await,
            Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
        ));
        let mut cursor = std::io::Cursor::new(oversized_hdr);
        assert!(matches!(
            read_shim_frame(&mut cursor).await,
            Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
        ));

        assert!(matches!(
            decode_client_frame(&[0xFF]),
            Err(ShimError::UnknownFrameTag(0xFF))
        ));
        assert!(matches!(
            decode_shim_frame(&[0x01]),
            Err(ShimError::UnknownFrameTag(0x01))
        ));
        assert!(matches!(
            decode_client_frame(&[0x81]),
            Err(ShimError::UnknownFrameTag(0x81))
        ));
        assert!(matches!(
            decode_client_frame(&[]),
            Err(ShimError::MalformedFrame(_))
        ));

        let mut with_trailing = encode_client_frame(&ClientFrame::Inspect).unwrap();
        with_trailing.push(0x00);
        assert!(matches!(
            decode_client_frame(&with_trailing),
            Err(ShimError::MalformedFrame(_))
        ));

        let mut shim_trailing = encode_shim_frame(&ShimFrame::Refused {
            reason: "nope".to_string(),
        })
        .unwrap();
        shim_trailing.push(0xAA);
        assert!(matches!(
            decode_shim_frame(&shim_trailing),
            Err(ShimError::MalformedFrame(_))
        ));

        let mut partial_hdr = std::io::Cursor::new([0x01u8, 0x00]);
        assert!(matches!(
            read_client_frame(&mut partial_hdr).await,
            Err(ShimError::UnexpectedEof)
        ));
    }

    #[test]
    fn shim_uri_round_trips_and_rejects_paths() {
        let id = ShimId::new();
        assert_eq!(id.as_str().len(), 32);
        let uri = shim_uri(&id);
        assert_eq!(uri, format!("akort-shim:{id}"));
        assert_eq!(parse_shim_uri(&uri).unwrap(), id);

        let fixed = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_shim_uri(&format!("akort-shim:{fixed}"))
                .unwrap()
                .as_str(),
            fixed
        );

        let rejected = [
            "",
            "akort-shim:",
            "akort-shim:0123456789ABCDEF0123456789ABCDEF",
            "akort-shim:0123456789abcdef",
            "akort-shim:0123456789abcdef0123456789abcdef0",
            "akort-shim:../0123456789abcdef0123456789abcd",
            "akort-shim:0123456789abcdef/0123456789abcde",
            "akort-shim:0123456789abcdef\\0123456789abcde",
            "/tmp/shims/0123456789abcdef0123456789abcdef.sock",
            "file:///tmp/0123456789abcdef0123456789abcdef",
            "akort-shim:..0123456789abcdef0123456789abcd",
            "other:0123456789abcdef0123456789abcdef",
        ];
        for bad in rejected {
            assert!(
                matches!(parse_shim_uri(bad), Err(ShimError::InvalidShimUri(_))),
                "expected InvalidShimUri for {bad:?}"
            );
        }
    }

    #[test]
    fn socket_path_refuses_over_sun_len() {
        let id = ShimId::parse("0123456789abcdef0123456789abcdef").unwrap();
        // Suffix appended to state_dir is "/shims/<32 hex>.sock" = 1 + 5 + 1 + 32 + 5 = 44 bytes.
        let suffix_len = 1 + SHIMS_DIR.len() + 1 + 32 + 5;
        let max_state_len = MAX_SUN_PATH_BYTES - suffix_len;

        let ok_dir = format!("/{}", "a".repeat(max_state_len - 1));
        let ok_path = socket_path(Path::new(&ok_dir), &id).expect("103-byte socket path allowed");
        assert_eq!(
            ok_path.as_os_str().as_encoded_bytes().len(),
            MAX_SUN_PATH_BYTES
        );

        let too_long_dir = format!("/{}", "a".repeat(max_state_len));
        let err = socket_path(Path::new(&too_long_dir), &id).unwrap_err();
        assert!(matches!(
            err,
            ShimError::SocketPathTooLong {
                len,
                ..
            } if len == MAX_SUN_PATH_BYTES + 1
        ));
    }

    #[test]
    fn command_argv_is_stable() {
        let full = ShimCommand {
            binary: PathBuf::from("/usr/local/bin/akort-shim"),
            socket: PathBuf::from("/tmp/akort/shims/abc.sock"),
            bind_token: "secret-token".to_string(),
            label: "sess-1".to_string(),
            stdio: StdioMode::Pipe,
            orphan_timeout: Some(DEFAULT_ORPHAN_TIMEOUT),
            ring_bytes: DEFAULT_RING_BYTES,
            stderr_log: Some(PathBuf::from("/tmp/akort/shim.err")),
        };
        let expected_full: Vec<OsString> = [
            "/usr/local/bin/akort-shim",
            "run",
            "--socket",
            "/tmp/akort/shims/abc.sock",
            "--bind-token",
            "secret-token",
            "--label",
            "sess-1",
            "--stdio",
            "pipe",
            "--orphan-timeout-secs",
            "1800",
            "--ring-bytes",
            "33554432",
            "--stderr-log",
            "/tmp/akort/shim.err",
            "--",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(full.argv(), expected_full);

        let minimal = ShimCommand {
            binary: PathBuf::from("akort-shim"),
            socket: PathBuf::from("/tmp/s.sock"),
            bind_token: "tok".to_string(),
            label: "lbl".to_string(),
            stdio: StdioMode::Inherit,
            orphan_timeout: None,
            ring_bytes: 1024,
            stderr_log: None,
        };
        let expected_minimal: Vec<OsString> = [
            "akort-shim",
            "run",
            "--socket",
            "/tmp/s.sock",
            "--bind-token",
            "tok",
            "--label",
            "lbl",
            "--stdio",
            "inherit",
            "--ring-bytes",
            "1024",
            "--",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(minimal.argv(), expected_minimal);
    }

    #[test]
    fn ct_eq_token_matches_and_rejects_different_lengths() {
        assert!(ct_eq_token("", ""));
        assert!(ct_eq_token("abc123", "abc123"));
        assert!(!ct_eq_token("abc123", "abc124"));
        assert!(!ct_eq_token("abc123", "abc12"));
        assert!(!ct_eq_token("abc12", "abc123"));
        assert!(!ct_eq_token("", "a"));
        assert!(!ct_eq_token("a", ""));
    }
}
