//! Which of claude's output the shim may forget: lines that are written, or, near the shim's limit, lines that are not.

use std::collections::VecDeque;

use super::shim_io::safe_ack_seq;

/// Output left unacknowledged before unwritten lines are given up. The shim stops reading claude at its ring size, and
/// every frame in its ring is counted here too, so this must stay below [`akort_shim::DEFAULT_RING_BYTES`].
pub(super) const UNACKED_LIMIT: usize = akort_shim::DEFAULT_RING_BYTES / 4 * 3;
const _: () = assert!(UNACKED_LIMIT < akort_shim::DEFAULT_RING_BYTES);

pub(super) struct AckWindow {
    limit: usize,
    /// Received and not acknowledged, oldest first, with their sizes.
    frames: VecDeque<(u64, usize)>,
    unacked_bytes: usize,
    completed: u64,
    acked: u64,
    stdout_start: Option<u64>,
    stderr_start: Option<u64>,
    /// First frame of the oldest stdout line that is not written yet.
    unwritten_start: Option<u64>,
    released: bool,
    refused: bool,
}

impl AckWindow {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            frames: VecDeque::new(),
            unacked_bytes: 0,
            completed: 0,
            acked: 0,
            stdout_start: None,
            stderr_start: None,
            unwritten_start: None,
            released: false,
            refused: false,
        }
    }

    pub(super) fn stdout(&mut self, seq: u64, bytes: usize) {
        self.stdout_start.get_or_insert(seq);
        self.received(seq, bytes);
    }

    pub(super) fn stderr(&mut self, seq: u64, bytes: usize, more: bool) {
        self.stderr_start.get_or_insert(seq);
        self.received(seq, bytes);
        if !more {
            self.stderr_start = None;
            self.completed = self.completed.max(seq);
        }
    }

    fn received(&mut self, seq: u64, bytes: usize) {
        self.frames.push_back((seq, bytes));
        self.unacked_bytes += bytes;
    }

    /// The stdout line that ends at `seq` was handled, and every line so far is written or not; `true` when acknowledgments stop with it.
    pub(super) fn handled(&mut self, seq: u64, written: bool) -> bool {
        let start = self.stdout_start.take().unwrap_or(seq);
        self.completed = self.completed.max(seq);
        if written {
            self.all_written();
            return false;
        }
        let stops = self.unwritten_start.is_none() && !self.released;
        self.unwritten_start.get_or_insert(start);
        stops
    }

    /// Some handled line is not written yet.
    pub(super) fn is_waiting(&self) -> bool {
        self.unwritten_start.is_some()
    }

    /// Every line handled so far is written.
    pub(super) fn all_written(&mut self) {
        self.unwritten_start = None;
        self.released = false;
        self.refused = false;
    }

    /// Unwritten lines fill the window: the shim would soon stop reading claude, and the turn could never end.
    pub(super) fn is_full(&self) -> bool {
        self.unwritten_start.is_some() && self.unacked_bytes >= self.limit
    }

    /// Gives the unwritten lines up; `true` only the first time until everything is written again.
    pub(super) fn release(&mut self) -> bool {
        self.unwritten_start = None;
        !std::mem::replace(&mut self.released, true)
    }

    /// The unwritten lines could not be given up yet; `true` only the first time until everything is written again.
    pub(super) fn release_refused(&mut self) -> bool {
        !std::mem::replace(&mut self.refused, true)
    }

    /// The next position to acknowledge, which then counts as acknowledged.
    pub(super) fn take_due(&mut self) -> Option<u64> {
        let seq = safe_ack_seq(
            self.completed,
            self.stdout_start,
            self.stderr_start,
            self.unwritten_start,
        );
        if seq <= self.acked {
            return None;
        }
        self.acked = seq;
        while let Some((_, bytes)) = self.frames.pop_front_if(|(frame, _)| *frame <= seq) {
            self.unacked_bytes -= bytes;
        }
        Some(seq)
    }
}
