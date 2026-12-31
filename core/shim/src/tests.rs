use super::*;
use crate::proto::{
    decode_client_frame, decode_shim_frame, encode_client_frame, encode_shim_frame,
    read_client_frame, read_shim_frame, write_client_frame, write_shim_frame,
};

#[tokio::test]
async fn frame_round_trips_every_tag() {
    let client_frames = vec![
        ClientFrame::Inspect,
        ClientFrame::AdminShutdown,
        ClientFrame::Hello {
            version: PROTOCOL_VERSION,
            bind_token: "tok-0123456789abcdef".to_string(),
        },
        ClientFrame::Stdin {
            tag: "turn-42".to_string(),
            bytes: b"{\"jsonrpc\":\"2.0\"}\n".to_vec(),
        },
        ClientFrame::CloseStdin,
        ClientFrame::Signal {
            kind: SignalKind::Term,
        },
        ClientFrame::Signal {
            kind: SignalKind::Int,
        },
        ClientFrame::Signal {
            kind: SignalKind::Kill,
        },
        ClientFrame::Ack { seq: 99_001 },
        ClientFrame::Shutdown,
    ];

    for frame in &client_frames {
        let encoded = encode_client_frame(frame).expect("encode client frame");
        let decoded = decode_client_frame(&encoded).expect("decode client frame");
        assert_eq!(&decoded, frame);

        let (mut writer, mut reader) = tokio::io::duplex(4096);
        write_client_frame(&mut writer, frame)
            .await
            .expect("write client frame");
        drop(writer);
        let streamed = read_client_frame(&mut reader)
            .await
            .expect("read client frame");
        assert_eq!(streamed.as_ref(), Some(frame));
        assert_eq!(
            read_client_frame(&mut reader)
                .await
                .expect("clean eof after client frame"),
            None
        );
    }

    let shim_frames = vec![
        ShimFrame::Status {
            version: PROTOCOL_VERSION,
            mode: StdioMode::Pipe,
            shim_pid: 1234,
            child_pid: Some(5678),
            child_alive: true,
            attached: false,
            bind_token: "bind-tok".to_string(),
            label: "agent:alpha".to_string(),
            exited: None,
        },
        ShimFrame::Status {
            version: PROTOCOL_VERSION,
            mode: StdioMode::Inherit,
            shim_pid: 1234,
            child_pid: None,
            child_alive: false,
            attached: true,
            bind_token: String::new(),
            label: String::new(),
            exited: Some(ExitStatusInfo {
                code: None,
                signal: Some(15),
            }),
        },
        ShimFrame::Welcome {
            version: PROTOCOL_VERSION,
            mode: StdioMode::Pipe,
            shim_pid: 42,
            child_pid: Some(43),
            bind_token: "bind-tok".to_string(),
            label: "worker-1".to_string(),
            acked_seq: 10,
            next_seq: 25,
            stdin_tags: vec!["tag-1".to_string(), "tag-2".to_string()],
            stdin_queued: vec!["tag-3".to_string()],
            stdin_failed: vec![
                StdinFailure {
                    tag: "tag-4".to_string(),
                    reason: "broken pipe".to_string(),
                },
                StdinFailure {
                    tag: "tag-5".to_string(),
                    reason: STDIN_CLOSED.to_string(),
                },
            ],
            exited: Some(ExitStatusInfo {
                code: Some(0),
                signal: None,
            }),
        },
        ShimFrame::Out {
            seq: 11,
            stream: StreamKind::Stdout,
            more: true,
            bytes: b"hello".to_vec(),
        },
        ShimFrame::Out {
            seq: 12,
            stream: StreamKind::Stderr,
            more: false,
            bytes: Vec::new(),
        },
        ShimFrame::Exited {
            seq: 13,
            exit: ExitStatusInfo {
                code: Some(137),
                signal: Some(9),
            },
        },
        ShimFrame::StdinAck {
            tag: "tag-1".to_string(),
            duplicate: true,
        },
        ShimFrame::StdinError {
            tag: "tag-2".to_string(),
            reason: "stdin closed".to_string(),
        },
        ShimFrame::Refused {
            reason: "invalid bind token".to_string(),
        },
    ];

    for frame in &shim_frames {
        let encoded = encode_shim_frame(frame).expect("encode shim frame");
        let decoded = decode_shim_frame(&encoded).expect("decode shim frame");
        assert_eq!(&decoded, frame);

        let (mut writer, mut reader) = tokio::io::duplex(4096);
        write_shim_frame(&mut writer, frame)
            .await
            .expect("write shim frame");
        drop(writer);
        let streamed = read_shim_frame(&mut reader).await.expect("read shim frame");
        assert_eq!(streamed.as_ref(), Some(frame));
        assert_eq!(
            read_shim_frame(&mut reader)
                .await
                .expect("clean eof after shim frame"),
            None
        );
    }
}

#[tokio::test]
async fn decode_rejects_oversized_and_unknown_tags() {
    let oversized = vec![0x01u8; MAX_FRAME + 1];
    assert!(matches!(
        decode_client_frame(&oversized),
        Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
    ));
    assert!(matches!(
        decode_shim_frame(&oversized),
        Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
    ));

    let too_big_frame = ClientFrame::Stdin {
        tag: "big".to_string(),
        bytes: vec![0u8; MAX_FRAME],
    };
    assert!(matches!(
        encode_client_frame(&too_big_frame),
        Err(ShimError::FrameTooLarge { .. })
    ));

    let oversized_hdr = ((MAX_FRAME as u32) + 1).to_le_bytes();
    let mut cursor = std::io::Cursor::new(oversized_hdr);
    assert!(matches!(
        read_client_frame(&mut cursor).await,
        Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
    ));
    let mut cursor = std::io::Cursor::new(oversized_hdr);
    assert!(matches!(
        read_shim_frame(&mut cursor).await,
        Err(ShimError::FrameTooLarge { len }) if len == MAX_FRAME + 1
    ));

    assert!(matches!(
        decode_client_frame(&[0xFF]),
        Err(ShimError::UnknownFrameTag(0xFF))
    ));
    assert!(matches!(
        decode_shim_frame(&[0x01]),
        Err(ShimError::UnknownFrameTag(0x01))
    ));
    assert!(matches!(
        decode_client_frame(&[0x81]),
        Err(ShimError::UnknownFrameTag(0x81))
    ));
    assert!(matches!(
        decode_client_frame(&[]),
        Err(ShimError::MalformedFrame(_))
    ));

    let mut with_trailing = encode_client_frame(&ClientFrame::Inspect).unwrap();
    with_trailing.push(0x00);
    assert!(matches!(
        decode_client_frame(&with_trailing),
        Err(ShimError::MalformedFrame(_))
    ));

    let mut shim_trailing = encode_shim_frame(&ShimFrame::Refused {
        reason: "nope".to_string(),
    })
    .unwrap();
    shim_trailing.push(0xAA);
    assert!(matches!(
        decode_shim_frame(&shim_trailing),
        Err(ShimError::MalformedFrame(_))
    ));

    let mut partial_hdr = std::io::Cursor::new([0x01u8, 0x00]);
    assert!(matches!(
        read_client_frame(&mut partial_hdr).await,
        Err(ShimError::UnexpectedEof)
    ));
}

#[test]
fn shim_uri_round_trips_and_rejects_paths() {
    let id = ShimId::new();
    assert_eq!(id.as_str().len(), 32);
    let uri = shim_uri(&id);
    assert_eq!(uri, format!("akort-shim:{id}"));
    assert_eq!(parse_shim_uri(&uri).unwrap(), id);

    let fixed = "0123456789abcdef0123456789abcdef";
    assert_eq!(
        parse_shim_uri(&format!("akort-shim:{fixed}"))
            .unwrap()
            .as_str(),
        fixed
    );

    let rejected = [
        "",
        "akort-shim:",
        "akort-shim:0123456789ABCDEF0123456789ABCDEF",
        "akort-shim:0123456789abcdef",
        "akort-shim:0123456789abcdef0123456789abcdef0",
        "akort-shim:../0123456789abcdef0123456789abcd",
        "akort-shim:0123456789abcdef/0123456789abcde",
        "akort-shim:0123456789abcdef\\0123456789abcde",
        "/tmp/shims/0123456789abcdef0123456789abcdef.sock",
        "file:///tmp/0123456789abcdef0123456789abcdef",
        "akort-shim:..0123456789abcdef0123456789abcd",
        "other:0123456789abcdef0123456789abcdef",
    ];
    for bad in rejected {
        assert!(
            matches!(parse_shim_uri(bad), Err(ShimError::InvalidShimUri(_))),
            "expected InvalidShimUri for {bad:?}"
        );
    }
}

#[test]
fn socket_path_refuses_over_sun_len() {
    let id = ShimId::parse("0123456789abcdef0123456789abcdef").unwrap();
    // Suffix appended to state_dir is "/shims/<32 hex>.sock" = 1 + 5 + 1 + 32 + 5 = 44 bytes.
    let suffix_len = 1 + SHIMS_DIR.len() + 1 + 32 + 5;
    let max_state_len = MAX_SUN_PATH_BYTES - suffix_len;

    let ok_dir = format!("/{}", "a".repeat(max_state_len - 1));
    let ok_path = socket_path(Path::new(&ok_dir), &id).expect("103-byte socket path allowed");
    assert_eq!(
        ok_path.as_os_str().as_encoded_bytes().len(),
        MAX_SUN_PATH_BYTES
    );

    let too_long_dir = format!("/{}", "a".repeat(max_state_len));
    let err = socket_path(Path::new(&too_long_dir), &id).unwrap_err();
    assert!(matches!(
        err,
        ShimError::SocketPathTooLong {
            len,
            ..
        } if len == MAX_SUN_PATH_BYTES + 1
    ));
}

#[test]
fn command_argv_is_stable() {
    let full = ShimCommand {
        binary: PathBuf::from("/usr/local/bin/akort-shim"),
        socket: PathBuf::from("/tmp/akort/shims/abc.sock"),
        bind_token: "secret-token".to_string(),
        label: "sess-1".to_string(),
        stdio: StdioMode::Pipe,
        orphan_timeout: Some(DEFAULT_ORPHAN_TIMEOUT),
        ring_bytes: DEFAULT_RING_BYTES,
        stderr_log: Some(PathBuf::from("/tmp/akort/shim.err")),
    };
    let expected_full: Vec<OsString> = [
        "/usr/local/bin/akort-shim",
        "run",
        "--socket",
        "/tmp/akort/shims/abc.sock",
        "--bind-token",
        "secret-token",
        "--label",
        "sess-1",
        "--stdio",
        "pipe",
        "--orphan-timeout-secs",
        "1800",
        "--ring-bytes",
        "33554432",
        "--stderr-log",
        "/tmp/akort/shim.err",
        "--",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(full.argv(), expected_full);

    let minimal = ShimCommand {
        binary: PathBuf::from("akort-shim"),
        socket: PathBuf::from("/tmp/s.sock"),
        bind_token: "tok".to_string(),
        label: "lbl".to_string(),
        stdio: StdioMode::Inherit,
        orphan_timeout: None,
        ring_bytes: 1024,
        stderr_log: None,
    };
    let expected_minimal: Vec<OsString> = [
        "akort-shim",
        "run",
        "--socket",
        "/tmp/s.sock",
        "--bind-token",
        "tok",
        "--label",
        "lbl",
        "--stdio",
        "inherit",
        "--ring-bytes",
        "1024",
        "--",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    assert_eq!(minimal.argv(), expected_minimal);
}

#[test]
fn ct_eq_token_matches_and_rejects_different_lengths() {
    assert!(ct_eq_token("", ""));
    assert!(ct_eq_token("abc123", "abc123"));
    assert!(!ct_eq_token("abc123", "abc124"));
    assert!(!ct_eq_token("abc123", "abc12"));
    assert!(!ct_eq_token("abc12", "abc123"));
    assert!(!ct_eq_token("", "a"));
    assert!(!ct_eq_token("a", ""));
}
