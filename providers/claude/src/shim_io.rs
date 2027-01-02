#[cfg(unix)]
use super::*;

/// `pgid:<pid>` only when the leader owns its process group; a shared group is never recorded.
#[cfg(unix)]
pub(super) fn own_process_group(pid: u32) -> Option<String> {
    let typed = rustix::process::Pid::from_raw(i32::try_from(pid).ok()?)?;
    let pgid = rustix::process::getpgid(Some(typed)).ok()?;
    (pgid == typed).then(|| akort_providers::pool::process_group_token(pid))
}

#[cfg(not(unix))]
pub(super) fn own_process_group(_pid: u32) -> Option<String> {
    None
}

#[cfg(unix)]
pub(super) async fn connect_shim_with_retry(
    socket: &Path,
    bind_token: &str,
    child: &mut Child,
) -> Result<(akort_shim::client::ShimClient, akort_shim::WelcomeInfo), PoolError> {
    let deadline = tokio::time::Instant::now() + SHIM_CONNECT_TIMEOUT;
    let mut backoff = Duration::from_millis(10);
    loop {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return Err(PoolError::Launch(format!(
                "claude: shim socket {} handshake timed out",
                socket.display()
            )));
        };
        let connected = match tokio::time::timeout(
            remaining,
            akort_shim::client::ShimClient::connect(socket, bind_token),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                return Err(PoolError::Launch(format!(
                    "claude: shim socket {} handshake timed out",
                    socket.display()
                )));
            }
        };
        match connected {
            Ok(connected) => return Ok(connected),
            Err(akort_shim::ShimError::Io(io))
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return Err(PoolError::Launch(format!(
                            "claude: shim exited before socket ready ({status})"
                        )));
                    }
                    Err(err) => {
                        return Err(PoolError::Launch(format!("claude: shim try_wait: {err}")));
                    }
                    Ok(None) => {}
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(PoolError::Launch(format!(
                        "claude: shim socket {} not ready: {io}",
                        socket.display()
                    )));
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
            Err(err) => {
                return Err(PoolError::Launch(format!("claude: shim connect: {err}")));
            }
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(super) fn build_shim_session(
    key: &SessionKey,
    session_gen: i64,
    external_session_id: String,
    program: PathBuf,
    client: akort_shim::client::ShimClient,
    child: Option<Child>,
    mode: Option<ContainmentMode>,
    initial_gate: ReaderGate,
    earlier: EarlierInput,
    wiring: Wiring,
) -> Arc<Session> {
    let (reader, writer) = client.split();
    // The reader drops a result that nobody waits for, so every waiter exists before it starts.
    let mut pending = PendingStdinAcks::default();
    let queued: Vec<_> = earlier
        .queued
        .iter()
        .map(|intent_key| (intent_key.clone(), pending.wait_for(intent_key.clone())))
        .collect();
    let observer = wiring.observer.clone();
    let permissions = Permissions::resumed(wiring, session_gen, earlier.replies, &mut pending);
    let mut unproven = earlier.failed;
    unproven.extend(earlier.queued);
    let pending_stdin: PendingStdinMap = Arc::new(Mutex::new(pending));
    let (gate_tx, gate_rx) = watch::channel(initial_gate);
    let (exited_tx, _exited_rx) = watch::channel(None);
    let (stream_tx, stream_rx) = mpsc::channel(SHIM_STREAM_CHANNEL_CAPACITY);
    let shim = Arc::new(ShimTransport {
        writer: tokio::sync::Mutex::new(writer),
        stdin_lock: Arc::new(tokio::sync::Mutex::new(())),
        pending_stdin: pending_stdin.clone(),
        gate: gate_tx,
        exited: exited_tx.clone(),
        child: child.map(tokio::sync::Mutex::new),
    });
    let session = Arc::new(Session {
        agent_id: key.agent_id.clone(),
        identity: key.sample_session(session_gen),
        model: Mutex::new(String::new()),
        external_session_id,
        program,
        transport: SessionTransport::Shim(shim.clone()),
        book: Mutex::new(TurnBook {
            delivered: earlier.delivered,
            unproven,
            ..TurnBook::default()
        }),
        io_tasks: Mutex::new(Vec::new()),
        mode,
        last_words: watch::Sender::default(),
        permissions,
    });
    // Dedicated reader task ensures `ShimReader::next` is never cancelled mid-frame by a `select!`.
    let pump = tokio::spawn(shim_frame_pump(reader, pending_stdin, exited_tx, stream_tx));
    let consumer = tokio::spawn(read_shim_stream(
        session.clone(),
        shim,
        gate_rx,
        stream_rx,
        observer,
    ));
    let settling = queued.into_iter().map(|(intent_key, written)| {
        let session = session.clone();
        tokio::spawn(async move { session.settle_queued(intent_key, written).await })
    });
    let tasks = [pump, consumer].into_iter().chain(settling);
    session.io_tasks.lock().extend(tasks);
    session
}

#[cfg(unix)]
async fn shim_frame_pump(
    mut reader: akort_shim::client::ShimReader,
    pending_stdin: PendingStdinMap,
    exited: watch::Sender<Option<ShimExit>>,
    stream_tx: mpsc::Sender<ShimStreamEvent>,
) {
    let _close_guard = PendingStdinCloseGuard {
        pending: pending_stdin.clone(),
    };
    loop {
        match reader.next().await {
            Ok(Some(akort_shim::ShimFrame::StdinAck { tag, duplicate })) => {
                if let Some(tx) = pending_stdin.lock().waiters.remove(&tag) {
                    let _ = tx.send(Ok(duplicate));
                }
            }
            Ok(Some(akort_shim::ShimFrame::StdinError { tag, reason })) => {
                if let Some(tx) = pending_stdin.lock().waiters.remove(&tag) {
                    let _ = tx.send(Err(reason));
                }
            }
            Ok(Some(akort_shim::ShimFrame::Out {
                seq,
                stream,
                more,
                bytes,
            })) => {
                // Keep draining even after a parked/shutdown consumer drops `stream_rx`.
                let _ = stream_tx
                    .send(ShimStreamEvent::Out {
                        seq,
                        stream,
                        more,
                        bytes,
                    })
                    .await;
            }
            Ok(Some(akort_shim::ShimFrame::Exited { seq, exit })) => {
                pending_stdin.lock().close("claude exited");
                exited.send_replace(Some(ShimExit::Exited {
                    seq,
                    code: exit.code,
                }));
                let _ = stream_tx.send(ShimStreamEvent::Exited { seq }).await;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                let reason = "claude shim disconnected".to_owned();
                pending_stdin.lock().close(&reason);
                exited.send_replace(Some(ShimExit::Disconnected));
                let _ = stream_tx.send(ShimStreamEvent::Disconnected(reason)).await;
                break;
            }
            Err(error) => {
                let reason = format!("claude shim read: {error}");
                pending_stdin.lock().close(&reason);
                exited.send_replace(Some(ShimExit::Disconnected));
                let _ = stream_tx.send(ShimStreamEvent::Disconnected(reason)).await;
                break;
            }
        }
    }
}

/// How soon giving unwritten output up is tried again after its mark could not be stored.
#[cfg(unix)]
const GIVE_UP_RETRY: Duration = Duration::from_secs(1);

#[cfg(unix)]
async fn read_shim_stream(
    session: Arc<Session>,
    shim: Arc<ShimTransport>,
    mut gate_rx: watch::Receiver<ReaderGate>,
    mut stream_rx: mpsc::Receiver<ShimStreamEvent>,
    observer: Option<Arc<dyn TurnObserver>>,
) {
    match gate_rx.wait_for(|state| *state != ReaderGate::Parked).await {
        Ok(state) if *state == ReaderGate::Armed => {}
        _ => return,
    }
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut acks = AckWindow::new(UNACKED_LIMIT);

    let (reason, exited_seq) = loop {
        let event = tokio::select! {
            event = stream_rx.recv() => event,
            // Claude may stay silent for long after its held output was written.
            () = async {
                if let Some(held) = &observer {
                    held.written(&session.agent_id).await;
                }
            }, if acks.is_waiting() => {
                acks.all_written();
                send_due_ack(&shim, &mut acks).await;
                continue;
            }
            // No frame may ever come again: a shim whose ring is full stops reading claude.
            () = tokio::time::sleep(GIVE_UP_RETRY), if acks.is_full() => {
                give_up_unwritten(&session, observer.as_deref(), &mut acks).await;
                send_due_ack(&shim, &mut acks).await;
                continue;
            }
        };
        match event {
            Some(ShimStreamEvent::Out {
                seq,
                stream,
                more,
                bytes,
            }) => {
                match stream {
                    akort_shim::StreamKind::Stdout => {
                        acks.stdout(seq, bytes.len());
                        session.last_words.send_modify(|words| words.spoke = true);
                        stdout_buf.extend_from_slice(&bytes);
                        if !more {
                            let full = std::mem::take(&mut stdout_buf);
                            handle_line(&session, &full, seq, observer.as_deref()).await;
                            let written = match &observer {
                                Some(observer) => observer.flush_durably(&session.agent_id).await,
                                None => true,
                            };
                            if acks.handled(seq, written) {
                                tracing::info!(
                                    code = "claude_output_not_written_yet",
                                    session = %session.external_session_id,
                                    seq,
                                    "claude output is held or could not be written; the shim keeps it until it is"
                                );
                            }
                        }
                    }
                    akort_shim::StreamKind::Stderr => {
                        acks.stderr(seq, bytes.len(), more);
                        stderr_buf.extend_from_slice(&bytes);
                        if !more {
                            let full = std::mem::take(&mut stderr_buf);
                            let raw = String::from_utf8_lossy(&full);
                            let line = raw.trim_end_matches(['\r', '\n']);
                            tracing::debug!(
                                session = %session.external_session_id,
                                stderr = %redact_bearers(line),
                                "claude"
                            );
                            session.note_stderr(line);
                        }
                    }
                }
                // Checked on every frame, so that the parts of one very large line count as well.
                if acks.is_full() {
                    give_up_unwritten(&session, observer.as_deref(), &mut acks).await;
                }
                send_due_ack(&shim, &mut acks).await;
            }
            Some(ShimStreamEvent::Exited { seq }) => {
                break ("claude exited".to_owned(), Some(seq));
            }
            Some(ShimStreamEvent::Disconnected(reason)) => {
                break (reason, None);
            }
            None => {
                break ("claude shim disconnected".to_owned(), None);
            }
        }
    };
    session.last_words.send_modify(|words| {
        words.stdout_ended = true;
        words.stderr_ended = true;
    });
    session.close(reason, None, observer.as_deref()).await;
    if let Some(seq) = exited_seq {
        let flushed = match &observer {
            Some(observer) => observer.flush_durably(&session.agent_id).await,
            None => true,
        };
        if flushed {
            let _ = shim.send_frame(&akort_shim::ClientFrame::Ack { seq }).await;
        } else {
            tracing::warn!(
                session = %session.external_session_id,
                seq,
                "durable flush failed; withholding shim Exited ack"
            );
        }
    }
}

/// Lets the shim forget the unwritten lines once it is stored that a restart cannot replay them; the window stays full until then.
#[cfg(unix)]
async fn give_up_unwritten(
    session: &Session,
    observer: Option<&dyn TurnObserver>,
    acks: &mut AckWindow,
) {
    let stored = match observer {
        Some(observer) => observer.release_unwritten(&session.agent_id).await,
        None => true,
    };
    if !stored {
        if acks.release_refused() {
            tracing::error!(
                code = "claude_unwritten_output_not_given_up",
                session = %session.external_session_id,
                agent_id = %session.agent_id,
                "the shim can hold no more unwritten output, and giving it up could not be stored; retried until it is"
            );
        }
        return;
    }
    if acks.release() {
        tracing::error!(
            code = "claude_unwritten_output_acknowledged",
            session = %session.external_session_id,
            agent_id = %session.agent_id,
            limit = UNACKED_LIMIT,
            "the shim can hold no more unwritten output; it is acknowledged, and a daemon restart in this turn loses it"
        );
    }
}

#[cfg(unix)]
async fn send_due_ack(shim: &ShimTransport, acks: &mut AckWindow) {
    if let Some(seq) = acks.take_due() {
        let _ = shim.send_frame(&akort_shim::ClientFrame::Ack { seq }).await;
    }
}

/// Reports one whole stdout line of claude.
#[cfg(unix)]
async fn handle_line(
    session: &Arc<Session>,
    full: &[u8],
    seq: u64,
    observer: Option<&dyn TurnObserver>,
) {
    let raw = String::from_utf8_lossy(full);
    let line = raw.trim_end_matches(['\r', '\n']);
    match serde_json::from_str::<Value>(line) {
        // Acknowledged by the caller, so an ask lost before its card is committed is replayed.
        Ok(event) => {
            if !on_control(session, &event, Some(seq)).await {
                handle_event(session, &event, observer).await;
            }
        }
        Err(_) => {
            tracing::debug!(
                session = %session.external_session_id,
                line = %redact_bearers(line),
                "unparsed claude output"
            );
        }
    }
}

#[cfg(unix)]
pub(super) fn safe_ack_seq(
    max_completed_seq: u64,
    stdout_pending_start: Option<u64>,
    stderr_pending_start: Option<u64>,
    unflushed_stdout_start: Option<u64>,
) -> u64 {
    let earliest_pending = [
        stdout_pending_start,
        stderr_pending_start,
        unflushed_stdout_start,
    ]
    .into_iter()
    .flatten()
    .min();
    match earliest_pending {
        Some(start) => max_completed_seq.min(start.saturating_sub(1)),
        None => max_completed_seq,
    }
}

#[cfg(unix)]
pub(super) async fn wait_shim_exit(
    exited_rx: &mut watch::Receiver<Option<ShimExit>>,
    grace: Duration,
) -> Option<ShimExit> {
    tokio::time::timeout(grace, exited_rx.wait_for(|state| state.is_some()))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|state| state.clone())
}
