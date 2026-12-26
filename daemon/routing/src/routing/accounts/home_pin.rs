//! F292: the persisted identity of a Local account's home, and the one rule that says a live home is still it.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use super::AccountError;

/// A Local home's `(st_dev, st_ino)` and the chain from the state dir down to it, as `account_sources` stores them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct HomePin {
    pub(super) dev: i64,
    pub(super) ino: i64,
    chain: Vec<(i64, i64)>,
}

impl HomePin {
    pub(super) fn from_identities(identities: &[(u64, u64)]) -> Self {
        let chain: Vec<_> = identities
            .iter()
            .map(|&(dev, ino)| (dev as i64, ino as i64))
            .collect();
        let (dev, ino) = *chain
            .last()
            .expect("a walked chain holds at least its base");
        Self { dev, ino, chain }
    }

    pub(super) fn chain_json(&self) -> String {
        serde_json::to_string(&self.chain).expect("integer pairs serialize")
    }

    /// The pin a row stores, or `None` for a non-Local or legacy 0012 row.
    pub(super) fn load(sql: &Connection, account_id: &str) -> Result<Option<Self>, AccountError> {
        let row: Option<(Option<i64>, Option<i64>, Option<String>)> = sql
            .query_row(
                "SELECT home_dev, home_ino, home_chain_pins FROM account_sources WHERE account_id = ?1",
                params![account_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((Some(dev), Some(ino), Some(chain))) = row else {
            return Ok(None);
        };
        let chain = serde_json::from_str(&chain).map_err(|error| AccountError::Invalid {
            field: "home_chain_pins",
            reason: error.to_string(),
        })?;
        Ok(Some(Self { dev, ino, chain }))
    }

    /// Whether `live` is the home this pin recorded, allowing for a reboot that renumbered its filesystems.
    pub(super) fn matches_live(&self, live: &Self, account_id: &str) -> bool {
        if self == live {
            return true;
        }
        if !self.renumbered_as(live) {
            return false;
        }
        tracing::info!(
            %account_id,
            old_dev = self.chain[0].0,
            new_dev = live.chain[0].0,
            "account home kept its inodes under a new st_dev; accepted as a filesystem renumbering"
        );
        true
    }

    /// Anonymous `st_dev`s (btrfs) change across boots, but a single-filesystem chain's inodes do not; Windows serials persist.
    /// Rejects any cross-mount child chain so a replacement subvolume at a child mount boundary can never pass.
    fn renumbered_as(&self, live: &Self) -> bool {
        let (pinned, now) = (&self.chain, &live.chain);
        let consistent = |pin: &Self| pin.chain.last() == Some(&(pin.dev, pin.ino));
        cfg!(unix)
            && consistent(self)
            && consistent(live)
            && pinned.len() == now.len()
            && pinned[0].0 != now[0].0
            && pinned.iter().all(|a| a.0 == pinned[0].0)
            && now.iter().all(|b| b.0 == now[0].0)
            && pinned.iter().zip(now).all(|(a, b)| a.1 == b.1)
    }
}

/// The live home must still be the pinned one; a legacy unpinned Local row records its first pin, all three columns at once.
pub(super) fn reconcile_pin(
    sql: &Connection,
    account_id: &str,
    home: &Path,
    live: &HomePin,
) -> Result<(), AccountError> {
    let replaced = || AccountError::HomeContainment {
        home: home.to_path_buf(),
        reason: "was replaced after it was created",
    };
    let same = |pinned: HomePin| pinned.matches_live(live, account_id);
    if let Some(pinned) = HomePin::load(sql, account_id)? {
        return same(pinned).then_some(()).ok_or_else(replaced);
    }
    let updated = sql.execute(
        "UPDATE account_sources SET home_dev = ?2, home_ino = ?3, home_chain_pins = ?4
         WHERE account_id = ?1 AND source_kind = 'local' AND home_dev IS NULL",
        params![account_id, live.dev, live.ino, live.chain_json()],
    )?;
    // Zero rows: another writer pinned it first, so its pin must be this one.
    if updated == 0 && !HomePin::load(sql, account_id)?.is_some_and(same) {
        return Err(replaced());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use super::super::test_support::{Dir, Shown, local};
    use super::super::{
        AccountPool, get, load, resolve_and_verify_launch_home, verify_fresh_launch,
    };
    use super::*;

    const LIVE: [(i64, i64); 4] = [(59, 160424), (59, 160441), (59, 160442), (59, 160443)];

    fn pin(chain: &[(i64, i64)]) -> HomePin {
        let (dev, ino) = *chain.last().unwrap();
        let chain = chain.to_vec();
        HomePin { dev, ino, chain }
    }

    fn store(sql: &Connection, pin: &HomePin) {
        let changed = sql.execute(
            "UPDATE account_sources SET home_dev = ?1, home_ino = ?2, home_chain_pins = ?3,
               generation = generation + 1 WHERE account_id = 'a1'",
            params![pin.dev, pin.ino, pin.chain_json()],
        );
        assert_eq!(changed.unwrap(), 1);
    }

    /// A registered account `a1` in the database a launch opens.
    async fn registered() -> (Dir, AccountPool, Connection) {
        let dir = Dir::new();
        let database = dir.0.join("state").join(crate::storage::DATABASE_FILE);
        let mut sql = Connection::open(database).unwrap();
        crate::storage::migrate_through(&mut sql, i64::MAX).unwrap();
        let pool = dir.pool(Arc::new(Shown::default()));
        pool.register(&sql, &local(&pool, "a1"), 1).await.unwrap();
        (dir, pool, sql)
    }

    #[tokio::test]
    async fn reconcile_pin_accepts_only_a_uniform_renumbering() {
        let (_dir, _pool, sql) = registered().await;
        let reconcile = |pinned: &[(i64, i64)], live: &[(i64, i64)]| {
            store(&sql, &pin(pinned));
            reconcile_pin(&sql, "a1", Path::new("/home/a1"), &pin(live))
        };
        let with_dev = |devs: [i64; 4]| {
            let mut chain = LIVE;
            for (level, dev) in chain.iter_mut().zip(devs) {
                level.0 = dev;
            }
            chain
        };
        let booted = with_dev([61; 4]);
        reconcile(&LIVE, &LIVE).unwrap();
        reconcile(&booted, &LIVE).unwrap();
        assert!(
            reconcile(&with_dev([61, 61, 70, 70]), &with_dev([59, 59, 61, 61])).is_err(),
            "cross-mount child chain is refused across a device shift"
        );

        for (case, devs) in [
            ("child", [61, 61, 61, 59]),
            ("every child", [61, 59, 59, 59]),
            ("child mount along with a reboot", [59, 59, 59, 58]),
            ("state dir alone", [59, 61, 61, 61]),
        ] {
            let refused = reconcile(&booted, &with_dev(devs));
            assert!(
                matches!(refused, Err(AccountError::HomeContainment { .. })),
                "{case}"
            );
        }
        let split = with_dev([61, 61, 61, 70]);
        assert!(reconcile(&split, &LIVE).is_err(), "a mount went away");
        for level in 0..LIVE.len() {
            for mut live in [LIVE, booted] {
                live[level].1 += 1;
                assert!(reconcile(&booted, &live).is_err(), "inode {level}");
            }
        }
        assert!(reconcile(&booted, &LIVE[1..]).is_err(), "a shorter chain");
        assert!(reconcile(&booted[1..], &LIVE).is_err(), "a longer chain");
    }

    #[test]
    fn an_empty_or_inconsistent_pin_never_counts_as_renumbered() {
        let live = pin(&LIVE);
        let mut pinned = pin(&LIVE.map(|(_, ino)| (61, ino)));
        assert!(pinned.renumbered_as(&live));
        pinned.ino += 1;
        assert!(!pinned.renumbered_as(&live));
        pinned.chain.clear();
        assert!(!pinned.renumbered_as(&live));
    }

    #[tokio::test]
    async fn every_check_accepts_a_renumbered_home_and_refuses_a_replaced_one() {
        let (dir, pool, sql) = registered().await;
        let state = dir.0.join("state");
        let user = dir.0.join("home");
        let home = pool.local_home("claude", "a1");
        let checks = || {
            let row = load(&sql, "a1").unwrap();
            [
                pool.verify_local_home(&sql, "a1").is_ok(),
                pool.verify_pinned_local_home(&sql, &row).is_ok(),
                verify_fresh_launch(&sql, &state, &row).is_ok(),
                resolve_and_verify_launch_home(&state, "claude", "a1", None, &[&user]).is_ok(),
            ]
        };
        let live = HomePin::load(&sql, "a1").unwrap().unwrap();
        let mut renumbered = live.chain.clone();
        renumbered.iter_mut().for_each(|level| level.0 ^= 1);
        let renumbered = pin(&renumbered);
        store(&sql, &renumbered);
        let generation = get(&sql, "a1").unwrap().unwrap().generation;
        assert_eq!(checks(), [true; 4]);
        assert_eq!(HomePin::load(&sql, "a1").unwrap(), Some(renumbered.clone()));
        assert_eq!(get(&sql, "a1").unwrap().unwrap().generation, generation);

        let mut child = live.chain.clone();
        child[3].0 ^= 1;
        store(&sql, &pin(&child));
        assert_eq!(checks(), [false; 4], "only the home changed filesystem");

        store(&sql, &renumbered);
        std::fs::rename(&home, home.with_file_name("moved")).unwrap();
        let fresh = dir.pool(Arc::new(Shown::default()));
        fresh.prepare_local_home("claude", "a1").unwrap();
        assert_eq!(checks(), [false; 4], "another inode");
    }
}
