use std::sync::Arc;

use super::support::{listed, replay, row, rows, same_rows, text};
use crate::transcripts::{ThreadWindow, WindowDiff};

fn window() -> ThreadWindow {
    ThreadWindow::from_rows(rows(1000..1200))
}

/// Changes a copy of the window and returns the diff, once it is known to replay.
fn after<R>(change: impl FnOnce(&mut ThreadWindow) -> R) -> WindowDiff {
    let old = window();
    let mut new = old.clone();
    change(&mut new);
    let diff = new.diff(&old);
    assert!(same_rows(
        &replay(&diff, &listed(&old), &listed(&new)),
        &listed(&new)
    ));
    diff
}

fn delta(
    trimmed_front: usize,
    prepended: usize,
    appended: usize,
    changed: &[std::ops::Range<usize>],
) -> WindowDiff {
    WindowDiff::Delta {
        trimmed_front,
        prepended,
        appended,
        changed: changed.to_vec(),
    }
}

fn edit(window: &mut ThreadWindow, ordinal: u64) {
    let (id, item) = row(&format!("item-{ordinal}"), text("t", ordinal, "edited"));
    window.upsert(id, item);
}

#[test]
fn each_kind_of_change_is_exact() {
    assert_eq!(after(|_| {}), delta(0, 0, 0, &[]));
    assert!(after(|_| {}).is_unchanged());
    assert_eq!(after(|w| w.install(rows(1200..1203))), delta(0, 0, 3, &[]));
    assert_eq!(
        after(|w| w.install(rows(1200..1400))),
        delta(0, 0, 200, &[])
    );
    assert_eq!(after(|w| w.install(rows(950..1000))), delta(0, 50, 0, &[]));
    assert_eq!(after(|w| w.trim_front_to(130)), delta(70, 0, 0, &[]));
    assert_eq!(after(|w| w.drop_front_chunk()), delta(50, 0, 0, &[]));
    assert_eq!(after(|w| w.trim_front_to(0)), delta(200, 0, 0, &[]));
    let edits = after(|w| {
        for ordinal in [1000, 1049, 1050, 1051, 1199] {
            edit(w, ordinal);
        }
    });
    assert_eq!(edits, delta(0, 0, 0, &[0..1, 49..52, 199..200]));
}

#[test]
fn a_page_that_repeats_held_rows_changes_only_what_differs() {
    assert_eq!(after(|w| w.install(rows(1150..1210))), delta(0, 0, 10, &[]));
    assert_eq!(
        after(|w| w.replace_all(rows(1000..1200))),
        delta(0, 0, 0, &[])
    );
    assert_eq!(
        after(|w| w.replace_all(rows(1100..1250))),
        delta(100, 0, 50, &[])
    );
}

#[test]
fn changes_combine_when_chunk_boundaries_shift() {
    let combined = after(|w| {
        w.trim_front_to(177);
        w.install(rows(900..903));
        edit(w, 1100);
        edit(w, 1150);
        w.install(rows(1200..1290));
    });
    assert_eq!(combined, delta(23, 3, 90, &[80..81, 130..131]));
    // An inserted and removed row leaves a split chunk with the same rows.
    let split = after(|w| {
        w.install(rows(1200..1256));
        for n in 0..20 {
            let (id, item) = row(&format!("between-{n:02}"), text("t", 1100, "between"));
            w.upsert(id, item);
        }
        for n in 0..20 {
            w.remove(&format!("between-{n:02}"));
        }
    });
    assert_eq!(split, delta(0, 0, 56, &[]));
}

#[test]
fn what_the_form_cannot_say_is_a_reset() {
    let reset = WindowDiff::Reset;
    assert_eq!(after(|w| w.remove("item-1100")), reset);
    assert_eq!(after(|w| w.remove("item-1199")), reset);
    assert_eq!(after(|w| w.replace_all(rows(0..50))), reset);
    let insert = |w: &mut ThreadWindow| {
        let (id, item) = row("between", text("t", 1100, "between"));
        w.upsert(id, item);
    };
    assert_eq!(after(insert), reset);
    let reorder = |w: &mut ThreadWindow| {
        let (id, item) = row("item-1010", text("t", 1500, "moved"));
        w.upsert(id, item);
    };
    assert_eq!(after(reorder), reset);
}

#[test]
fn empty_windows_have_exact_diffs() {
    let (empty, full) = (ThreadWindow::default(), window());
    assert_eq!(full.diff(&empty), delta(0, 0, 200, &[]));
    assert_eq!(empty.diff(&full), delta(200, 0, 0, &[]));
    assert!(empty.diff(&empty).is_unchanged());
}

#[test]
fn a_prepended_page_keeps_the_chunks_after_it() {
    let old = window();
    let mut new = old.clone();
    new.install(rows(950..1000));
    let kept = &new.chunks()[1..];
    assert_eq!(kept.len(), old.chunks().len());
    assert!(
        kept.iter()
            .zip(old.chunks())
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );
}
