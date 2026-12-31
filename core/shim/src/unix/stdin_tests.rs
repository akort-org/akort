use super::*;

fn port() -> (StdinPort, mpsc::UnboundedReceiver<StdinWrite>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (StdinPort::new(Some(tx), STDIN_CLOSED), rx)
}

fn written(tag: &str) -> StdinResult {
    StdinResult {
        tag: tag.to_string(),
        outcome: Ok(()),
    }
}

fn ack(tag: &str, duplicate: bool) -> ShimFrame {
    ShimFrame::StdinAck {
        tag: tag.to_string(),
        duplicate,
    }
}

fn error(tag: &str, reason: &str) -> ShimFrame {
    ShimFrame::StdinError {
        tag: tag.to_string(),
        reason: reason.to_string(),
    }
}

#[test]
fn a_repeated_queued_tag_is_written_once_and_acknowledged_once_written() {
    let (mut port, mut writes) = port();
    assert_eq!(port.accept("a".into(), b"1".to_vec()), None);
    assert_eq!(port.accept("a".into(), b"1".to_vec()), None);
    assert_eq!(port.queued(), ["a"]);
    assert!(port.written().is_empty());

    assert_eq!(writes.try_recv().unwrap().tag, "a");
    assert!(writes.try_recv().is_err());

    assert_eq!(port.finish(written("a")), [ack("a", false)]);
    assert!(port.queued().is_empty());
    assert_eq!(port.written(), ["a"]);
    assert_eq!(port.accept("a".into(), b"1".to_vec()), Some(ack("a", true)));
    assert!(writes.try_recv().is_err());
}

#[test]
fn only_written_tags_are_evicted_at_the_limit() {
    let (mut port, _writes) = port();
    let total = MAX_STDIN_TAGS * 2 + 10;
    for i in 0..total {
        assert_eq!(port.accept(format!("t{i}"), Vec::new()), None);
    }
    assert_eq!(port.queued().len(), total);

    let finished = MAX_STDIN_TAGS + 5;
    for i in 0..finished {
        port.finish(written(&format!("t{i}")));
    }
    let kept = port.written();
    assert_eq!(kept.len(), MAX_STDIN_TAGS);
    assert_eq!(kept[0], "t5");
    assert_eq!(port.queued().len(), total - finished);
    assert_eq!(port.queued()[0], format!("t{finished}"));
}

#[test]
fn control_tags_never_evict_the_tag_of_a_turn() {
    let (mut port, _writes) = port();
    let replies = (0..MAX_STDIN_TAGS * 2).map(|i| format!("__akort_permission:{i}"));
    for tag in std::iter::once("turn".to_string()).chain(replies) {
        assert_eq!(port.accept(tag.clone(), Vec::new()), None);
        port.finish(written(&tag));
    }
    let kept = port.written();
    assert_eq!(kept.len(), MAX_STDIN_TAGS);
    assert_eq!(kept[0], "turn");
    let last = format!("__akort_permission:{}", MAX_STDIN_TAGS * 2 - 1);
    assert_eq!(kept.last(), Some(&last));
}

#[test]
fn a_failed_write_fails_everything_behind_it_for_good() {
    let (mut port, _writes) = port();
    for tag in ["ok", "bad", "next", "last"] {
        assert_eq!(port.accept(tag.into(), Vec::new()), None);
    }
    port.finish(written("ok"));

    let told = port.finish(StdinResult {
        tag: "bad".into(),
        outcome: Err("broken pipe".into()),
    });
    let expected = [
        error("bad", "broken pipe"),
        error("next", STDIN_CLOSED),
        error("last", STDIN_CLOSED),
    ];
    assert_eq!(told, expected);
    assert!(port.queued().is_empty());
    assert_eq!(port.written(), ["ok"]);

    for repeated in &expected {
        let ShimFrame::StdinError { tag, .. } = repeated else {
            unreachable!()
        };
        assert_eq!(
            port.accept(tag.clone(), Vec::new()).as_ref(),
            Some(repeated)
        );
    }
    assert_eq!(
        port.accept("new".into(), Vec::new()),
        Some(error("new", STDIN_CLOSED))
    );
    assert_eq!(port.failed().len(), expected.len());
}

#[test]
fn closing_input_keeps_the_writes_already_queued() {
    let (mut port, mut writes) = port();
    assert_eq!(port.accept("a".into(), Vec::new()), None);
    port.close();
    assert_eq!(
        port.accept("b".into(), Vec::new()),
        Some(error("b", STDIN_CLOSED))
    );
    assert_eq!(writes.try_recv().unwrap().tag, "a");
    assert_eq!(port.accept("a".into(), Vec::new()), None);
    assert_eq!(port.finish(written("a")), [ack("a", false)]);
}

#[test]
fn input_sent_to_a_stopped_writer_is_refused_and_not_listed() {
    let (mut port, writes) = port();
    assert_eq!(port.accept("bad".into(), Vec::new()), None);
    drop(writes);
    assert_eq!(
        port.accept("late".into(), Vec::new()),
        Some(error("late", STDIN_CLOSED))
    );
    assert_eq!(port.queued(), ["bad"]);
    let told = port.finish(StdinResult {
        tag: "bad".into(),
        outcome: Err("broken pipe".into()),
    });
    assert_eq!(told, [error("bad", "broken pipe")]);
}
