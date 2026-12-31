use super::*;

#[test]
fn parse_args_distinguishes_orphan_zero_from_omitted() {
    let base = [
        "run",
        "--socket",
        "/tmp/akort-test.sock",
        "--bind-token",
        "tok",
        "--label",
        "lbl",
        "--stdio",
        "pipe",
    ];

    let mut omitted: Vec<OsString> = base.iter().map(OsString::from).collect();
    omitted.extend(["--", "echo", "hi"].into_iter().map(OsString::from));
    let parsed = parse_args(&omitted).expect("parse omitted").unwrap();
    assert_eq!(parsed.orphan_timeout, None);
    assert_eq!(parsed.ring_bytes, DEFAULT_RING_BYTES);

    let mut zero: Vec<OsString> = base.iter().map(OsString::from).collect();
    zero.extend(
        [
            "--orphan-timeout-secs",
            "0",
            "--ring-bytes",
            "4096",
            "--",
            "echo",
        ]
        .into_iter()
        .map(OsString::from),
    );
    let parsed_zero = parse_args(&zero).expect("parse zero").unwrap();
    assert_eq!(parsed_zero.orphan_timeout, Some(Duration::ZERO));
    assert_eq!(parsed_zero.ring_bytes, 4096);
}

#[tokio::test]
async fn line_reader_splits_over_1mib_lines_with_more_flag() {
    let mut input = vec![b'a'; MAX_LINE_CHUNK_BYTES + 123];
    input.push(b'\n');
    input.extend_from_slice(b"short\n");
    let mut reader = LineReader::new(std::io::Cursor::new(input));

    let (c1, m1) = reader.next_chunk().await.unwrap().unwrap();
    assert_eq!(c1.len(), MAX_LINE_CHUNK_BYTES);
    assert!(m1);

    let (c2, m2) = reader.next_chunk().await.unwrap().unwrap();
    assert_eq!(c2.len(), 124);
    assert_eq!(c2.last(), Some(&b'\n'));
    assert!(!m2);

    let (c3, m3) = reader.next_chunk().await.unwrap().unwrap();
    assert_eq!(c3, b"short\n");
    assert!(!m3);

    assert!(reader.next_chunk().await.unwrap().is_none());
}

#[test]
fn ring_state_backpressure_admits_one_frame_when_empty_and_caps_stdin_tags() {
    let mut state = RingState::new(4);
    assert!(state.can_read_child_output());
    let f1 = state.push_out(StreamKind::Stdout, false, b"0123456789".to_vec());
    assert_eq!(f1.seq(), 1);
    assert!(!state.can_read_child_output());
    assert!(!state.ack(1));
    assert!(state.can_read_child_output());
    assert_eq!(state.ring_bytes_used, 0);

    for i in 0..300 {
        state.record_stdin_tag(format!("tag-{i}"));
    }
    assert_eq!(state.stdin_tags.len(), MAX_STDIN_TAGS);
    assert!(!state.has_stdin_tag("tag-0"));
    assert!(state.has_stdin_tag("tag-299"));
}

#[cfg(target_os = "linux")]
#[test]
fn read_proc_stat_parses_ppid_pgrp_and_start_time() {
    let pid = std::process::id();
    let (ppid, pgrp, start_time) = read_proc_stat(pid).expect("read_proc_stat for current process");
    assert!(ppid > 0);
    assert_eq!(pgrp, getpgrp().as_raw() as u32);
    assert!(start_time > 0);
}
