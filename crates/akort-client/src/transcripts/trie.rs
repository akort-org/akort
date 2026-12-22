//! A small persistent hash trie keyed by string ids.

use std::fmt;
use std::hash::{DefaultHasher, Hasher};
use std::slice;
use std::sync::Arc;

use super::counters;

/// Hash bits per level: 32 slots at most in one node.
const BITS: u32 = 5;

/// The same id hashes the same in every map of the process.
pub(super) fn hash_id(id: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(id.as_bytes());
    hasher.finish()
}

struct Entry<V> {
    hash: u64,
    key: Arc<String>,
    value: V,
}

/// Entries whose whole hashes are equal.
struct Bucket<V>(Vec<Arc<Entry<V>>>);

struct Branch<V> {
    bitmap: u32,
    slots: Vec<Slot<V>>,
}

enum Slot<V> {
    Leaf(Arc<Entry<V>>),
    Bucket(Arc<Bucket<V>>),
    Branch(Arc<Branch<V>>),
}

impl<V> Clone for Slot<V> {
    fn clone(&self) -> Self {
        match self {
            Self::Leaf(entry) => Self::Leaf(Arc::clone(entry)),
            Self::Bucket(bucket) => Self::Bucket(Arc::clone(bucket)),
            Self::Branch(branch) => Self::Branch(Arc::clone(branch)),
        }
    }
}

impl<V> Clone for Bucket<V> {
    fn clone(&self) -> Self {
        counters::trie_entries_cloned(self.0.len());
        Self(self.0.clone())
    }
}

impl<V> Clone for Branch<V> {
    fn clone(&self) -> Self {
        counters::trie_entries_cloned(self.slots.len());
        Self {
            bitmap: self.bitmap,
            slots: self.slots.clone(),
        }
    }
}

fn bit_at(hash: u64, shift: u32) -> u32 {
    1 << ((hash >> shift) & ((1 << BITS) - 1))
}

/// Puts two entries with different hashes under one node.
fn join<V>(held: Slot<V>, held_hash: u64, entry: Arc<Entry<V>>, shift: u32) -> Slot<V> {
    let (held_bit, new_bit) = (bit_at(held_hash, shift), bit_at(entry.hash, shift));
    let slots = if held_bit == new_bit {
        vec![join(held, held_hash, entry, shift + BITS)]
    } else if held_bit < new_bit {
        vec![held, Slot::Leaf(entry)]
    } else {
        vec![Slot::Leaf(entry), held]
    };
    Slot::Branch(Arc::new(Branch {
        bitmap: held_bit | new_bit,
        slots,
    }))
}

impl<V> Branch<V> {
    fn position(&self, bit: u32) -> usize {
        (self.bitmap & (bit - 1)).count_ones() as usize
    }

    /// Whether the key is new.
    fn insert(&mut self, shift: u32, entry: Arc<Entry<V>>) -> bool {
        let bit = bit_at(entry.hash, shift);
        let at = self.position(bit);
        if self.bitmap & bit == 0 {
            self.bitmap |= bit;
            self.slots.insert(at, Slot::Leaf(entry));
            return true;
        }
        let slot = &mut self.slots[at];
        let held_hash = match slot {
            Slot::Branch(child) => return Arc::make_mut(child).insert(shift + BITS, entry),
            Slot::Leaf(held) if held.hash == entry.hash => {
                if held.key == entry.key {
                    *held = entry;
                    return false;
                }
                *slot = Slot::Bucket(Arc::new(Bucket(vec![Arc::clone(held), entry])));
                return true;
            }
            Slot::Bucket(bucket) if bucket.0[0].hash == entry.hash => {
                let entries = &mut Arc::make_mut(bucket).0;
                if let Some(held) = entries.iter_mut().find(|held| held.key == entry.key) {
                    *held = entry;
                    return false;
                }
                entries.push(entry);
                return true;
            }
            Slot::Leaf(held) => held.hash,
            Slot::Bucket(bucket) => bucket.0[0].hash,
        };
        *slot = join(slot.clone(), held_hash, entry, shift + BITS);
        true
    }

    /// Removes a key known to be present; a node left with one entry folds into its parent.
    fn remove(&mut self, shift: u32, hash: u64, key: &str) {
        let bit = bit_at(hash, shift);
        let at = self.position(bit);
        let slot = &mut self.slots[at];
        match slot {
            Slot::Leaf(_) => {
                self.bitmap &= !bit;
                self.slots.remove(at);
            }
            Slot::Bucket(bucket) => {
                let entries = &mut Arc::make_mut(bucket).0;
                entries.retain(|entry| *entry.key != key);
                if let [last] = entries.as_slice() {
                    *slot = Slot::Leaf(Arc::clone(last));
                }
            }
            Slot::Branch(child) => {
                let child = Arc::make_mut(child);
                child.remove(shift + BITS, hash, key);
                if let [last @ (Slot::Leaf(_) | Slot::Bucket(_))] = child.slots.as_slice() {
                    *slot = last.clone();
                }
            }
        }
    }
}

/// A persistent map from string ids to `V`.
///
/// A clone is one pointer; a change copies the nodes from the root to one leaf and shares the rest.
/// Iteration order is stable for one value of the map but is NOT sorted by id; sort where order matters.
pub(crate) struct PersistentMap<V> {
    root: Arc<Branch<V>>,
    len: usize,
}

impl<V> PersistentMap<V> {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn get(&self, key: &str) -> Option<&V> {
        self.get_hashed(hash_id(key), key)
    }

    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub(crate) fn insert(&mut self, key: impl Into<Arc<String>>, value: V) {
        let key = key.into();
        self.insert_hashed(hash_id(&key), key, value);
    }

    /// Whether the key was present; a miss copies nothing.
    pub(crate) fn remove(&mut self, key: &str) -> bool {
        self.remove_hashed(hash_id(key), key)
    }

    pub(super) fn get_hashed(&self, hash: u64, key: &str) -> Option<&V> {
        let (mut branch, mut shift) = (&self.root, 0);
        loop {
            let bit = bit_at(hash, shift);
            if branch.bitmap & bit == 0 {
                return None;
            }
            let entry = match &branch.slots[branch.position(bit)] {
                Slot::Branch(child) => {
                    (branch, shift) = (child, shift + BITS);
                    continue;
                }
                Slot::Leaf(entry) => Some(entry),
                Slot::Bucket(bucket) => bucket.0.iter().find(|entry| *entry.key == key),
            };
            return entry
                .filter(|entry| entry.hash == hash && *entry.key == key)
                .map(|entry| &entry.value);
        }
    }

    pub(super) fn insert_hashed(&mut self, hash: u64, key: Arc<String>, value: V) {
        let entry = Arc::new(Entry { hash, key, value });
        self.len += usize::from(Arc::make_mut(&mut self.root).insert(0, entry));
    }

    pub(super) fn remove_hashed(&mut self, hash: u64, key: &str) -> bool {
        let present = self.get_hashed(hash, key).is_some();
        if present {
            Arc::make_mut(&mut self.root).remove(0, hash, key);
            self.len -= 1;
        }
        present
    }

    fn entries(&self) -> Entries<'_, V> {
        Entries {
            nodes: vec![self.root.slots.iter()],
            bucket: [].iter(),
            left: self.len,
        }
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = (&String, &V)> {
        self.entries().map(|entry| (&*entry.key, &entry.value))
    }

    pub(crate) fn keys(&self) -> impl ExactSizeIterator<Item = &String> {
        self.iter().map(|(key, _)| key)
    }

    pub(crate) fn values(&self) -> impl ExactSizeIterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }
}

struct Entries<'a, V> {
    nodes: Vec<slice::Iter<'a, Slot<V>>>,
    bucket: slice::Iter<'a, Arc<Entry<V>>>,
    left: usize,
}

impl<'a, V> Iterator for Entries<'a, V> {
    type Item = &'a Entry<V>;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = loop {
            if let Some(entry) = self.bucket.next() {
                break entry;
            }
            match self.nodes.last_mut()?.next() {
                Some(Slot::Leaf(entry)) => break entry,
                Some(Slot::Bucket(bucket)) => self.bucket = bucket.0.iter(),
                Some(Slot::Branch(branch)) => self.nodes.push(branch.slots.iter()),
                None => drop(self.nodes.pop()),
            }
        };
        self.left -= 1;
        Some(entry)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

impl<V> ExactSizeIterator for Entries<'_, V> {}

impl<V> Default for PersistentMap<V> {
    fn default() -> Self {
        Self {
            root: Arc::new(Branch {
                bitmap: 0,
                slots: Vec::new(),
            }),
            len: 0,
        }
    }
}

impl<V> Clone for PersistentMap<V> {
    fn clone(&self) -> Self {
        Self {
            root: Arc::clone(&self.root),
            len: self.len,
        }
    }
}

impl<V: fmt::Debug> fmt::Debug for PersistentMap<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<V: PartialEq> PartialEq for PersistentMap<V> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.root, &other.root)
            || self.len == other.len
                && self
                    .entries()
                    .all(|entry| other.get_hashed(entry.hash, &entry.key) == Some(&entry.value))
    }
}

impl<K: Into<Arc<String>>, V> FromIterator<(K, V)> for PersistentMap<V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(entries: I) -> Self {
        let mut map = Self::default();
        for (key, value) in entries {
            map.insert(key, value);
        }
        map
    }
}
