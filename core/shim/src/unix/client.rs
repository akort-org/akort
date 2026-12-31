use super::*;

pub(super) struct AttachedClient {
    pub(super) id: u64,
    out_tx: mpsc::UnboundedSender<ShimFrame>,
    reader_handle: JoinHandle<()>,
    writer_handle: JoinHandle<()>,
}

impl AttachedClient {
    pub(super) fn send(&self, frame: ShimFrame) {
        let _ = self.out_tx.send(frame);
    }

    pub(super) fn abort_now(self) {
        self.reader_handle.abort();
        self.writer_handle.abort();
    }

    pub(super) async fn flush_and_close(self, final_frame: ShimFrame) {
        self.reader_handle.abort();
        let _ = self.out_tx.send(final_frame);
        drop(self.out_tx);
        let _ = timeout(BEST_EFFORT_FLUSH_TIMEOUT, self.writer_handle).await;
    }
}

pub(super) enum ClientEvent {
    Frame { client_id: u64, frame: ClientFrame },
    Disconnected { client_id: u64 },
}

pub(super) fn spawn_attached_client(
    client_id: u64,
    stream: UnixStream,
    event_tx: mpsc::Sender<ClientEvent>,
) -> AttachedClient {
    let (mut read_half, mut write_half) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ShimFrame>();

    let read_events = event_tx.clone();
    let reader_handle = tokio::spawn(async move {
        loop {
            match proto::read_client_frame(&mut read_half).await {
                Ok(Some(frame)) => {
                    if read_events
                        .send(ClientEvent::Frame { client_id, frame })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(None) | Err(_) => {
                    let _ = read_events
                        .send(ClientEvent::Disconnected { client_id })
                        .await;
                    break;
                }
            }
        }
    });

    let writer_handle = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if proto::write_shim_frame(&mut write_half, &frame)
                .await
                .is_err()
            {
                let _ = event_tx.send(ClientEvent::Disconnected { client_id }).await;
                break;
            }
        }
    });

    AttachedClient {
        id: client_id,
        out_tx,
        reader_handle,
        writer_handle,
    }
}
