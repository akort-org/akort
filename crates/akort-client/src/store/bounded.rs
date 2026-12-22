use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::StoreSnapshot;
use crate::{ClientError, v1};

/// A Wave 4 SQL-backed row: its map key, revision, residency cap, byte budget and wire validator.
pub(super) trait BoundedRow: Clone + PartialEq {
    type Key: Ord + Clone;
    const KIND: &'static str;
    const MAX_ROWS: usize;
    const MAX_ROW_BYTES: usize;
    fn row_key(&self) -> Option<Self::Key>;
    fn row_revision(&self) -> u64;
    fn row_bytes(&self) -> usize;
    fn validate_row(&self) -> Result<(), ClientError>;
}

/// The one admission check for a Wave 4 row: map key, wire validator, then in-memory byte budget.
pub(super) fn check_row<T: BoundedRow>(row: &T) -> Result<(), ClientError> {
    if row.row_key().is_none() {
        return Err(ClientError::InvalidArgument(format!(
            "{} missing key",
            T::KIND
        )));
    }
    row.validate_row()?;
    let bytes = row.row_bytes();
    if bytes > T::MAX_ROW_BYTES {
        return Err(ClientError::InvalidArgument(format!(
            "{} row is {bytes} bytes; maximum is {}",
            T::KIND,
            T::MAX_ROW_BYTES
        )));
    }
    Ok(())
}

fn insert_capped<T: BoundedRow>(rows: &mut BTreeMap<T::Key, T>, key: T::Key, row: T) {
    if !rows.contains_key(&key) {
        while rows.len() >= T::MAX_ROWS {
            rows.pop_first();
        }
    }
    rows.insert(key, row);
}

/// Inserts an admitted row; keyless, stale and unchanged rows leave the shared `Arc` untouched.
pub(super) fn upsert_admitted<T: BoundedRow>(map: &mut Arc<BTreeMap<T::Key, T>>, row: T) {
    let Some(key) = row.row_key() else { return };
    match map.get(&key) {
        Some(current) if current.row_revision() > row.row_revision() || *current == row => return,
        _ => {}
    }
    insert_capped(Arc::make_mut(map), key, row);
}

pub(super) fn upsert_bounded<T: BoundedRow>(
    map: &mut Arc<BTreeMap<T::Key, T>>,
    row: T,
) -> Result<(), ClientError> {
    check_row(&row)?;
    upsert_admitted(map, row);
    Ok(())
}

pub(super) fn collect_rows<T: BoundedRow>(rows: Vec<T>) -> BTreeMap<T::Key, T> {
    let mut next: BTreeMap<T::Key, T> = BTreeMap::new();
    for row in rows {
        let Some(key) = row.row_key() else { continue };
        if next
            .get(&key)
            .is_some_and(|current| current.row_revision() > row.row_revision())
        {
            continue;
        }
        insert_capped(&mut next, key, row);
    }
    next
}

/// Keeps a cached row whose revision is strictly newer than the listed one, so a listing never regresses a delta.
pub(super) fn keep_newer<T: BoundedRow>(
    current: &BTreeMap<T::Key, T>,
    next: &mut BTreeMap<T::Key, T>,
) {
    for (key, row) in next.iter_mut() {
        if let Some(existing) = current.get(key)
            && existing.row_revision() > row.row_revision()
        {
            *row = existing.clone();
        }
    }
}

/// Installs an authoritative, already-admitted listing so rows the server dropped do not linger.
pub(super) fn replace_admitted<T: BoundedRow>(map: &mut Arc<BTreeMap<T::Key, T>>, rows: Vec<T>) {
    let mut next = collect_rows(rows);
    keep_newer(map, &mut next);
    if **map != next {
        *map = Arc::new(next);
    }
}

/// Replaces only the rows matching `in_subset` (one manifest's items, one PR's guide).
pub(super) fn replace_subset_admitted<T: BoundedRow>(
    map: &mut Arc<BTreeMap<T::Key, T>>,
    in_subset: impl Fn(&T) -> bool,
    rows: Vec<T>,
) {
    let mut next = collect_rows(rows);
    keep_newer(map, &mut next);
    let unchanged = map.values().filter(|row| in_subset(row)).count() == next.len()
        && next.iter().all(|(key, row)| map.get(key) == Some(row));
    if unchanged {
        return;
    }
    let rows = Arc::make_mut(map);
    rows.retain(|_, row| !in_subset(row));
    for (key, row) in next {
        insert_capped(rows, key, row);
    }
}

pub(super) type RowMap<T> = Arc<BTreeMap<<T as BoundedRow>::Key, T>>;
pub(super) type SelectRows<T> = fn(&mut StoreSnapshot) -> &mut RowMap<T>;

pub(super) fn install_rows<T: BoundedRow>(
    map: &mut Arc<BTreeMap<T::Key, T>>,
    rows: Vec<T>,
    replace: bool,
) {
    if replace {
        replace_admitted(map, rows);
    } else {
        for row in rows {
            upsert_admitted(map, row);
        }
    }
}

/// Drops rows that fail admission, counting each one, and returns the rest.
pub(super) fn admit_rows<T: BoundedRow>(rows: Vec<T>, rejected: &mut u64) -> Vec<T> {
    let mut admitted = Vec::with_capacity(rows.len());
    for row in rows {
        if check_row(&row).is_ok() {
            admitted.push(row);
        } else {
            *rejected = rejected.saturating_add(1);
        }
    }
    admitted
}

pub(super) fn remove_row<K: Ord + Clone + std::borrow::Borrow<Q>, Q: Ord + ?Sized, T: Clone>(
    map: &mut Arc<BTreeMap<K, T>>,
    id: &Q,
) {
    if map.contains_key(id) {
        Arc::make_mut(map).remove(id);
    }
}

pub(super) fn unindex_item(
    index: &mut BTreeMap<String, BTreeSet<String>>,
    manifest_id: &str,
    id: &str,
) {
    if let Some(children) = index.get_mut(manifest_id) {
        children.remove(id);
        if children.is_empty() {
            index.remove(manifest_id);
        }
    }
}

pub(super) fn rid(r: &Option<v1::Ref>) -> &str {
    r.as_ref().map_or("", |r| r.id.as_str())
}

pub(super) fn rrev(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

/// Whether a delta for `id` is older than, or identical to, the cached row and so changes nothing.
pub(super) fn stale_or_unchanged<T: PartialEq>(
    map: &BTreeMap<String, T>,
    id: &str,
    revision: u64,
    item: &T,
    rev_of: impl Fn(&T) -> u64,
) -> bool {
    id.is_empty()
        || map
            .get(id)
            .is_some_and(|current| rev_of(current) > revision || current == item)
}

/// Inserts a delta; stale and identical deltas leave the shared `Arc` untouched.
pub(super) fn upsert<T: Clone + PartialEq>(
    map: &mut Arc<BTreeMap<String, T>>,
    id: &str,
    revision: u64,
    item: T,
    rev_of: impl Fn(&T) -> u64,
) {
    if stale_or_unchanged(map, id, revision, &item, rev_of) {
        return;
    }
    Arc::make_mut(map).insert(id.to_owned(), item);
}

/// Pulls the PR id out of a guide entry id shaped `guide-{pr_id}-{ordinal}`; any other id names the PR itself.
pub(super) fn guide_pr_id(id: &str) -> &str {
    id.strip_prefix("guide-")
        .and_then(|rest| rest.rsplit_once('-'))
        .filter(|(pr, ordinal)| {
            !pr.is_empty() && !ordinal.is_empty() && ordinal.bytes().all(|b| b.is_ascii_digit())
        })
        .map_or(id, |(pr, _)| pr)
}
