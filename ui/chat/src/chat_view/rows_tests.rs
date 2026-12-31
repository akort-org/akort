//! The row map and the splices against a flat list with one entry per row.

use std::collections::BTreeMap;

use super::super::splice::{Alignment, hunks, shifted};
use super::super::test_rows::{Random, TestThread, id, text};
use super::*;

/// The whole conversation as plain data, by message ordinal.
struct Model {
    thread: TestThread,
    marks: BTreeMap<u64, Mark>,
    end: Vec<Extra>,
    tail: Vec<RowId>,
    has_older: bool,
    shows_unmarked: bool,
    made: usize,
}

impl Model {
    fn new() -> Self {
        Self {
            thread: TestThread::new(0),
            marks: BTreeMap::new(),
            end: Vec::new(),
            tail: Vec::new(),
            has_older: false,
            shows_unmarked: true,
            made: 0,
        }
    }

    fn extras(&mut self, random: &mut Random) -> Vec<Extra> {
        let count = random.below(4);
        let ids = self.made..self.made + count;
        self.made += count;
        ids.map(|ix| {
            let id = SharedString::from(ix.to_string());
            match random.below(3) {
                0 => RowId::Batch(id).into(),
                1 => RowId::Worker(id).into(),
                _ => Extra {
                    id: RowId::MoreWorkers(Some(id)),
                    hidden_workers: ix,
                },
            }
        })
        .collect()
    }

    fn mark_some(&mut self, random: &mut Random) {
        self.marks.retain(|_, _| !random.one_in(4));
        for _ in 0..random.below(6) {
            let Some(ordinal) = self.any(random) else {
                break;
            };
            let before = self.extras(random);
            self.made += 1;
            let worker = RowId::Worker(SharedString::from(format!("spawned-{}", self.made)));
            let item = match random.below(3) {
                0 => ItemRow::Shown,
                1 => ItemRow::As(worker),
                _ => ItemRow::Hidden,
            };
            self.marks.insert(ordinal, Mark { before, item });
        }
        self.end = self.extras(random);
    }

    fn any(&self, random: &mut Random) -> Option<u64> {
        let ordinals = &self.thread.ordinals;
        ordinals.get(random.below(ordinals.len())).copied()
    }

    /// One change of the store; true when the marks have to be built again.
    fn edit(&mut self, random: &mut Random) -> bool {
        let loaded = self.thread.ordinals.len();
        let new_text = |ordinal| text(&format!("New {ordinal}"));
        let mut is_rebuilt = false;
        for _ in 0..=random.below(3) {
            match random.below(9) {
                0 | 1 => self.thread.append(random.below(90), new_text),
                2 => self.thread.prepend(random.below(90), new_text),
                3 if loaded > 0 => {
                    self.thread
                        .trim(random.below(self.thread.ordinals.len().min(80)));
                    is_rebuilt = true;
                }
                4 => {
                    self.mark_some(random);
                    is_rebuilt = true;
                }
                5 if random.one_in(3) => {
                    let index = random.below(self.thread.ordinals.len());
                    self.thread.remove(index);
                    is_rebuilt = true;
                }
                6 => self.has_older = !self.has_older,
                7 => {
                    let sent = (0..random.below(3)).map(|ix| format!("request-{ix}"));
                    self.tail = sent.map(|id| RowId::Outgoing(id.into())).collect();
                }
                _ => {
                    if let Some(ordinal) = self.any(random) {
                        self.made += 1;
                        let item = text(&format!("Changed {}", self.made));
                        self.thread.put(ordinal, item);
                    }
                }
            }
        }
        let first = self.thread.ordinals.front().copied().unwrap_or(u64::MAX);
        self.marks.retain(|ordinal, _| *ordinal >= first);
        let ordinals = &self.thread.ordinals;
        self.marks
            .retain(|ordinal, _| ordinals.binary_search(ordinal).is_ok());
        is_rebuilt
    }

    fn sparse(&self, origin: i64) -> Sparse {
        let marks = self.marks.iter().map(|(ordinal, mark)| {
            let index = self.thread.ordinals.binary_search(ordinal).expect("loaded");
            (origin + as_key(index), mark.clone())
        });
        Sparse::new(self.shows_unmarked, marks, self.end.clone())
    }

    fn flat(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        if self.has_older {
            rows.push(Extra::from(RowId::Older).row());
        }
        for (index, ordinal) in self.thread.ordinals.iter().enumerate() {
            let own = RowId::Item(id(*ordinal).into());
            let mark = self.marks.get(ordinal);
            rows.extend(
                mark.into_iter()
                    .flat_map(|mark| &mark.before)
                    .map(Extra::row),
            );
            let shown = match mark.map(|mark| &mark.item) {
                None => self.shows_unmarked.then_some(own),
                Some(ItemRow::Shown) => Some(own),
                Some(ItemRow::As(id)) => Some(id.clone()),
                Some(ItemRow::Hidden) => None,
            };
            rows.extend(shown.map(|id| Row {
                id,
                item: Some(index),
                hidden_workers: 0,
            }));
        }
        rows.extend(self.end.iter().map(Extra::row));
        rows.extend(self.tail.iter().cloned().map(Extra::from).map(|e| e.row()));
        rows
    }
}

fn check(rows: &ChatRows, flat: &[Row], model: &Model) {
    assert_eq!(rows.len(), flat.len());
    assert_eq!(rows.row(flat.len()), None);
    for (position, row) in flat.iter().enumerate() {
        assert_eq!(rows.row(position).as_ref(), Some(row), "row at {position}");
        assert_eq!(rows.position_of(&row.id), Some(position), "{:?}", row.id);
    }
    let shown = |from: usize| {
        flat.iter()
            .filter(|r| r.item.is_some_and(|ix| ix >= from))
            .count()
    };
    for (index, ordinal) in model.thread.ordinals.iter().enumerate() {
        let item = RowId::Item(id(*ordinal).into());
        let expected = flat.iter().position(|row| row.item == Some(index));
        assert_eq!(rows.position_of(&item), expected, "message {index}");
        if index % 7 == 0 {
            assert_eq!(rows.map.shown_from(index), shown(index));
        }
    }
    let absent = RowId::Item("m-absent".into());
    assert_eq!(rows.position_of(&absent), None);
    assert_eq!(rows.position_of(&RowId::Worker("absent".into())), None);
}

/// Edits the old flat list as `ChatView` edits its list, and marks what has to be measured again.
fn check_splices(old: &ChatRows, new: &ChatRows, was: &[Row], is: &[Row], alignment: &Alignment) {
    let found = hunks(old, new, &alignment.runs);
    let mut list: Vec<Option<RowId>> = was.iter().map(|row| Some(row.id.clone())).collect();
    for hunk in found.iter().rev() {
        let fresh = std::iter::repeat_n(None, hunk.new.len());
        list.splice(hunk.old.clone(), fresh);
    }
    assert_eq!(list.len(), is.len());
    for (kept, row) in list.iter().zip(is) {
        assert!(
            kept.as_ref().is_none_or(|id| *id == row.id),
            "{kept:?} became {row:?}"
        );
    }
    for (position, row) in was.iter().enumerate() {
        if let Some(position) = shifted(position, &found) {
            assert_eq!(is[position].id, row.id);
        }
    }
    for (position, row) in is.iter().enumerate() {
        let Some((index, held)) = row.item.and_then(|ix| Some((ix, new.window.id(ix)?))) else {
            continue;
        };
        let before = old.window.index_of(held).and_then(|ix| old.window.row(ix));
        let is_changed =
            before.is_some_and(|row| !Arc::ptr_eq(row, new.window.row(index).unwrap()));
        let is_measured = alignment.changed.iter().any(|range| range.contains(&index));
        assert!(
            !is_changed || is_measured || list[position].is_none(),
            "message {index} changed"
        );
    }
}

#[test]
fn rows_and_splices_match_a_flat_list_under_random_edits() {
    let mut resets = 0;
    for seed in 0..60 {
        let mut random = Random::new(seed);
        let mut model = Model::new();
        model.shows_unmarked = seed % 4 != 0;
        let mut rows = ChatRows::default();
        rows.map.sparse = Arc::new(model.sparse(0));
        let mut flat = model.flat();
        for _ in 0..25 {
            let is_rebuilt = model.edit(&mut random);
            let window = model.thread.window();
            let diff = window.diff(&rows.window);
            let origin = match &diff {
                akort_client::WindowDiff::Reset => {
                    resets += 1;
                    0
                }
                akort_client::WindowDiff::Delta {
                    trimmed_front,
                    prepended,
                    ..
                } => rows.map.origin() + as_key(*trimmed_front) - as_key(*prepended),
            };
            let is_reset = matches!(diff, akort_client::WindowDiff::Reset);
            let sparse = if is_rebuilt || is_reset {
                Arc::new(model.sparse(origin))
            } else {
                Arc::clone(rows.map.sparse())
            };
            let alignment = Alignment::of(&rows.window, &window, &diff);
            let tail = model.tail.clone().into();
            let map = RowMap::new(window.len(), origin, model.has_older, sparse, tail);
            let next = ChatRows {
                window,
                map,
                ..ChatRows::default()
            };
            let next_flat = model.flat();
            check(&next, &next_flat, &model);
            check_splices(&rows, &next, &flat, &next_flat, &alignment);
            (rows, flat) = (next, next_flat);
        }
    }
    assert!(resets > 20, "only {resets} resets were covered");
}

#[test]
fn element_ids_differ_between_kinds_and_never_name_a_position() {
    let same = SharedString::from("x");
    let ids = [
        RowId::Item(same.clone()),
        RowId::Batch(same.clone()),
        RowId::Worker(same.clone()),
        RowId::MoreWorkers(Some(same.clone())),
        RowId::MoreWorkers(None),
        RowId::RouteSwitch(same.clone()),
        RowId::Outgoing(same.clone()),
        RowId::Older,
        RowId::Verification(same),
    ];
    let distinct: std::collections::HashSet<ElementId> =
        ids.iter().map(RowId::element_id).collect();
    assert_eq!(distinct.len(), ids.len());
}
