//! Random changes checked against a sorted map after every step.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use prost::Message;

use super::support::{IdRow, Prng, listed, random_item, replay, row, same_rows};
use crate::transcripts::edit::MERGE_ROWS;
use crate::transcripts::{ThreadSummary, ThreadWindow, Transcripts, WindowDiff, transcript_line};
use crate::v1::{TranscriptItem, transcript_item::Body};

const THREADS: [&str; 3] = ["a", "b", "c"];
const ORDINALS: usize = 400;

type Model = BTreeMap<String, TranscriptItem>;

fn of_thread(model: &Model, thread_id: &str) -> Vec<(String, TranscriptItem)> {
    let mut rows: Vec<_> = model
        .iter()
        .filter(|(_, item)| item.thread_id == thread_id)
        .map(|(id, item)| (id.clone(), item.clone()))
        .collect();
    rows.sort_by(|(a_id, a), (b_id, b)| (a.ordinal, a_id).cmp(&(b.ordinal, b_id)));
    rows
}

fn check_window(window: &ThreadWindow, expected: &[(String, TranscriptItem)]) {
    assert_eq!(window.len(), expected.len());
    assert!(window.ids().eq(expected.iter().map(|(id, _)| id)));
    assert!(
        window
            .rows()
            .map(|row| &**row)
            .eq(expected.iter().map(|(_, item)| item))
    );
    assert!(
        window
            .rows()
            .rev()
            .map(|row| &**row)
            .eq(expected.iter().rev().map(|(_, item)| item))
    );
    for (ix, (id, item)) in expected.iter().enumerate() {
        assert_eq!(window.index_of(id), Some(ix));
        assert_eq!(window.id(ix), Some(id));
        assert_eq!(window.row(ix).map(|row| &**row), Some(item));
    }
    assert_eq!(window.row(expected.len()), None);
    assert_eq!(window.id(expected.len()), None);

    let sizes: Vec<usize> = window.chunks().iter().map(|chunk| chunk.len()).collect();
    assert!(
        sizes.iter().all(|size| (1..=64).contains(size)),
        "{sizes:?}"
    );
    assert!(
        sizes.windows(2).all(|pair| pair[0] + pair[1] > MERGE_ROWS),
        "{sizes:?}"
    );
    for chunk in window.chunks() {
        assert_eq!(chunk.ids().len(), chunk.rows().len());
        let bytes: usize = chunk.rows().iter().map(|row| row.encoded_len()).sum();
        assert_eq!(chunk.encoded_bytes(), bytes);
    }

    let items = || expected.iter().map(|(_, item)| item);
    let bytes: usize = items().map(Message::encoded_len).sum();
    assert_eq!(window.encoded_bytes(), bytes);
    let latest_at = items()
        .filter_map(|item| item.occurred_at)
        .max_by_key(|at| (at.seconds, at.nanos));
    assert_eq!(window.latest_at(), latest_at);
    let latest_turn = items()
        .rev()
        .map(|item| item.turn_id.as_str())
        .find(|id| !id.is_empty());
    assert_eq!(window.latest_turn_id(), latest_turn);
    let latest_line = items().rev().find_map(transcript_line);
    assert_eq!(window.latest_line(), latest_line);
    let handoff = expected
        .iter()
        .rev()
        .find(|(_, item)| matches!(item.body, Some(Body::Handoff(_))));
    assert_eq!(
        window.latest_handoff().map(|(id, row)| (id, &**row)),
        handoff.map(|(id, item)| (id, item))
    );
    let tools = items()
        .filter(|item| matches!(item.body, Some(Body::Tool(_))))
        .count();
    assert_eq!(window.tool_count(), tools);

    let summary = ThreadSummary::from(window);
    assert_eq!(summary.latest_at(), latest_at);
    assert_eq!(summary.latest_line(), latest_line);
    assert_eq!(summary.latest_turn_id(), latest_turn);
    let newest = expected
        .last()
        .map(|(id, item)| (item.ordinal, id.as_str()));
    assert_eq!(summary.newest(), newest);
}

fn check(map: &Transcripts, model: &Model) {
    assert_eq!(map.len(), model.len());
    assert_eq!(map.is_empty(), model.is_empty());
    let mut all = Vec::new();
    for thread_id in THREADS {
        let expected = of_thread(model, thread_id);
        match map.thread(thread_id) {
            Some(window) => check_window(window, &expected),
            None => assert!(expected.is_empty()),
        }
        all.extend(expected);
    }
    for (id, item) in model {
        assert_eq!(map.get(id), Some(item));
    }
    assert!(map.iter().eq(all.iter().map(|(id, item)| (id, item))));
    assert!(map.keys().rev().eq(all.iter().rev().map(|(id, _)| id)));
    assert!(
        map.values()
            .rev()
            .eq(all.iter().rev().map(|(_, item)| item))
    );
}

/// Every window's diff turns its old rows into its new ones; returns how many were not a reset.
fn check_diffs(old: &Transcripts, new: &Transcripts) -> usize {
    let empty = Arc::new(ThreadWindow::default());
    let mut deltas = 0;
    for thread_id in THREADS {
        let old = old.thread(thread_id).unwrap_or(&empty);
        let new = new.thread(thread_id).unwrap_or(&empty);
        let diff = new.diff(old);
        let (old, new) = (listed(old), listed(new));
        assert!(same_rows(&replay(&diff, &old, &new), &new), "{diff:?}");
        deltas += usize::from(diff != WindowDiff::Reset);
    }
    deltas
}

fn pick(rng: &mut Prng, model: &Model) -> Option<String> {
    (!model.is_empty()).then(|| {
        let at = rng.below(model.len());
        model.keys().nth(at).expect("in range").clone()
    })
}

/// A contiguous run of ordinals with new, changed and unchanged rows of one thread.
fn page(rng: &mut Prng, model: &Model, thread_id: &str) -> Vec<IdRow> {
    let start = rng.below(ORDINALS);
    let held = of_thread(model, thread_id);
    (start..start + rng.below(150))
        .map(|ordinal| {
            let ordinal = ordinal as u64;
            let known = held.iter().find(|(_, item)| item.ordinal == ordinal);
            match known {
                Some((id, item)) if rng.below(2) == 0 => row(id, item.clone()),
                Some((id, _)) => row(id, random_item(rng, thread_id, ordinal)),
                None => {
                    let id = format!("{thread_id}-page-{ordinal}");
                    // A row of this name may sit at another ordinal: the page then moves it.
                    row(&id, random_item(rng, thread_id, ordinal))
                }
            }
        })
        .collect()
}

/// A page whose rows no other thread holds, as `change_thread` asks of its callers.
fn own_page(
    rng: &mut Prng,
    map: &mut Arc<Transcripts>,
    model: &mut Model,
    thread_id: &str,
) -> Vec<IdRow> {
    let page = page(rng, model, thread_id);
    for (id, _) in &page {
        if model
            .get(&**id)
            .is_some_and(|item| item.thread_id != thread_id)
        {
            Arc::make_mut(map).remove(id);
            model.remove(&**id);
        }
    }
    page
}

fn step(rng: &mut Prng, map: &mut Arc<Transcripts>, model: &mut Model, next_id: &mut usize) {
    let thread_id = THREADS[rng.below(THREADS.len())];
    match rng.below(13) {
        0..=2 => {
            // Mostly at the end, sometimes anywhere, often on a taken ordinal.
            let ordinal = if rng.below(3) == 0 {
                rng.below(ORDINALS)
            } else {
                *next_id
            };
            *next_id += 1;
            let id = format!("item-{next_id}");
            let item = random_item(rng, thread_id, ordinal as u64);
            assert_eq!(Arc::make_mut(map).insert(id.clone(), item.clone()), None);
            model.insert(id, item);
        }
        3..=4 => {
            // The same ordinal, another one, or another thread.
            let Some(id) = pick(rng, model) else { return };
            let held = &model[&id];
            let elsewhere = rng.below(ORDINALS) as u64;
            let item = match rng.below(3) {
                0 => random_item(rng, &held.thread_id, held.ordinal),
                1 => random_item(rng, &held.thread_id, elsewhere),
                _ => random_item(rng, thread_id, held.ordinal),
            };
            let previous = Arc::make_mut(map).insert(id.clone(), item.clone());
            assert_eq!(previous.as_deref(), model.insert(id, item).as_ref());
        }
        5 => {
            let Some(id) = pick(rng, model) else { return };
            let mut guard = Arc::make_mut(map).get_mut(&id).expect("held");
            guard.ordinal = rng.below(ORDINALS) as u64;
            guard.occurred_at = None;
            let item = (*guard).clone();
            drop(guard);
            model.insert(id, item);
        }
        6..=7 => {
            for _ in 0..rng.below(30) {
                let Some(id) = pick(rng, model) else { return };
                let removed = Arc::make_mut(map).remove(&id);
                assert_eq!(removed.as_deref(), model.remove(&id).as_ref());
            }
            assert_eq!(Arc::make_mut(map).remove("missing"), None);
        }
        8..=9 => {
            let page = own_page(rng, map, model, thread_id);
            let installed =
                Arc::make_mut(map).change_thread(thread_id, |window| window.install(page.clone()));
            if installed.is_none() {
                assert!(map.thread(thread_id).is_none());
                let window = Arc::new(ThreadWindow::from_rows(page.clone()));
                Arc::make_mut(map).insert_thread(thread_id, window);
            }
            model.extend(
                page.into_iter()
                    .map(|(id, item)| ((*id).clone(), (*item).clone())),
            );
        }
        10 => {
            let held = of_thread(model, thread_id);
            let keep = rng.below(held.len() + 20);
            let by_chunk = rng.below(2) == 0;
            let dropped = Arc::make_mut(map).change_thread(thread_id, |window| {
                if by_chunk {
                    window.drop_front_chunk()
                } else {
                    window.trim_front_to(keep)
                }
            });
            if !by_chunk {
                assert_eq!(dropped.unwrap_or(0), held.len().saturating_sub(keep));
            }
            for (id, _) in &held[..dropped.unwrap_or(0)] {
                model.remove(id);
            }
        }
        11 => {
            let residue = rng.below(10) as u64;
            let keep = |item: &TranscriptItem| item.ordinal % 10 != residue;
            Arc::make_mut(map).retain(|id, item| {
                assert_eq!(model.get(id), Some(item));
                keep(item)
            });
            model.retain(|_, item| keep(item));
        }
        _ if rng.below(2) == 0 => {
            let page = own_page(rng, map, model, thread_id);
            let replace = |window: &mut ThreadWindow| window.replace_all(page.clone());
            if Arc::make_mut(map)
                .change_thread(thread_id, replace)
                .is_some()
            {
                model.retain(|_, item| item.thread_id != thread_id);
                model.extend(
                    page.into_iter()
                        .map(|(id, item)| ((*id).clone(), (*item).clone())),
                );
            }
        }
        _ => {
            let rebuilt = Transcripts::from(model.clone());
            assert!(rebuilt.iter().eq(map.iter()));
            assert_eq!(rebuilt, model.clone().into_iter().collect());
            *map = Arc::new(rebuilt);
        }
    }
}

#[test]
fn random_changes_agree_with_a_sorted_map() {
    let mut deltas = 0;
    for seed in 1..=6 {
        let mut rng = Prng(seed);
        let mut map = Arc::new(Transcripts::default());
        let mut model = Model::new();
        let mut next_id = 0;
        let mut kept = Vec::new();
        for ix in 0..400 {
            let old = Arc::clone(&map);
            step(&mut rng, &mut map, &mut model, &mut next_id);
            check(&map, &model);
            deltas += check_diffs(&old, &map);
            if ix % 50 == 0 {
                kept.push((Arc::clone(&map), model.clone()));
            }
        }
        for (map, model) in &kept {
            check(map, model);
        }
    }
    assert!(deltas > 1000, "most diffs are exact: {deltas}");
}

#[test]
fn scattered_removals_leave_no_tiny_chunks() {
    let mut map: Transcripts = (0..2000)
        .map(|n| (format!("item-{n:04}"), super::support::text("a", n, "text")))
        .collect();
    let survivors: BTreeSet<String> = (0..2000)
        .step_by(40)
        .map(|n| format!("item-{n:04}"))
        .collect();
    map.retain(|id, _| survivors.contains(id));
    let window = map.thread("a").expect("resident");
    assert!(window.ids().eq(&survivors));
    assert!(
        window.chunks().len() <= 4,
        "{} chunks",
        window.chunks().len()
    );
}

#[test]
fn a_summary_follows_rows_without_a_window() {
    for seed in 1..=4 {
        let mut rng = Prng(seed);
        let mut window = ThreadWindow::default();
        let mut summary = ThreadSummary::default();
        for ordinal in 0..200 {
            // New rows arrive in any order; edits are covered below.
            let ordinal = (ordinal * 37) % 200;
            let (id, item) = row(
                &format!("item-{ordinal}"),
                random_item(&mut rng, "t", ordinal),
            );
            summary.observe(&id, &item);
            window.upsert(id, item);
            assert_eq!(summary, ThreadSummary::from(&window));
        }
    }
    let mut summary = ThreadSummary::default();
    let (id, first) = row("first", super::support::text("t", 1, "Str"));
    summary.observe(&id, &first);
    let mut silent = super::support::text("t", 2, "");
    silent.turn_id = "turn-2".to_owned();
    let (last_id, last) = row("last", silent);
    summary.observe(&last_id, &last);
    let (_, edited) = row("first", super::support::text("t", 1, "Streamed"));
    summary.observe(&id, &edited);
    assert_eq!(summary.latest_line().as_deref(), Some("Streamed"));
    assert_eq!(summary.latest_turn_id(), Some("turn-2"));
    assert_eq!(summary.newest(), Some((2, "last")));
    let (_, emptied) = row("first", super::support::text("t", 1, " "));
    summary.observe(&id, &emptied);
    assert_eq!(summary.latest_line(), None);
}
