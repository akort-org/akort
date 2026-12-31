use super::*;

pub(super) async fn run_supervisor(
    args: RunArgs,
    passthrough_fds: Vec<RawFd>,
    logger: &mut ShimLogger,
) -> Result<u8, String> {
    let mut sig_hup = unix_signal(TokioSignalKind::hangup())
        .map_err(|err| format!("failed to install SIGHUP handler: {err}"))?;
    let mut sig_term = unix_signal(TokioSignalKind::terminate())
        .map_err(|err| format!("failed to install SIGTERM handler: {err}"))?;
    let mut sig_int = unix_signal(TokioSignalKind::interrupt())
        .map_err(|err| format!("failed to install SIGINT handler: {err}"))?;

    let (listener, mut socket_guard) = bind_socket(&args.socket)
        .map_err(|err| format!("failed to bind {}: {err}", args.socket.display()))?;

    let mut cmd = Command::new(&args.program);
    cmd.args(&args.program_args);
    match args.stdio {
        StdioMode::Pipe => {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        StdioMode::Inherit => {
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {:?}: {err}", args.program))?;
    let child_pid = child.id();

    // Close shim copies immediately so containment status pipes observe EOF on child close.
    for fd in passthrough_fds {
        let _ = close(fd);
    }

    let shim_pid = std::process::id();
    let mut state = RingState::new(args.ring_bytes);

    let (mut stdin_tx, mut stdin_res_rx, mut stdin_closed) = if args.stdio == StdioMode::Pipe {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<StdinCommand>();
        let (res_tx, res_rx) = mpsc::unbounded_channel::<StdinResult>();
        if let Some(child_stdin) = child.stdin.take() {
            spawn_stdin_worker(child_stdin, cmd_rx, res_tx);
            (Some(cmd_tx), res_rx, false)
        } else {
            (None, res_rx, true)
        }
    } else {
        let (_res_tx, res_rx) = mpsc::unbounded_channel::<StdinResult>();
        (None, res_rx, true)
    };

    let mut stdout_reader = child.stdout.take().map(LineReader::new);
    let mut stderr_reader = child.stderr.take().map(LineReader::new);
    let mut stdout_done = stdout_reader.is_none();
    let mut stderr_done = stderr_reader.is_none();
    let mut child_exit_status: Option<ExitStatusInfo> = None;

    let (incoming_tx, mut incoming_rx) = mpsc::channel::<(ClientFrame, UnixStream)>(64);
    let (client_event_tx, mut client_event_rx) = mpsc::channel::<ClientEvent>(128);

    let mut attached: Option<AttachedClient> = None;
    let mut next_client_id: u64 = 1;

    let orphan_sleep = sleep(Duration::ZERO);
    tokio::pin!(orphan_sleep);
    let mut orphan_armed = false;
    if let Some(dur) = args.orphan_timeout {
        orphan_sleep.as_mut().reset(Instant::now() + dur);
        orphan_armed = true;
    }

    loop {
        tokio::select! {
            _ = sig_hup.recv() => {}

            _ = sig_term.recv() => {
                return run_shutdown(
                    &mut child,
                    child_pid,
                    shim_pid,
                    &mut child_exit_status,
                    &mut state,
                    &mut attached,
                    None,
                    &mut socket_guard,
                )
                .await;
            }

            _ = sig_int.recv() => {
                return run_shutdown(
                    &mut child,
                    child_pid,
                    shim_pid,
                    &mut child_exit_status,
                    &mut state,
                    &mut attached,
                    None,
                    &mut socket_guard,
                )
                .await;
            }

            _ = &mut orphan_sleep, if orphan_armed => {
                return run_shutdown(
                    &mut child,
                    child_pid,
                    shim_pid,
                    &mut child_exit_status,
                    &mut state,
                    &mut attached,
                    None,
                    &mut socket_guard,
                )
                .await;
            }

            accept_res = listener.accept() => {
                match accept_res {
                    Ok((mut stream, _)) => {
                        let tx = incoming_tx.clone();
                        tokio::spawn(async move {
                            if let Ok(Ok(Some(first))) = timeout(
                                HANDSHAKE_TIMEOUT,
                                proto::read_client_frame(&mut stream),
                            ).await {
                                let _ = tx.send((first, stream)).await;
                            }
                        });
                    }
                    Err(err) => {
                        logger.log(&format!("accept error: {err}"));
                    }
                }
            }

            Some((first_frame, mut stream)) = incoming_rx.recv() => {
                match first_frame {
                    ClientFrame::Inspect => {
                        let status = ShimFrame::Status {
                            version: PROTOCOL_VERSION,
                            mode: args.stdio,
                            shim_pid,
                            child_pid,
                            child_alive: child_exit_status.is_none(),
                            attached: attached.is_some(),
                            bind_token: args.bind_token.clone(),
                            label: args.label.clone(),
                            exited: child_exit_status,
                        };
                        tokio::spawn(async move {
                            let _ = timeout(
                                HANDSHAKE_TIMEOUT,
                                proto::write_shim_frame(&mut stream, &status),
                            ).await;
                        });
                    }
                    ClientFrame::AdminShutdown => {
                        return run_shutdown(
                            &mut child,
                            child_pid,
                            shim_pid,
                            &mut child_exit_status,
                            &mut state,
                            &mut attached,
                            Some(stream),
                            &mut socket_guard,
                        )
                        .await;
                    }
                    ClientFrame::Hello { version, bind_token } => {
                        if version != PROTOCOL_VERSION {
                            let refused = ShimFrame::Refused {
                                reason: format!(
                                    "unsupported protocol version {version} (expected {PROTOCOL_VERSION})"
                                ),
                            };
                            tokio::spawn(async move {
                                let _ = timeout(
                                    HANDSHAKE_TIMEOUT,
                                    proto::write_shim_frame(&mut stream, &refused),
                                ).await;
                            });
                        } else if !ct_eq_token(&bind_token, &args.bind_token) {
                            let refused = ShimFrame::Refused {
                                reason: "invalid bind token".to_string(),
                            };
                            tokio::spawn(async move {
                                let _ = timeout(
                                    HANDSHAKE_TIMEOUT,
                                    proto::write_shim_frame(&mut stream, &refused),
                                ).await;
                            });
                        } else {
                            if let Some(prev) = attached.take() {
                                prev.abort_now();
                            }
                            let cid = next_client_id;
                            next_client_id += 1;
                            let client = spawn_attached_client(
                                cid,
                                stream,
                                client_event_tx.clone(),
                            );
                            client.send(ShimFrame::Welcome {
                                version: PROTOCOL_VERSION,
                                mode: args.stdio,
                                shim_pid,
                                child_pid,
                                bind_token: args.bind_token.clone(),
                                label: args.label.clone(),
                                acked_seq: state.acked_seq,
                                next_seq: state.next_seq,
                                stdin_tags: state.stdin_tags.iter().cloned().collect(),
                                exited: state.exited,
                            });
                            for frame in &state.ring {
                                if frame.seq() > state.acked_seq {
                                    client.send(frame.to_shim_frame());
                                }
                            }
                            attached = Some(client);
                            orphan_armed = false;
                        }
                    }
                    _ => {
                        let refused = ShimFrame::Refused {
                            reason: "expected Hello, Inspect, or AdminShutdown".to_string(),
                        };
                        tokio::spawn(async move {
                            let _ = timeout(
                                HANDSHAKE_TIMEOUT,
                                proto::write_shim_frame(&mut stream, &refused),
                            ).await;
                        });
                    }
                }
            }

            Some(event) = client_event_rx.recv() => {
                match event {
                    ClientEvent::Disconnected { client_id } => {
                        if attached.as_ref().is_some_and(|c| c.id == client_id) {
                            if let Some(old) = attached.take() {
                                old.abort_now();
                            }
                            if let Some(dur) = args.orphan_timeout {
                                orphan_sleep.as_mut().reset(Instant::now() + dur);
                                orphan_armed = true;
                            }
                        }
                    }
                    ClientEvent::Frame { client_id, frame } => {
                        if !attached.as_ref().is_some_and(|c| c.id == client_id) {
                            continue;
                        }
                        match frame {
                            ClientFrame::Ack { seq } => {
                                if state.ack(seq) {
                                    let exit = child_exit_status.unwrap_or(ExitStatusInfo {
                                        code: Some(0),
                                        signal: None,
                                    });
                                    socket_guard.unlink_now();
                                    if let Some(old) = attached.take() {
                                        old.abort_now();
                                    }
                                    return Ok(process_exit_code(exit));
                                }
                            }
                            ClientFrame::Stdin { tag, bytes } => {
                                if state.has_stdin_tag(&tag) {
                                    if let Some(client) = attached.as_ref() {
                                        client.send(ShimFrame::StdinAck {
                                            tag,
                                            duplicate: true,
                                        });
                                    }
                                } else if stdin_closed || stdin_tx.is_none() {
                                    let reason = if args.stdio == StdioMode::Inherit {
                                        "stdin not piped in inherit mode"
                                    } else {
                                        STDIN_CLOSED
                                    };
                                    if let Some(client) = attached.as_ref() {
                                        client.send(ShimFrame::StdinError {
                                            tag,
                                            reason: reason.to_string(),
                                        });
                                    }
                                } else if let Some(tx) = stdin_tx.as_ref() {
                                    state.record_stdin_tag(tag.clone());
                                    if tx
                                        .send(StdinCommand::Write {
                                            client_id,
                                            tag: tag.clone(),
                                            bytes,
                                        })
                                        .is_err()
                                    {
                                        stdin_closed = true;
                                        stdin_tx = None;
                                        state.remove_stdin_tag(&tag);
                                        if let Some(client) = attached.as_ref() {
                                            client.send(ShimFrame::StdinError {
                                                tag,
                                                reason: STDIN_CLOSED.to_string(),
                                            });
                                        }
                                    }
                                }
                            }
                            ClientFrame::CloseStdin => {
                                stdin_closed = true;
                                stdin_tx = None;
                            }
                            ClientFrame::Signal { kind } => {
                                if child_exit_status.is_none()
                                    && let Some(pid) = child_pid
                                {
                                    let _ = send_signal_to_pid(pid, to_nix_signal(kind));
                                }
                            }
                            ClientFrame::Shutdown | ClientFrame::AdminShutdown => {
                                return run_shutdown(
                                    &mut child,
                                    child_pid,
                                    shim_pid,
                                    &mut child_exit_status,
                                    &mut state,
                                    &mut attached,
                                    None,
                                    &mut socket_guard,
                                )
                                .await;
                            }
                            ClientFrame::Inspect => {
                                if let Some(client) = attached.as_ref() {
                                    client.send(ShimFrame::Status {
                                        version: PROTOCOL_VERSION,
                                        mode: args.stdio,
                                        shim_pid,
                                        child_pid,
                                        child_alive: child_exit_status.is_none(),
                                        attached: true,
                                        bind_token: args.bind_token.clone(),
                                        label: args.label.clone(),
                                        exited: child_exit_status,
                                    });
                                }
                            }
                            ClientFrame::Hello { .. } => {}
                        }
                    }
                }
            }

            Some(res) = stdin_res_rx.recv() => {
                match res {
                    StdinResult::Written { client_id, tag } => {
                        if let Some(client) = attached.as_ref()
                            && client.id == client_id
                        {
                            client.send(ShimFrame::StdinAck {
                                tag,
                                duplicate: false,
                            });
                        }
                    }
                    StdinResult::Failed {
                        client_id,
                        tag,
                        reason,
                    } => {
                        stdin_closed = true;
                        stdin_tx = None;
                        state.remove_stdin_tag(&tag);
                        if let Some(client) = attached.as_ref()
                            && client.id == client_id
                        {
                            client.send(ShimFrame::StdinError { tag, reason });
                        }
                    }
                }
            }

            chunk = read_stream_opt(&mut stdout_reader), if !stdout_done && state.can_read_child_output() => {
                match chunk {
                    Ok(Some((bytes, more))) => {
                        let frame = state.push_out(StreamKind::Stdout, more, bytes);
                        if let Some(client) = attached.as_ref() {
                            client.send(frame.to_shim_frame());
                        }
                    }
                    Ok(None) | Err(_) => {
                        stdout_done = true;
                        stdout_reader = None;
                        if let Some(exit) = child_exit_status
                            && stderr_done
                            && state.exited_seq.is_none()
                        {
                            emit_exited(&mut state, exit, attached.as_ref());
                        }
                    }
                }
            }

            chunk = read_stream_opt(&mut stderr_reader), if !stderr_done && state.can_read_child_output() => {
                match chunk {
                    Ok(Some((bytes, more))) => {
                        let frame = state.push_out(StreamKind::Stderr, more, bytes);
                        if let Some(client) = attached.as_ref() {
                            client.send(frame.to_shim_frame());
                        }
                    }
                    Ok(None) | Err(_) => {
                        stderr_done = true;
                        stderr_reader = None;
                        if let Some(exit) = child_exit_status
                            && stdout_done
                            && state.exited_seq.is_none()
                        {
                            emit_exited(&mut state, exit, attached.as_ref());
                        }
                    }
                }
            }

            wait_res = child.wait(), if child_exit_status.is_none() => {
                let exit = match wait_res {
                    Ok(status) => exit_status_info(status),
                    Err(_) => ExitStatusInfo {
                        code: Some(1),
                        signal: None,
                    },
                };
                child_exit_status = Some(exit);
                stdin_closed = true;
                stdin_tx = None;

                if args.stdio == StdioMode::Inherit {
                    socket_guard.unlink_now();
                    if let Some(client) = attached.take() {
                        let frame = state.push_exited(exit);
                        client.flush_and_close(frame.to_shim_frame()).await;
                    }
                    return Ok(process_exit_code(exit));
                }

                if stdout_done && stderr_done && state.exited_seq.is_none() {
                    emit_exited(&mut state, exit, attached.as_ref());
                }
            }
        }
    }
}

async fn read_stream_opt<R: AsyncRead + Unpin>(
    reader: &mut Option<LineReader<R>>,
) -> io::Result<Option<(Vec<u8>, bool)>> {
    match reader {
        Some(r) => r.next_chunk().await,
        None => Ok(None),
    }
}

fn emit_exited(state: &mut RingState, exit: ExitStatusInfo, attached: Option<&AttachedClient>) {
    let frame = state.push_exited(exit);
    if let Some(client) = attached {
        client.send(frame.to_shim_frame());
    }
}
