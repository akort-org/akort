mod http;

use std::cell::{Cell, RefCell};
use std::fmt;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write as _};
#[cfg(unix)]
use std::net::IpAddr;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

#[cfg(target_os = "linux")]
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;
#[cfg(unix)]
use tokio::io::copy_bidirectional;
#[cfg(unix)]
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, stdin, stdout};
#[cfg(unix)]
use tokio::io::{Interest, Ready};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout, timeout_at};

use http::{BodyReader, LineRead, SseDecoder, Token};

const ENV_AGENT_TOKEN: &str = "AKORT_AGENT_TOKEN";
// Gateway DEFAULT_MAX_BODY_BYTES for requests.
const MAX_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
// Gateway MAX_EXTERNAL_RESPONSE_BYTES is 16 MiB, so 64 MiB leaves JSON-escaping headroom.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
// Responses above this stream through unbuffered, so only this much counts against the budget.
const SMALL_RESPONSE_BYTES: usize = 256 * 1024;
const BUDGET_BYTES: usize = 3 * 1024 * 1024;
const SSE_BASE_BYTES: usize = 16 * 1024;
const SHRINK_SLACK_BYTES: usize = 64 * 1024;
const MAX_ID_BYTES: usize = 256;
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const ERROR_BODY_BYTES: usize = 64 * 1024;
const VALIDATE_BUFFER_BYTES: usize = 64 * 1024;
const COPY_CHUNK_BYTES: usize = 64 * 1024;
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);
const DELETE_DEADLINE: Duration = Duration::from_secs(2);
const FLUSH_DEADLINE: Duration = Duration::from_secs(5);
const RECONNECT_DEADLINE: Duration = Duration::from_secs(120);
const RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(25);
const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(1);
const MAX_CACHED_INITIALIZE_BYTES: usize = 64 * 1024;
const OUTPUT_QUEUE_MESSAGES: usize = 32;
const MAX_INFLIGHT_REQUESTS: usize = 64;
#[cfg(any(windows, test))]
const INPUT_PIPE_BYTES: usize = 64 * 1024;
#[cfg(any(windows, test))]
const INPUT_CHUNK_BYTES: usize = 8 * 1024;
#[cfg(unix)]
const MAX_TUNNELS: usize = 128;
#[cfg(unix)]
const CLIENT_HEAD_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(unix)]
const UPSTREAM_HEAD_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(unix)]
const CHILD_REAP_DEADLINE: Duration = Duration::from_secs(2);
const USAGE: &str = "usage: akort-mcp-bridge stdio <mcp.sock> | egress <127.0.0.1:port> <egress.sock> --ready-fd N | ingress-exec <control.sock> <127.0.0.1:port> -- <program> [args...]";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Stdio {
        sock: PathBuf,
    },
    Egress {
        listen: SocketAddr,
        sock: PathBuf,
        ready_fd: u32,
    },
    IngressExec {
        sock: PathBuf,
        target: SocketAddr,
        program: String,
        args: Vec<String>,
    },
}

fn parse_loopback(addr: &str, label: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = addr
        .parse()
        .map_err(|_| format!("{label} must be ip:port"))?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(format!("{label} must be loopback with a non-zero port"));
    }
    Ok(addr)
}

fn parse_ingress_exec(
    sock: &str,
    target: &str,
    program: &str,
    args: &[String],
) -> Result<Command, String> {
    if sock.is_empty() {
        return Err("ingress-exec control socket path must not be empty".into());
    }
    if program.is_empty() {
        return Err("ingress-exec program must not be empty".into());
    }
    Ok(Command::IngressExec {
        sock: sock.into(),
        target: parse_loopback(target, "ingress-exec target address")?,
        program: program.to_owned(),
        args: args.to_vec(),
    })
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    let bad = || USAGE.to_owned();
    match args {
        [mode, sock] if mode == "stdio" => Ok(Command::Stdio { sock: sock.into() }),
        [mode, sock, target, sep, program, rest @ ..] if mode == "ingress-exec" && sep == "--" => {
            parse_ingress_exec(sock, target, program, rest)
        }
        [mode, listen, sock, flag, fd] if mode == "egress" && flag == "--ready-fd" => {
            parse_egress(listen, sock, fd)
        }
        [mode, listen, sock, flag] if mode == "egress" => {
            let fd = flag.strip_prefix("--ready-fd=").ok_or_else(bad)?;
            parse_egress(listen, sock, fd)
        }
        _ => Err(bad()),
    }
}

fn parse_egress(listen: &str, sock: &str, fd: &str) -> Result<Command, String> {
    let listen = parse_loopback(listen, "egress listen address")?;
    let ready_fd: u32 = fd
        .parse()
        .ok()
        .filter(|fd| *fd >= 3)
        .ok_or_else(|| "--ready-fd must be an integer >= 3".to_owned())?;
    Ok(Command::Egress {
        listen,
        sock: sock.into(),
        ready_fd,
    })
}

pub(crate) fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_args(&args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("akort-mcp-bridge: {message}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("akort-mcp-bridge: runtime: {error}");
            return ExitCode::from(1);
        }
    };
    let result = runtime.block_on(async move {
        match command {
            Command::Stdio { sock } => {
                let token = std::env::var_os(ENV_AGENT_TOKEN)
                    .and_then(|raw| Token::parse(raw.into_encoded_bytes()))
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("{ENV_AGENT_TOKEN} is missing or malformed"),
                        )
                    })?;
                let (input, shutdown) = stdio_input();
                run_stdio(sock, token, input, stdout(), DEFAULT_LIMITS, shutdown)
                    .await
                    .map(|()| 0)
            }
            Command::Egress {
                listen,
                sock,
                ready_fd,
            } => {
                let listener = TcpListener::bind(listen).await?;
                signal_ready(listener, ready_fd, sock.into())
                    .await
                    .map(|()| 0)
            }
            Command::IngressExec {
                sock,
                target,
                program,
                args,
            } => run_ingress_exec(sock, target, program, args).await,
        }
    });
    // A blocking stdin read may still be parked; dropping the runtime would wait for it.
    runtime.shutdown_background();
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("akort-mcp-bridge: {error}");
            ExitCode::from(1)
        }
    }
}

#[cfg(unix)]
fn signal_ready_at(path: &Path) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .write_all(b"R")
}

// Apple has no procfs; `/dev/fd/N` there reopens the inherited descriptor the same way.
#[cfg(unix)]
fn ready_fd_path(fd: u32) -> PathBuf {
    if cfg!(target_vendor = "apple") {
        PathBuf::from(format!("/dev/fd/{fd}"))
    } else {
        PathBuf::from(format!("/proc/self/fd/{fd}"))
    }
}

#[cfg(unix)]
async fn signal_ready(listener: TcpListener, ready_fd: u32, sock: Arc<Path>) -> io::Result<()> {
    signal_ready_at(&ready_fd_path(ready_fd))?;
    serve_egress(listener, sock, RECONNECT_DEADLINE).await
}

#[cfg(not(unix))]
async fn signal_ready(_listener: TcpListener, _ready_fd: u32, _sock: Arc<Path>) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "egress mode is unsupported on this platform",
    ))
}

#[cfg(not(unix))]
async fn run_ingress_exec(
    _sock: PathBuf,
    _target: SocketAddr,
    _program: String,
    _args: Vec<String>,
) -> io::Result<u8> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ingress-exec mode is unsupported on this platform",
    ))
}

#[cfg(unix)]
async fn run_ingress_exec(
    sock: PathBuf,
    target: SocketAddr,
    program: String,
    args: Vec<String>,
) -> io::Result<u8> {
    let (listener, guard) = bind_ingress(&sock)?;
    serve_ingress_exec(listener, guard, target, &program, &args, ingress_shutdown()).await
}

#[derive(Clone, Copy)]
struct Limits {
    budget_bytes: usize,
    drain: Duration,
    delete: Duration,
    flush: Duration,
    reconnect: Duration,
    queue: usize,
    spill_dirs: Option<&'static [&'static str]>,
}

const DEFAULT_LIMITS: Limits = Limits {
    budget_bytes: BUDGET_BYTES,
    drain: DRAIN_DEADLINE,
    delete: DELETE_DEADLINE,
    flush: FLUSH_DEADLINE,
    reconnect: RECONNECT_DEADLINE,
    queue: OUTPUT_QUEUE_MESSAGES,
    spill_dirs: None,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shutdown {
    Drain,
    Immediate,
}

fn over_budget() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "message exceeds byte budget")
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

struct Budget {
    sem: Arc<Semaphore>,
    total: usize,
}

impl Budget {
    fn new(total: usize) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(total)),
            total,
        }
    }

    async fn acquire(&self, bytes: usize) -> io::Result<OwnedSemaphorePermit> {
        let bytes = u32::try_from(bytes.max(1)).map_err(|_| over_budget())?;
        if bytes as usize > self.total {
            return Err(over_budget());
        }
        self.sem
            .clone()
            .acquire_many_owned(bytes)
            .await
            .map_err(io::Error::other)
    }

    fn grow(&self, held: &mut OwnedSemaphorePermit, want: usize) -> io::Result<()> {
        let have = held.num_permits();
        if want <= have {
            return Ok(());
        }
        let extra = u32::try_from(want - have).map_err(|_| over_budget())?;
        let more = self
            .sem
            .clone()
            .try_acquire_many_owned(extra)
            .map_err(|_| over_budget())?;
        held.merge(more);
        Ok(())
    }

    #[cfg(all(test, unix))]
    fn available(&self) -> usize {
        self.sem.available_permits()
    }

    fn shrink(held: &mut OwnedSemaphorePermit, want: usize) {
        let have = held.num_permits();
        if have > want + SHRINK_SLACK_BYTES {
            drop(held.split(have - want));
        }
    }
}

// Exact JSON text of a request id: strings are canonicalised and numbers keep their source text,
// so `1` and `1.0` stay distinct and ids beyond u64 never pass through f64.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RequestId(String);

impl RequestId {
    fn from_raw(raw: &str) -> Result<Option<Self>, &'static str> {
        const BAD: &str = "invalid request id";
        match raw.as_bytes().first() {
            _ if raw == "null" => Ok(None),
            Some(b'"') if raw.len() <= 6 * MAX_ID_BYTES + 2 => {
                let text: String = serde_json::from_str(raw).map_err(|_| BAD)?;
                if text.len() > MAX_ID_BYTES {
                    return Err("request id too long");
                }
                serde_json::to_string(&text)
                    .map(|json| Some(Self(json)))
                    .map_err(|_| BAD)
            }
            Some(b'-' | b'0'..=b'9') if raw.len() <= MAX_ID_BYTES => Ok(Some(Self(raw.to_owned()))),
            _ => Err(BAD),
        }
    }

    fn json(&self) -> &str {
        &self.0
    }
}

fn is_jsonrpc_2<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    struct Version;

    impl Visitor<'_> for Version {
        type Value = bool;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a jsonrpc version string")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<bool, E> {
            Ok(v == "2.0")
        }
    }

    deserializer.deserialize_str(Version)
}

fn is_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    struct Text;

    impl Visitor<'_> for Text {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a string")
        }

        fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
    }

    deserializer.deserialize_str(Text)
}

fn is_integer<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    struct Whole;

    impl Visitor<'_> for Whole {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an integer")
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
            Ok(())
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
    }

    deserializer.deserialize_any(Whole)
}

fn is_json_ws(byte: &u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

// Worst-case wire size of a MAX_ID_BYTES id: every decoded byte as a six-byte \uXXXX plus quotes.
const ID_WIRE_BYTES: usize = 6 * MAX_ID_BYTES + 2;
// Reading an id aborts past this, leaving room for surrounding whitespace and the lookahead byte.
const ID_READ_CAP: usize = ID_WIRE_BYTES + 64;

// Watches the bytes serde_json consumes while it decides an id, so nothing larger is ever buffered.
struct Tap {
    active: Cell<bool>,
    poisoned: Cell<bool>,
    left: Cell<usize>,
    seen: RefCell<Vec<u8>>,
}

impl Tap {
    fn new() -> Self {
        Self {
            active: Cell::new(false),
            poisoned: Cell::new(false),
            left: Cell::new(0),
            seen: RefCell::new(Vec::new()),
        }
    }

    fn begin(&self) {
        self.active.set(true);
        self.left.set(ID_READ_CAP);
        self.seen.borrow_mut().clear();
    }

    // Poisoned for good: serde_json keeps skipping whitespace after an error and must not get far.
    fn observe(&self, bytes: &[u8]) -> io::Result<()> {
        if self.poisoned.get() {
            return Err(invalid("request id too long"));
        }
        if !self.active.get() {
            return Ok(());
        }
        let left = self.left.get();
        if bytes.len() > left {
            self.poisoned.set(true);
            return Err(invalid("request id too long"));
        }
        self.left.set(left - bytes.len());
        self.seen.borrow_mut().extend_from_slice(bytes);
        Ok(())
    }

    fn number_text(&self) -> Option<String> {
        let seen = self.seen.borrow();
        let start = seen.iter().position(|b| !is_json_ws(b))?;
        let len = seen[start..]
            .iter()
            .take_while(|b| matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
            .count();
        let text = std::str::from_utf8(&seen[start..start + len]).ok()?;
        (!text.is_empty() && text.len() <= MAX_ID_BYTES).then(|| text.to_owned())
    }
}

struct Counted<'t, R> {
    inner: R,
    tap: &'t Tap,
}

impl<R: io::Read> io::Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.tap.observe(&buf[..read])?;
        Ok(read)
    }
}

enum IdKind {
    Null,
    Text(String),
    Number,
}

struct IdSeed<'t>(&'t Tap);

impl<'de> DeserializeSeed<'de> for IdSeed<'_> {
    type Value = Option<RequestId>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct Scalar;

        impl Visitor<'_> for Scalar {
            type Value = IdKind;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or number request id")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<IdKind, E> {
                if v.len() > MAX_ID_BYTES {
                    return Err(E::custom("request id too long"));
                }
                serde_json::to_string(v)
                    .map(IdKind::Text)
                    .map_err(E::custom)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<IdKind, E> {
                Ok(IdKind::Number)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<IdKind, E> {
                Ok(IdKind::Number)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<IdKind, E> {
                Ok(IdKind::Number)
            }

            fn visit_unit<E: de::Error>(self) -> Result<IdKind, E> {
                Ok(IdKind::Null)
            }
        }

        self.0.begin();
        let kind = deserializer.deserialize_any(Scalar);
        self.0.active.set(false);
        match kind? {
            IdKind::Null => Ok(None),
            IdKind::Text(json) => Ok(Some(RequestId(json))),
            IdKind::Number => self
                .0
                .number_text()
                .map(|json| Some(RequestId(json)))
                .ok_or_else(|| de::Error::custom("invalid request id")),
        }
    }
}

struct MethodIsInitialize(bool);

impl<'de> Deserialize<'de> for MethodIsInitialize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Check;

        impl<'de> Visitor<'de> for Check {
            type Value = bool;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<bool, E> {
                Ok(v == "initialize")
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<bool, E> {
                Ok(false)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<bool, E> {
                Ok(false)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<bool, E> {
                Ok(false)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<bool, E> {
                Ok(false)
            }

            fn visit_unit<E: de::Error>(self) -> Result<bool, E> {
                Ok(false)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(false)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(false)
            }
        }

        deserializer.deserialize_any(Check).map(Self)
    }
}

struct ProbedRequest {
    id: Option<RequestId>,
    is_initialize: bool,
}

fn probe_request(line: &[u8]) -> io::Result<ProbedRequest> {
    struct Probe<'t>(&'t Tap);

    impl<'de> DeserializeSeed<'de> for Probe<'_> {
        type Value = ProbedRequest;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            struct Members<'t>(&'t Tap);

            impl<'de> Visitor<'de> for Members<'_> {
                type Value = ProbedRequest;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a request object")
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut id = None;
                    let mut seen = false;
                    let mut is_initialize = false;
                    while let Some(field) = map.next_key::<Field>()? {
                        match field {
                            Field::Id => {
                                if std::mem::replace(&mut seen, true) {
                                    return Err(de::Error::custom("duplicate member"));
                                }
                                id = map.next_value_seed(IdSeed(self.0))?;
                            }
                            Field::Method => {
                                is_initialize = map.next_value::<MethodIsInitialize>()?.0;
                            }
                            _ => {
                                map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }
                    Ok(ProbedRequest { id, is_initialize })
                }
            }

            deserializer.deserialize_map(Members(self.0))
        }
    }

    let rejected = |error: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, error);
    let tap = Tap::new();
    let mut de = serde_json::Deserializer::from_reader(Counted {
        inner: line,
        tap: &tap,
    });
    let probed = Probe(&tap).deserialize(&mut de).map_err(rejected)?;
    de.end().map_err(rejected)?;
    Ok(probed)
}

// Every frame bound for stdout is checked by validate_response; derived structs would accept arrays.
#[derive(Clone, Copy)]
enum Expect<'a> {
    Response(Option<&'a RequestId>),
    Failure,
    Incoming,
}

enum Input<'a, R> {
    Bytes(&'a [u8]),
    Reader(R),
}

struct Version(bool);
struct Text;
struct Whole;
struct ResultObject;
struct Params;

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        is_jsonrpc_2(deserializer).map(Self)
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        is_string(deserializer).map(|()| Self)
    }
}

impl<'de> Deserialize<'de> for Whole {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        is_integer(deserializer).map(|()| Self)
    }
}

impl<'de> Deserialize<'de> for ResultObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> Visitor<'de> for Object {
            type Value = ResultObject;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a result object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ResultObject, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(ResultObject)
            }
        }

        deserializer.deserialize_map(Object)
    }
}

impl<'de> Deserialize<'de> for Params {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Container;

        impl<'de> Visitor<'de> for Container {
            type Value = Params;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object or array of params")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Params, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Params)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Params, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Params)
            }
        }

        deserializer.deserialize_any(Container)
    }
}

#[derive(Clone, Copy)]
enum Field {
    Jsonrpc,
    Id,
    Method,
    Result,
    Error,
    Params,
    Other,
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Name;

        impl Visitor<'_> for Name {
            type Value = Field;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a member name")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Field, E> {
                Ok(match v {
                    "jsonrpc" => Field::Jsonrpc,
                    "id" => Field::Id,
                    "method" => Field::Method,
                    "result" => Field::Result,
                    "error" => Field::Error,
                    "params" => Field::Params,
                    _ => Field::Other,
                })
            }
        }

        deserializer.deserialize_identifier(Name)
    }
}

struct ErrorMember;

impl<'de> Deserialize<'de> for ErrorMember {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> Visitor<'de> for Object {
            type Value = ErrorMember;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an error object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ErrorMember, A::Error> {
                let (mut code, mut message) = (false, false);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "code" if !code => {
                            map.next_value::<Whole>()?;
                            code = true;
                        }
                        "message" if !message => {
                            map.next_value::<Text>()?;
                            message = true;
                        }
                        "code" | "message" => return Err(de::Error::custom("duplicate member")),
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                if code && message {
                    Ok(ErrorMember)
                } else {
                    Err(de::Error::custom(
                        "error needs an integer code and a string message",
                    ))
                }
            }
        }

        deserializer.deserialize_map(Object)
    }
}

struct MessageSeed<'a>(Expect<'a>, &'a Tap);

impl<'de> DeserializeSeed<'de> for MessageSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct Object<'a>(Expect<'a>, &'a Tap);

        impl<'de> Visitor<'de> for Object<'_> {
            type Value = ();

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC message object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                let mut seen = [false; 6];
                let mut version = false;
                let mut id = None;
                while let Some(field) = map.next_key::<Field>()? {
                    if matches!(field, Field::Other) {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                    if std::mem::replace(&mut seen[field as usize], true) {
                        return Err(de::Error::custom("duplicate member"));
                    }
                    match field {
                        Field::Jsonrpc => version = map.next_value::<Version>()?.0,
                        Field::Id => id = map.next_value_seed(IdSeed(self.1))?,
                        Field::Method => {
                            map.next_value::<Text>()?;
                        }
                        Field::Result => {
                            map.next_value::<ResultObject>()?;
                        }
                        Field::Error => {
                            map.next_value::<ErrorMember>()?;
                        }
                        Field::Params => {
                            map.next_value::<Params>()?;
                        }
                        Field::Other => {}
                    }
                }
                let [_, id_seen, method, result, error, params] = seen;
                let fits = match self.0 {
                    Expect::Response(expected) => {
                        expected.is_some()
                            && id.as_ref() == expected
                            && !method
                            && !params
                            && result != error
                    }
                    Expect::Failure => id.is_none() && !method && !params && error && !result,
                    Expect::Incoming => method && !result && !error && (!id_seen || id.is_some()),
                };
                if version && fits {
                    Ok(())
                } else {
                    Err(de::Error::custom(
                        "not a valid JSON-RPC message for this request",
                    ))
                }
            }
        }

        deserializer.deserialize_map(Object(self.0, self.1))
    }
}

fn validate_response<R: io::Read>(input: Input<'_, R>, expect: Expect<'_>) -> io::Result<()> {
    fn run<R: io::Read>(reader: R, expect: Expect<'_>) -> io::Result<()> {
        let rejected = |error: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, error);
        let tap = Tap::new();
        let mut de = serde_json::Deserializer::from_reader(Counted {
            inner: reader,
            tap: &tap,
        });
        MessageSeed(expect, &tap)
            .deserialize(&mut de)
            .map_err(rejected)?;
        de.end().map_err(rejected)
    }

    match input {
        Input::Bytes(bytes) => {
            let mut text = TextCheck::default();
            if !(text.push(bytes) && text.finish()) {
                return Err(invalid("response is not valid JSON text"));
            }
            run(bytes, expect)
        }
        Input::Reader(reader) => run(reader, expect),
    }
}

fn is_valid(bytes: &[u8], expect: Expect<'_>) -> bool {
    validate_response(Input::<io::Empty>::Bytes(bytes), expect).is_ok()
}

#[derive(Default)]
struct Utf8Check {
    carry: Vec<u8>,
}

impl Utf8Check {
    fn push(&mut self, chunk: &[u8]) -> bool {
        let joined: Vec<u8>;
        let data = if self.carry.is_empty() {
            chunk
        } else {
            joined = [self.carry.as_slice(), chunk].concat();
            &joined
        };
        match std::str::from_utf8(data) {
            Ok(_) => {
                self.carry.clear();
                true
            }
            Err(error) if error.error_len().is_none() => {
                self.carry = data[error.valid_up_to()..].to_vec();
                true
            }
            Err(_) => false,
        }
    }

    fn finish(&self) -> bool {
        self.carry.is_empty()
    }
}

#[derive(Default, Clone, Copy)]
enum Scan {
    #[default]
    Outside,
    InString,
    Escape,
    Hex(u8, u16),
    NeedBackslash,
    NeedU,
    LowHex(u8, u16),
}

// serde_json skips ignored strings without UTF-8 or surrogate checks, so frames get this pass too.
#[derive(Default)]
struct TextCheck {
    utf8: Utf8Check,
    scan: Scan,
}

fn hex_digit(byte: u8) -> Option<u16> {
    char::from(byte)
        .to_digit(16)
        .and_then(|digit| u16::try_from(digit).ok())
}

impl TextCheck {
    fn push(&mut self, chunk: &[u8]) -> bool {
        self.utf8.push(chunk) && chunk.iter().all(|byte| self.step(*byte))
    }

    fn finish(&self) -> bool {
        self.utf8.finish() && matches!(self.scan, Scan::Outside)
    }

    fn step(&mut self, byte: u8) -> bool {
        self.scan = match self.scan {
            Scan::Outside if byte == b'"' => Scan::InString,
            Scan::Outside => Scan::Outside,
            Scan::InString => match byte {
                b'"' => Scan::Outside,
                b'\\' => Scan::Escape,
                _ => Scan::InString,
            },
            Scan::Escape if byte == b'u' => Scan::Hex(0, 0),
            Scan::Escape => Scan::InString,
            Scan::Hex(digits, value) => {
                let Some(digit) = hex_digit(byte) else {
                    return false;
                };
                let value = value << 4 | digit;
                match (digits + 1, value) {
                    (4, 0xD800..=0xDBFF) => Scan::NeedBackslash,
                    (4, 0xDC00..=0xDFFF) => return false,
                    (4, _) => Scan::InString,
                    (next, _) => Scan::Hex(next, value),
                }
            }
            Scan::NeedBackslash if byte == b'\\' => Scan::NeedU,
            Scan::NeedU if byte == b'u' => Scan::LowHex(0, 0),
            Scan::NeedBackslash | Scan::NeedU => return false,
            Scan::LowHex(digits, value) => {
                let Some(digit) = hex_digit(byte) else {
                    return false;
                };
                let value = value << 4 | digit;
                match (digits + 1, value) {
                    (4, 0xDC00..=0xDFFF) => Scan::InString,
                    (4, _) => return false,
                    (next, _) => Scan::LowHex(next, value),
                }
            }
        };
        true
    }
}

struct TextReader<R> {
    inner: R,
    check: TextCheck,
}

impl<R: io::Read> io::Read for TextReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        let ok = if read == 0 {
            self.check.finish()
        } else {
            self.check.push(&buf[..read])
        };
        if ok {
            Ok(read)
        } else {
            Err(invalid("response is not valid JSON text"))
        }
    }
}

#[cfg(unix)]
fn anonymous_file(dir: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    if let Ok(fd) = rustix::fs::open(
        dir,
        OFlags::RDWR | OFlags::TMPFILE | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) {
        return Ok(File::from(fd));
    }
    anonymous_file_excl(dir)
}

#[cfg(unix)]
fn anonymous_file_excl(dir: &Path) -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let name = format!(
            ".akb-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = dir.join(name);
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        std::fs::remove_file(&path)?;
        return Ok(file);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no unique temp file name",
    ))
}

#[cfg(windows)]
fn anonymous_file(dir: &Path) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE,
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let name = format!(
            ".akb-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .attributes(FILE_ATTRIBUTE_TEMPORARY)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(&path)
        {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no unique temp file name",
    ))
}

enum Outgoing {
    Line {
        bytes: Vec<u8>,
        _permit: Option<OwnedSemaphorePermit>,
    },
    Staged {
        file: File,
    },
}

impl Outgoing {
    fn line(mut bytes: Vec<u8>, permit: Option<OwnedSemaphorePermit>) -> Self {
        // Valid JSON escapes newlines inside strings, so raw ones are only whitespace.
        bytes.retain(|b| !matches!(b, b'\n' | b'\r'));
        Self::Line {
            bytes,
            _permit: permit,
        }
    }
}

// The only code that touches stdout. A frame is written whole or not started; only process exit at
// the flush deadline can cut one short, which is a client that stopped reading, not a framing bug.
async fn write_outgoing<W: AsyncWrite + Unpin>(
    out: &mut W,
    message: Outgoing,
    chunk: &mut [u8],
) -> io::Result<()> {
    match message {
        Outgoing::Line { bytes, .. } => out.write_all(&bytes).await?,
        Outgoing::Staged { file } => {
            let mut staged = tokio::fs::File::from_std(file);
            loop {
                let read = staged.read(chunk).await?;
                if read == 0 {
                    break;
                }
                let mut kept = 0;
                for at in 0..read {
                    if !matches!(chunk[at], b'\n' | b'\r') {
                        chunk[kept] = chunk[at];
                        kept += 1;
                    }
                }
                out.write_all(&chunk[..kept]).await?;
            }
        }
    }
    out.write_all(b"\n").await?;
    out.flush().await
}

async fn writer_task<W: AsyncWrite + Unpin>(mut out: W, mut queue: mpsc::Receiver<Outgoing>) {
    let mut chunk = vec![0u8; COPY_CHUNK_BYTES];
    while let Some(message) = queue.recv().await {
        if write_outgoing(&mut out, message, &mut chunk).await.is_err() {
            return;
        }
    }
}

struct Shared {
    sock: PathBuf,
    token: Token,
    session: Mutex<Option<String>>,
    cached_initialize: Mutex<Option<Vec<u8>>>,
    reinit: tokio::sync::Mutex<()>,
    reconnect: Duration,
    budget: Arc<Budget>,
    spill_dirs: Option<&'static [&'static str]>,
    out: mpsc::Sender<Outgoing>,
}

fn error_json(id_json: &str, code: i32, message: &str) -> Option<Vec<u8>> {
    let text = serde_json::to_string(message).ok()?;
    let bytes =
        format!(r#"{{"jsonrpc":"2.0","id":{id_json},"error":{{"code":{code},"message":{text}}}}}"#)
            .into_bytes();
    let valid = match RequestId::from_raw(id_json) {
        Ok(None) => is_valid(&bytes, Expect::Failure),
        Ok(Some(id)) => is_valid(&bytes, Expect::Response(Some(&id))),
        Err(_) => false,
    };
    debug_assert!(valid, "locally built error failed validation");
    valid.then_some(bytes)
}

impl Shared {
    fn session(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_session(&self, sid: String) {
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = Some(sid);
    }

    fn cached_initialize(&self) -> Option<Vec<u8>> {
        self.cached_initialize
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn has_cached_initialize(&self) -> bool {
        self.cached_initialize
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn set_cached_initialize(&self, body: Vec<u8>) {
        *self
            .cached_initialize
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(body);
    }

    fn spill_file(&self) -> io::Result<File> {
        let dirs: Vec<PathBuf> = match self.spill_dirs {
            Some(dirs) => dirs.iter().map(PathBuf::from).collect(),
            None => default_spill_dirs(),
        };
        let mut last = io::Error::from(io::ErrorKind::NotFound);
        for dir in dirs {
            match anonymous_file(&dir) {
                Ok(file) => return Ok(file),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    async fn enqueue(&self, message: Outgoing) {
        let _ = self.out.send(message).await;
    }

    async fn emit_error_json(&self, id_json: &str, code: i32, message: &str) {
        if let Some(bytes) = error_json(id_json, code, message) {
            self.enqueue(Outgoing::line(bytes, None)).await;
        }
    }

    async fn emit_error(&self, id: Option<&RequestId>, code: i32, message: &str) {
        match id {
            Some(id) => self.emit_error_json(id.json(), code, message).await,
            None => eprintln!("akort-mcp-bridge: {message}"),
        }
    }
}

#[cfg(unix)]
fn default_spill_dirs() -> Vec<PathBuf> {
    std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/tmp")])
        .collect()
}

#[cfg(windows)]
fn default_spill_dirs() -> Vec<PathBuf> {
    vec![std::env::temp_dir()]
}

// Stop waiting for stdout and give up on the reply: only used once shutdown is already decided.
fn drop_error(shared: &Shared, id: Option<&RequestId>, message: &str) {
    let Some(id) = id else { return };
    if let Some(bytes) = error_json(id.json(), -32000, message) {
        let _ = shared.out.try_send(Outgoing::line(bytes, None));
    }
}

// Waits until shutdown must cut work short; a drain request only starts the deadline.
struct Gate {
    stop: watch::Receiver<Option<Shutdown>>,
    drain: Duration,
    deadline: Option<Instant>,
    seen: bool,
}

impl Gate {
    fn start_drain(&mut self) {
        let drain = self.drain;
        self.deadline.get_or_insert_with(|| Instant::now() + drain);
    }

    async fn terminal(&mut self) {
        loop {
            tokio::select! {
                biased;
                () = until(self.deadline) => return,
                how = stop_requested(&mut self.stop), if !self.seen => {
                    self.seen = true;
                    if how == Shutdown::Immediate {
                        return;
                    }
                    self.start_drain();
                }
            }
        }
    }

    async fn reject(
        &mut self,
        shared: &Shared,
        id_json: Option<&str>,
        code: i32,
        message: &str,
    ) -> bool {
        let Some(bytes) = id_json.and_then(|id| error_json(id, code, message)) else {
            eprintln!("akort-mcp-bridge: {message}");
            return true;
        };
        tokio::select! {
            biased;
            () = self.terminal() => false,
            _ = shared.out.send(Outgoing::line(bytes, None)) => true,
        }
    }
}

#[cfg(unix)]
fn stdio_input() -> (
    BufReader<tokio::io::Stdin>,
    impl Future<Output = Shutdown> + Send + 'static,
) {
    let shutdown = async {
        tokio::select! {
            how = termination() => how,
            how = input_hangup(std::io::stdin()) => how,
        }
    };
    (BufReader::new(stdin()), shutdown)
}

#[cfg(windows)]
fn stdio_input() -> (
    BufReader<tokio::io::DuplexStream>,
    impl Future<Output = Shutdown> + Send + 'static,
) {
    let (input, eof) = watch_input_eof(
        stdin(),
        INPUT_PIPE_BYTES,
        MAX_MESSAGE_BYTES + INPUT_PIPE_BYTES,
        DEFAULT_LIMITS.drain,
    );
    let shutdown = async {
        tokio::select! {
            how = termination() => how,
            how = eof => how,
        }
    };
    (input, shutdown)
}

// register_with_interest is unsafe and this crate forbids unsafe code.
#[cfg(unix)]
#[allow(deprecated)]
async fn input_hangup<T: AsRawFd>(fd: T) -> Shutdown {
    let Ok(fd) = AsyncFd::with_interest(fd, Interest::READABLE) else {
        return std::future::pending().await;
    };
    loop {
        let Ok(mut ready) = fd.ready(Interest::READABLE).await else {
            return std::future::pending().await;
        };
        if ready.ready().is_read_closed() {
            return Shutdown::Drain;
        }
        ready.clear_ready_matching(Ready::READABLE);
    }
}

/// Windows has no hangup event for stdin, so a pump copies `reader` into a `buffer_bytes` pipe and reports `Drain` when it
/// ends (EOF or an error such as `BrokenPipe`). While the loop stalls, it keeps reading up to `read_ahead_bytes` ahead so
/// EOF behind a backlog still drains (delivering what it read), and drains anyway once that is full with no progress for
/// `stall_timeout`.
#[cfg(any(windows, test))]
fn watch_input_eof<R>(
    mut reader: R,
    buffer_bytes: usize,
    read_ahead_bytes: usize,
    stall_timeout: Duration,
) -> (
    BufReader<tokio::io::DuplexStream>,
    impl Future<Output = Shutdown> + Send + 'static,
)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let (mut tx, rx) = tokio::io::duplex(buffer_bytes.max(1));
    let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut eof_tx = Some(eof_tx);
        let mut drain = || {
            if let Some(eof_tx) = eof_tx.take() {
                let _ = eof_tx.send(Shutdown::Drain);
            }
        };
        let mut chunk = vec![0u8; INPUT_CHUNK_BYTES];
        let mut pending = std::collections::VecDeque::new();
        let mut reading = true;
        loop {
            if pending.is_empty() {
                if !reading {
                    break;
                }
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => pending.extend(&chunk[..read]),
                }
                continue;
            }
            let room = read_ahead_bytes.saturating_sub(pending.len());
            let ahead = room.min(chunk.len());
            let (front, _) = pending.as_slices();
            tokio::select! {
                biased;
                written = tx.write(front) => match written {
                    Ok(0) | Err(_) => break,
                    Ok(written) => drop(pending.drain(..written)),
                },
                read = reader.read(&mut chunk[..ahead]), if reading && ahead > 0 => match read {
                    Ok(0) | Err(_) => {
                        reading = false;
                        drain();
                    }
                    Ok(read) => pending.extend(&chunk[..read]),
                },
                () = tokio::time::sleep(stall_timeout), if reading && ahead == 0 => {
                    reading = false;
                    drain();
                }
            }
        }
        drain();
        drop(tx);
    });
    let eof = async move {
        match eof_rx.await {
            Ok(how) => how,
            Err(_) => std::future::pending().await,
        }
    };
    (BufReader::new(rx), eof)
}

#[cfg(unix)]
async fn termination() -> Shutdown {
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
        _ = hup.recv() => {}
    }
    Shutdown::Immediate
}

#[cfg(windows)]
async fn termination() -> Shutdown {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
    let (Ok(mut c), Ok(mut brk), Ok(mut cls), Ok(mut shut)) =
        (ctrl_c(), ctrl_break(), ctrl_close(), ctrl_shutdown())
    else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = c.recv() => {}
        _ = brk.recv() => {}
        _ = cls.recv() => {}
        _ = shut.recv() => {}
    }
    Shutdown::Immediate
}

async fn stop_requested(stop: &mut watch::Receiver<Option<Shutdown>>) -> Shutdown {
    loop {
        if let Some(how) = *stop.borrow_and_update() {
            return how;
        }
        if stop.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn run_stdio<R, W, S>(
    sock: PathBuf,
    token: Token,
    input: R,
    output: W,
    limits: Limits,
    shutdown: S,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    S: Future<Output = Shutdown> + Send + 'static,
{
    let budget = Arc::new(Budget::new(limits.budget_bytes));
    serve_stdio(sock, token, input, output, limits, shutdown, budget).await
}

async fn serve_stdio<R, W, S>(
    sock: PathBuf,
    token: Token,
    mut input: R,
    output: W,
    limits: Limits,
    shutdown: S,
    budget: Arc<Budget>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    S: Future<Output = Shutdown> + Send + 'static,
{
    let (out_tx, out_rx) = mpsc::channel(limits.queue.max(1));
    let mut writer = tokio::spawn(writer_task(output, out_rx));
    let shared = Arc::new(Shared {
        sock,
        token,
        session: Mutex::new(None),
        cached_initialize: Mutex::new(None),
        reinit: tokio::sync::Mutex::new(()),
        reconnect: limits.reconnect,
        budget,
        spill_dirs: limits.spill_dirs,
        out: out_tx,
    });
    let (stop_tx, stop) = watch::channel(None);
    let observer = tokio::spawn(async move {
        let _ = stop_tx.send(Some(shutdown.await));
    });
    let mut gate = Gate {
        stop,
        drain: limits.drain,
        deadline: None,
        seen: false,
    };
    let slots = Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS));
    let mut tasks = JoinSet::new();
    let mut line = Vec::new();
    let mut forced = false;
    loop {
        let read = tokio::select! {
            biased;
            () = gate.terminal() => {
                forced = true;
                break;
            }
            read = http::read_line_limited(&mut input, &mut line, MAX_MESSAGE_BYTES) => read?,
        };
        let rejection = match read {
            LineRead::Eof => {
                gate.start_drain();
                break;
            }
            LineRead::TooLong => Some((-32600, "request line too large")),
            LineRead::Line => match line.iter().find(|b| !is_json_ws(b)) {
                None => continue,
                Some(_) if serde_json::from_slice::<IgnoredAny>(&line).is_err() => {
                    Some((-32700, "parse error"))
                }
                Some(b'[') => Some((-32600, "batch requests are not supported")),
                Some(b'{') => None,
                Some(_) => Some((-32600, "invalid request")),
            },
        };
        if let Some((code, message)) = rejection {
            if !gate.reject(&shared, Some("null"), code, message).await {
                forced = true;
                break;
            }
            continue;
        }
        let Ok(ProbedRequest { id, is_initialize }) = probe_request(&line) else {
            if !gate
                .reject(&shared, Some("null"), -32600, "invalid request id")
                .await
            {
                forced = true;
                break;
            }
            continue;
        };
        let mut body = std::mem::take(&mut line);
        body.shrink_to_fit();
        let admitted = {
            let mut admit = pin!(async {
                let permit = shared.budget.acquire(body.capacity()).await?;
                let slot = slots
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(io::Error::other)?;
                io::Result::Ok((permit, slot))
            });
            tokio::select! {
                biased;
                () = gate.terminal() => Err(()),
                granted = &mut admit => Ok(granted),
            }
        };
        match admitted {
            Ok(Ok((permit, slot))) => {
                let shared = shared.clone();
                tasks.spawn(async move {
                    let _slot = slot;
                    if let Err(error) =
                        post(&shared, body, permit, id.as_ref(), is_initialize).await
                    {
                        let message = match error.kind() {
                            io::ErrorKind::InvalidData => {
                                "akort gateway response rejected".to_owned()
                            }
                            kind => format!("akort gateway unreachable: {kind}"),
                        };
                        shared.emit_error(id.as_ref(), -32000, &message).await;
                    }
                });
            }
            Ok(Err(_)) => {
                if !gate
                    .reject(
                        &shared,
                        id.as_ref().map(RequestId::json),
                        -32600,
                        "request exceeds byte budget",
                    )
                    .await
                {
                    forced = true;
                    break;
                }
            }
            Err(()) => {
                drop_error(&shared, id.as_ref(), "akort bridge is shutting down");
                forced = true;
                break;
            }
        }
        while tasks.try_join_next().is_some() {}
    }
    if !forced {
        let until = gate
            .deadline
            .unwrap_or_else(|| Instant::now() + limits.drain);
        let drained = timeout_at(until, async { while tasks.join_next().await.is_some() {} })
            .await
            .is_ok();
        forced = !drained;
    }
    if forced {
        tasks.abort_all();
    }
    while tasks.join_next().await.is_some() {}
    observer.abort();
    let _ = timeout(limits.delete, close_session(&shared)).await;
    drop(shared);
    if timeout(limits.flush, &mut writer).await.is_err() {
        writer.abort();
    }
    Ok(())
}

async fn close_session(shared: &Shared) {
    let Some(sid) = shared.session() else { return };
    let request = http::build_request("DELETE", &shared.token, Some(&sid), None);
    let _ = async {
        let mut stream = connect_gateway(&shared.sock, Duration::ZERO).await?;
        stream.write_all(&request).await?;
        stream.flush().await?;
        let mut sink = BufReader::new(stream);
        http::read_head(&mut sink).await.map(drop)
    }
    .await;
}

#[cfg(unix)]
type GatewayStream = UnixStream;
#[cfg(windows)]
type GatewayStream = tokio::net::windows::named_pipe::NamedPipeClient;

fn is_retryable_connect_error(error: &io::Error) -> bool {
    let retryable_kind = matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    );
    #[cfg(windows)]
    {
        const FILE_NOT_FOUND: i32 = windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND as i32;
        const PIPE_BUSY: i32 = windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32;
        retryable_kind || matches!(error.raw_os_error(), Some(FILE_NOT_FOUND | PIPE_BUSY))
    }
    #[cfg(not(windows))]
    {
        retryable_kind
    }
}

async fn retry_connect<T, F, Fut>(max_wait: Duration, mut attempt: F) -> io::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let deadline = Instant::now() + max_wait;
    let mut backoff = RECONNECT_INITIAL_BACKOFF;
    loop {
        match attempt().await {
            Ok(stream) => return Ok(stream),
            Err(error) if is_retryable_connect_error(&error) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(error);
                }
                let wait = backoff.min(deadline.saturating_duration_since(now));
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF);
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
async fn connect_unix_with_retry(endpoint: &Path, max_wait: Duration) -> io::Result<UnixStream> {
    retry_connect(max_wait, || UnixStream::connect(endpoint)).await
}

#[cfg(unix)]
async fn connect_gateway(endpoint: &Path, max_wait: Duration) -> io::Result<GatewayStream> {
    connect_unix_with_retry(endpoint, max_wait).await
}

#[cfg(windows)]
async fn connect_gateway(endpoint: &Path, max_wait: Duration) -> io::Result<GatewayStream> {
    use tokio::net::windows::named_pipe::ClientOptions;
    retry_connect(max_wait, || async { ClientOptions::new().open(endpoint) }).await
}

type GatewayBody = BodyReader<BufReader<GatewayStream>>;

fn too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "response too large")
}

async fn send_once(
    shared: &Shared,
    body: &[u8],
    session: Option<&str>,
) -> io::Result<(BufReader<GatewayStream>, http::ResponseHead)> {
    // Only connect retries; once any byte is written, a reset is never retried.
    let mut stream = BufReader::new(connect_gateway(&shared.sock, shared.reconnect).await?);
    let request = http::build_request("POST", &shared.token, session, Some(body.len()));
    stream.write_all(&request).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    let head = http::parse_response_head(&http::read_head(&mut stream).await?)?;
    Ok((stream, head))
}

async fn reinitialize_session(shared: &Shared, stale_sid: &str) -> io::Result<Option<String>> {
    const INITIALIZED_NOTIFICATION: &[u8] =
        br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let _guard = shared.reinit.lock().await;
    if let Some(current) = shared.session()
        && current != stale_sid
    {
        return Ok(Some(current));
    }
    let Some(init_body) = shared.cached_initialize() else {
        return Ok(None);
    };
    let (init_stream, init_head) = send_once(shared, &init_body, None).await?;
    drop(init_stream);
    if !(200..300).contains(&init_head.status) {
        return Ok(None);
    }
    let Some(new_sid) = init_head.session_id else {
        return Ok(None);
    };
    let (notif_stream, notif_head) =
        send_once(shared, INITIALIZED_NOTIFICATION, Some(&new_sid)).await?;
    drop(notif_stream);
    if !(200..300).contains(&notif_head.status) {
        return Ok(None);
    }
    shared.set_session(new_sid.clone());
    Ok(Some(new_sid))
}

async fn post(
    shared: &Shared,
    body: Vec<u8>,
    request_permit: OwnedSemaphorePermit,
    id: Option<&RequestId>,
    is_initialize: bool,
) -> io::Result<()> {
    let sent_session = shared.session();
    let (mut stream, mut head) = send_once(shared, &body, sent_session.as_deref()).await?;
    if head.status == 404
        && !is_initialize
        && let Some(stale_sid) = sent_session
        && (shared.has_cached_initialize()
            || shared.session().as_deref() != Some(stale_sid.as_str()))
    {
        drop(stream);
        match reinitialize_session(shared, &stale_sid).await? {
            Some(new_sid) => {
                (stream, head) = send_once(shared, &body, Some(&new_sid)).await?;
            }
            None => {
                drop(body);
                drop(request_permit);
                return relay_http_error(shared, &[], id, head.status).await;
            }
        }
    }
    if is_initialize
        && (200..300).contains(&head.status)
        && body.len() <= MAX_CACHED_INITIALIZE_BYTES
    {
        shared.set_cached_initialize(body.clone());
    }
    if let Some(sid) = head.session_id {
        shared.set_session(sid);
    }
    drop(body);
    drop(request_permit);
    let mut body = BodyReader::new(stream, head.framing);
    let failed = !(200..300).contains(&head.status);
    if head.is_sse {
        if failed {
            return relay_http_error(shared, &[], id, head.status).await;
        }
        return relay_sse(shared, body, id).await;
    }
    let known = match head.framing {
        http::Framing::Length(n) => Some(n),
        _ => None,
    };
    if known.is_some_and(|n| n > MAX_RESPONSE_BYTES as u64) {
        return Err(too_large());
    }
    let mut small = if failed {
        ERROR_BODY_BYTES
    } else {
        SMALL_RESPONSE_BYTES
    };
    let mut spill = None;
    if let Some(n) = known.filter(|n| !failed && *n > small as u64) {
        match shared.spill_file() {
            Ok(file) => spill = Some(file),
            Err(_) if n <= shared.budget.total as u64 => small = n as usize,
            Err(_) => return Err(too_large()),
        }
    }
    let reserve = known.map_or(small, |n| usize::try_from(n).unwrap_or(small).min(small));
    let mut held = shared.budget.acquire(reserve).await?;
    if let Some(file) = spill {
        return relay_via_file(shared, file, Vec::new(), &mut body, id, held).await;
    }
    let mut bytes = Vec::with_capacity(reserve);
    let mut no_spill = false;
    while let Some(piece) = body.next().await? {
        let need = bytes.len() + piece.len();
        if need > held.num_permits().max(small) {
            if failed {
                return Err(too_large());
            }
            if !no_spill {
                match shared.spill_file() {
                    Ok(file) => {
                        bytes.extend_from_slice(&piece);
                        return relay_via_file(shared, file, bytes, &mut body, id, held).await;
                    }
                    Err(_) => no_spill = true,
                }
            }
            shared
                .budget
                .grow(&mut held, need)
                .map_err(|_| too_large())?;
        }
        bytes.extend_from_slice(&piece);
    }
    if bytes.iter().all(is_json_ws) {
        return empty_response(shared, id, head.status, failed).await;
    }
    if failed {
        return relay_http_error(shared, &bytes, id, head.status).await;
    }
    if !is_valid(&bytes, Expect::Response(id)) {
        return Err(invalid("response is not a matching JSON-RPC response"));
    }
    shared.enqueue(Outgoing::line(bytes, Some(held))).await;
    Ok(())
}

async fn empty_response(
    shared: &Shared,
    id: Option<&RequestId>,
    status: u16,
    failed: bool,
) -> io::Result<()> {
    if failed || id.is_some() {
        shared
            .emit_error(
                id,
                -32000,
                &format!("gateway returned HTTP {status} without a message"),
            )
            .await;
    }
    Ok(())
}

async fn relay_http_error(
    shared: &Shared,
    bytes: &[u8],
    id: Option<&RequestId>,
    status: u16,
) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Failure {
        error: Box<RawValue>,
    }

    let fallback = format!("gateway returned HTTP {status}");
    let Some(id) = id else {
        eprintln!("akort-mcp-bridge: {fallback}");
        return Ok(());
    };
    let forwarded = is_valid(bytes, Expect::Failure)
        .then(|| serde_json::from_slice::<Failure>(bytes).ok())
        .flatten()
        .map(|failure| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{},"error":{}}}"#,
                id.json(),
                failure.error.get()
            )
            .into_bytes()
        })
        .filter(|rewritten| is_valid(rewritten, Expect::Response(Some(id))));
    match forwarded {
        Some(rewritten) => shared.enqueue(Outgoing::line(rewritten, None)).await,
        None => shared.emit_error_json(id.json(), -32000, &fallback).await,
    }
    Ok(())
}

enum Staged {
    Empty,
    Valid(File),
}

fn validate_staged(mut file: File, request_id: Option<RequestId>) -> io::Result<Staged> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = std::io::BufReader::with_capacity(
        VALIDATE_BUFFER_BYTES,
        TextReader {
            inner: file,
            check: TextCheck::default(),
        },
    );
    loop {
        let buffered = std::io::BufRead::fill_buf(&mut reader)?;
        if buffered.is_empty() {
            return Ok(Staged::Empty);
        }
        let blanks = buffered.iter().take_while(|b| is_json_ws(b)).count();
        let first = buffered.get(blanks).copied();
        std::io::BufRead::consume(&mut reader, blanks);
        match first {
            None => {}
            Some(b'{') => break,
            Some(_) => return Err(invalid("response is not a JSON object")),
        }
    }
    validate_response(
        Input::Reader(&mut reader),
        Expect::Response(request_id.as_ref()),
    )?;
    let mut file = reader.into_inner().inner;
    file.seek(SeekFrom::Start(0))?;
    Ok(Staged::Valid(file))
}

async fn write_blocking(file: File, mut data: Vec<u8>) -> io::Result<(File, Vec<u8>)> {
    if data.is_empty() {
        return Ok((file, data));
    }
    tokio::task::spawn_blocking(move || {
        (&file).write_all(&data)?;
        data.clear();
        Ok((file, data))
    })
    .await
    .map_err(io::Error::other)?
}

async fn flush_stage(file: File, stage: Vec<u8>, total: &mut usize) -> io::Result<(File, Vec<u8>)> {
    *total += stage.len();
    if *total > MAX_RESPONSE_BYTES {
        return Err(too_large());
    }
    write_blocking(file, stage).await
}

// `held` covers the read buffer and validation buffers until the staged file is queued.
async fn relay_via_file(
    shared: &Shared,
    file: File,
    stage: Vec<u8>,
    body: &mut GatewayBody,
    id: Option<&RequestId>,
    held: OwnedSemaphorePermit,
) -> io::Result<()> {
    let mut total = 0usize;
    let (mut file, mut stage) = flush_stage(file, stage, &mut total).await?;
    loop {
        match timeout(STREAM_IDLE_TIMEOUT, body.next()).await {
            Ok(Ok(Some(piece))) => {
                if stage.len() + piece.len() > SMALL_RESPONSE_BYTES {
                    (file, stage) = flush_stage(file, stage, &mut total).await?;
                }
                stage.extend_from_slice(&piece);
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(io::ErrorKind::TimedOut.into()),
        }
    }
    (file, stage) = flush_stage(file, stage, &mut total).await?;
    drop(stage);
    let request_id = id.cloned();
    let checked = tokio::task::spawn_blocking(move || validate_staged(file, request_id))
        .await
        .map_err(io::Error::other)??;
    drop(held);
    match checked {
        Staged::Valid(file) => shared.enqueue(Outgoing::Staged { file }).await,
        Staged::Empty => return empty_response(shared, id, 200, false).await,
    }
    Ok(())
}

// Once the reply is out, later failures are logged: a request id never gets a second line.
async fn relay_sse(shared: &Shared, body: GatewayBody, id: Option<&RequestId>) -> io::Result<()> {
    let mut answered = id.is_none();
    match pump_sse(shared, body, id, &mut answered).await {
        Ok(()) if answered => Ok(()),
        Ok(()) => Err(invalid("stream ended without a response")),
        Err(error) if answered => {
            eprintln!("akort-mcp-bridge: SSE stream ended early: {error}");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn pump_sse(
    shared: &Shared,
    mut body: GatewayBody,
    id: Option<&RequestId>,
    answered: &mut bool,
) -> io::Result<()> {
    let mut held = shared.budget.acquire(SSE_BASE_BYTES).await?;
    let mut decoder = SseDecoder::new(MAX_MESSAGE_BYTES);
    let mut events = Vec::new();
    while let Some(piece) = body.next().await? {
        let need = (decoder.buffered() + piece.len()).max(SSE_BASE_BYTES);
        shared.budget.grow(&mut held, need)?;
        decoder.push(&piece, &mut events)?;
        for event in events.drain(..) {
            if event.is_empty() {
                continue;
            }
            let reply = !*answered && is_valid(&event, Expect::Response(id));
            if !reply && !is_valid(&event, Expect::Incoming) {
                if *answered {
                    eprintln!("akort-mcp-bridge: dropped invalid SSE message");
                    continue;
                }
                return Err(invalid("invalid SSE message"));
            }
            let permit = held.split(event.len());
            shared.enqueue(Outgoing::line(event, permit)).await;
            *answered |= reply;
        }
        Budget::shrink(&mut held, decoder.buffered().max(SSE_BASE_BYTES));
    }
    Ok(())
}

#[cfg(unix)]
mod egress {
    use super::*;

    pub async fn reply(client: &mut BufReader<TcpStream>, status: u16) -> io::Result<()> {
        let reason = match status {
            400 => "Bad Request",
            403 => "Forbidden",
            405 => "Method Not Allowed",
            504 => "Gateway Timeout",
            _ => "Bad Gateway",
        };
        let allow = if status == 405 {
            "Allow: CONNECT\r\n"
        } else {
            ""
        };
        let text = format!(
            "HTTP/1.1 {status} {reason}\r\n{allow}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        client.write_all(text.as_bytes()).await?;
        client.flush().await
    }

    pub async fn tunnel(stream: TcpStream, sock: &Path, reconnect: Duration) -> io::Result<()> {
        let mut client = BufReader::new(stream);
        let Ok(Ok(head)) = timeout(CLIENT_HEAD_TIMEOUT, http::read_head(&mut client)).await else {
            return Ok(());
        };
        let authority = match http::parse_connect_head(&head) {
            Ok(authority) => authority,
            Err(http::ConnectError::NotConnect) => return reply(&mut client, 405).await,
            Err(http::ConnectError::Malformed) => return reply(&mut client, 400).await,
        };
        let Ok(upstream) = connect_unix_with_retry(sock, reconnect).await else {
            return reply(&mut client, 502).await;
        };
        let mut upstream = BufReader::new(upstream);
        let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
        upstream.write_all(request.as_bytes()).await?;
        upstream.flush().await?;
        let status = match timeout(UPSTREAM_HEAD_TIMEOUT, http::read_head(&mut upstream)).await {
            Ok(Ok(raw)) => http::parse_response_head(&raw).map(|head| head.status),
            Ok(Err(error)) => Err(error),
            Err(_) => return reply(&mut client, 504).await,
        };
        match status {
            Ok(200) => {}
            Ok(code @ 400..=599) => return reply(&mut client, code).await,
            _ => return reply(&mut client, 502).await,
        }
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        client.flush().await?;
        copy_bidirectional(&mut client, &mut upstream)
            .await
            .map(drop)
    }
}

#[cfg(unix)]
async fn serve_egress(
    listener: TcpListener,
    sock: Arc<Path>,
    reconnect: Duration,
) -> io::Result<()> {
    let permits = Arc::new(Semaphore::new(MAX_TUNNELS));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        if !matches!(peer.ip(), IpAddr::V4(ip) if ip.is_loopback())
            && !matches!(peer.ip(), IpAddr::V6(ip) if ip.is_loopback())
        {
            continue;
        }
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let sock = sock.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = egress::tunnel(stream, &sock, reconnect).await;
        });
    }
}

#[cfg(unix)]
struct SockGuard(PathBuf);

#[cfg(unix)]
impl Drop for SockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn bind_ingress(sock: &Path) -> io::Result<(UnixListener, SockGuard)> {
    match std::fs::symlink_metadata(sock) {
        Ok(meta) if meta.file_type().is_socket() => {
            match std::os::unix::net::UnixStream::connect(sock) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{} is served by a live listener", sock.display()),
                    ));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) => {}
                Err(error) => return Err(error),
            }
            std::fs::remove_file(sock)?
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", sock.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(sock).map_err(|error| {
        io::Error::new(error.kind(), format!("bind {}: {error}", sock.display()))
    })?;
    let guard = SockGuard(sock.to_path_buf());
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}

#[cfg(unix)]
async fn ingress_shutdown() -> u8 {
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => 143,
        _ = int.recv() => 130,
        _ = hup.recv() => 129,
    }
}

// A refused connect (child still starting) just closes the client; callers poll readiness.
#[cfg(unix)]
async fn ingress_forward(mut client: UnixStream, target: SocketAddr) -> io::Result<()> {
    let mut upstream = TcpStream::connect(target).await?;
    copy_bidirectional(&mut client, &mut upstream)
        .await
        .map(drop)
}

#[cfg(unix)]
async fn serve_ingress_exec(
    listener: UnixListener,
    guard: SockGuard,
    target: SocketAddr,
    program: &str,
    args: &[String],
    shutdown: impl Future<Output = u8>,
) -> io::Result<u8> {
    let _guard = guard;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("spawn {program}: {error}")))?;
    let permits = Arc::new(Semaphore::new(MAX_TUNNELS));
    let mut tunnels = JoinSet::new();
    let mut shutdown = pin!(shutdown);
    let code = loop {
        tokio::select! {
            status = child.wait() => {
                break status?.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1);
            }
            code = &mut shutdown => {
                let _ = child.start_kill();
                let _ = timeout(CHILD_REAP_DEADLINE, child.wait()).await;
                break code;
            }
            accepted = listener.accept() => match accepted {
                Ok((client, _)) => {
                    if let Ok(permit) = permits.clone().try_acquire_owned() {
                        tunnels.spawn(async move {
                            let _permit = permit;
                            let _ = ingress_forward(client, target).await;
                        });
                    }
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            Some(_) = tunnels.join_next(), if !tunnels.is_empty() => {}
        }
    };
    tunnels.abort_all();
    Ok(code)
}

#[cfg(test)]
fn unique_temp_dir(prefix: &str) -> PathBuf {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let pid = std::process::id();
    for _ in 0..64 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nonce = (RandomState::new().hash_one((pid, n)) & 0xffff_ffff) as u32;
        let dir = std::env::temp_dir().join(format!("{prefix}-{pid}-{nonce:08x}-{n}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create temp dir {}: {error}", dir.display()),
        }
    }
    panic!("failed to create unique temp dir after 64 attempts");
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::fd::AsFd;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::net::UnixListener;

    struct TempSock(PathBuf, PathBuf);

    impl TempSock {
        fn new() -> Self {
            let dir = unique_temp_dir("akb");
            Self(dir.join("s.sock"), dir)
        }
    }

    impl Drop for TempSock {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    fn serve_gateway(
        listener: UnixListener,
        respond: impl Fn(&str, &[u8]) -> Vec<u8> + Send + Sync + 'static,
    ) -> Seen {
        let seen = Seen::default();
        let record = seen.clone();
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let record = record.clone();
                let respond = respond.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let Ok(head) = http::read_head(&mut stream).await else {
                        return;
                    };
                    let head = String::from_utf8(head).unwrap();
                    let mut body = vec![0; read_head_and_body_len(&head)];
                    stream.read_exact(&mut body).await.unwrap();
                    let reply = respond(&head, &body);
                    record.lock().unwrap().push((head, body));
                    let _ = stream.write_all(&reply).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        seen
    }

    fn json_reply(extra: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    async fn drive(sock: &TempSock, lines: &[&str]) -> Vec<String> {
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        for line in lines {
            client_in.write_all(line.as_bytes()).await.unwrap();
            client_in.write_all(b"\n").await.unwrap();
        }
        drop(client_in);
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            Limits {
                reconnect: Duration::ZERO,
                ..DEFAULT_LIMITS
            },
            std::future::pending(),
        )
        .await
        .unwrap();
        let mut text = String::new();
        client_out.read_to_string(&mut text).await.unwrap();
        text.lines().map(str::to_owned).collect()
    }

    const FAST: Limits = Limits {
        budget_bytes: DEFAULT_LIMITS.budget_bytes,
        drain: Duration::from_millis(150),
        delete: Duration::from_millis(150),
        flush: Duration::from_millis(150),
        reconnect: Duration::ZERO,
        queue: DEFAULT_LIMITS.queue,
        spill_dirs: None,
    };

    const SLOW: Limits = Limits {
        drain: Duration::from_secs(60),
        flush: Duration::from_secs(60),
        ..FAST
    };

    fn read_head_and_body_len(head: &str) -> usize {
        head.lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .map_or(0, |v| v.parse().unwrap())
    }

    #[test]
    fn args_accept_only_the_two_documented_shapes() {
        let to =
            |parts: &[&str]| parse_args(&parts.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert_eq!(
            to(&["stdio", "/run/mcp.sock"]),
            Ok(Command::Stdio {
                sock: "/run/mcp.sock".into()
            })
        );
        let egress = Command::Egress {
            listen: "127.0.0.1:3128".parse().unwrap(),
            sock: "/run/egress.sock".into(),
            ready_fd: 7,
        };
        assert_eq!(
            to(&[
                "egress",
                "127.0.0.1:3128",
                "/run/egress.sock",
                "--ready-fd",
                "7"
            ]),
            Ok(egress)
        );
        assert!(
            to(&[
                "egress",
                "127.0.0.1:3128",
                "/run/egress.sock",
                "--ready-fd=7"
            ])
            .is_ok()
        );
        for bad in [
            &[][..],
            &["stdio"],
            &["stdio", "a", "tok-in-argv"],
            &["egress", "127.0.0.1:3128", "/s"],
            &["egress", "0.0.0.0:3128", "/s", "--ready-fd", "7"],
            &["egress", "10.0.0.1:3128", "/s", "--ready-fd", "7"],
            &["egress", "127.0.0.1:0", "/s", "--ready-fd", "7"],
            &["egress", "127.0.0.1:3128", "/s", "--ready-fd", "1"],
            &["egress", "127.0.0.1:3128", "/s", "--ready-fd", "x"],
            &["other", "a"],
        ] {
            assert!(to(bad).is_err(), "{bad:?}");
        }
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn args_accept_ingress_exec_with_a_loopback_target_and_a_program() {
        assert_eq!(
            parse_args(&strings(&[
                "ingress-exec",
                "/run/c.sock",
                "127.0.0.1:4096",
                "--",
                "opencode",
                "serve",
                "--port",
                "4096"
            ])),
            Ok(Command::IngressExec {
                sock: "/run/c.sock".into(),
                target: "127.0.0.1:4096".parse().unwrap(),
                program: "opencode".into(),
                args: strings(&["serve", "--port", "4096"]),
            })
        );
        assert!(
            parse_args(&strings(&[
                "ingress-exec",
                "/c",
                "[::1]:4096",
                "--",
                "opencode"
            ]))
            .is_ok()
        );
        for bad in [
            &["ingress-exec", "/c", "127.0.0.1:4096", "opencode"][..],
            &["ingress-exec", "/c", "127.0.0.1:4096", "--"],
            &["ingress-exec", "/c", "127.0.0.1:4096", "--", ""],
            &["ingress-exec", "", "127.0.0.1:4096", "--", "opencode"],
            &["ingress-exec", "/c", "0.0.0.0:4096", "--", "opencode"],
            &["ingress-exec", "/c", "10.0.0.1:4096", "--", "opencode"],
            &["ingress-exec", "/c", "127.0.0.1:0", "--", "opencode"],
            &["ingress-exec", "/c", "localhost:4096", "--", "opencode"],
            &["ingress-exec", "/c", "127.0.0.1:4096", "-x", "opencode"],
        ] {
            assert!(parse_args(&strings(bad)).is_err(), "{bad:?}");
        }
    }

    async fn spawn_echo() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        (addr, task)
    }

    async fn echo_roundtrip(sock: &Path, payload: &[u8]) {
        let mut client = UnixStream::connect(sock).await.unwrap();
        client.write_all(payload).await.unwrap();
        let mut echoed = vec![0; payload.len()];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
    }

    const TEST_DEADLINE: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn ingress_exec_forwards_over_the_socket_and_propagates_the_child_exit() {
        let sock = TempSock::new();
        let trigger = TempSock::new();
        let (target, echo) = spawn_echo().await;
        let (listener, guard) = bind_ingress(&sock.0).unwrap();
        assert_eq!(
            std::fs::metadata(&sock.0).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let wait_for_trigger = r#"i=0; while [ ! -e "$1" ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done; exit 7"#;
        let args = strings(&["-c", wait_for_trigger, "sh", trigger.0.to_str().unwrap()]);
        let serve = tokio::spawn(async move {
            serve_ingress_exec(
                listener,
                guard,
                target,
                "/bin/sh",
                &args,
                std::future::pending(),
            )
            .await
        });
        timeout(TEST_DEADLINE, async {
            echo_roundtrip(&sock.0, b"GET /api/info HTTP/1.1\r\n\r\n").await;
            echo_roundtrip(&sock.0, b"second tunnel").await;
        })
        .await
        .unwrap();
        std::fs::write(&trigger.0, b"").unwrap();
        let code = timeout(TEST_DEADLINE, serve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(code, 7);
        assert!(!sock.0.exists());
        echo.abort();
    }

    #[tokio::test]
    async fn ingress_exec_survives_a_refused_target_and_kills_the_child_on_shutdown() {
        let sock = TempSock::new();
        let closed = {
            let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
            probe.local_addr().unwrap()
        };
        let (listener, guard) = bind_ingress(&sock.0).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<u8>();
        let args = strings(&["30"]);
        let serve = tokio::spawn(async move {
            serve_ingress_exec(listener, guard, closed, "sleep", &args, async move {
                stopped.await.unwrap_or(1)
            })
            .await
        });
        timeout(TEST_DEADLINE, async {
            for _ in 0..2 {
                let mut client = UnixStream::connect(&sock.0).await.unwrap();
                let mut rest = Vec::new();
                client.read_to_end(&mut rest).await.unwrap();
                assert!(rest.is_empty());
            }
        })
        .await
        .unwrap();
        stop.send(143).unwrap();
        let code = timeout(TEST_DEADLINE, serve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(code, 143);
        assert!(!sock.0.exists());
    }

    #[tokio::test]
    async fn ingress_exec_reports_a_missing_program_and_cleans_up_the_socket() {
        let sock = TempSock::new();
        let (listener, guard) = bind_ingress(&sock.0).unwrap();
        let error = serve_ingress_exec(
            listener,
            guard,
            "127.0.0.1:1".parse().unwrap(),
            "/nonexistent/akort-ingress-program",
            &[],
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!sock.0.exists());
    }

    #[tokio::test]
    async fn bind_ingress_replaces_a_stale_socket_but_refuses_a_regular_file() {
        let sock = TempSock::new();
        drop(std::os::unix::net::UnixListener::bind(&sock.0).unwrap());
        assert!(sock.0.exists());
        let (_listener, guard) = bind_ingress(&sock.0).unwrap();
        drop(guard);
        assert!(!sock.0.exists());
        std::fs::write(&sock.0, b"keep").unwrap();
        let error = bind_ingress(&sock.0).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&sock.0).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn bind_ingress_refuses_to_unlink_a_live_listener() {
        let sock = TempSock::new();
        let live = std::os::unix::net::UnixListener::bind(&sock.0).unwrap();
        let error = bind_ingress(&sock.0).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            std::fs::symlink_metadata(&sock.0)
                .unwrap()
                .file_type()
                .is_socket()
        );
        drop(live);
        let (_listener, guard) = bind_ingress(&sock.0).unwrap();
        drop(guard);
        assert!(!sock.0.exists());
    }

    #[tokio::test]
    async fn stdio_initialize_stores_session_and_reuses_it() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let seen = serve_gateway(listener, |head, body| {
            if head.starts_with("DELETE") {
                return b"HTTP/1.1 204 No Content\r\n\r\n".to_vec();
            }
            let value: Value = serde_json::from_slice(body).unwrap();
            match value["method"].as_str().unwrap() {
                "initialize" => json_reply(
                    "Mcp-Session-Id: sid-9\r\n",
                    r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#,
                ),
                "notifications/initialized" => {
                    b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n".to_vec()
                }
                _ => json_reply("", r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#),
            }
        });
        let first = drive(
            &sock,
            &[r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#],
        )
        .await;
        assert_eq!(first, [r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#]);
        {
            let seen = seen.lock().unwrap();
            assert!(
                seen[0]
                    .0
                    .contains("\r\nAuthorization: Bearer secret-bearer\r\n")
            );
            assert!(!seen[0].0.contains("Mcp-Session-Id"));
            let delete = &seen[1].0;
            assert!(delete.starts_with("DELETE /mcp") && delete.contains("Mcp-Session-Id: sid-9"));
        }

        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            DEFAULT_LIMITS,
            std::future::pending(),
        ));
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n")
            .await
            .unwrap();
        let mut out = BufReader::new(&mut client_out);
        let mut reply = Vec::new();
        assert_eq!(
            http::read_line_limited(&mut out, &mut reply, 4096)
                .await
                .unwrap(),
            LineRead::Line
        );
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n")
            .await
            .unwrap();
        assert_eq!(
            http::read_line_limited(&mut out, &mut reply, 4096)
                .await
                .unwrap(),
            LineRead::Line
        );
        assert_eq!(reply, br#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#);
        drop(client_in);
        bridge.await.unwrap().unwrap();
        let seen = seen.lock().unwrap();
        for (head, body) in seen.iter().filter(|(head, _)| head.starts_with("POST")) {
            let method = serde_json::from_slice::<Value>(body).unwrap()["method"].clone();
            assert_eq!(
                head.contains("Mcp-Session-Id: sid-9"),
                method != "initialize",
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn stdio_notification_produces_no_output() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let seen = serve_gateway(listener, |_, _| {
            b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n".to_vec()
        });
        let out = drive(
            &sock,
            &[r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#],
        )
        .await;
        assert!(out.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stdio_sse_response_becomes_one_line_per_event() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        serve_gateway(listener, |_, _| {
            let sse = ": ready\n\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":4,\"result\":{}}\n\n";
            let (a, b) = sse.split_at(37);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
                a.len(),
                b.len()
            )
            .into_bytes()
        });
        let out = drive(
            &sock,
            &[r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{}}"#],
        )
        .await;
        assert_eq!(
            out,
            [
                r#"{"jsonrpc":"2.0","method":"notifications/progress"}"#,
                r#"{"jsonrpc":"2.0","id":4,"result":{}}"#,
            ]
        );
    }

    #[tokio::test]
    async fn stdio_http_errors_are_addressed_to_the_request_id() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        serve_gateway(listener, |_, body| {
            let value: Value = serde_json::from_slice(body).unwrap();
            let body = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32001,"message":"nope"}}"#;
            match value["method"].as_str().unwrap() {
                "plain" => b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 4\r\n\r\noops".to_vec(),
                _ => format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes(),
            }
        });
        let out = drive(
            &sock,
            &[
                r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#,
                r#"{"jsonrpc":"2.0","id":"b","method":"plain"}"#,
                r#"{"jsonrpc":"2.0","method":"dropped"}"#,
            ],
        )
        .await;
        let mut by_id: Vec<Value> = out
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        by_id.sort_by_key(|v| v["id"].to_string());
        assert_eq!(by_id.len(), 2);
        assert_eq!(by_id[0]["id"], "a");
        assert_eq!(by_id[0]["error"]["message"], "nope");
        assert_eq!(by_id[1]["id"], "b");
        assert_eq!(by_id[1]["error"]["code"], -32000);
    }

    #[tokio::test]
    async fn stdio_local_failures_answer_without_leaking_the_bearer() {
        let sock = TempSock::new();
        let out = drive(
            &sock,
            &[
                "not json",
                "42",
                r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
            ],
        )
        .await;
        assert_eq!(out.len(), 3);
        let parsed: Vec<Value> = out
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(parsed.iter().any(|v| v["error"]["code"] == -32700));
        assert!(parsed.iter().any(|v| v["error"]["code"] == -32600));
        let unreachable = parsed.iter().find(|v| v["id"] == 7).unwrap();
        assert_eq!(unreachable["error"]["code"], -32000);
        assert!(out.iter().all(|l| !l.contains("secret-bearer")));
    }

    fn line_with_pad(id: usize, pad: usize) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"m","params":{{"pad":"{}"}}}}"#,
            "x".repeat(pad)
        )
    }

    #[tokio::test]
    async fn stdin_eof_cancels_an_endless_sse_and_bounds_the_delete() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let deletes = Arc::new(AtomicUsize::new(0));
        let counted = deletes.clone();
        tokio::spawn(async move {
            let mut parked = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let head = String::from_utf8(http::read_head(&mut stream).await.unwrap()).unwrap();
                let mut body = vec![0; read_head_and_body_len(&head)];
                stream.read_exact(&mut body).await.unwrap();
                if head.starts_with("DELETE") {
                    counted.fetch_add(1, Ordering::SeqCst);
                } else if body.windows(10).any(|w| w == b"initialize") {
                    let reply = json_reply(
                        "Mcp-Session-Id: sid-1\r\n",
                        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                    );
                    stream.write_all(&reply).await.unwrap();
                } else {
                    let event =
                        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
                        event.len()
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                }
                parked.push(stream);
            }
        });
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{}}"#,
        ] {
            client_in.write_all(line.as_bytes()).await.unwrap();
            client_in.write_all(b"\n").await.unwrap();
        }
        drop(client_in);
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let started = std::time::Instant::now();
        timeout(
            Duration::from_secs(10),
            run_stdio(
                sock.0.clone(),
                token,
                BufReader::new(bridge_in),
                bridge_out,
                FAST,
                std::future::pending(),
            ),
        )
        .await
        .expect("bridge must exit by its deadlines")
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(deletes.load(Ordering::SeqCst), 1);
        let mut text = String::new();
        client_out.read_to_string(&mut text).await.unwrap();
        assert!(text.contains(r#""id":1,"result""#));
        assert!(text.contains("notifications/progress"));
    }

    #[test]
    fn budget_blocks_until_bytes_are_released_and_refuses_oversize() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let budget = Arc::new(Budget::new(100));
            let held = budget.acquire(60).await.unwrap();
            assert!(budget.acquire(101).await.is_err());
            let contender = budget.clone();
            let waiter = tokio::spawn(async move { contender.acquire(60).await });
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            assert!(!waiter.is_finished());
            drop(held);
            let _granted = waiter.await.unwrap().unwrap();
        });
    }

    #[tokio::test]
    async fn flood_of_large_calls_completes_under_a_small_byte_budget() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let pad = "y".repeat(400 * 1024);
        serve_gateway(listener, move |_, request| {
            let id = serde_json::from_slice::<Value>(request).unwrap()["id"].clone();
            let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"pad":"{pad}"}}}}"#);
            json_reply("", &body)
        });
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        let writer = async move {
            for id in 0..16 {
                client_in
                    .write_all(line_with_pad(id, 400 * 1024).as_bytes())
                    .await
                    .unwrap();
                client_in.write_all(b"\n").await.unwrap();
            }
        };
        let reader = async move {
            let mut text = Vec::new();
            client_out.read_to_end(&mut text).await.unwrap();
            text
        };
        let limits = Limits {
            budget_bytes: 1 << 20,
            drain: Duration::from_secs(60),
            flush: Duration::from_secs(60),
            ..FAST
        };
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            limits,
            std::future::pending(),
        );
        let (result, (), text) = tokio::join!(bridge, writer, reader);
        result.unwrap();
        let replies: Vec<&[u8]> = text
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(replies.len(), 16);
        assert!(replies.iter().all(|line| line.len() > 400 * 1024));
    }

    #[tokio::test]
    async fn requests_and_responses_beyond_their_limits_are_answered_with_errors() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        serve_gateway(listener, |_, _| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 104857600\r\n\r\n".to_vec()
        });
        let (mut client_in, bridge_in) = duplex(1 << 18);
        let (bridge_out, mut client_out) = duplex(1 << 18);
        for line in [line_with_pad(1, 100 * 1024), line_with_pad(2, 10)] {
            client_in.write_all(line.as_bytes()).await.unwrap();
            client_in.write_all(b"\n").await.unwrap();
        }
        drop(client_in);
        let limits = Limits {
            budget_bytes: 64 * 1024,
            ..FAST
        };
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            limits,
            std::future::pending(),
        )
        .await
        .unwrap();
        let mut text = String::new();
        client_out.read_to_string(&mut text).await.unwrap();
        let mut replies: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        replies.sort_by_key(|v| v["id"].as_u64());
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["error"]["code"], -32600);
        assert_eq!(replies[1]["id"], 2);
        assert_eq!(
            replies[1]["error"]["message"],
            "akort gateway response rejected"
        );
    }

    enum Reply {
        Close(Vec<u8>),
        Hold(Vec<u8>),
        Silent,
    }

    type Scripted = Box<dyn Fn(&str, &[u8]) -> Reply + Send + Sync>;

    struct Parking {
        arrived: tokio::sync::mpsc::UnboundedReceiver<()>,
        deletes: Arc<AtomicUsize>,
    }

    fn serve_parking(listener: UnixListener, script: Scripted) -> Parking {
        let (tx, arrived) = tokio::sync::mpsc::unbounded_channel();
        let deletes = Arc::new(AtomicUsize::new(0));
        let counted = deletes.clone();
        tokio::spawn(async move {
            let mut parked = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let Ok(head) = http::read_head(&mut stream).await else {
                    continue;
                };
                let head = String::from_utf8(head).unwrap();
                let mut body = vec![0; read_head_and_body_len(&head)];
                stream.read_exact(&mut body).await.unwrap();
                let _ = tx.send(());
                let reply = if head.starts_with("DELETE") {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Reply::Silent
                } else {
                    script(&head, &body)
                };
                match reply {
                    Reply::Close(bytes) => {
                        stream.write_all(&bytes).await.unwrap();
                        stream.shutdown().await.unwrap();
                        continue;
                    }
                    Reply::Hold(bytes) => stream.write_all(&bytes).await.unwrap(),
                    Reply::Silent => {}
                }
                parked.push(stream);
            }
        });
        Parking { arrived, deletes }
    }

    fn hanging_script() -> Scripted {
        Box::new(|_, body| {
            if body.windows(10).any(|w| w == b"initialize") {
                Reply::Close(json_reply(
                    "Mcp-Session-Id: sid-1\r\n",
                    r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
                ))
            } else {
                Reply::Silent
            }
        })
    }

    fn hanging_lines() -> Vec<String> {
        let mut lines = vec![r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#.to_owned()];
        lines
            .extend((1..=65).map(|id| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hang"}}"#)));
        lines
    }

    #[tokio::test]
    async fn eof_with_buffered_requests_behind_a_blocked_admission_still_exits_and_sends_delete() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let mut gateway = serve_parking(listener, hanging_script());
        let (mut writer, reader) = tokio::net::unix::pipe::pipe().unwrap();
        let hangup = input_hangup(reader.as_fd().try_clone_to_owned().unwrap());
        let (bridge_out, mut client_out) = duplex(1 << 16);
        let mut lines = hanging_lines();
        lines.push(r#"{"jsonrpc":"2.0","id":66,"method":"hang"}"#.to_owned());
        for line in &lines {
            writer.write_all(line.as_bytes()).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
        }
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(reader),
            bridge_out,
            FAST,
            hangup,
        ));
        for _ in 0..65 {
            gateway.arrived.recv().await.unwrap();
        }
        let started = std::time::Instant::now();
        drop(writer);
        timeout(Duration::from_secs(10), bridge)
            .await
            .expect("bridge must exit by its deadlines")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(gateway.deletes.load(Ordering::SeqCst), 1);
        let mut text = String::new();
        client_out.read_to_string(&mut text).await.unwrap();
        let replies: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let refused = replies.iter().find(|v| v["id"] == 65).unwrap();
        assert_eq!(refused["error"]["message"], "akort bridge is shutting down");
        assert!(replies.iter().all(|v| v["id"] != 66));
    }

    /// Request #66 padded past the input pipe plus a pipe's worth of read-ahead, so it backs up behind #65's stalled admission.
    fn oversized_request_66() -> String {
        let pad = "x".repeat(4 * INPUT_PIPE_BYTES);
        format!(r#"{{"jsonrpc":"2.0","id":66,"method":"hang","params":{{"pad":"{pad}"}}}}"#)
    }

    /// F647: with 64 requests hanging and #66 backed up past the input pipe, the bridge still drains in bounded time,
    /// refuses #65, never answers #66 and DELETEs its session, either at stdin EOF or once read-ahead is exhausted.
    async fn watched_backlog_behind_a_blocked_admission_exits_and_sends_delete(
        read_ahead_bytes: usize,
        stall_timeout: Duration,
        close_stdin: bool,
    ) {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let mut gateway = serve_parking(listener, hanging_script());
        let (mut writer, source) = duplex(4 * MAX_MESSAGE_BYTES);
        let (input, eof) =
            watch_input_eof(source, INPUT_PIPE_BYTES, read_ahead_bytes, stall_timeout);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        let mut lines = hanging_lines();
        lines.push(oversized_request_66());
        for line in &lines {
            writer.write_all(line.as_bytes()).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
        }
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(
            sock.0.clone(),
            token,
            input,
            bridge_out,
            FAST,
            eof,
        ));
        for _ in 0..65 {
            gateway.arrived.recv().await.unwrap();
        }
        let started = std::time::Instant::now();
        let open = if close_stdin {
            drop(writer);
            None
        } else {
            Some(writer)
        };
        timeout(Duration::from_secs(10), bridge)
            .await
            .expect("bridge must exit by its deadlines")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(open);
        assert_eq!(gateway.deletes.load(Ordering::SeqCst), 1);
        let mut text = String::new();
        client_out.read_to_string(&mut text).await.unwrap();
        let replies: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let refused = replies.iter().find(|v| v["id"] == 65).unwrap();
        assert_eq!(refused["error"]["message"], "akort bridge is shutting down");
        assert!(replies.iter().all(|v| v["id"] != 66));
    }

    #[tokio::test]
    async fn watched_input_eof_behind_full_buffer_and_blocked_admission_exits_and_sends_delete() {
        watched_backlog_behind_a_blocked_admission_exits_and_sends_delete(
            MAX_MESSAGE_BYTES + INPUT_PIPE_BYTES,
            Duration::from_secs(60),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn exhausted_read_ahead_behind_a_blocked_admission_exits_and_sends_delete() {
        watched_backlog_behind_a_blocked_admission_exits_and_sends_delete(
            INPUT_PIPE_BYTES,
            FAST.drain,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn watched_input_reads_ahead_of_a_stalled_reader_without_a_false_drain() {
        let (mut writer, source) = duplex(1 << 20);
        let (mut input, eof) = watch_input_eof(source, 16, 1 << 20, Duration::from_millis(10));
        let mut eof = pin!(eof);
        let backlog = vec![b'x'; 128 * 1024];
        writer.write_all(&backlog).await.unwrap();
        assert!(
            timeout(Duration::from_millis(200), &mut eof).await.is_err(),
            "a backlog within read-ahead on open input is not a hangup"
        );
        drop(writer);
        assert_eq!(
            timeout(Duration::from_secs(5), &mut eof).await,
            Ok(Shutdown::Drain),
            "EOF behind the backlog drains before the backlog is read"
        );
        let mut delivered = Vec::new();
        input.read_to_end(&mut delivered).await.unwrap();
        assert_eq!(
            delivered, backlog,
            "everything read ahead is still delivered"
        );

        let (mut writer, source) = duplex(1 << 20);
        let (mut input, eof) = watch_input_eof(source, 16, 64, Duration::from_millis(50));
        writer.write_all(&backlog).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), eof).await,
            Ok(Shutdown::Drain),
            "exhausted read-ahead with no progress drains while input stays open"
        );
        let mut delivered = Vec::new();
        input.read_to_end(&mut delivered).await.unwrap();
        assert!(delivered.len() <= 16 + 64 + INPUT_CHUNK_BYTES);
        assert_eq!(delivered, backlog[..delivered.len()]);
        drop(writer);
    }

    #[tokio::test]
    async fn watched_input_reports_drain_on_eof_and_on_read_errors() {
        let (mut writer, source) = duplex(64);
        let (mut input, eof) = watch_input_eof(source, 16, 64, Duration::from_secs(60));
        let mut eof = pin!(eof);
        writer.write_all(b"{\"id\":1}\n").await.unwrap();
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut input, &mut line)
            .await
            .unwrap();
        assert_eq!(line, "{\"id\":1}\n");
        assert!(
            timeout(Duration::from_millis(50), &mut eof).await.is_err(),
            "open input is not a hangup"
        );
        drop(writer);
        assert_eq!(eof.await, Shutdown::Drain);

        struct Broken;
        impl tokio::io::AsyncRead for Broken {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
            }
        }
        let (mut input, eof) = watch_input_eof(Broken, 16, 64, Duration::from_secs(60));
        assert_eq!(eof.await, Shutdown::Drain);
        let mut rest = Vec::new();
        input.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
    }

    #[tokio::test]
    async fn shutdown_signal_while_admission_is_blocked_exits_with_stdin_open() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let mut gateway = serve_parking(listener, hanging_script());
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, _client_out) = duplex(1 << 16);
        for line in hanging_lines() {
            client_in.write_all(line.as_bytes()).await.unwrap();
            client_in.write_all(b"\n").await.unwrap();
        }
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            FAST,
            async move {
                let _ = stopped.await;
                Shutdown::Immediate
            },
        ));
        for _ in 0..65 {
            gateway.arrived.recv().await.unwrap();
        }
        stop.send(()).unwrap();
        timeout(Duration::from_secs(10), bridge)
            .await
            .expect("bridge must exit on shutdown")
            .unwrap()
            .unwrap();
        assert_eq!(gateway.deletes.load(Ordering::SeqCst), 1);
        drop(client_in);
    }

    #[tokio::test]
    async fn idle_sse_streams_do_not_starve_new_calls() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let event = "data: {\"jsonrpc\":\"2.0\",\"method\":\"n\"}\n\n";
        let sse_head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
            event.len()
        );
        serve_parking(
            listener,
            Box::new(move |_, body| {
                if body.windows(3).any(|w| w == b"sse") {
                    Reply::Hold(sse_head.clone().into_bytes())
                } else {
                    Reply::Close(json_reply("", r#"{"jsonrpc":"2.0","id":99,"result":{}}"#))
                }
            }),
        );
        let mut lines: Vec<String> = (1..=60)
            .map(|id| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"sse"}}"#))
            .collect();
        lines.push(r#"{"jsonrpc":"2.0","id":99,"method":"ping"}"#.to_owned());
        let text = run_collect(&sock, lines, FAST).await;
        let replies = output_lines(&text);
        assert!(
            replies
                .iter()
                .any(|l| *l == br#"{"jsonrpc":"2.0","id":99,"result":{}}"#)
        );
        assert_eq!(
            replies
                .iter()
                .filter(|l| l.ends_with(br#""method":"n"}"#))
                .count(),
            60
        );
    }

    fn big_json(pad: usize) -> String {
        format!(
            "{{\"jsonrpc\":\"2.0\",\n\"id\":1,\"result\":{{\"pad\":\"{}\"}}\n}}",
            "y".repeat(pad)
        )
    }

    fn chunked_json_reply(body: &str) -> Vec<u8> {
        let mut out = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for chunk in body.as_bytes().chunks(65536) {
            out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            out.extend_from_slice(chunk);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    }

    async fn run_collect(sock: &TempSock, lines: Vec<String>, limits: Limits) -> Vec<u8> {
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        let writer = async move {
            for line in lines {
                client_in.write_all(line.as_bytes()).await.unwrap();
                client_in.write_all(b"\n").await.unwrap();
            }
        };
        let reader = async move {
            let mut text = Vec::new();
            client_out.read_to_end(&mut text).await.unwrap();
            text
        };
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            limits,
            std::future::pending(),
        );
        let (result, (), text) = tokio::join!(bridge, writer, reader);
        result.unwrap();
        text
    }

    fn output_lines(text: &[u8]) -> Vec<&[u8]> {
        text.split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .collect()
    }

    #[tokio::test]
    async fn responses_beyond_the_buffer_stream_through_with_or_without_a_length() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let body = big_json(3 * 1024 * 1024);
        let (with_length, chunked) = (json_reply("", &body), chunked_json_reply(&body));
        serve_gateway(listener, move |_, request| {
            if request.windows(7).any(|w| w == b"chunked") {
                chunked.clone()
            } else {
                with_length.clone()
            }
        });
        let lines = vec![
            r#"{"jsonrpc":"2.0","id":1,"method":"len"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":1,"method":"chunked"}"#.to_owned(),
        ];
        let limits = Limits {
            drain: Duration::from_secs(60),
            flush: Duration::from_secs(60),
            ..FAST
        };
        let text = run_collect(&sock, lines, limits).await;
        let expected = body.replace('\n', "");
        let replies = output_lines(&text);
        assert_eq!(replies.len(), 2);
        assert!(replies.iter().all(|line| *line == expected.as_bytes()));
    }

    fn one_error_line(text: &[u8], id: u64) {
        let replies = output_lines(text);
        assert_eq!(replies.len(), 1, "{}", String::from_utf8_lossy(text));
        let error: Value = serde_json::from_slice(replies[0]).unwrap();
        assert_eq!(error["id"], id);
        assert_eq!(error["error"]["code"], -32000);
    }

    fn call_line(id: u64) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"m"}}"#)
    }

    fn raw_reply(length: usize, body: &[u8]) -> Vec<u8> {
        let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n").into_bytes();
        reply.extend_from_slice(body);
        reply
    }

    #[tokio::test]
    async fn invalid_or_truncated_large_responses_yield_exactly_one_error_and_no_frame() {
        let pad = "z".repeat(1024 * 1024);
        let truncated = format!(r#"{{"jsonrpc":"2.0","id":7,"result":"{pad}"#);
        let unterminated = format!(r#"{{"jsonrpc":"2.0","id":7,"result":"{pad}"#);
        let trailing = format!(r#"{{"jsonrpc":"2.0","id":7,"result":"{pad}"}}tail"#);
        let array = format!(r#"[{{"id":7,"result":"{pad}"}}]"#);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "closed early",
                raw_reply(truncated.len() + 4096, truncated.as_bytes()),
            ),
            (
                "unterminated",
                raw_reply(unterminated.len(), unterminated.as_bytes()),
            ),
            (
                "trailing garbage",
                raw_reply(trailing.len(), trailing.as_bytes()),
            ),
            ("batch array", raw_reply(array.len(), array.as_bytes())),
        ];
        for (name, reply) in cases {
            let sock = TempSock::new();
            let listener = UnixListener::bind(&sock.0).unwrap();
            serve_gateway(listener, move |_, _| reply.clone());
            let text = run_collect(&sock, vec![call_line(7)], SLOW).await;
            one_error_line(&text, 7);
            let _ = name;
        }
    }

    #[tokio::test]
    async fn without_a_temp_dir_responses_are_capped_at_the_memory_budget() {
        let limits = Limits {
            spill_dirs: Some(&[]),
            ..SLOW
        };
        let fits = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"pad":"{}"}}}}"#,
            "a".repeat(1024 * 1024)
        );
        let over = format!(
            r#"{{"jsonrpc":"2.0","id":2,"result":{{"pad":"{}"}}}}"#,
            "a".repeat(limits.budget_bytes + 1)
        );
        for (id, body, ok) in [(1u64, fits, true), (2, over, false)] {
            let sock = TempSock::new();
            let listener = UnixListener::bind(&sock.0).unwrap();
            let reply = json_reply("", &body);
            serve_gateway(listener, move |_, _| reply.clone());
            let text = run_collect(&sock, vec![call_line(id)], limits).await;
            if ok {
                assert_eq!(output_lines(&text), [body.as_bytes()]);
            } else {
                one_error_line(&text, id);
            }
        }
    }

    #[tokio::test]
    async fn an_unwritable_first_temp_dir_falls_back_to_the_next() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let body = big_json(1024 * 1024);
        let reply = json_reply("", &body);
        serve_gateway(listener, move |_, _| reply.clone());
        let limits = Limits {
            spill_dirs: Some(&["/nonexistent-akb-dir", "/tmp"]),
            ..SLOW
        };
        let text = run_collect(&sock, vec![call_line(1)], limits).await;
        assert_eq!(output_lines(&text), [body.replace('\n', "").as_bytes()]);
    }

    #[tokio::test]
    async fn batch_arrays_are_rejected_before_any_post() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let mut gateway = serve_parking(
            listener,
            Box::new(|_, _| Reply::Close(json_reply("", "{}"))),
        );
        let batch =
            r#"[{"jsonrpc":"2.0","id":1,"method":"m"},{"jsonrpc":"2.0","id":2,"method":"m"}]"#;
        let text = run_collect(&sock, vec![batch.to_owned()], FAST).await;
        let replies = output_lines(&text);
        assert_eq!(replies.len(), 1);
        let error: Value = serde_json::from_slice(replies[0]).unwrap();
        assert_eq!(error["id"], Value::Null);
        assert_eq!(error["error"]["code"], -32600);
        assert_eq!(
            error["error"]["message"],
            "batch requests are not supported"
        );
        assert!(gateway.arrived.try_recv().is_err());
    }

    #[tokio::test]
    async fn oversized_or_malformed_request_ids_are_rejected_without_a_post() {
        let sock = TempSock::new();
        let long = "i".repeat(MAX_ID_BYTES + 1);
        let edge = "j".repeat(MAX_ID_BYTES);
        let lines = vec![
            format!(r#"{{"jsonrpc":"2.0","id":"{long}","method":"m"}}"#),
            r#"{"jsonrpc":"2.0","id":{"nested":[1,2]},"method":"m"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":true,"method":"m"}"#.to_owned(),
            format!(r#"{{"jsonrpc":"2.0","id":"{edge}","method":"m"}}"#),
            r#"{"jsonrpc":"2.0","id":5,"method":"m"}"#.to_owned(),
        ];
        let text = run_collect(&sock, lines, FAST).await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        let rejected = replies
            .iter()
            .filter(|v| v["error"]["message"] == "invalid request id")
            .count();
        assert_eq!(rejected, 3);
        assert!(replies.iter().any(|v| v["id"] == edge));
        assert!(replies.iter().any(|v| v["id"] == 5));
        assert!(replies.iter().all(|v| !v.to_string().contains(&long)));
    }

    fn raw_json_reply(body: &[u8]) -> Vec<u8> {
        let mut reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        reply.extend_from_slice(body);
        reply
    }

    fn method_of(request: &[u8]) -> (String, Value) {
        let value: Value = serde_json::from_slice(request).unwrap();
        (
            value["method"].as_str().unwrap().to_owned(),
            value["id"].clone(),
        )
    }

    #[tokio::test]
    async fn stdout_blocked_on_a_reply_cannot_hold_shutdown_hostage() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let big = "p".repeat(1024 * 1024);
        let mut gateway = serve_parking(
            listener,
            Box::new(move |_, request| {
                let (method, id) = method_of(request);
                if method == "initialize" {
                    return Reply::Close(json_reply(
                        "Mcp-Session-Id: sid-1\r\n",
                        r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
                    ));
                }
                let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"pad":"{big}"}}}}"#);
                Reply::Close(json_reply("", &body))
            }),
        );
        let (mut writer, reader) = tokio::net::unix::pipe::pipe().unwrap();
        let hangup = input_hangup(reader.as_fd().try_clone_to_owned().unwrap());
        let (bridge_out, mut client_out) = duplex(1024);
        let limits = Limits { queue: 1, ..FAST };
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(reader),
            bridge_out,
            limits,
            hangup,
        ));
        for line in [
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"big"}"#,
        ] {
            writer.write_all(line.as_bytes()).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
        }
        for _ in 0..2 {
            gateway.arrived.recv().await.unwrap();
        }
        for _ in 0..200 {
            writer.write_all(b"not json\n").await.unwrap();
        }
        drop(writer);
        let started = std::time::Instant::now();
        timeout(Duration::from_secs(10), bridge)
            .await
            .expect("bridge must exit by its deadlines")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(gateway.deletes.load(Ordering::SeqCst), 1);
        let mut seen = Vec::new();
        client_out.read_to_end(&mut seen).await.unwrap();
        assert!(
            seen.len() <= 1024 + 4096,
            "stdout was never drained: {}",
            seen.len()
        );
    }

    #[tokio::test]
    async fn only_validated_json_rpc_responses_for_the_request_reach_stdout() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let pad = "q".repeat(300 * 1024);
        serve_gateway(listener, move |_, request| {
            let (method, id) = method_of(request);
            let id = id.to_string();
            let wrong = id.parse::<u64>().unwrap() + 1000;
            let body: Vec<u8> = match method.as_str() {
                "ok" => format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#).into_bytes(),
                "bad_utf8_small" => {
                    let mut b = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":""#).into_bytes();
                    b.extend_from_slice(b"\xff\xfe\"}");
                    b
                }
                "bad_utf8_big" => {
                    let mut b =
                        format!(r#"{{"jsonrpc":"2.0","id":{id},"result":"{pad}"#).into_bytes();
                    b.extend_from_slice(b"\xc3\"}");
                    b
                }
                "not_rpc" => br#"{"foo":1}"#.to_vec(),
                "not_rpc_big" => format!(r#"{{"foo":"{pad}"}}"#).into_bytes(),
                "wrong_version" => {
                    format!(r#"{{"jsonrpc":"1.0","id":{id},"result":1}}"#).into_bytes()
                }
                "both" => {
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":1,"error":{{}}}}"#).into_bytes()
                }
                "neither" => format!(r#"{{"jsonrpc":"2.0","id":{id}}}"#).into_bytes(),
                "is_request" => {
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"x","result":1}}"#).into_bytes()
                }
                "wrong_id" => {
                    format!(r#"{{"jsonrpc":"2.0","id":{wrong},"result":1}}"#).into_bytes()
                }
                "wrong_id_big" => {
                    format!(r#"{{"jsonrpc":"2.0","id":{wrong},"result":"{pad}"}}"#).into_bytes()
                }
                "null_id" => br#"{"jsonrpc":"2.0","id":null,"result":1}"#.to_vec(),
                "string_id" => {
                    format!(r#"{{"jsonrpc":"2.0","id":"{id}","result":1}}"#).into_bytes()
                }
                "array_body" => {
                    format!(r#"[{{"jsonrpc":"2.0","id":{id},"result":1}}]"#).into_bytes()
                }
                "dup_key" => {
                    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":1,"result":2}}"#).into_bytes()
                }
                other => panic!("unscripted {other}"),
            };
            raw_json_reply(&body)
        });
        let methods = [
            "ok",
            "bad_utf8_small",
            "bad_utf8_big",
            "not_rpc",
            "not_rpc_big",
            "wrong_version",
            "both",
            "neither",
            "is_request",
            "wrong_id",
            "wrong_id_big",
            "null_id",
            "string_id",
            "array_body",
            "dup_key",
        ];
        let lines: Vec<String> = methods
            .iter()
            .enumerate()
            .map(|(id, m)| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{m}"}}"#))
            .collect();
        let text = run_collect(&sock, lines, SLOW).await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_str(std::str::from_utf8(line).unwrap()).unwrap())
            .collect();
        assert_eq!(replies.len(), methods.len(), "exactly one line per request");
        for (id, method) in methods.iter().enumerate() {
            let mine: Vec<&Value> = replies.iter().filter(|v| v["id"] == id as u64).collect();
            assert_eq!(mine.len(), 1, "{method}");
            if *method == "ok" {
                assert_eq!(mine[0]["result"], json!({}));
            } else {
                assert_eq!(
                    mine[0]["error"]["message"], "akort gateway response rejected",
                    "{method}"
                );
            }
        }
    }

    #[tokio::test]
    async fn staged_responses_tolerate_any_amount_of_whitespace_and_empty_bodies() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        serve_gateway(listener, |_, request| {
            let (method, id) = method_of(request);
            let body = match method.as_str() {
                "spaced" => format!(
                    "{}\n{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n\n",
                    " ".repeat(200 * 1024)
                ),
                "blank_big" => " \n".repeat(200 * 1024),
                "blank_small" => "  \n".to_owned(),
                "note_blank" => " ".repeat(200 * 1024),
                other => panic!("unscripted {other}"),
            };
            raw_json_reply(body.as_bytes())
        });
        let lines = vec![
            r#"{"jsonrpc":"2.0","id":1,"method":"spaced"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":2,"method":"blank_big"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":3,"method":"blank_small"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"note_blank"}"#.to_owned(),
        ];
        let text = run_collect(&sock, lines, SLOW).await;
        let replies = output_lines(&text);
        assert_eq!(replies.len(), 3);
        let parsed: Vec<Value> = replies
            .iter()
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect();
        assert_eq!(
            parsed.iter().find(|v| v["id"] == 1).unwrap()["result"],
            json!({})
        );
        for id in [2, 3] {
            let error = &parsed.iter().find(|v| v["id"] == id).unwrap()["error"];
            assert!(
                error["message"]
                    .as_str()
                    .unwrap()
                    .contains("without a message")
            );
        }
    }

    #[tokio::test]
    async fn chunked_responses_without_a_temp_dir_stay_within_the_memory_budget() {
        let limits = Limits {
            spill_dirs: Some(&[]),
            ..SLOW
        };
        for (id, pad, ok) in [
            (1u64, 1024 * 1024, true),
            (2, limits.budget_bytes + 1, false),
        ] {
            let sock = TempSock::new();
            let listener = UnixListener::bind(&sock.0).unwrap();
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"pad":"{}"}}}}"#,
                "c".repeat(pad)
            );
            let reply = chunked_json_reply(&body);
            serve_gateway(listener, move |_, _| reply.clone());
            let text = run_collect(&sock, vec![call_line(id)], limits).await;
            if ok {
                assert_eq!(output_lines(&text), [body.as_bytes()]);
            } else {
                one_error_line(&text, id);
            }
        }
    }

    #[test]
    fn utf8_check_handles_sequences_split_across_chunks() {
        let text = "a\u{e9}\u{20ac}\u{1f600}z".as_bytes();
        for cut in 0..=text.len() {
            let mut check = Utf8Check::default();
            assert!(check.push(&text[..cut]) && check.push(&text[cut..]) && check.finish());
        }
        let mut truncated = Utf8Check::default();
        assert!(truncated.push(&text[..4]) && !truncated.finish());
        let mut bad = Utf8Check::default();
        assert!(!bad.push(b"ok\xff"));
        let mut overlong = Utf8Check::default();
        assert!(overlong.push(b"\xe2\x82") && !overlong.push(b"A"));
    }

    fn assert_valid_response(value: &Value, id: u64) {
        let object = value.as_object().expect("a JSON object");
        assert_eq!(object.get("jsonrpc"), Some(&json!("2.0")), "{value}");
        assert_eq!(object.get("id"), Some(&json!(id)), "{value}");
        let result = object.contains_key("result");
        let error = object.contains_key("error");
        assert!(result != error, "exactly one of result/error: {value}");
        if error {
            let error = object["error"].as_object().expect("error object");
            assert!(error.get("code").is_some_and(Value::is_i64), "{value}");
            assert!(
                error.get("message").is_some_and(Value::is_string),
                "{value}"
            );
        }
    }

    #[tokio::test]
    async fn malformed_response_shapes_are_each_rejected_as_exactly_one_valid_error_line() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let ok = r#""jsonrpc":"2.0","id":{id}"#;
        let rejected: Vec<String> = [
            format!("{{{ok},\"error\":null{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"a\":\"\\ud800\"}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"\\ud800\":1}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"a\":\"\\udc00\"}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"a\":\"\\ud800\\u0041\"}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"a\":\"x\\ud800\"}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"a\":\"\\ud800\\ud800\"}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"extra\":[{{\"deep\":\"\\udfff\"}}]}}{{pad}}}}"),
            format!(
                "{{{ok},\"error\":{{\"code\":1,\"message\":\"m\",\"data\":\"\\ud800\"}}{{pad}}}}"
            ),
            format!("{{{ok},\"error\":{{\"code\":1,\"message\":\"\\udc00\"}}{{pad}}}}"),
            format!("{{{ok},\"result\":null{{pad}}}}"),
            format!("{{{ok},\"result\":1{{pad}}}}"),
            format!("{{{ok},\"result\":\"text\"{{pad}}}}"),
            format!("{{{ok},\"result\":[1]{{pad}}}}"),
            format!("{{{ok},\"result\":true{{pad}}}}"),
            format!("{{{ok},\"result\":{{}},\"params\":{{}}{{pad}}}}"),
            format!("{{{ok},\"error\":\"boom\"{{pad}}}}"),
            format!("{{{ok},\"error\":[1,2]{{pad}}}}"),
            format!("{{{ok},\"error\":[1,\"message\"]{{pad}}}}"),
            format!("{{{ok},\"error\":{{\"code\":1,\"message\":\"m\"}},\"method\":\"x\"{{pad}}}}"),
            format!("{{{ok},\"method\":\"x\",\"result\":{{}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{}},\"result\":2{{pad}}}}"),
            format!("{{{ok},\"error\":{{\"code\":1,\"code\":2,\"message\":\"m\"}}{{pad}}}}"),
            format!("{{{ok},\"error\":{{\"message\":\"m\"}}{{pad}}}}"),
            format!("{{{ok},\"error\":{{\"code\":1.5,\"message\":\"m\"}}{{pad}}}}"),
            format!("{{{ok},\"error\":{{\"code\":\"1\",\"message\":\"m\"}}{{pad}}}}"),
            format!("{{{ok},\"error\":{{\"code\":1}}{{pad}}}}"),
            format!("{{{ok},\"error\":{{\"code\":1,\"message\":5}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{}},\"error\":{{\"code\":1,\"message\":\"m\"}}{{pad}}}}"),
            format!("{{{ok}{{pad}}}}"),
            "{\"jsonrpc\":\"1.0\",\"id\":{id},\"result\":{}{pad}}".to_owned(),
            "{\"jsonrpc\":2,\"id\":{id},\"result\":{}{pad}}".to_owned(),
            "{\"id\":{id},\"result\":{}{pad}}".to_owned(),
            "{\"jsonrpc\":\"2.0\",\"id\":9999,\"result\":{}{pad}}".to_owned(),
            "{\"jsonrpc\":\"2.0\",\"id\":null,\"result\":{}{pad}}".to_owned(),
            "{\"jsonrpc\":\"2.0\",\"result\":{}{pad}}".to_owned(),
            format!("{{{ok},\"result\":{{}},\"method\":\"m\"{{pad}}}}"),
            format!("\u{c}{{{ok},\"result\":{{}}{{pad}}}}"),
            format!("\u{b}{{{ok},\"result\":{{}}{{pad}}}}"),
            format!("\u{a0}{{{ok},\"result\":{{}}{{pad}}}}"),
            format!("\u{feff}{{{ok},\"result\":{{}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{}}{{pad}}}}x"),
            format!("{{{ok},\"result\":{{}}{{pad}}}}\u{c}"),
            format!("{{{ok},\"result\":{{}}{{pad}}}}{{}}"),
            format!("[{{{ok},\"result\":{{}}{{pad}}}}]"),
        ]
        .into();
        let accepted: Vec<String> = [
            format!("{{{ok},\"error\":{{\"code\":-32000,\"message\":\"m\",\"data\":[1]}}{{pad}}}}"),
            format!(" \t\r\n{{{ok},\"result\":{{}}{{pad}}}}\r\n\t "),
            format!("{{{ok},\"result\":{{\"a\":\"\\\\ud800\",\"b\":\"\\ud83d\\ude00\"}}{{pad}}}}"),
            format!("{{{ok},\"result\":{{\"a\":[1,{{\"b\":null}}],\"emoji\":\"\\ud83d\\ude00\"}}{{pad}}}}"),
        ]
        .into();
        let all: Vec<(String, bool)> = rejected
            .iter()
            .map(|t| (t.clone(), false))
            .chain(accepted.iter().map(|t| (t.clone(), true)))
            .collect();
        let pad = format!(r#","pad":"{}""#, "q".repeat(300 * 1024));
        let table = all.clone();
        serve_gateway(listener, move |_, request| {
            let (method, id) = method_of(request);
            let (index, big) = method
                .strip_prefix("case")
                .map(|rest| match rest.strip_suffix('b') {
                    Some(n) => (n.parse::<usize>().unwrap(), true),
                    None => (rest.parse::<usize>().unwrap(), false),
                })
                .unwrap();
            let body = table[index]
                .0
                .replace("{id}", &id.to_string())
                .replace("{pad}", if big { &pad } else { "" });
            raw_json_reply(body.as_bytes())
        });
        let mut lines = Vec::new();
        let mut expect = Vec::new();
        for (index, (_, valid)) in all.iter().enumerate() {
            for big in [false, true] {
                let id = lines.len() as u64;
                let suffix = if big { "b" } else { "" };
                lines.push(format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"method":"case{index}{suffix}"}}"#
                ));
                expect.push((id, *valid));
            }
        }
        let text = run_collect(&sock, lines, SLOW).await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), expect.len(), "exactly one line per request");
        for (id, valid) in expect {
            let mine: Vec<&Value> = replies.iter().filter(|v| v["id"] == id).collect();
            assert_eq!(mine.len(), 1, "id {id}");
            assert_valid_response(mine[0], id);
            if valid {
                assert!(mine[0]["error"]["message"] != "akort gateway response rejected");
            } else {
                assert_eq!(
                    mine[0]["error"]["message"], "akort gateway response rejected",
                    "id {id}"
                );
            }
        }
    }

    fn reply_with(status: &str, content_type: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn case_of(request: &[u8]) -> (usize, u64) {
        let (method, id) = method_of(request);
        let index = method.strip_prefix("case").unwrap().parse().unwrap();
        (index, id.as_u64().unwrap())
    }

    fn case_lines(count: usize) -> Vec<String> {
        (0..count)
            .map(|id| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"case{id}"}}"#))
            .collect()
    }

    fn lines_for(replies: &[Value], id: u64) -> Vec<&Value> {
        replies.iter().filter(|v| v["id"] == id).collect()
    }

    #[tokio::test]
    async fn http_error_envelopes_go_through_the_same_validator() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let good = r#","error":{"code":-32001,"message":"nope"}"#;
        let cases: Vec<(String, bool)> = vec![
            (format!(r#"{{"jsonrpc":"2.0","id":null{good}}}"#), true),
            (
                format!(r#"{{"jsonrpc":"2.0","id":null{good},"method":"x"}}"#),
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"error":[1,"message"]}"#.to_owned(),
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"error":null}"#.to_owned(),
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"error":"boom"}"#.to_owned(),
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"error":{"message":"m"}}"#.to_owned(),
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"result":1}"#.to_owned(),
                false,
            ),
            (
                format!(r#"{{"jsonrpc":"2.0","id":null,"result":1{good}}}"#),
                false,
            ),
            (format!(r#"{{"jsonrpc":"1.0","id":null{good}}}"#), false),
            (format!(r#"[{{"jsonrpc":"2.0","id":null{good}}}]"#), false),
            (
                format!("\u{c}{{\"jsonrpc\":\"2.0\",\"id\":null{good}}}"),
                false,
            ),
            ("oops".to_owned(), false),
        ];
        let table = cases.clone();
        serve_gateway(listener, move |_, request| {
            let (index, _) = case_of(request);
            reply_with(
                "500 Internal Server Error",
                "application/json",
                &table[index].0,
            )
        });
        let text = run_collect(&sock, case_lines(cases.len()), SLOW).await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), cases.len(), "exactly one line per request");
        for (id, (_, forwarded)) in cases.iter().enumerate() {
            let id = id as u64;
            let mine = lines_for(&replies, id);
            assert_eq!(mine.len(), 1, "id {id}");
            assert_valid_response(mine[0], id);
            let message = if *forwarded {
                "nope"
            } else {
                "gateway returned HTTP 500"
            };
            assert_eq!(mine[0]["error"]["message"], message, "id {id}");
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Want {
        Reply,
        Rejected,
    }

    #[tokio::test]
    async fn sse_replies_go_through_the_same_validator() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let prime = "id: 0\ndata:\n\n";
        let note = "data: {\"jsonrpc\":\"2.0\",\"method\":\"n\"}\n\n";
        let reply = "data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{}}\n\n";
        let cases: Vec<(String, Want, bool)> = vec![
            (reply.to_owned(), Want::Reply, false),
            (format!("{prime}{note}{reply}"), Want::Reply, false),
            (format!("{prime}{reply}{prime}"), Want::Reply, false),
            ("data:\n\n".to_owned() + reply, Want::Reply, false),
            (format!("{reply}{reply}"), Want::Reply, false),
            (format!("{reply}data: not json\n\n"), Want::Reply, false),
            (reply.to_owned(), Want::Reply, true),
            (format!("{prime}{reply}data: {{\"jsonrpc\""), Want::Reply, true),
            (format!("{note}{reply}{note}"), Want::Reply, true),
            ("data: {\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":[1,2]}\n\n".to_owned() + reply, Want::Reply, false),
            ("data: {\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":{\"a\":1}}\n\n".to_owned() + reply, Want::Reply, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":\"s1\",\"method\":\"ping\"}\n\n".to_owned() + reply, Want::Reply, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":9999,\"result\":{}}\n\n".to_owned(), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":[1,\"message\"]}\n\n".to_owned(), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"x\",\"error\":{\"code\":1,\"message\":\"m\"}}\n\n".to_owned(), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"x\",\"result\":{}}\n\n".to_owned(), Want::Rejected, false),
            (note.to_owned(), Want::Rejected, false),
            (prime.to_owned(), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{}}\n".to_owned(), Want::Rejected, false),
            (format!("data: not json\n\n{reply}"), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"1.0\",\"id\":{id},\"result\":{}}\n\n".to_owned(), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{},\"result\":{}}\n\n".to_owned(), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":1}\n\n".to_owned(), Want::Rejected, false),
            ("data: {\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":null}\n\n".to_owned(), Want::Rejected, false),
            (format!("data: {{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"n\"}}\n\n{reply}"), Want::Rejected, false),
            (format!("data: {{\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":1}}\n\n{reply}"), Want::Rejected, false),
            (format!("data: {{\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":\"s\"}}\n\n{reply}"), Want::Rejected, false),
            (format!("data: {{\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":{{\"a\":\"\\ud800\"}}}}\n\n{reply}"), Want::Rejected, false),
            (note.to_owned(), Want::Rejected, true),
            (format!("{prime}{note}"), Want::Rejected, true),
        ];
        let table = cases.clone();
        serve_gateway(listener, move |_, request| {
            let (index, id) = case_of(request);
            let (stream, _, truncated) = &table[index];
            let stream = stream.replace("{id}", &id.to_string());
            let length = if *truncated {
                format!("Content-Length: {}\r\n", stream.len() + 4096)
            } else {
                String::new()
            };
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{length}\r\n{stream}")
                .into_bytes()
        });
        let text = run_collect(&sock, case_lines(cases.len()), SLOW).await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        for (id, (_, want, truncated)) in cases.iter().enumerate() {
            let id = id as u64;
            let mine = lines_for(&replies, id);
            assert_eq!(mine.len(), 1, "id {id}");
            assert_valid_response(mine[0], id);
            let message = &mine[0]["error"]["message"];
            match (want, truncated) {
                (Want::Reply, _) => assert_eq!(mine[0]["result"], json!({}), "id {id}"),
                (Want::Rejected, false) => {
                    assert_eq!(message, "akort gateway response rejected", "id {id}")
                }
                (Want::Rejected, true) => {
                    assert!(
                        message.as_str().unwrap().starts_with("akort gateway"),
                        "id {id}"
                    )
                }
            }
        }
    }

    #[tokio::test]
    async fn non_2xx_statuses_never_forward_a_success() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let statuses = [
            "100 Continue",
            "301 Moved Permanently",
            "404 Not Found",
            "500 Internal Server Error",
        ];
        let reply = "{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{}}";
        serve_gateway(listener, move |_, request| {
            let (index, id) = case_of(request);
            let status = statuses[index / 2];
            let body = reply.replace("{id}", &id.to_string());
            if index % 2 == 0 {
                reply_with(status, "application/json", &body)
            } else {
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\n\r\ndata: {body}\n\n"
                )
                .into_bytes()
            }
        });
        let text = run_collect(&sock, case_lines(statuses.len() * 2), SLOW).await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), statuses.len() * 2);
        for id in 0..statuses.len() as u64 * 2 {
            let mine = lines_for(&replies, id);
            assert_eq!(mine.len(), 1, "id {id}");
            assert_valid_response(mine[0], id);
            assert!(mine[0].get("result").is_none(), "id {id}: {}", mine[0]);
            let code = &statuses[id as usize / 2][..3];
            assert_eq!(
                mine[0]["error"]["message"],
                format!("gateway returned HTTP {code}")
            );
        }
    }

    #[tokio::test]
    async fn request_ids_round_trip_as_exact_json_text() {
        let cases: [(&str, &str, bool); 14] = [
            (
                "123456789012345678901234567890",
                "123456789012345678901234567890",
                true,
            ),
            (
                "123456789012345678901234567890",
                "123456789012345678901234567891",
                false,
            ),
            ("18446744073709551616", "18446744073709551616", true),
            ("18446744073709551616", "18446744073709551617", false),
            ("-9223372036854775809", "-9223372036854775809", true),
            ("1", "1.0", false),
            ("1.0", "1", false),
            ("1.0", "1.0", true),
            ("1e2", "100", false),
            ("1e2", "1e2", true),
            (r#""ab""#, r#""ab""#, true),
            (r#""a\u0062""#, r#""ab""#, true),
            (r#""ab""#, "7", false),
            ("7", r#""7""#, false),
        ];
        for (request_id, response_id, accepted) in cases {
            let sock = TempSock::new();
            let listener = UnixListener::bind(&sock.0).unwrap();
            let reply = json_reply(
                "",
                &format!(r#"{{"jsonrpc":"2.0","id":{response_id},"result":{{}}}}"#),
            );
            serve_gateway(listener, move |_, _| reply.clone());
            let line = format!(r#"{{"jsonrpc":"2.0","id":{request_id},"method":"m"}}"#);
            let text = run_collect(&sock, vec![line], FAST).await;
            let lines = output_lines(&text);
            assert_eq!(lines.len(), 1, "{request_id} vs {response_id}");
            let out = std::str::from_utf8(lines[0]).unwrap();
            serde_json::from_str::<Value>(out).unwrap();
            if accepted {
                assert!(out.contains(&format!(r#""id":{response_id},"#)), "{out}");
                assert!(out.contains(r#""result":{}"#), "{out}");
            } else {
                let canonical = RequestId::from_raw(request_id).unwrap().unwrap();
                assert!(
                    out.contains(&format!(r#""id":{},"#, canonical.json())),
                    "{out}"
                );
                assert!(out.contains("akort gateway response rejected"), "{out}");
            }
        }
    }

    #[test]
    fn locally_built_errors_are_valid_responses_for_any_id_and_message() {
        let ids = [
            "null",
            "0",
            "-7",
            "123456789012345678901234567890",
            "1.5e3",
            r#""plain""#,
            "\"quote \\\" slash \\\\ nl \\n \u{2028} \u{1f600}\"",
        ];
        let messages = [
            "x",
            "",
            "quote \" slash \\ nl \n tab \t",
            "emoji \u{1f600} sep \u{2028}",
        ];
        for id in ids {
            let canonical = RequestId::from_raw(id).unwrap();
            let id_json = canonical.as_ref().map_or("null", RequestId::json);
            for message in messages {
                let bytes = error_json(id_json, -32000, message).expect("a valid error");
                let value: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(value["error"]["message"], message);
                assert!(!bytes.contains(&b'\n'));
            }
        }
        assert!(RequestId::from_raw("{}").is_err());
        assert!(RequestId::from_raw("true").is_err());
        assert!(RequestId::from_raw("[1]").is_err());
        assert!(RequestId::from_raw(r#""\ud800""#).is_err());
    }

    #[test]
    fn text_check_rejects_lone_surrogates_across_any_chunking() {
        let ok = br#"{"a":"\ud83d\ude00","b":"\\ud800","c":"x"}"#;
        let bad: [&[u8]; 6] = [
            br#"{"a":"\ud800"}"#,
            br#"{"a":"\udc00"}"#,
            br#"{"a":"\ud800\u0041"}"#,
            br#"{"a":"\ud800x"}"#,
            br#"{"\ud800":1}"#,
            br#"{"a":["\udfff"]}"#,
        ];
        for cut in 0..=ok.len() {
            let mut check = TextCheck::default();
            assert!(check.push(&ok[..cut]) && check.push(&ok[cut..]) && check.finish());
        }
        for text in bad {
            for cut in 0..=text.len() {
                let mut check = TextCheck::default();
                assert!(!(check.push(&text[..cut]) && check.push(&text[cut..]) && check.finish()));
            }
        }
    }

    struct Tally<R> {
        inner: R,
        read: usize,
    }

    impl<R: io::Read> io::Read for Tally<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buf)?;
            self.read += read;
            Ok(read)
        }
    }

    #[test]
    fn oversized_response_ids_are_abandoned_after_a_few_hundred_bytes() {
        const HUGE: u64 = 32 * 1024 * 1024;
        let expected = RequestId::from_raw("7").unwrap();
        let heads: [(&str, &[u8]); 6] = [
            ("string", br#"{"jsonrpc":"2.0","id":""#),
            ("object", br#"{"jsonrpc":"2.0","id":{"k":""#),
            ("array", br#"{"jsonrpc":"2.0","id":[""#),
            ("number", br#"{"jsonrpc":"2.0","id":"#),
            ("padded", br#"{"jsonrpc":"2.0","id":                 "#),
            ("escaped", br#"{"jsonrpc":"2.0","id":"a"#),
        ];
        for (name, head) in heads {
            let fill = match name {
                "number" => b'1',
                "padded" => b' ',
                "escaped" => b'a',
                _ => b'a',
            };
            let source = io::Read::chain(head, io::Read::take(io::repeat(fill), HUGE));
            let mut tally = Tally {
                inner: source,
                read: 0,
            };
            let outcome = validate_response(
                Input::Reader(&mut tally),
                Expect::Response(expected.as_ref()),
            );
            assert!(outcome.is_err(), "{name}");
            assert!(tally.read < 2048, "{name}: read {} bytes", tally.read);
        }
    }

    #[tokio::test]
    async fn sixteen_mib_ids_are_each_rejected_as_exactly_one_error() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let huge = 16 * 1024 * 1024;
        serve_gateway(listener, move |_, request| {
            let (method, _) = method_of(request);
            let id = match method.as_str() {
                "object" => format!(r#"{{"k":"{}"}}"#, "y".repeat(huge)),
                "string" => format!(r#""{}""#, "y".repeat(huge)),
                "number" => "7".repeat(huge),
                other => panic!("unscripted {other}"),
            };
            let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#);
            raw_json_reply(body.as_bytes())
        });
        let lines = ["object", "string", "number"]
            .iter()
            .enumerate()
            .map(|(id, m)| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{m}"}}"#))
            .collect();
        let text = run_collect(&sock, lines, SLOW).await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 3);
        for id in 0..3 {
            let mine = lines_for(&replies, id);
            assert_eq!(mine.len(), 1, "id {id}");
            assert_valid_response(mine[0], id);
            assert_eq!(
                mine[0]["error"]["message"],
                "akort gateway response rejected"
            );
        }
    }

    #[tokio::test]
    async fn oversized_request_ids_are_rejected_before_any_post() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let mut gateway = serve_parking(
            listener,
            Box::new(|_, _| Reply::Close(json_reply("", "{}"))),
        );
        let mib = 1024 * 1024;
        let lines = vec![
            format!(
                r#"{{"jsonrpc":"2.0","id":{{"k":"{}"}},"method":"m"}}"#,
                "o".repeat(mib)
            ),
            format!(
                r#"{{"jsonrpc":"2.0","id":"{}","method":"m"}}"#,
                "s".repeat(mib)
            ),
            format!(
                r#"{{"jsonrpc":"2.0","id":{},"method":"m"}}"#,
                "9".repeat(mib)
            ),
            format!(
                r#"{{"jsonrpc":"2.0","id":[{}],"method":"m"}}"#,
                "1,".repeat(mib / 2) + "1"
            ),
        ];
        let text = run_collect(&sock, lines, SLOW).await;
        let replies = output_lines(&text);
        assert_eq!(replies.len(), 4);
        for reply in replies {
            let error: Value = serde_json::from_slice(reply).unwrap();
            assert_eq!(error["id"], Value::Null);
            assert_eq!(error["error"]["message"], "invalid request id");
        }
        assert!(gateway.arrived.try_recv().is_err());
    }

    fn escaped(text: &str) -> String {
        text.chars()
            .map(|c| format!("\\u{:04x}", c as u32))
            .collect()
    }

    #[tokio::test]
    async fn ids_within_the_decoded_limit_match_literal_or_escaped_on_both_sides() {
        let decoded = "\u{e9}".repeat(90);
        let forms = [
            ("literal", format!("\"{decoded}\"")),
            ("escaped", format!("\"{}\"", escaped(&decoded))),
        ];
        for (request_form, request_id) in &forms {
            for (reply_form, reply_id) in &forms {
                let sock = TempSock::new();
                let listener = UnixListener::bind(&sock.0).unwrap();
                let body = format!(r#"{{"jsonrpc":"2.0","id":{reply_id},"result":{{}}}}"#);
                let reply = json_reply("", &body);
                serve_gateway(listener, move |_, _| reply.clone());
                let line = format!(r#"{{"jsonrpc":"2.0","id":{request_id},"method":"m"}}"#);
                let text = run_collect(&sock, vec![line], FAST).await;
                let lines = output_lines(&text);
                let case = format!("request {request_form}, reply {reply_form}");
                assert_eq!(lines.len(), 1, "{case}");
                let value: Value = serde_json::from_slice(lines[0]).unwrap();
                assert_eq!(value["id"], decoded.as_str(), "{case}");
                assert_eq!(value["result"], json!({}), "{case}");
            }
        }
    }

    #[tokio::test]
    async fn ids_beyond_the_decoded_limit_are_rejected_literal_or_escaped() {
        let over = format!("{}a", "\u{e9}".repeat(128));
        assert_eq!(over.len(), MAX_ID_BYTES + 1);
        let forms = [format!("\"{over}\""), format!("\"{}\"", escaped(&over))];
        for id in &forms {
            let sock = TempSock::new();
            let listener = UnixListener::bind(&sock.0).unwrap();
            let mut gateway = serve_parking(
                listener,
                Box::new(|_, _| Reply::Close(json_reply("", "{}"))),
            );
            let line = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"m"}}"#);
            let text = run_collect(&sock, vec![line], FAST).await;
            let lines = output_lines(&text);
            assert_eq!(lines.len(), 1);
            let error: Value = serde_json::from_slice(lines[0]).unwrap();
            assert_eq!(error["id"], Value::Null);
            assert_eq!(error["error"]["message"], "invalid request id");
            assert!(gateway.arrived.try_recv().is_err());

            let sock = TempSock::new();
            let listener = UnixListener::bind(&sock.0).unwrap();
            let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#);
            let reply = json_reply("", &body);
            serve_gateway(listener, move |_, _| reply.clone());
            let text = run_collect(&sock, vec![call_line(7)], FAST).await;
            one_error_line(&text, 7);
        }
    }

    async fn wait_until_available(budget: &Budget, want: usize) {
        timeout(Duration::from_secs(10), async {
            while budget.available() != want {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("budget stuck at {} (wanted {want})", budget.available()));
    }

    async fn collect_lines(mut out: tokio::io::DuplexStream) -> Vec<Value> {
        let mut text = Vec::new();
        out.read_to_end(&mut text).await.unwrap();
        output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn spilled_replies_paused_mid_delivery_hold_one_read_buffer_permit_each() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let gate = Arc::new(Semaphore::new(0));
        let release = gate.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let gate = gate.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let head =
                        String::from_utf8(http::read_head(&mut stream).await.unwrap()).unwrap();
                    let mut request = vec![0; read_head_and_body_len(&head)];
                    stream.read_exact(&mut request).await.unwrap();
                    let (_, id) = method_of(&request);
                    let pad = "r".repeat(512 * 1024 - 64);
                    let body =
                        format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"pad":"{pad}"}}}}"#);
                    let reply = raw_json_reply(body.as_bytes());
                    let (first, rest) = reply.split_at(128 * 1024);
                    stream.write_all(first).await.unwrap();
                    let _paused = gate.acquire().await.unwrap();
                    stream.write_all(rest).await.unwrap();
                    stream.shutdown().await.unwrap();
                });
            }
        });
        let budget = Arc::new(Budget::new(4 * SMALL_RESPONSE_BYTES));
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, client_out) = duplex(1 << 16);
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(serve_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            SLOW,
            std::future::pending(),
            budget.clone(),
        ));
        let collector = tokio::spawn(collect_lines(client_out));
        for id in 0..20 {
            client_in.write_all(call_line(id).as_bytes()).await.unwrap();
            client_in.write_all(b"\n").await.unwrap();
        }
        wait_until_available(&budget, 0).await;
        release.add_permits(20);
        drop(client_in);
        timeout(Duration::from_secs(30), bridge)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let replies = collector.await.unwrap();
        assert_eq!(replies.len(), 20);
        for id in 0..20 {
            let mine = replies.iter().find(|v| v["id"] == id).unwrap();
            assert_valid_response(mine, id);
        }
        assert_eq!(budget.available(), 4 * SMALL_RESPONSE_BYTES);
    }

    #[tokio::test]
    async fn queued_in_memory_replies_keep_their_permits_until_the_writer_has_written_them() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let wrapper = r#"{"jsonrpc":"2.0","id":0,"result":{"pad":""}}"#.len();
        let pad = "m".repeat(200 * 1024 - wrapper);
        serve_gateway(listener, move |_, request| {
            let (_, id) = method_of(request);
            json_reply(
                "",
                &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"pad":"{pad}"}}}}"#),
            )
        });
        let total = 1 << 20;
        let budget = Arc::new(Budget::new(total));
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, client_out) = duplex(1024);
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(serve_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            SLOW,
            std::future::pending(),
            budget.clone(),
        ));
        for id in 0..4 {
            client_in.write_all(call_line(id).as_bytes()).await.unwrap();
            client_in.write_all(b"\n").await.unwrap();
        }
        let reply_bytes = 200 * 1024;
        wait_until_available(&budget, total - 4 * reply_bytes).await;
        let collector = tokio::spawn(collect_lines(client_out));
        drop(client_in);
        timeout(Duration::from_secs(30), bridge)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(collector.await.unwrap().len(), 4);
        assert_eq!(budget.available(), total);
    }

    async fn spawn_egress_with_reconnect(
        sock: &Path,
        reconnect: Duration,
    ) -> (SocketAddr, tokio::task::JoinHandle<io::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sock: Arc<Path> = sock.into();
        (addr, tokio::spawn(serve_egress(listener, sock, reconnect)))
    }

    async fn spawn_egress(sock: &Path) -> (SocketAddr, tokio::task::JoinHandle<io::Result<()>>) {
        spawn_egress_with_reconnect(sock, Duration::ZERO).await
    }

    async fn read_status_head(stream: &mut BufReader<TcpStream>) -> String {
        String::from_utf8(http::read_head(stream).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn egress_tunnels_connect_with_a_canonical_upstream_request() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let record = heads.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let head = http::read_head(&mut stream).await.unwrap();
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(head).unwrap());
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                let mut early = [0u8; 4];
                stream.read_exact(&mut early).await.unwrap();
                stream.write_all(&early).await.unwrap();
                stream.write_all(b"-pong").await.unwrap();
            }
        });
        let (addr, server) = spawn_egress(&sock.0).await;
        let mut client = BufReader::new(TcpStream::connect(addr).await.unwrap());
        client
            .write_all(
                b"CONNECT 93.184.216.34:443 HTTP/1.1\r\nHost: 93.184.216.34:443\r\nProxy-Authorization: Basic c2VjcmV0\r\nX-Evil: 1\r\n\r\nping",
            )
            .await
            .unwrap();
        let head = read_status_head(&mut client).await;
        assert!(head.starts_with("HTTP/1.1 200 Connection Established\r\n"));
        let mut echoed = [0u8; 9];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping-pong");
        assert_eq!(
            heads.lock().unwrap().as_slice(),
            ["CONNECT 93.184.216.34:443 HTTP/1.1\r\nHost: 93.184.216.34:443\r\n\r\n"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn egress_refuses_everything_but_connect_without_touching_the_socket() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        let (addr, server) = spawn_egress(&sock.0).await;
        for (request, status) in [
            ("GET http://127.0.0.1:9/ HTTP/1.1\r\nHost: x\r\n\r\n", "405"),
            ("GET / HTTP/1.1\r\n\r\n", "405"),
            ("CONNECT 127.0.0.1 HTTP/1.1\r\n\r\n", "400"),
            ("CONNECT 127.0.0.1:80/x HTTP/1.1\r\n\r\n", "400"),
            ("CONNECT a@b:80 HTTP/1.1\r\n\r\n", "400"),
        ] {
            let mut client = BufReader::new(TcpStream::connect(addr).await.unwrap());
            client.write_all(request.as_bytes()).await.unwrap();
            let head = read_status_head(&mut client).await;
            assert!(
                head.starts_with(&format!("HTTP/1.1 {status} ")),
                "{request:?}: {head}"
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn egress_relays_daemon_denial_and_unreachable_socket() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let _ = http::read_head(&mut stream).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 6\r\n\r\ndenied")
                    .await;
            }
        });
        let (addr, server) = spawn_egress(&sock.0).await;
        let mut client = BufReader::new(TcpStream::connect(addr).await.unwrap());
        client
            .write_all(b"CONNECT 127.0.0.1:22 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        assert!(
            read_status_head(&mut client)
                .await
                .starts_with("HTTP/1.1 403 ")
        );
        server.abort();

        let missing = TempSock::new();
        let (addr, server) = spawn_egress(&missing.0).await;
        let mut client = BufReader::new(TcpStream::connect(addr).await.unwrap());
        client
            .write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        assert!(
            read_status_head(&mut client)
                .await
                .starts_with("HTTP/1.1 502 ")
        );
        server.abort();
    }

    #[test]
    fn ready_byte_is_written_to_the_given_fd_path() {
        let (mut r, w) = std::io::pipe().unwrap();
        signal_ready_at(&ready_fd_path(w.as_raw_fd() as u32)).unwrap();
        drop(w);
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut r, &mut buf).unwrap();
        assert_eq!(buf, b"R");
        assert!(signal_ready_at(&ready_fd_path(9999)).is_err());
        let own = ready_fd_path(2);
        assert!(
            own.exists(),
            "{} names this process's stderr",
            own.display()
        );
    }

    #[tokio::test]
    async fn post_waits_out_a_restarting_gateway() {
        let sock = TempSock::new();
        let path = sock.0.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let listener = UnixListener::bind(&path).unwrap();
            serve_gateway(listener, |_, body| {
                let req: Value = serde_json::from_slice(body).unwrap();
                json_reply(
                    "",
                    &format!(
                        r#"{{"jsonrpc":"2.0","id":{},"result":{{"ok":true}}}}"#,
                        req["id"]
                    ),
                )
            });
        });
        let limits = Limits {
            reconnect: Duration::from_secs(5),
            ..SLOW
        };
        let text = run_collect(
            &sock,
            vec![r#"{"jsonrpc":"2.0","id":11,"method":"tools/list"}"#.to_owned()],
            limits,
        )
        .await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], 11);
        assert_eq!(replies[0]["result"]["ok"], true);
    }

    #[tokio::test]
    async fn unknown_session_404_reinitializes_once_and_retries() {
        use std::sync::atomic::AtomicBool;
        use tokio::io::AsyncBufReadExt;

        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let restarted = Arc::new(AtomicBool::new(false));
        let init_count = Arc::new(AtomicUsize::new(0));
        let initialized_count = Arc::new(AtomicUsize::new(0));
        let stale_404s = Arc::new(AtomicUsize::new(0));
        let two_404s_barrier = Arc::new(tokio::sync::Barrier::new(2));

        let restarted_srv = restarted.clone();
        let init_srv = init_count.clone();
        let initialized_srv = initialized_count.clone();
        let stale_srv = stale_404s.clone();
        let barrier_srv = two_404s_barrier.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let restarted = restarted_srv.clone();
                let init_count = init_srv.clone();
                let initialized_count = initialized_srv.clone();
                let stale_404s = stale_srv.clone();
                let barrier = barrier_srv.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let Ok(head) = http::read_head(&mut stream).await else {
                        return;
                    };
                    let head = String::from_utf8(head).unwrap();
                    if head.starts_with("DELETE ") {
                        let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
                        return;
                    }
                    let mut body = vec![0; read_head_and_body_len(&head)];
                    stream.read_exact(&mut body).await.unwrap();
                    let req: Value = serde_json::from_slice(&body).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let sid = head
                        .lines()
                        .find_map(|line| line.strip_prefix("Mcp-Session-Id: "));
                    let reply = match method {
                        "initialize" => {
                            let n = init_count.fetch_add(1, Ordering::SeqCst) + 1;
                            let new_sid = format!("sid-{n}");
                            json_reply(
                                &format!("Mcp-Session-Id: {new_sid}\r\n"),
                                &format!(
                                    r#"{{"jsonrpc":"2.0","id":{},"result":{{"session":"{new_sid}"}}}}"#,
                                    req["id"]
                                ),
                            )
                        }
                        "notifications/initialized" => {
                            initialized_count.fetch_add(1, Ordering::SeqCst);
                            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_vec()
                        }
                        _ if restarted.load(Ordering::SeqCst) && sid == Some("sid-1") => {
                            stale_404s.fetch_add(1, Ordering::SeqCst);
                            // Hold both concurrent requests until both observe 404 on sid-1.
                            barrier.wait().await;
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
                        }
                        _ => json_reply(
                            "",
                            &format!(
                                r#"{{"jsonrpc":"2.0","id":{},"result":{{"sid":"{}"}}}}"#,
                                req["id"],
                                sid.unwrap_or("none")
                            ),
                        ),
                    };
                    let _ = stream.write_all(&reply).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, client_out) = duplex(1 << 16);
        let mut out_lines = BufReader::new(client_out).lines();
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(
            sock.0.clone(),
            token,
            BufReader::new(bridge_in),
            bridge_out,
            SLOW,
            std::future::pending(),
        ));

        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .unwrap();
        let init_reply: Value =
            serde_json::from_str(&out_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init_reply["id"], 1);
        assert_eq!(init_reply["result"]["session"], "sid-1");

        // Simulate daemon restart losing sid-1, then send two concurrent requests.
        restarted.store(true, Ordering::SeqCst);
        client_in
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n",
            )
            .await
            .unwrap();
        let mut results = [
            serde_json::from_str::<Value>(&out_lines.next_line().await.unwrap().unwrap()).unwrap(),
            serde_json::from_str::<Value>(&out_lines.next_line().await.unwrap().unwrap()).unwrap(),
        ];
        results.sort_by_key(|v| v["id"].as_u64().unwrap());
        assert_eq!(results[0]["id"], 2);
        assert_eq!(results[0]["result"]["sid"], "sid-2");
        assert_eq!(results[1]["id"], 3);
        assert_eq!(results[1]["result"]["sid"], "sid-2");
        assert_eq!(stale_404s.load(Ordering::SeqCst), 2);
        assert_eq!(
            init_count.load(Ordering::SeqCst),
            2,
            "single-flight must re-initialize exactly once for both concurrent 404s"
        );
        assert_eq!(initialized_count.load(Ordering::SeqCst), 1);

        drop(client_in);
        bridge.await.unwrap().unwrap();

        // A 404 to `initialize` itself must never re-initialize.
        let init_404_sock = TempSock::new();
        let init_404_listener = UnixListener::bind(&init_404_sock.0).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        serve_gateway(init_404_listener, move |_, _| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
        });
        let text = run_collect(
            &init_404_sock,
            vec![r#"{"jsonrpc":"2.0","id":9,"method":"initialize","params":{}}"#.to_owned()],
            SLOW,
        )
        .await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["error"]["code"], -32000);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reset_after_send_is_not_retried() {
        let sock = TempSock::new();
        let listener = UnixListener::bind(&sock.0).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let Ok(head) = http::read_head(&mut stream).await else {
                    continue;
                };
                let head = String::from_utf8(head).unwrap();
                let mut body = vec![0; read_head_and_body_len(&head)];
                let _ = stream.read_exact(&mut body).await;
                hits_srv.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        let limits = Limits {
            reconnect: Duration::from_secs(5),
            ..SLOW
        };
        let text = run_collect(
            &sock,
            vec![r#"{"jsonrpc":"2.0","id":4,"method":"tools/call"}"#.to_owned()],
            limits,
        )
        .await;
        let replies: Vec<Value> = output_lines(&text)
            .into_iter()
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], 4);
        assert_eq!(replies[0]["error"]["code"], -32000);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a reset after request bytes were sent must never retry"
        );
    }

    #[tokio::test]
    async fn egress_forwarder_waits_out_a_restarting_proxy() {
        let sock = TempSock::new();
        let (addr, server) = spawn_egress_with_reconnect(&sock.0, Duration::from_secs(5)).await;
        let path = sock.0.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let listener = UnixListener::bind(&path).unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let _ = http::read_head(&mut stream).await.unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
        });
        let mut client = BufReader::new(TcpStream::connect(addr).await.unwrap());
        client
            .write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\nping")
            .await
            .unwrap();
        let head = read_status_head(&mut client).await;
        assert!(head.starts_with("HTTP/1.1 200 Connection Established\r\n"));
        let mut echoed = [0u8; 4];
        client.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
        server.abort();
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use serde_json::Value;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::duplex;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    struct Gateway {
        arrived: mpsc::UnboundedReceiver<(String, String)>,
        deletes: Arc<AtomicUsize>,
    }

    fn pipe_name() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        PathBuf::from(format!(
            r"\\.\pipe\akort-mcp-test-{}-{n}",
            std::process::id()
        ))
    }

    fn json_reply(extra: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn content_length(head: &str) -> usize {
        head.lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .map_or(0, |v| v.parse().unwrap())
    }

    /// A mock gateway on `name`: `initialize` gets a session, `echo` is answered, anything else is held open unanswered.
    fn serve_pipe(name: &Path) -> Gateway {
        let (tx, arrived) = mpsc::unbounded_channel();
        let deletes = Arc::new(AtomicUsize::new(0));
        let counted = deletes.clone();
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(name)
            .unwrap();
        let name = name.to_path_buf();
        tokio::spawn(async move {
            loop {
                if server.connect().await.is_err() {
                    return;
                }
                let next = ServerOptions::new().create(&name).unwrap();
                let stream = BufReader::new(std::mem::replace(&mut server, next));
                // Handled off the accept loop so a free instance is always listening for the next client.
                tokio::spawn(answer_pipe(stream, tx.clone(), counted.clone()));
            }
        });
        Gateway { arrived, deletes }
    }

    async fn answer_pipe(
        mut stream: BufReader<NamedPipeServer>,
        tx: mpsc::UnboundedSender<(String, String)>,
        counted: Arc<AtomicUsize>,
    ) {
        let Ok(head) = http::read_head(&mut stream).await else {
            return;
        };
        let head = String::from_utf8(head).unwrap();
        let mut body = vec![0; content_length(&head)];
        stream.read_exact(&mut body).await.unwrap();
        let method = if head.starts_with("DELETE") {
            counted.fetch_add(1, Ordering::SeqCst);
            "DELETE".to_owned()
        } else {
            let value: Value = serde_json::from_slice(&body).unwrap();
            value["method"].as_str().unwrap().to_owned()
        };
        let _ = tx.send((method.clone(), head));
        let reply = match method.as_str() {
            "initialize" => json_reply(
                "Mcp-Session-Id: sid-1\r\n",
                r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
            ),
            "echo" => json_reply("", r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#),
            "DELETE" => b"HTTP/1.1 204 No Content\r\n\r\n".to_vec(),
            _ => {
                let mut held = stream;
                let _ = held.read_to_end(&mut Vec::new()).await;
                return;
            }
        };
        let _ = stream.write_all(&reply).await;
        let _ = stream.flush().await;
    }

    const FAST: Limits = Limits {
        drain: Duration::from_millis(150),
        delete: Duration::from_millis(500),
        flush: Duration::from_millis(500),
        reconnect: Duration::ZERO,
        ..DEFAULT_LIMITS
    };

    fn replies(text: &str) -> Vec<Value> {
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn named_pipe_gateway_initializes_forwards_and_deletes_on_eof() {
        let name = pipe_name();
        let mut gateway = serve_pipe(&name);
        let (mut client_in, bridge_in) = duplex(1 << 16);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(
            name,
            token,
            BufReader::new(bridge_in),
            bridge_out,
            FAST,
            std::future::pending(),
        ));
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\"}\n")
            .await
            .unwrap();
        let (method, head) = gateway.arrived.recv().await.unwrap();
        assert_eq!(method, "initialize");
        assert!(!head.contains("Mcp-Session-Id"), "{head}");
        let mut out = BufReader::new(&mut client_out);
        let mut reply = Vec::new();
        assert_eq!(
            http::read_line_limited(&mut out, &mut reply, 4096)
                .await
                .unwrap(),
            LineRead::Line
        );
        assert_eq!(
            String::from_utf8(reply.clone()).unwrap(),
            r#"{"jsonrpc":"2.0","id":0,"result":{}}"#
        );
        assert!(!String::from_utf8_lossy(&reply).contains("secret-bearer"));
        client_in
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"echo\"}\n")
            .await
            .unwrap();
        let (method, head) = gateway.arrived.recv().await.unwrap();
        assert_eq!(method, "echo");
        assert!(head.contains("Mcp-Session-Id: sid-1\r\n"), "{head}");
        assert_eq!(
            http::read_line_limited(&mut out, &mut reply, 4096)
                .await
                .unwrap(),
            LineRead::Line
        );
        assert_eq!(
            String::from_utf8(reply).unwrap(),
            r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#
        );
        drop(out);
        drop(client_in);
        timeout(Duration::from_secs(10), bridge)
            .await
            .expect("bridge must exit on EOF")
            .unwrap()
            .unwrap();
        assert_eq!(gateway.deletes.load(Ordering::SeqCst), 1);
    }

    /// F647 on a named-pipe gateway: #66 is padded past the input pipe plus a pipe's worth of read-ahead.
    async fn named_pipe_backlog_behind_a_blocked_admission_exits_and_deletes(
        read_ahead_bytes: usize,
        stall_timeout: Duration,
        close_stdin: bool,
    ) {
        let name = pipe_name();
        let mut gateway = serve_pipe(&name);
        let (mut writer, source) = duplex(4 * MAX_MESSAGE_BYTES);
        let (input, eof) =
            watch_input_eof(source, INPUT_PIPE_BYTES, read_ahead_bytes, stall_timeout);
        let (bridge_out, mut client_out) = duplex(1 << 16);
        let mut lines = vec![r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#.to_owned()];
        lines
            .extend((1..=65).map(|id| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"hang"}}"#)));
        let pad = "x".repeat(4 * INPUT_PIPE_BYTES);
        lines.push(format!(
            r#"{{"jsonrpc":"2.0","id":66,"method":"hang","params":{{"pad":"{pad}"}}}}"#
        ));
        for line in &lines {
            writer.write_all(line.as_bytes()).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
        }
        let token = Token::parse(b"secret-bearer".to_vec()).unwrap();
        let bridge = tokio::spawn(run_stdio(name, token, input, bridge_out, FAST, eof));
        for _ in 0..65 {
            gateway.arrived.recv().await.unwrap();
        }
        let started = std::time::Instant::now();
        let open = if close_stdin {
            drop(writer);
            None
        } else {
            Some(writer)
        };
        timeout(Duration::from_secs(10), bridge)
            .await
            .expect("bridge must exit by its deadlines")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(open);
        assert_eq!(gateway.deletes.load(Ordering::SeqCst), 1);
        let mut text = String::new();
        client_out.read_to_string(&mut text).await.unwrap();
        let replies = replies(&text);
        let refused = replies.iter().find(|v| v["id"] == 65).unwrap();
        assert_eq!(refused["error"]["message"], "akort bridge is shutting down");
        assert!(replies.iter().all(|v| v["id"] != 66));
    }

    #[tokio::test]
    async fn named_pipe_stdin_close_behind_full_buffer_and_blocked_admission_exits_and_deletes() {
        named_pipe_backlog_behind_a_blocked_admission_exits_and_deletes(
            MAX_MESSAGE_BYTES + INPUT_PIPE_BYTES,
            Duration::from_secs(60),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn named_pipe_exhausted_read_ahead_behind_a_blocked_admission_exits_and_deletes() {
        named_pipe_backlog_behind_a_blocked_admission_exits_and_deletes(
            INPUT_PIPE_BYTES,
            FAST.drain,
            false,
        )
        .await;
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::{Read, Seek, SeekFrom, Write};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            Self(unique_temp_dir("akb-dir"))
        }

        fn entries(&self) -> Vec<PathBuf> {
            std::fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn assert_usable_temp_file(mut file: File) {
        file.write_all(b"staged").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "staged");
    }

    #[test]
    fn anonymous_file_is_readable_writable_and_leaves_no_entry_after_close() {
        let dir = TempDir::new();
        let file = anonymous_file(&dir.0).unwrap();
        assert_usable_temp_file(file);
        assert!(dir.entries().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn anonymous_file_excl_unlinks_the_entry_and_stays_usable() {
        let dir = TempDir::new();
        let file = anonymous_file_excl(&dir.0).unwrap();
        assert!(dir.entries().is_empty());
        assert_usable_temp_file(file);
    }

    #[test]
    fn token_take_accepts_only_visible_ascii_tokens() {
        let valid = OsString::from("secret-bearer").into_encoded_bytes();
        assert!(Token::parse(valid).is_some());
        for rejected in [
            Vec::new(),
            b"has space".to_vec(),
            b"has\x7fdel".to_vec(),
            b"non\xffutf8".to_vec(),
        ] {
            assert!(Token::parse(rejected).is_none());
        }
    }
}
