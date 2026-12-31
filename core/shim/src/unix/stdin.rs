use super::*;

pub(super) enum StdinCommand {
    Write {
        client_id: u64,
        tag: String,
        bytes: Vec<u8>,
    },
}

pub(super) enum StdinResult {
    Written {
        client_id: u64,
        tag: String,
    },
    Failed {
        client_id: u64,
        tag: String,
        reason: String,
    },
}

pub(super) fn spawn_stdin_worker(
    mut stdin: ChildStdin,
    mut cmd_rx: mpsc::UnboundedReceiver<StdinCommand>,
    res_tx: mpsc::UnboundedSender<StdinResult>,
) {
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                StdinCommand::Write {
                    client_id,
                    tag,
                    bytes,
                } => {
                    let outcome = match stdin.write_all(&bytes).await {
                        Ok(()) => stdin.flush().await,
                        Err(err) => Err(err),
                    };
                    match outcome {
                        Ok(()) => {
                            let _ = res_tx.send(StdinResult::Written { client_id, tag });
                        }
                        Err(err) => {
                            let _ = res_tx.send(StdinResult::Failed {
                                client_id,
                                tag,
                                reason: err.to_string(),
                            });
                            return;
                        }
                    }
                }
            }
        }
    });
}
