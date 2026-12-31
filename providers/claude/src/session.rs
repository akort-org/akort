use super::*;

/// One live `claude` process, keyed in [`ClaudeCli`] by its `session_bind_token`.
pub(super) struct Session {
    pub(super) agent_id: String,
    /// The launch's own identity; every usage sample carries it, never the live session's.
    pub(super) identity: SampleSession,
    /// The model claude last reported in a session init; empty until reported.
    pub(super) model: Mutex<String>,
    pub(super) external_session_id: String,
    pub(super) program: PathBuf,
    pub(super) transport: SessionTransport,
    pub(super) book: Mutex<TurnBook>,
    pub(super) io_tasks: Mutex<Vec<JoinHandle<()>>>,
    pub(super) mode: Option<ContainmentMode>,
    pub(super) last_words: watch::Sender<LastWords>,
}

/// What tells a claude that ran from a launcher that could not start it.
#[derive(Debug, Default)]
pub(super) struct LastWords {
    /// The launcher's shell wrote to stderr.
    complaint: bool,
    /// Anything reached stdout.
    pub(super) spoke: bool,
    pub(super) stdout_ended: bool,
    pub(super) stderr_ended: bool,
}

pub(super) enum SessionTransport {
    Direct {
        stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
        child: Box<tokio::sync::Mutex<Child>>,
    },
    #[cfg(unix)]
    Shim(Arc<ShimTransport>),
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReaderGate {
    Parked,
    Armed,
    Shutdown,
}

#[cfg(unix)]
#[derive(Debug, Clone)]
pub(super) enum ShimExit {
    Exited { seq: u64, code: Option<i32> },
    Disconnected,
}

#[cfg(unix)]
pub(super) enum ShimStreamEvent {
    Out {
        seq: u64,
        stream: akort_shim::StreamKind,
        more: bool,
        bytes: Vec<u8>,
    },
    Exited {
        seq: u64,
    },
    Disconnected(String),
}

#[cfg(unix)]
#[derive(Default)]
pub(super) struct PendingStdinAcks {
    pub(super) closed: bool,
    close_reason: Option<String>,
    pub(super) waiters: HashMap<String, oneshot::Sender<Result<bool, String>>>,
}

#[cfg(unix)]
impl PendingStdinAcks {
    pub(super) fn close(&mut self, reason: &str) {
        self.closed = true;
        if self.close_reason.is_none() {
            self.close_reason = Some(reason.to_owned());
        }
        let message = self
            .close_reason
            .as_deref()
            .unwrap_or("shim reader closed")
            .to_owned();
        for (_, tx) in self.waiters.drain() {
            let _ = tx.send(Err(message.clone()));
        }
    }
}

#[cfg(unix)]
pub(super) struct PendingStdinCloseGuard {
    pub(super) pending: Arc<Mutex<PendingStdinAcks>>,
}

#[cfg(unix)]
impl Drop for PendingStdinCloseGuard {
    fn drop(&mut self) {
        self.pending.lock().close("shim reader exited");
    }
}

#[cfg(unix)]
pub(super) type PendingStdinMap = Arc<Mutex<PendingStdinAcks>>;

#[cfg(unix)]
pub(super) struct ShimTransport {
    pub(super) writer: tokio::sync::Mutex<akort_shim::client::ShimWriter>,
    pub(super) stdin_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) pending_stdin: PendingStdinMap,
    pub(super) gate: watch::Sender<ReaderGate>,
    pub(super) exited: watch::Sender<Option<ShimExit>>,
    pub(super) child: Option<tokio::sync::Mutex<Child>>,
}

#[cfg(unix)]
impl ShimTransport {
    pub(super) fn arm(&self) {
        self.gate.send_if_modified(|state| {
            if *state == ReaderGate::Parked {
                *state = ReaderGate::Armed;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn shutdown_if_parked(&self) -> bool {
        let mut was_parked = false;
        self.gate.send_if_modified(|state| {
            if *state == ReaderGate::Parked {
                *state = ReaderGate::Shutdown;
                was_parked = true;
                true
            } else {
                false
            }
        });
        was_parked
    }

    pub(super) async fn send_frame(
        &self,
        frame: &akort_shim::ClientFrame,
    ) -> Result<(), akort_shim::ShimError> {
        self.writer.lock().await.send(frame).await
    }

    pub(super) async fn send_stdin(&self, tag: String, bytes: Vec<u8>) -> Result<bool, Unsent> {
        let unproven = |reason: String| Unsent {
            unwritten: false,
            reason,
        };
        let rx = {
            let mut pending = self.pending_stdin.lock();
            if pending.closed {
                let reason = pending
                    .close_reason
                    .as_deref()
                    .unwrap_or("shim reader closed");
                return Err(Unsent {
                    unwritten: true,
                    reason: format!("shim session closed: {reason}"),
                });
            }
            let (tx, rx) = oneshot::channel();
            pending.waiters.insert(tag.clone(), tx);
            rx
        };
        if let Err(error) = self
            .send_frame(&akort_shim::ClientFrame::Stdin {
                tag: tag.clone(),
                bytes,
            })
            .await
        {
            self.pending_stdin.lock().waiters.remove(&tag);
            return Err(unproven(format!("shim stdin send: {error}")));
        }
        match rx.await {
            Ok(Ok(duplicate)) => Ok(duplicate),
            Ok(Err(reason)) => Err(Unsent {
                unwritten: reason == akort_shim::STDIN_CLOSED,
                reason,
            }),
            Err(_) => Err(unproven("shim reader closed awaiting stdin ack".into())),
        }
    }
}

impl Session {
    pub(super) fn abort_io_tasks(&self) {
        #[cfg(unix)]
        if let SessionTransport::Shim(shim) = &self.transport {
            let _ = shim.gate.send(ReaderGate::Shutdown);
        }
        for task in self.io_tasks.lock().drain(..) {
            task.abort();
        }
    }

    pub(super) fn note_stderr(&self, line: &str) {
        if is_launcher_complaint(line) {
            self.last_words.send_modify(|words| words.complaint = true);
        }
    }

    /// Queues `attempt` and marks it unproven until its write is acknowledged or known never to have begun.
    pub(super) fn enqueue(&self, attempt: &TurnAttempt) -> Enqueued {
        let mut book = self.book.lock();
        if let Some(accepted) = book.delivered.get(&attempt.intent_key) {
            return Enqueued::Delivered(accepted.clone());
        }
        if book.unproven.contains(&attempt.intent_key) {
            return Enqueued::Unproven;
        }
        if book.closed.is_some() {
            return Enqueued::Closed;
        }
        book.unproven.insert(attempt.intent_key.clone());
        book.queue.push_back(Queued {
            attempt: attempt.clone(),
            cancel_requested: false,
            evidence: Evidence::default(),
            reported_models: Vec::new(),
        });
        Enqueued::Queued
    }

    fn unqueue(&self, attempt: &TurnAttempt) {
        self.book
            .lock()
            .queue
            .retain(|queued| queued.attempt.intent_key != attempt.intent_key);
    }

    pub(super) fn delivered(&self, attempt: &TurnAttempt) -> TurnAccepted {
        let accepted = TurnAccepted {
            runtime_ack_id: runtime_ack_id(&self.external_session_id, &attempt.intent_key),
        };
        let mut book = self.book.lock();
        book.unproven.remove(&attempt.intent_key);
        book.delivered
            .insert(attempt.intent_key.clone(), accepted.clone());
        accepted
    }

    /// Proof that the sandbox never started claude: its shell complained, claude wrote nothing, and the exit code is the
    /// shell's own for a failed exec.
    pub(super) async fn not_started(&self) -> Option<NotRun> {
        let mut words = self.last_words.subscribe();
        let ended = words.wait_for(|words| words.stdout_ended && words.stderr_ended);
        let silent = match tokio::time::timeout(LAST_WORDS_TIMEOUT, ended).await {
            Ok(Ok(words)) => words.complaint && !words.spoke,
            _ => false,
        };
        if !silent {
            return None;
        }
        let exit_code = match &self.transport {
            SessionTransport::Direct { child, .. } => {
                let exited = async { child.lock().await.wait().await };
                tokio::time::timeout(LAST_WORDS_TIMEOUT, exited)
                    .await
                    .ok()?
                    .ok()?
                    .code()?
            }
            #[cfg(unix)]
            SessionTransport::Shim(shim) => match &*shim.exited.borrow() {
                Some(ShimExit::Exited { code, .. }) => (*code)?,
                _ => return None,
            },
        };
        is_exec_failure(exit_code).then(|| NotRun::Program {
            adapter: "claude",
            program: self.program.clone(),
            exit_code,
        })
    }

    /// A turn of which nothing was written.
    pub(super) async fn unwritten(&self, attempt: &TurnAttempt) -> PoolError {
        self.unqueue(attempt);
        self.book.lock().unproven.remove(&attempt.intent_key);
        PoolError::NeverRan(
            self.not_started()
                .await
                .unwrap_or(NotRun::SessionOver("claude")),
        )
    }

    /// A turn claude may have read: only proof that claude never started says otherwise.
    pub(super) async fn unacknowledged(&self, attempt: &TurnAttempt, reason: &str) -> PoolError {
        self.unqueue(attempt);
        match self.not_started().await {
            Some(why) => {
                self.book.lock().unproven.remove(&attempt.intent_key);
                PoolError::NeverRan(why)
            }
            None => PoolError::Launch(format!("claude: write not acknowledged: {reason}")),
        }
    }

    /// Ends every open turn: claude is gone, or was never there.
    pub(super) async fn close(&self, reason: String, observer: Option<&dyn TurnObserver>) {
        let failed = match self.not_started().await {
            Some(why) => TurnOutcome::NotRun(why),
            None => TurnOutcome::Failed(reason.clone()),
        };
        let unsettled: Vec<_> = {
            let mut book = self.book.lock();
            book.closed = Some(reason);
            book.queue.drain(..).collect()
        };
        let Some(observer) = observer else {
            return;
        };
        for queued in unsettled {
            let outcome = match queued.cancel_requested {
                true => TurnOutcome::Cancelled,
                false => failed.clone(),
            };
            observer
                .on_turn_settled(&self.agent_id, &queued.attempt, outcome)
                .await;
        }
    }
}

pub(super) enum Enqueued {
    Queued,
    Delivered(TurnAccepted),
    /// An earlier write of the same turn was never acknowledged.
    Unproven,
    Closed,
}

/// A stdin frame that was not acknowledged.
#[cfg(unix)]
#[derive(Debug)]
pub(super) struct Unsent {
    /// Whether the shim provably wrote none of it.
    pub(super) unwritten: bool,
    pub(super) reason: String,
}

#[derive(Default)]
pub(super) struct TurnBook {
    pub(super) delivered: BTreeMap<String, TurnAccepted>,
    /// Intents whose write began and was never acknowledged; claude may have read them.
    pub(super) unproven: BTreeSet<String>,
    /// Turns written to stdin and not yet settled; claude answers them in order.
    pub(super) queue: VecDeque<Queued>,
    pub(super) closed: Option<String>,
    pub(super) cumulative_input_tokens: u64,
    /// Prompt size of the latest main-loop request; the turn's `result` usage sums every request, so it is not the live context.
    pub(super) context_tokens: u64,
}

pub(super) struct Queued {
    pub(super) attempt: TurnAttempt,
    pub(super) cancel_requested: bool,
    /// Provider failure evidence seen while this attempt ran.
    pub(super) evidence: Evidence,
    /// Distinct provider-reported models observed during this attempt.
    pub(super) reported_models: Vec<String>,
}

/// Structured outage evidence of one attempt; any later healthy event of the attempt clears it.
#[derive(Debug, Default)]
pub(super) struct Evidence {
    pub(super) retry_status: Option<u16>,
    pub(super) retry_delay_ms: Option<u64>,
    /// The SDK's assistant error code (`rate_limit`, `server_error`, ...).
    pub(super) error_code: Option<String>,
    pub(super) rejected_limit: Option<RejectedLimit>,
}
