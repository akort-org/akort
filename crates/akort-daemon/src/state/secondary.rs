//! `bucket -> row keys` secondary indexes; a bucket without keys is dropped.

use std::collections::{BTreeMap, BTreeSet};

pub(super) type Secondary = BTreeMap<String, BTreeSet<String>>;

pub(super) fn link(index: &mut Secondary, bucket: &str, key: &str) {
    index
        .entry(bucket.to_owned())
        .or_default()
        .insert(key.to_owned());
}

pub(super) fn unlink(index: &mut Secondary, bucket: &str, key: &str) {
    let empty = index.get_mut(bucket).is_some_and(|keys| {
        keys.remove(key);
        keys.is_empty()
    });
    if empty {
        index.remove(bucket);
    }
}

/// [`link`], for an index that leaves rows with an empty bucket out.
pub(super) fn insert_secondary(index: &mut Secondary, bucket: &str, key: &str) {
    if !bucket.is_empty() {
        link(index, bucket, key);
    }
}

pub(super) fn remove_secondary(index: &mut Secondary, bucket: &str, key: &str) {
    if !bucket.is_empty() {
        unlink(index, bucket, key);
    }
}
