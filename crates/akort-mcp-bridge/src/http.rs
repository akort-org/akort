use std::fmt;
use std::io;
#[cfg(any(unix, test))]
use std::net::Ipv6Addr;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use zeroize::{Zeroize, Zeroizing};

pub const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_FRAMING_LINE: usize = 1024;
const MAX_REQUEST_HEAD_STATIC: usize = 320;

pub struct Token(Zeroizing<Vec<u8>>);

impl Token {
    pub fn parse(raw: Vec<u8>) -> Option<Self> {
        Self::take(&mut Zeroizing::new(raw))
    }

    pub fn take(raw: &mut Zeroizing<Vec<u8>>) -> Option<Self> {
        if raw.is_empty() || !raw.iter().all(|b| (0x21..=0x7e).contains(b)) {
            raw.zeroize();
            return None;
        }
        Some(Self(Zeroizing::new(std::mem::take(&mut **raw))))
    }

    fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineRead {
    Eof,
    Line,
    TooLong,
}

pub async fn read_line_limited<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> io::Result<LineRead> {
    buf.clear();
    let mut too_long = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if too_long {
                LineRead::TooLong
            } else if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        let (take, found) = match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (chunk.len(), false),
        };
        if !too_long {
            if buf.len() + take > max {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        reader.consume(take);
        if found {
            if too_long {
                return Ok(LineRead::TooLong);
            }
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(LineRead::Line);
        }
    }
}

pub async fn read_head<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(512);
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut used = 0;
        let mut done = false;
        for &byte in chunk {
            head.push(byte);
            used += 1;
            if head.len() > MAX_HEAD_BYTES {
                return Err(invalid("HTTP head too large"));
            }
            if head.ends_with(b"\r\n\r\n") {
                done = true;
                break;
            }
        }
        reader.consume(used);
        if done {
            return Ok(head);
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    Length(u64),
    Chunked,
    Close,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    pub is_sse: bool,
    pub session_id: Option<String>,
    pub framing: Framing,
}

pub fn parse_response_head(head: &[u8]) -> io::Result<ResponseHead> {
    let text = std::str::from_utf8(head).map_err(|_| invalid("non-UTF-8 HTTP head"))?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let status: u16 = parts
        .next()
        .and_then(|raw| raw.parse().ok())
        .filter(|_| version.starts_with("HTTP/1."))
        .ok_or_else(|| invalid("malformed HTTP status line"))?;

    let mut is_sse = false;
    let mut session_id = None;
    let mut length: Option<u64> = None;
    let mut transfer_encoding = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        if line.contains(['\r', '\n']) || line.starts_with([' ', '\t']) {
            return Err(invalid("malformed HTTP header"));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(invalid("malformed HTTP header"));
        };
        if name.is_empty() || name.contains([' ', '\t']) {
            return Err(invalid("malformed HTTP header name"));
        }
        let value = value.trim_matches([' ', '\t']);
        if name.eq_ignore_ascii_case("content-type") {
            is_sse = value
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"));
        } else if name.eq_ignore_ascii_case("mcp-session-id") {
            let visible = !value.is_empty() && value.bytes().all(|b| (0x21..=0x7e).contains(&b));
            if visible {
                session_id = Some(value.to_owned());
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(invalid("duplicate Content-Length"));
            }
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid("malformed Content-Length"));
            }
            length = Some(
                value
                    .parse()
                    .map_err(|_| invalid("malformed Content-Length"))?,
            );
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if transfer_encoding.is_some() {
                return Err(invalid("duplicate Transfer-Encoding"));
            }
            if !value.eq_ignore_ascii_case("chunked") {
                return Err(invalid("unsupported Transfer-Encoding"));
            }
            transfer_encoding = Some(Framing::Chunked);
        }
    }
    let framing = match (transfer_encoding, length) {
        (Some(_), Some(_)) => return Err(invalid("both Content-Length and Transfer-Encoding")),
        (Some(chunked), None) => chunked,
        (None, Some(len)) => Framing::Length(len),
        (None, None) if status < 200 || status == 204 || status == 304 => Framing::Length(0),
        (None, None) => Framing::Close,
    };
    Ok(ResponseHead {
        status,
        is_sse,
        session_id,
        framing,
    })
}

pub fn request_head_capacity(method: &str, token: &Token, session: Option<&str>) -> usize {
    MAX_REQUEST_HEAD_STATIC + method.len() + token.as_bytes().len() + session.map_or(0, str::len)
}

pub fn build_request(
    method: &str,
    token: &Token,
    session: Option<&str>,
    body_len: Option<usize>,
) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(request_head_capacity(
        method, token, session,
    )));
    out.extend_from_slice(method.as_bytes());
    out.extend_from_slice(b" /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer ");
    out.extend_from_slice(token.as_bytes());
    out.extend_from_slice(
        b"\r\nAccept: application/json, text/event-stream\r\nConnection: close\r\n",
    );
    if let Some(sid) = session {
        out.extend_from_slice(b"Mcp-Session-Id: ");
        out.extend_from_slice(sid.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if let Some(len) = body_len {
        out.extend_from_slice(b"Content-Type: application/json\r\nContent-Length: ");
        out.extend_from_slice(len.to_string().as_bytes());
        out.extend_from_slice(b"\r\n\r\n");
    } else {
        out.extend_from_slice(b"\r\n");
    }
    out
}

#[derive(Debug, Clone, Copy)]
enum BodyState {
    Length(u64),
    ChunkSize,
    ChunkData(u64),
    ChunkDataEnd,
    Trailers,
    Close,
    Done,
}

pub struct BodyReader<R> {
    reader: R,
    state: BodyState,
    scratch: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> BodyReader<R> {
    pub fn new(reader: R, framing: Framing) -> Self {
        let state = match framing {
            Framing::Length(0) => BodyState::Done,
            Framing::Length(n) => BodyState::Length(n),
            Framing::Chunked => BodyState::ChunkSize,
            Framing::Close => BodyState::Close,
        };
        Self {
            reader,
            state,
            scratch: Vec::new(),
        }
    }

    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            match self.state {
                BodyState::Done => return Ok(None),
                BodyState::Length(left) => {
                    let piece = self.take(left).await?;
                    self.state = match left - piece.len() as u64 {
                        0 => BodyState::Done,
                        rest => BodyState::Length(rest),
                    };
                    return Ok(Some(piece));
                }
                BodyState::Close => {
                    let chunk = self.reader.fill_buf().await?;
                    if chunk.is_empty() {
                        self.state = BodyState::Done;
                        return Ok(None);
                    }
                    let piece = chunk.to_vec();
                    self.reader.consume(piece.len());
                    return Ok(Some(piece));
                }
                BodyState::ChunkSize => {
                    self.framing_line().await?;
                    let line = std::str::from_utf8(&self.scratch)
                        .map_err(|_| invalid("malformed chunk size"))?;
                    let hex = line.split(';').next().unwrap_or_default().trim();
                    let size = u64::from_str_radix(hex, 16)
                        .map_err(|_| invalid("malformed chunk size"))?;
                    self.state = if size == 0 {
                        BodyState::Trailers
                    } else {
                        BodyState::ChunkData(size)
                    };
                }
                BodyState::ChunkData(left) => {
                    let piece = self.take(left).await?;
                    self.state = match left - piece.len() as u64 {
                        0 => BodyState::ChunkDataEnd,
                        rest => BodyState::ChunkData(rest),
                    };
                    return Ok(Some(piece));
                }
                BodyState::ChunkDataEnd => {
                    self.framing_line().await?;
                    if !self.scratch.is_empty() {
                        return Err(invalid("missing chunk terminator"));
                    }
                    self.state = BodyState::ChunkSize;
                }
                BodyState::Trailers => {
                    self.framing_line().await?;
                    if self.scratch.is_empty() {
                        self.state = BodyState::Done;
                    }
                }
            }
        }
    }

    async fn take(&mut self, left: u64) -> io::Result<Vec<u8>> {
        let chunk = self.reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let len = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let piece = chunk[..len].to_vec();
        self.reader.consume(len);
        Ok(piece)
    }

    async fn framing_line(&mut self) -> io::Result<()> {
        match read_line_limited(&mut self.reader, &mut self.scratch, MAX_FRAMING_LINE).await? {
            LineRead::Line => Ok(()),
            LineRead::Eof => Err(io::ErrorKind::UnexpectedEof.into()),
            LineRead::TooLong => Err(invalid("HTTP framing line too long")),
        }
    }

    #[cfg(test)]
    pub async fn collect(mut self, cap: usize) -> io::Result<Vec<u8>> {
        let hint = match self.state {
            BodyState::Length(n) => usize::try_from(n).unwrap_or(usize::MAX).min(cap),
            _ => 0,
        };
        let mut all = Vec::with_capacity(hint);
        while let Some(piece) = self.next().await? {
            if all.len() + piece.len() > cap {
                return Err(invalid("HTTP body too large"));
            }
            all.extend_from_slice(&piece);
        }
        Ok(all)
    }
}

const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

pub struct SseDecoder {
    cap: usize,
    bom_matched: usize,
    last_cr: bool,
    line: Vec<u8>,
    data: Vec<u8>,
}

impl SseDecoder {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            bom_matched: 0,
            last_cr: false,
            line: Vec::new(),
            data: Vec::new(),
        }
    }

    pub fn buffered(&self) -> usize {
        self.line.len() + self.data.len()
    }

    pub fn push(&mut self, bytes: &[u8], events: &mut Vec<Vec<u8>>) -> io::Result<()> {
        for &byte in bytes {
            if self.bom_matched < BOM.len() {
                if byte == BOM[self.bom_matched] {
                    self.bom_matched += 1;
                    continue;
                }
                let matched = std::mem::replace(&mut self.bom_matched, BOM.len());
                for &held in &BOM[..matched] {
                    self.byte(held, events)?;
                }
            }
            self.byte(byte, events)?;
        }
        Ok(())
    }

    fn byte(&mut self, byte: u8, events: &mut Vec<Vec<u8>>) -> io::Result<()> {
        match byte {
            b'\r' => {
                self.last_cr = true;
                self.end_line(events)
            }
            b'\n' => {
                if std::mem::take(&mut self.last_cr) {
                    Ok(())
                } else {
                    self.end_line(events)
                }
            }
            _ => {
                self.last_cr = false;
                self.line.push(byte);
                if self.line.len() > self.cap {
                    return Err(invalid("SSE line too large"));
                }
                Ok(())
            }
        }
    }

    fn end_line(&mut self, events: &mut Vec<Vec<u8>>) -> io::Result<()> {
        if self.line.is_empty() {
            if !self.data.is_empty() {
                self.data.pop();
                events.push(std::mem::take(&mut self.data));
            }
            return Ok(());
        }
        if self.line[0] != b':' {
            let (field, value) = match self.line.iter().position(|&b| b == b':') {
                Some(at) => {
                    let value = &self.line[at + 1..];
                    (&self.line[..at], value.strip_prefix(b" ").unwrap_or(value))
                }
                None => (&self.line[..], &[][..]),
            };
            if field == b"data" {
                if self.data.len() + value.len() + 1 > self.cap {
                    return Err(invalid("SSE event too large"));
                }
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            }
        }
        self.line.clear();
        Ok(())
    }
}

#[cfg(any(unix, test))]
#[derive(Debug, PartialEq, Eq)]
pub enum ConnectError {
    NotConnect,
    Malformed,
}

#[cfg(any(unix, test))]
pub fn parse_connect_head(head: &[u8]) -> Result<&str, ConnectError> {
    let text = std::str::from_utf8(head).map_err(|_| ConnectError::Malformed)?;
    let line = text.split("\r\n").next().unwrap_or_default();
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ConnectError::Malformed);
    };
    if method != "CONNECT" {
        return Err(ConnectError::NotConnect);
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(ConnectError::Malformed);
    }
    if valid_authority(target) {
        Ok(target)
    } else {
        Err(ConnectError::Malformed)
    }
}

#[cfg(any(unix, test))]
fn valid_authority(authority: &str) -> bool {
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    let port_ok = !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p != 0);
    let host_ok = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<Ipv6Addr>().is_ok(),
        None => {
            !host.is_empty()
                && host.len() <= 253
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        }
    };
    port_ok && host_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    fn token() -> Token {
        Token::parse(b"tok-123".to_vec()).expect("token")
    }

    #[test]
    fn token_rejects_empty_whitespace_and_control() {
        for bad in ["", "a b", "a\nb", "a\tb", "caf\u{e9}"] {
            assert!(Token::parse(bad.as_bytes().to_vec()).is_none(), "{bad:?}");
        }
        assert_eq!(format!("{:?}", token()), "Token(<redacted>)");
    }

    #[test]
    fn rejected_token_storage_is_wiped_in_place() {
        for bad in [&b""[..], b"has space", b"new\nline"] {
            let mut raw = Zeroizing::new(bad.to_vec());
            assert!(Token::take(&mut raw).is_none());
            assert!(raw.is_empty());
        }
        let mut raw = Zeroizing::new(b"good-token".to_vec());
        assert!(Token::take(&mut raw).is_some());
        assert!(raw.is_empty());
    }

    #[test]
    fn request_carries_bearer_session_and_length() {
        let req = build_request("POST", &token(), Some("sid-1"), Some(2));
        let text = std::str::from_utf8(&req).unwrap();
        assert!(text.starts_with("POST /mcp HTTP/1.1\r\n"));
        assert!(text.contains("\r\nAuthorization: Bearer tok-123\r\n"));
        assert!(text.contains("\r\nMcp-Session-Id: sid-1\r\n"));
        assert!(text.ends_with("\r\nContent-Length: 2\r\n\r\n"));
        let bare = build_request("DELETE", &token(), None, None);
        let text = std::str::from_utf8(&bare).unwrap();
        assert!(text.ends_with("\r\n\r\n") && !text.contains("Mcp-Session-Id"));
    }

    #[test]
    fn request_head_never_outgrows_its_reserved_capacity() {
        let long_token = Token::parse(vec![b'x'; 4096]).unwrap();
        let long_sid = "s".repeat(512);
        for (token, sid) in [(token(), None), (long_token, Some(long_sid.as_str()))] {
            for len in [None, Some(0), Some(usize::MAX)] {
                let reserved = request_head_capacity("DELETE", &token, sid);
                let req = build_request("DELETE", &token, sid, len);
                assert!(req.len() <= reserved, "{} > {reserved}", req.len());
                assert!(req.capacity() >= reserved);
            }
        }
    }

    #[test]
    fn response_head_framing_and_headers() {
        let head = parse_response_head(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\nmcp-session-id: abc\r\n\r\n",
        )
        .unwrap();
        assert_eq!(head.status, 200);
        assert!(head.is_sse);
        assert_eq!(head.session_id.as_deref(), Some("abc"));
        assert_eq!(head.framing, Framing::Chunked);

        let head =
            parse_response_head(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n").unwrap();
        assert_eq!(head.framing, Framing::Length(0));
        let head = parse_response_head(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        assert_eq!(head.framing, Framing::Close);
        let head = parse_response_head(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        assert_eq!(head.framing, Framing::Length(0));
    }

    #[test]
    fn response_head_rejects_malformed() {
        for bad in [
            &b"garbage\r\n\r\n"[..],
            b"HTTP/1.1 abc OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nno-colon\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n",
        ] {
            assert!(parse_response_head(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn response_head_rejects_ambiguous_framing() {
        for bad in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length:\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, chunked\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length : 5\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX: a\r\n Content-Length: 5\r\n\r\n",
        ] {
            assert!(parse_response_head(bad).is_err(), "{bad:?}");
        }
        let ok = parse_response_head(b"HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\n");
        assert_eq!(ok.unwrap().framing, Framing::Chunked);
    }

    #[tokio::test]
    async fn head_reader_stops_at_blank_line_and_keeps_body() {
        let mut reader = BufReader::new(&b"HTTP/1.1 200 OK\r\n\r\nbody"[..]);
        let head = read_head(&mut reader).await.unwrap();
        assert_eq!(head, b"HTTP/1.1 200 OK\r\n\r\n");
        let rest = BodyReader::new(reader, Framing::Close)
            .collect(64)
            .await
            .unwrap();
        assert_eq!(rest, b"body");
    }

    #[tokio::test]
    async fn head_reader_caps_size_and_eof() {
        let big = vec![b'a'; MAX_HEAD_BYTES + 10];
        assert!(read_head(&mut BufReader::new(&big[..])).await.is_err());
        let err = read_head(&mut BufReader::new(&b"HTTP/1.1 200"[..]))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn head_cap_is_enforced_before_the_terminator_is_accepted() {
        let head_of = |len: usize| {
            let mut head = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
            head.resize(len - 4, b'a');
            head.extend_from_slice(b"\r\n\r\n");
            head
        };
        let at_cap = head_of(MAX_HEAD_BYTES);
        assert_eq!(
            read_head(&mut BufReader::new(&at_cap[..])).await.unwrap(),
            at_cap
        );
        let over = head_of(MAX_HEAD_BYTES + 1);
        let err = read_head(&mut BufReader::new(&over[..])).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn chunked_body_decodes_with_extensions_and_trailers() {
        let wire = b"5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-T: 1\r\n\r\nNEXT";
        let mut reader = BufReader::new(&wire[..]);
        let mut body = BodyReader::new(&mut reader, Framing::Chunked);
        let mut all = Vec::new();
        while let Some(piece) = body.next().await.unwrap() {
            all.extend_from_slice(&piece);
        }
        assert_eq!(all, b"hello world");
        let mut rest = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut rest)
            .await
            .unwrap();
        assert_eq!(rest, b"NEXT");
    }

    #[tokio::test]
    async fn body_errors_on_truncation_and_bad_framing() {
        let short = BodyReader::new(BufReader::new(&b"abc"[..]), Framing::Length(5));
        assert_eq!(
            short.collect(64).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let bad = BodyReader::new(BufReader::new(&b"zz\r\n"[..]), Framing::Chunked);
        assert!(bad.collect(64).await.is_err());
        let no_crlf = BodyReader::new(BufReader::new(&b"1\r\nxZZ"[..]), Framing::Chunked);
        assert!(no_crlf.collect(64).await.is_err());
        let capped = BodyReader::new(BufReader::new(&b"abcdef"[..]), Framing::Length(6));
        assert!(capped.collect(3).await.is_err());
    }

    #[tokio::test]
    async fn line_reader_handles_crlf_eof_and_overlong() {
        let mut reader = BufReader::new(&b"one\r\ntwo\n\nlast"[..]);
        let mut buf = Vec::new();
        let mut seen = Vec::new();
        while read_line_limited(&mut reader, &mut buf, 16).await.unwrap() == LineRead::Line {
            seen.push(buf.clone());
        }
        assert_eq!(
            seen,
            [
                b"one".to_vec(),
                b"two".to_vec(),
                Vec::new(),
                b"last".to_vec()
            ]
        );

        let mut reader = BufReader::with_capacity(4, &b"0123456789\nok\n"[..]);
        assert_eq!(
            read_line_limited(&mut reader, &mut buf, 5).await.unwrap(),
            LineRead::TooLong
        );
        assert_eq!(
            read_line_limited(&mut reader, &mut buf, 5).await.unwrap(),
            LineRead::Line
        );
        assert_eq!(buf, b"ok");
    }

    #[test]
    fn sse_decoder_joins_data_and_ignores_noise_across_splits() {
        let wire = b": comment\r\nid: 7\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata:{\"b\":2}\n\n:keepalive\n\ndata: tail";
        for split in 0..wire.len() {
            let mut decoder = SseDecoder::new(1 << 20);
            let mut events = Vec::new();
            decoder.push(&wire[..split], &mut events).unwrap();
            decoder.push(&wire[split..], &mut events).unwrap();
            assert_eq!(
                events,
                [b"{\"a\":\n1}".to_vec(), b"{\"b\":2}".to_vec()],
                "split {split}"
            );
        }
    }

    fn decode_split_everywhere(wire: &[u8]) -> Vec<Vec<Vec<u8>>> {
        (0..=wire.len())
            .map(|split| {
                let mut decoder = SseDecoder::new(1 << 20);
                let mut events = Vec::new();
                decoder.push(&wire[..split], &mut events).unwrap();
                decoder.push(&wire[split..], &mut events).unwrap();
                events
            })
            .collect()
    }

    #[test]
    fn sse_decoder_follows_whatwg_line_endings_and_bom() {
        let cases: [(&[u8], &[&[u8]]); 6] = [
            (b"data: a\r\rdata: b\r\r", &[b"a", b"b"]),
            (b"data: a\n\ndata: b\r\n\r\n", &[b"a", b"b"]),
            (b"data: a\rdata: b\r\n\n", &[b"a\nb"]),
            (b"\xEF\xBB\xBFdata: a\n\n", &[b"a"]),
            (b"\xEF\xBB\xBFdata: a\r\r\xEF\xBB\xBFdata: b\n\n", &[b"a"]),
            (b"data\n\ndata:\ndata: z\n\n", &[b"", b"\nz"]),
        ];
        for (wire, want) in cases {
            for events in decode_split_everywhere(wire) {
                assert_eq!(events, want, "{wire:?}");
            }
        }
    }

    #[test]
    fn sse_decoder_replays_a_partial_bom_that_turns_out_to_be_data() {
        let wire = b"\xEF\xBBdata: a\n\n";
        for events in decode_split_everywhere(wire) {
            assert!(events.is_empty());
        }
    }

    #[test]
    fn sse_decoder_enforces_its_cap() {
        let mut decoder = SseDecoder::new(8);
        let mut events = Vec::new();
        assert!(decoder.push(b"data: 0123456789\n\n", &mut events).is_err());
        let mut decoder = SseDecoder::new(8);
        assert!(
            decoder
                .push(b"data: 0123\ndata: 4567\n\n", &mut events)
                .is_err()
        );
    }

    #[test]
    fn connect_head_accepts_authority_only() {
        let ok = |head: &'static str| parse_connect_head(head.as_bytes()).map(str::to_owned);
        assert_eq!(
            ok("CONNECT example.com:443 HTTP/1.1\r\nHost: x\r\n\r\n"),
            Ok("example.com:443".into())
        );
        assert_eq!(
            ok("CONNECT 127.0.0.1:8080 HTTP/1.0\r\n\r\n"),
            Ok("127.0.0.1:8080".into())
        );
        assert_eq!(
            ok("CONNECT [::1]:443 HTTP/1.1\r\n\r\n"),
            Ok("[::1]:443".into())
        );
        for (head, want) in [
            (
                "GET http://example.com/ HTTP/1.1\r\n\r\n",
                ConnectError::NotConnect,
            ),
            ("POST /mcp HTTP/1.1\r\n\r\n", ConnectError::NotConnect),
            (
                "CONNECT example.com HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT example.com:0 HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT example.com:99999 HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT user@example.com:443 HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT example.com:443/path HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT http://example.com:443 HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT [zzz]:443 HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT example.com:443 HTTP/2\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT example.com:443  HTTP/1.1\r\n\r\n",
                ConnectError::Malformed,
            ),
            (
                "CONNECT a:1 HTTP/1.1 extra\r\n\r\n",
                ConnectError::Malformed,
            ),
        ] {
            assert_eq!(ok(head), Err(want), "{head:?}");
        }
    }
}
