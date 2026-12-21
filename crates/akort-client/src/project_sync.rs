use std::collections::BTreeMap;
use std::sync::Arc;

use crate::store::MAX_PROJECTS;
use crate::v1;

const MAX_TRACKED_CURSORS: usize = MAX_PROJECTS * 2;

/// Cut-aware live-event cursor and tombstone tracker for reconciling project listings with live deltas.
#[derive(Debug, Default)]
pub(crate) struct ProjectSyncState {
    epoch: Option<String>,
    live_upserts: BTreeMap<String, u64>,
    tombstones: BTreeMap<String, u64>,
}

pub(crate) fn event_cursor(event: &v1::Event, fallback_cursor: u64) -> u64 {
    event
        .event_id
        .rsplit_once(':')
        .and_then(|(_, raw)| raw.parse::<u64>().ok())
        .filter(|&cursor| cursor > 0)
        .unwrap_or(fallback_cursor)
}

fn project_id(project: &v1::Project) -> Option<&str> {
    project
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
}

fn project_rev(project: &v1::Project) -> u64 {
    project.r#ref.as_ref().map_or(0, |r| r.revision)
}

fn evict_oldest_cursor(map: &mut BTreeMap<String, u64>) {
    while map.len() > MAX_TRACKED_CURSORS {
        let Some(victim) = map
            .iter()
            .min_by_key(|&(_, c)| *c)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        map.remove(&victim);
    }
}

fn insert_capped(map: &mut BTreeMap<String, v1::Project>, id: String, row: v1::Project) {
    if !map.contains_key(&id) {
        while map.len() >= MAX_PROJECTS && map.pop_first().is_some() {}
    }
    map.insert(id, row);
}

impl ProjectSyncState {
    pub(crate) fn observe_epoch(&mut self, epoch: &str) {
        if epoch.is_empty() {
            return;
        }
        if self.epoch.as_deref().is_some_and(|prev| prev != epoch) {
            self.live_upserts.clear();
            self.tombstones.clear();
        }
        self.epoch = Some(epoch.to_owned());
    }

    pub(crate) fn should_apply_event(&self, id: &str, cursor: u64) -> bool {
        if id.is_empty() {
            return true;
        }
        let latest = [
            self.live_upserts.get(id).copied(),
            self.tombstones.get(id).copied(),
        ]
        .into_iter()
        .flatten()
        .max();
        latest.is_none_or(|prev| cursor > prev)
    }

    pub(crate) fn allows_point_read(&self, id: &str, read_cut: u64) -> bool {
        !self.is_tombstoned_after(id, read_cut) && !self.has_newer_upsert(id, read_cut)
    }

    pub(crate) fn record_upsert(&mut self, id: &str, cursor: u64) {
        if id.is_empty() || cursor == 0 || !self.should_apply_event(id, cursor) {
            return;
        }
        self.tombstones.remove(id);
        let slot = self.live_upserts.entry(id.to_owned()).or_insert(0);
        *slot = (*slot).max(cursor);
        evict_oldest_cursor(&mut self.live_upserts);
    }

    pub(crate) fn record_delete(&mut self, id: &str, cursor: u64) {
        if id.is_empty() || cursor == 0 || !self.should_apply_event(id, cursor) {
            return;
        }
        self.live_upserts.remove(id);
        let slot = self.tombstones.entry(id.to_owned()).or_insert(0);
        *slot = (*slot).max(cursor);
        evict_oldest_cursor(&mut self.tombstones);
    }

    pub(crate) fn is_tombstoned_after(&self, id: &str, cut: u64) -> bool {
        self.tombstones.get(id).is_some_and(|&del| del > cut)
    }

    fn has_newer_upsert(&self, id: &str, cut: u64) -> bool {
        self.live_upserts.get(id).is_some_and(|&up| up > cut)
    }

    fn choose_row(
        &self,
        id: &str,
        existing: &v1::Project,
        listed: v1::Project,
        cut: u64,
    ) -> v1::Project {
        let (er, lr) = (project_rev(existing), project_rev(&listed));
        if er > lr || (self.has_newer_upsert(id, cut) && er >= lr) {
            existing.clone()
        } else {
            listed
        }
    }

    fn merge_row(
        &self,
        current: &mut Arc<BTreeMap<String, v1::Project>>,
        id: String,
        row: v1::Project,
        cut: u64,
    ) {
        let next_row = match current.get(&id) {
            Some(existing) => {
                let chosen = self.choose_row(&id, existing, row, cut);
                if chosen == *existing {
                    return;
                }
                chosen
            }
            None => row,
        };
        insert_capped(Arc::make_mut(current), id, next_row);
    }

    pub(crate) fn reconcile_listing(
        &mut self,
        current: &mut Arc<BTreeMap<String, v1::Project>>,
        rows: Vec<v1::Project>,
        listing_cut: u64,
        replace: bool,
        scoped_project_id: Option<&str>,
        prune_floor: Option<u64>,
    ) {
        if let Some(pid) = scoped_project_id {
            self.reconcile_scoped(current, rows, listing_cut, replace, pid, prune_floor);
            return;
        }
        if !replace {
            for row in rows {
                if let Some(id) = project_id(&row).map(str::to_owned)
                    && !self.is_tombstoned_after(&id, listing_cut)
                {
                    self.merge_row(current, id, row, listing_cut);
                }
            }
            return;
        }
        let mut next: BTreeMap<String, v1::Project> = BTreeMap::new();
        for row in rows {
            let Some(id) = project_id(&row).map(str::to_owned) else {
                continue;
            };
            if self.is_tombstoned_after(&id, listing_cut)
                || next
                    .get(&id)
                    .is_some_and(|l| project_rev(l) > project_rev(&row))
            {
                continue;
            }
            insert_capped(&mut next, id, row);
        }
        for (id, row) in next.iter_mut() {
            if let Some(existing) = current.get(id) {
                *row = self.choose_row(id, existing, row.clone(), listing_cut);
            }
        }
        for (id, existing) in current.iter() {
            if !next.contains_key(id) && self.has_newer_upsert(id, listing_cut) {
                insert_capped(&mut next, id.clone(), existing.clone());
            }
        }
        if **current != next {
            *current = Arc::new(next);
        }
        if let Some(floor) = prune_floor {
            self.live_upserts.retain(|_, &mut c| c >= floor);
            self.tombstones.retain(|_, &mut c| c >= floor);
        }
    }

    fn reconcile_scoped(
        &mut self,
        current: &mut Arc<BTreeMap<String, v1::Project>>,
        rows: Vec<v1::Project>,
        listing_cut: u64,
        replace: bool,
        pid: &str,
        prune_floor: Option<u64>,
    ) {
        let mut listed_row: Option<v1::Project> = None;
        for row in rows {
            if project_id(&row) == Some(pid)
                && listed_row
                    .as_ref()
                    .is_none_or(|p| project_rev(&row) >= project_rev(p))
            {
                listed_row = Some(row);
            }
        }
        if self.is_tombstoned_after(pid, listing_cut) {
            if replace && current.contains_key(pid) {
                Arc::make_mut(current).remove(pid);
            }
            return;
        }
        match listed_row {
            Some(row) => self.merge_row(current, pid.to_owned(), row, listing_cut),
            None if replace
                && !self.has_newer_upsert(pid, listing_cut)
                && current.contains_key(pid) =>
            {
                Arc::make_mut(current).remove(pid);
            }
            None => {}
        }
        if replace && let Some(floor) = prune_floor {
            self.live_upserts.retain(|k, c| k != pid || *c >= floor);
            self.tombstones.retain(|k, c| k != pid || *c >= floor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proj(id: &str, rev: u64, name: &str) -> v1::Project {
        v1::Project {
            r#ref: Some(v1::Ref {
                environment_id: "env-local".into(),
                kind: "projects".into(),
                id: id.into(),
                revision: rev,
            }),
            name: name.into(),
            settings: Some(Default::default()),
            ..Default::default()
        }
    }

    #[test]
    fn reconcile_unscoped_scoped_and_epoch_reset() {
        let mut sync = ProjectSyncState::default();
        let mut map = Arc::new(BTreeMap::from([
            ("p1".into(), proj("p1", 1, "One")),
            ("p-new".into(), proj("p-new", 1, "Created Live")),
        ]));
        assert!(sync.should_apply_event("p-new", 11));
        sync.record_upsert("p-new", 11);
        assert!(!sync.should_apply_event("p-new", 11));
        assert!(!sync.should_apply_event("p-new", 10));
        assert!(sync.should_apply_event("p-new", 12));
        assert!(!sync.allows_point_read("p-new", 10));
        assert!(sync.allows_point_read("p-new", 11));

        sync.record_delete("p-del", 12);
        assert!(!sync.should_apply_event("p-del", 11));
        assert!(!sync.allows_point_read("p-del", 11));
        sync.reconcile_listing(
            &mut map,
            vec![proj("p1", 1, "One"), proj("p-del", 1, "Del")],
            10,
            true,
            None,
            None,
        );
        assert!(map.contains_key("p1") && map.contains_key("p-new") && !map.contains_key("p-del"));
        assert!(!sync.live_upserts.is_empty() && !sync.tombstones.is_empty());

        sync.reconcile_listing(
            &mut map,
            vec![proj("p1", 1, "One"), proj("p-new", 1, "Created Live")],
            12,
            true,
            None,
            Some(12),
        );
        assert!(sync.live_upserts.is_empty() && sync.tombstones.contains_key("p-del"));

        sync.reconcile_listing(
            &mut map,
            vec![proj("p1", 1, "One"), proj("p-new", 1, "Created Live")],
            13,
            true,
            None,
            Some(13),
        );
        assert!(sync.live_upserts.is_empty() && sync.tombstones.is_empty());

        sync.reconcile_listing(
            &mut map,
            vec![proj("p1", 2, "New")],
            13,
            true,
            Some("p1"),
            Some(14),
        );
        assert_eq!(
            (map["p1"].name.as_str(), map["p-new"].name.as_str()),
            ("New", "Created Live")
        );
        sync.reconcile_listing(&mut map, vec![], 14, true, Some("p1"), Some(15));
        assert!(!map.contains_key("p1") && map.contains_key("p-new"));
        sync.observe_epoch("e1");
        sync.record_delete("p-new", 500);
        sync.observe_epoch("e2");
        assert!(!sync.is_tombstoned_after("p-new", 1));
    }
}
