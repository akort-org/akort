use super::*;

/// Starts the tags of an adapter's own input, such as interrupts and permission replies, as opposed to turns.
const CONTROL_TAG_PREFIX: &str = "__akort_";

pub(super) struct StdinWrite {
    pub(super) tag: String,
    pub(super) bytes: Vec<u8>,
}

pub(super) struct StdinResult {
    pub(super) tag: String,
    pub(super) outcome: Result<(), String>,
}

/// The child's input: every tag is queued, written or failed, and moves on only by a write's result.
pub(super) struct StdinPort {
    tx: Option<mpsc::UnboundedSender<StdinWrite>>,
    refusal: &'static str,
    queued: VecDeque<String>,
    written: VecDeque<String>,
    failed: Vec<StdinFailure>,
}

impl StdinPort {
    pub(super) fn open(
        stdin: Option<ChildStdin>,
        mode: StdioMode,
    ) -> (Self, mpsc::UnboundedReceiver<StdinResult>) {
        let (res_tx, res_rx) = mpsc::unbounded_channel();
        let tx = stdin.map(|stdin| {
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            spawn_stdin_worker(stdin, cmd_rx, res_tx);
            cmd_tx
        });
        let refusal = match mode {
            StdioMode::Pipe => STDIN_CLOSED,
            StdioMode::Inherit => "stdin not piped in inherit mode",
        };
        (Self::new(tx, refusal), res_rx)
    }

    pub(super) fn new(
        tx: Option<mpsc::UnboundedSender<StdinWrite>>,
        refusal: &'static str,
    ) -> Self {
        Self {
            tx,
            refusal,
            queued: VecDeque::new(),
            written: VecDeque::new(),
            failed: Vec::new(),
        }
    }

    /// Takes one input frame; `None` means the answer is the result of a write that is still queued.
    pub(super) fn accept(&mut self, tag: String, bytes: Vec<u8>) -> Option<ShimFrame> {
        if self.written.contains(&tag) {
            return Some(ShimFrame::StdinAck {
                tag,
                duplicate: true,
            });
        }
        if self.queued.contains(&tag) {
            return None;
        }
        if let Some(failure) = self.failed.iter().find(|failure| failure.tag == tag) {
            return Some(failure.clone().into());
        }
        let write = StdinWrite {
            tag: tag.clone(),
            bytes,
        };
        if self.tx.as_ref().is_some_and(|tx| tx.send(write).is_ok()) {
            self.queued.push_back(tag);
            return None;
        }
        self.close();
        Some(ShimFrame::StdinError {
            tag,
            reason: self.refusal.to_string(),
        })
    }

    /// Records a finished write and returns what the attached client must hear; a failure ends all input.
    pub(super) fn finish(&mut self, result: StdinResult) -> Vec<ShimFrame> {
        let StdinResult { tag, outcome } = result;
        self.queued.retain(|queued| *queued != tag);
        match outcome {
            Ok(()) => {
                if self.written.len() >= MAX_STDIN_TAGS {
                    // One turn can write any number of control tags; the turn's own tag is the proof that it was delivered.
                    let control = self
                        .written
                        .iter()
                        .position(|tag| tag.starts_with(CONTROL_TAG_PREFIX));
                    self.written.remove(control.unwrap_or(0));
                }
                self.written.push_back(tag.clone());
                vec![ShimFrame::StdinAck {
                    tag,
                    duplicate: false,
                }]
            }
            Err(reason) => {
                self.close();
                self.failed.push(StdinFailure { tag, reason });
                // The worker stopped at the first failure, so nothing queued behind it was written.
                self.failed
                    .extend(self.queued.drain(..).map(|tag| StdinFailure {
                        tag,
                        reason: STDIN_CLOSED.to_string(),
                    }));
                self.failed.iter().cloned().map(ShimFrame::from).collect()
            }
        }
    }

    /// Accepts nothing more; writes already queued still finish.
    pub(super) fn close(&mut self) {
        self.tx = None;
    }

    pub(super) fn written(&self) -> Vec<String> {
        self.written.iter().cloned().collect()
    }

    pub(super) fn queued(&self) -> Vec<String> {
        self.queued.iter().cloned().collect()
    }

    pub(super) fn failed(&self) -> Vec<StdinFailure> {
        self.failed.clone()
    }
}

fn spawn_stdin_worker(
    mut stdin: ChildStdin,
    mut cmd_rx: mpsc::UnboundedReceiver<StdinWrite>,
    res_tx: mpsc::UnboundedSender<StdinResult>,
) {
    tokio::spawn(async move {
        while let Some(StdinWrite { tag, bytes }) = cmd_rx.recv().await {
            let outcome = match stdin.write_all(&bytes).await {
                Ok(()) => stdin.flush().await,
                Err(err) => Err(err),
            }
            .map_err(|err| err.to_string());
            let failed = outcome.is_err();
            let _ = res_tx.send(StdinResult { tag, outcome });
            if failed {
                return;
            }
        }
    });
}
