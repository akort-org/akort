use super::*;

pub(super) struct LineReader<R> {
    reader: R,
    buf: Vec<u8>,
    eof: bool,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub(super) fn new(reader: R) -> Self {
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

    pub(super) async fn next_chunk(&mut self) -> io::Result<Option<(Vec<u8>, bool)>> {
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
pub(super) enum BufferedFrame {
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
    pub(super) fn seq(&self) -> u64 {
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

    pub(super) fn to_shim_frame(&self) -> ShimFrame {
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

pub(super) struct RingState {
    pub(super) ring: VecDeque<BufferedFrame>,
    pub(super) ring_bytes_used: usize,
    ring_limit: usize,
    pub(super) acked_seq: u64,
    pub(super) next_seq: u64,
    pub(super) exited_seq: Option<u64>,
    pub(super) exited: Option<ExitStatusInfo>,
    pub(super) stdin_tags: VecDeque<String>,
}

impl RingState {
    pub(super) fn new(ring_limit: usize) -> Self {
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

    pub(super) fn can_read_child_output(&self) -> bool {
        self.ring.is_empty() || self.ring_bytes_used < self.ring_limit
    }

    pub(super) fn push_out(
        &mut self,
        stream: StreamKind,
        more: bool,
        bytes: Vec<u8>,
    ) -> BufferedFrame {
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

    pub(super) fn push_exited(&mut self, exit: ExitStatusInfo) -> BufferedFrame {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.exited_seq = Some(seq);
        self.exited = Some(exit);
        let frame = BufferedFrame::Exited { seq, exit };
        self.ring.push_back(frame.clone());
        frame
    }

    pub(super) fn ack(&mut self, seq: u64) -> bool {
        let max_assigned = self.next_seq.saturating_sub(1);
        let effective = seq.min(max_assigned);
        if effective > self.acked_seq {
            self.acked_seq = effective;
            while let Some(front) = self.ring.front() {
                if front.seq() <= self.acked_seq {
                    let popped = self.ring.pop_front().expect("front exists");
                    self.ring_bytes_used = self.ring_bytes_used.saturating_sub(popped.byte_len());
                } else {
                    break;
                }
            }
        }
        self.exited_seq
            .is_some_and(|exited_seq| self.acked_seq >= exited_seq)
    }

    pub(super) fn has_stdin_tag(&self, tag: &str) -> bool {
        self.stdin_tags.iter().any(|existing| existing == tag)
    }

    pub(super) fn record_stdin_tag(&mut self, tag: String) {
        if self.has_stdin_tag(&tag) {
            return;
        }
        if self.stdin_tags.len() >= MAX_STDIN_TAGS {
            self.stdin_tags.pop_front();
        }
        self.stdin_tags.push_back(tag);
    }

    pub(super) fn remove_stdin_tag(&mut self, tag: &str) {
        if let Some(pos) = self.stdin_tags.iter().position(|existing| existing == tag) {
            self.stdin_tags.remove(pos);
        }
    }
}
