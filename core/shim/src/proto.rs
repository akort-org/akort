use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    ExitStatusInfo, MAX_FRAME, ShimError, SignalKind, StdinFailure, StdioMode, StreamKind,
};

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
        stdin_queued: Vec<String>,
        stdin_failed: Vec<StdinFailure>,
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
            stdin_queued,
            stdin_failed,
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
            enc.put_strings(stdin_queued)?;
            enc.put_failures(stdin_failed)?;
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
            stdin_queued: dec.get_strings()?,
            stdin_failed: dec.get_failures()?,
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

async fn read_payload<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>, ShimError> {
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

    fn put_count(&mut self, len: usize) -> Result<(), ShimError> {
        let count = u32::try_from(len).map_err(|_| ShimError::FrameTooLarge { len })?;
        self.ensure_budget(4)?;
        self.put_u32(count);
        Ok(())
    }

    fn put_failures(&mut self, failures: &[StdinFailure]) -> Result<(), ShimError> {
        self.put_count(failures.len())?;
        for failure in failures {
            self.put_str(&failure.tag)?;
            self.put_str(&failure.reason)?;
        }
        Ok(())
    }

    fn put_strings(&mut self, values: &[String]) -> Result<(), ShimError> {
        self.put_count(values.len())?;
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

    /// Refuses a count the rest of the frame cannot hold, before anything is allocated for it.
    fn get_count(&mut self, min_item_bytes: usize) -> Result<usize, ShimError> {
        let count = self.get_u32()? as usize;
        if count > self.input.len() / min_item_bytes {
            return Err(ShimError::MalformedFrame("truncated list".to_string()));
        }
        Ok(count)
    }

    fn get_failures(&mut self) -> Result<Vec<StdinFailure>, ShimError> {
        let count = self.get_count(8)?;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(StdinFailure {
                tag: self.get_string()?,
                reason: self.get_string()?,
            });
        }
        Ok(out)
    }

    fn get_strings(&mut self) -> Result<Vec<String>, ShimError> {
        let count = self.get_count(4)?;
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
