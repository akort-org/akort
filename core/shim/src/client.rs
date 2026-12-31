#[cfg(unix)]
mod unix {
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    use tokio::net::UnixStream;
    use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

    use crate::proto::{self, ClientFrame, ShimFrame};
    use crate::{PROTOCOL_VERSION, ShimError};
    pub use crate::{StatusInfo, WelcomeInfo};

    #[derive(Debug)]
    pub struct ShimClient {
        stream: UnixStream,
    }

    #[derive(Debug)]
    pub struct ShimReader {
        reader: OwnedReadHalf,
    }

    #[derive(Debug)]
    pub struct ShimWriter {
        writer: OwnedWriteHalf,
    }

    impl ShimClient {
        pub async fn connect(
            socket: &Path,
            bind_token: &str,
        ) -> Result<(Self, WelcomeInfo), ShimError> {
            let mut stream = UnixStream::connect(socket).await?;
            proto::write_client_frame(
                &mut stream,
                &ClientFrame::Hello {
                    version: PROTOCOL_VERSION,
                    bind_token: bind_token.to_string(),
                },
            )
            .await?;
            match proto::read_shim_frame(&mut stream).await? {
                Some(ShimFrame::Welcome {
                    version,
                    mode,
                    shim_pid,
                    child_pid,
                    bind_token,
                    label,
                    acked_seq,
                    next_seq,
                    stdin_tags,
                    stdin_queued,
                    stdin_failed,
                    exited,
                }) => Ok((
                    Self { stream },
                    WelcomeInfo {
                        version,
                        mode,
                        shim_pid,
                        child_pid,
                        bind_token,
                        label,
                        acked_seq,
                        next_seq,
                        stdin_tags,
                        stdin_queued,
                        stdin_failed,
                        exited,
                    },
                )),
                Some(ShimFrame::Refused { reason }) => Err(ShimError::Refused(reason)),
                Some(other) => Err(ShimError::UnexpectedFrame(format!(
                    "expected Welcome or Refused, got {other:?}"
                ))),
                None => Err(ShimError::UnexpectedEof),
            }
        }

        pub async fn inspect(socket: &Path) -> Result<StatusInfo, ShimError> {
            let mut stream = UnixStream::connect(socket).await?;
            proto::write_client_frame(&mut stream, &ClientFrame::Inspect).await?;
            match proto::read_shim_frame(&mut stream).await? {
                Some(ShimFrame::Status {
                    version,
                    mode,
                    shim_pid,
                    child_pid,
                    child_alive,
                    attached,
                    bind_token,
                    label,
                    exited,
                }) => Ok(StatusInfo {
                    version,
                    mode,
                    shim_pid,
                    child_pid,
                    child_alive,
                    attached,
                    bind_token,
                    label,
                    exited,
                }),
                Some(ShimFrame::Refused { reason }) => Err(ShimError::Refused(reason)),
                Some(other) => Err(ShimError::UnexpectedFrame(format!(
                    "expected Status, got {other:?}"
                ))),
                None => Err(ShimError::UnexpectedEof),
            }
        }

        pub async fn admin_shutdown(socket: &Path) -> Result<(), ShimError> {
            let mut stream = UnixStream::connect(socket).await?;
            proto::write_client_frame(&mut stream, &ClientFrame::AdminShutdown).await?;
            loop {
                match proto::read_shim_frame(&mut stream).await {
                    Ok(None) | Ok(Some(ShimFrame::Exited { .. })) => return Ok(()),
                    Ok(Some(ShimFrame::Refused { reason })) => {
                        return Err(ShimError::Refused(reason));
                    }
                    Ok(Some(_)) => continue,
                    Err(ShimError::Io(err))
                        if matches!(
                            err.kind(),
                            ErrorKind::ConnectionReset
                                | ErrorKind::BrokenPipe
                                | ErrorKind::UnexpectedEof
                        ) =>
                    {
                        return Ok(());
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        pub async fn next(&mut self) -> Result<Option<ShimFrame>, ShimError> {
            proto::read_shim_frame(&mut self.stream).await
        }

        pub async fn send(&mut self, frame: &ClientFrame) -> Result<(), ShimError> {
            proto::write_client_frame(&mut self.stream, frame).await
        }

        pub fn split(self) -> (ShimReader, ShimWriter) {
            let (reader, writer) = self.stream.into_split();
            (ShimReader { reader }, ShimWriter { writer })
        }

        pub fn list(shims_dir: &Path) -> Result<Vec<PathBuf>, ShimError> {
            let entries = match std::fs::read_dir(shims_dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
                Err(err) => return Err(ShimError::Io(err)),
            };
            let mut sockets = Vec::new();
            for entry in entries {
                let path = entry?.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("sock") {
                    sockets.push(path);
                }
            }
            sockets.sort();
            Ok(sockets)
        }
    }

    impl ShimReader {
        pub async fn next(&mut self) -> Result<Option<ShimFrame>, ShimError> {
            proto::read_shim_frame(&mut self.reader).await
        }
    }

    impl ShimWriter {
        pub async fn send(&mut self, frame: &ClientFrame) -> Result<(), ShimError> {
            proto::write_client_frame(&mut self.writer, frame).await
        }
    }
}

#[cfg(unix)]
pub use unix::{ShimClient, ShimReader, ShimWriter, StatusInfo, WelcomeInfo};

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use tokio::net::UnixListener;

    use super::*;
    use crate::proto::{ClientFrame, ShimFrame, read_client_frame, write_shim_frame};
    use crate::{
        ExitStatusInfo, PROTOCOL_VERSION, ShimError, ShimId, StdinFailure, StdioMode, StreamKind,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "akort-shim-{prefix}-{}",
                &ShimId::new().as_str()[..8]
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn client_connect_inspect_split_and_admin_shutdown() {
        let dir = TempDir::new("client");
        let sock = dir.0.join("test.sock");
        let listener = UnixListener::bind(&sock).expect("bind unix socket");

        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s1).await.unwrap(),
                Some(ClientFrame::Inspect)
            );
            write_shim_frame(
                &mut s1,
                &ShimFrame::Status {
                    version: PROTOCOL_VERSION,
                    mode: StdioMode::Pipe,
                    shim_pid: 100,
                    child_pid: Some(101),
                    child_alive: true,
                    attached: false,
                    bind_token: "tok".to_string(),
                    label: "demo".to_string(),
                    exited: None,
                },
            )
            .await
            .unwrap();

            let (mut s2, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s2).await.unwrap(),
                Some(ClientFrame::Hello {
                    version: PROTOCOL_VERSION,
                    bind_token: "wrong".to_string(),
                })
            );
            write_shim_frame(
                &mut s2,
                &ShimFrame::Refused {
                    reason: "bad token".to_string(),
                },
            )
            .await
            .unwrap();

            let (mut s3, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s3).await.unwrap(),
                Some(ClientFrame::Hello {
                    version: PROTOCOL_VERSION,
                    bind_token: "tok".to_string(),
                })
            );
            write_shim_frame(
                &mut s3,
                &ShimFrame::Welcome {
                    version: PROTOCOL_VERSION,
                    mode: StdioMode::Pipe,
                    shim_pid: 100,
                    child_pid: Some(101),
                    bind_token: "tok".to_string(),
                    label: "demo".to_string(),
                    acked_seq: 0,
                    next_seq: 1,
                    stdin_tags: vec!["t1".to_string()],
                    stdin_queued: vec!["t2".to_string()],
                    stdin_failed: vec![StdinFailure {
                        tag: "t3".to_string(),
                        reason: "broken pipe".to_string(),
                    }],
                    exited: None,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                read_client_frame(&mut s3).await.unwrap(),
                Some(ClientFrame::Ack { seq: 1 })
            );
            write_shim_frame(
                &mut s3,
                &ShimFrame::Out {
                    seq: 1,
                    stream: StreamKind::Stdout,
                    more: false,
                    bytes: b"ok".to_vec(),
                },
            )
            .await
            .unwrap();

            let (mut s4, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s4).await.unwrap(),
                Some(ClientFrame::AdminShutdown)
            );
            write_shim_frame(
                &mut s4,
                &ShimFrame::Exited {
                    seq: 2,
                    exit: ExitStatusInfo {
                        code: Some(0),
                        signal: None,
                    },
                },
            )
            .await
            .unwrap();
        });

        let status = ShimClient::inspect(&sock).await.expect("inspect");
        assert_eq!(status.shim_pid, 100);
        assert_eq!(status.child_pid, Some(101));
        assert!(status.child_alive);
        assert!(!status.attached);

        let refused = ShimClient::connect(&sock, "wrong").await.unwrap_err();
        assert!(matches!(refused, ShimError::Refused(msg) if msg == "bad token"));

        let (client, welcome) = ShimClient::connect(&sock, "tok").await.expect("connect");
        assert_eq!(welcome.label, "demo");
        assert_eq!(welcome.stdin_tags, vec!["t1".to_string()]);
        assert_eq!(welcome.stdin_queued, vec!["t2".to_string()]);
        assert_eq!(welcome.stdin_failed[0].tag, "t3");
        assert_eq!(welcome.stdin_failed[0].reason, "broken pipe");
        let (mut reader, mut writer) = client.split();
        writer
            .send(&ClientFrame::Ack { seq: 1 })
            .await
            .expect("send ack");
        assert_eq!(
            reader.next().await.expect("read out"),
            Some(ShimFrame::Out {
                seq: 1,
                stream: StreamKind::Stdout,
                more: false,
                bytes: b"ok".to_vec(),
            })
        );

        ShimClient::admin_shutdown(&sock)
            .await
            .expect("admin shutdown");
        server.await.expect("server task");
    }

    #[test]
    fn client_list_filters_sock_files_and_handles_missing_dir() {
        let dir = TempDir::new("list");
        let missing = dir.0.join("does-not-exist");
        assert_eq!(
            ShimClient::list(&missing).expect("missing dir"),
            Vec::<PathBuf>::new()
        );

        let sock_b = dir.0.join("b.sock");
        let sock_a = dir.0.join("a.sock");
        let other = dir.0.join("notes.txt");
        let hidden = dir.0.join(".sock");
        std::fs::write(&sock_b, b"").unwrap();
        std::fs::write(&sock_a, b"").unwrap();
        std::fs::write(&other, b"").unwrap();
        std::fs::write(&hidden, b"").unwrap();

        assert_eq!(
            ShimClient::list(&dir.0).expect("list"),
            vec![sock_a, sock_b]
        );
    }
}
