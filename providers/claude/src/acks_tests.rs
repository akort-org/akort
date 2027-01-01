//! Which output positions are acknowledged while some of claude's lines are unwritten.

use super::acks::{AckWindow, UNACKED_LIMIT};

const LIMIT: usize = 100;

/// One whole line of `bytes`; the position to acknowledge after it.
fn line(acks: &mut AckWindow, seq: u64, bytes: usize, written: bool) -> Option<u64> {
    acks.stdout(seq, bytes);
    acks.handled(seq, written);
    acks.take_due()
}

#[test]
fn below_the_limit_nothing_unwritten_is_acknowledged() {
    let mut acks = AckWindow::new(LIMIT);
    assert_eq!(line(&mut acks, 1, 10, true), Some(1));
    for seq in 2..=10 {
        assert_eq!(line(&mut acks, seq, 10, false), None, "{seq}");
        assert!(!acks.is_full(), "{seq}");
    }
    acks.stderr(11, 5, false);
    assert_eq!(
        acks.take_due(),
        None,
        "stderr does not pass an unwritten line"
    );
    assert_eq!(line(&mut acks, 12, 10, true), Some(12), "all at once");
}

#[test]
fn a_full_window_gives_up_its_lines_and_reports_that_once() {
    let mut acks = AckWindow::new(LIMIT);
    let mut reports = 0;
    let mut acknowledged = Vec::new();
    for seq in 1..=30 {
        acks.stdout(seq, 10);
        acks.handled(seq, false);
        if acks.is_full() && acks.release() {
            reports += 1;
        }
        acknowledged.extend(acks.take_due());
    }
    assert_eq!(acknowledged, [10, 20, 30]);
    assert_eq!(reports, 1);
    assert_eq!(line(&mut acks, 31, 10, true), Some(31));
    for seq in 32..=41 {
        acks.stdout(seq, 10);
        acks.handled(seq, false);
    }
    assert!(
        acks.is_full() && acks.release(),
        "a later turn reports again"
    );
}

#[test]
fn the_parts_of_one_very_large_line_fill_the_window() {
    let mut acks = AckWindow::new(LIMIT);
    assert_eq!(line(&mut acks, 1, 40, false), None);
    acks.stdout(2, 50);
    assert!(!acks.is_full());
    acks.stdout(3, 50);
    assert!(acks.is_full(), "before the line is complete");
    assert!(acks.release());
    assert_eq!(acks.take_due(), Some(1), "the open line is kept");
    acks.stdout(4, 50);
    assert!(!acks.is_full(), "no unwritten line is left to give up");
}

#[test]
fn acknowledgments_stop_once_per_stretch() {
    let mut acks = AckWindow::new(LIMIT);
    acks.stdout(1, 1);
    assert!(acks.handled(1, false));
    acks.stdout(2, 1);
    assert!(!acks.handled(2, false));
    acks.stdout(3, 1);
    assert!(!acks.handled(3, true));
    acks.stdout(4, 1);
    assert!(acks.handled(4, false));
}

#[test]
fn the_limit_is_reached_before_the_shim_stops_reading() {
    let mut acks = AckWindow::new(UNACKED_LIMIT);
    acks.stdout(1, 1);
    acks.handled(1, false);
    acks.stdout(2, akort_shim::DEFAULT_RING_BYTES - 1);
    acks.handled(2, false);
    assert!(acks.is_full());
}

#[test]
fn a_refused_release_keeps_the_window_full_and_is_reported_once() {
    let mut acks = AckWindow::new(LIMIT);
    acks.stdout(1, 100);
    acks.handled(1, false);
    for attempt in 0..3 {
        assert!(acks.is_full());
        assert_eq!(acks.release_refused(), attempt == 0);
        assert_eq!(acks.take_due(), None);
    }
    assert!(acks.release());
    assert_eq!(acks.take_due(), Some(1));
    assert_eq!(line(&mut acks, 2, 1, true), Some(2));
    acks.stdout(3, 100);
    acks.handled(3, false);
    assert!(acks.release_refused(), "a later stretch reports again");
}
