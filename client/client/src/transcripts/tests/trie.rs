use std::collections::BTreeMap;
use std::sync::Arc;

use super::support::Prng;
use crate::transcripts::trie::{PersistentMap, hash_id};

fn check(map: &PersistentMap<u64>, model: &BTreeMap<String, u64>, squeeze: fn(u64) -> u64) {
    assert_eq!(map.len(), model.len());
    assert_eq!(map.is_empty(), model.is_empty());
    let sorted: BTreeMap<String, u64> = map.iter().map(|(k, v)| (k.clone(), *v)).collect();
    assert_eq!(&sorted, model);
    assert_eq!(map.iter().len(), model.len());
    assert_eq!(map.iter().count(), model.len(), "no key comes twice");
    for (key, value) in model {
        assert_eq!(map.get_hashed(squeeze(hash_id(key)), key), Some(value));
    }
}

#[test]
fn agrees_with_a_sorted_map_also_when_hashes_collide() {
    let squeezes: [fn(u64) -> u64; 4] = [|h| h, |h| h % 7, |h| h << 60, |_| 0];
    for (seed, squeeze) in squeezes.into_iter().enumerate() {
        let mut rng = Prng(seed as u64);
        let mut map = PersistentMap::default();
        let mut model = BTreeMap::new();
        let mut kept = Vec::new();
        for step in 0..3000 {
            let key = format!("key-{}", rng.below(300));
            let hash = squeeze(hash_id(&key));
            // The first half mostly grows the map, the second mostly shrinks it.
            if rng.below(10) < if step < 1500 { 7 } else { 3 } {
                let value = rng.next();
                map.insert_hashed(hash, Arc::new(key.clone()), value);
                model.insert(key, value);
            } else {
                assert_eq!(map.remove_hashed(hash, &key), model.remove(&key).is_some());
                assert_eq!(map.get_hashed(hash, &key), None);
            }
            if step % 100 == 0 {
                check(&map, &model, squeeze);
                kept.push((map.clone(), model.clone()));
            }
        }
        for (map, model) in &kept {
            check(map, model, squeeze);
        }
    }
}

#[test]
fn equality_ignores_the_way_a_map_was_built() {
    let forward: PersistentMap<u64> = (0..500).map(|n| (format!("k{n}"), n)).collect();
    let mut backward: PersistentMap<u64> = (0..600).rev().map(|n| (format!("k{n}"), n)).collect();
    assert_ne!(forward, backward);
    for n in 500..600 {
        assert!(backward.remove(&format!("k{n}")));
    }
    assert_eq!(forward, backward);
    assert!(
        forward.keys().eq(backward.keys()),
        "removal leaves the same shape"
    );
    backward.insert("k7".to_owned(), 0);
    assert_ne!(forward, backward);
    assert_eq!(forward.values().sum::<u64>(), 499 * 250);
    assert!(forward.contains_key("k7") && !forward.contains_key("k500"));
    assert_eq!(
        format!("{:?}", PersistentMap::from_iter([("a".to_owned(), 1)])),
        r#"{"a": 1}"#
    );
}
