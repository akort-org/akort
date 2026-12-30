//! The host's activity journal. The Shadow's caller is the owner, who sees rows of every audience.

use akort_proto::MAX_ACTIVITY_ROWS;
use uuid::Uuid;

use super::*;
use crate::{ShadowControls, Shared};

pub(crate) const ACTIVITY_KIND: &str = "activity";

#[derive(Debug, Clone, Default)]
pub(crate) struct Journal {
    rows: BTreeMap<String, v1::ActivityEvent>,
    evicted_through: u64,
}

impl Journal {
    /// The row a deletion names, while the journal still has it.
    pub(super) fn row_of(&self, r: &v1::Ref) -> Option<&v1::ActivityEvent> {
        (r.kind == ACTIVITY_KIND).then(|| self.rows.get(&r.id))?
    }
}

/// The journal and stream position of a host at one moment, to go back to with `restore_activity`.
#[derive(Debug, Clone)]
pub struct ActivityBackup {
    journal: Journal,
    head: u64,
}

pub(super) fn scope_of_row(row: &v1::ActivityEvent) -> EventScope {
    EventScope {
        collection: Collection::Activity,
        project_id: row.project_id.clone().filter(|id| !id.is_empty()),
        mission_id: row.mission_id.clone().filter(|id| !id.is_empty()),
        thread_id: None,
    }
}

/// Whether a target of `[project, mission, thread]` covers a row; rows name no thread id, so one that asks for it gets none.
pub(super) fn is_in_target(target: [&Option<String>; 3], scope: &EventScope) -> bool {
    let have = [&scope.project_id, &scope.mission_id, &scope.thread_id];
    target.into_iter().zip(have).all(|(want, have)| {
        let want = want.as_deref().filter(|want| !want.is_empty());
        want.is_none_or(|want| have.as_deref() == Some(want))
    })
}

impl World {
    /// Writes one row like the daemon: the floor first, then the row, then the deletions down to `keep` rows.
    fn record_activity(&mut self, mut row: v1::ActivityEvent, keep: usize) -> String {
        self.seq += 1;
        let id = format!("{:020}-{}", self.head + 1, Uuid::from_u128(self.seq.into()));
        let excess = (self.journal.rows.len() + 1).saturating_sub(keep.max(1));
        let evicted: Vec<v1::ActivityEvent> =
            self.journal.rows.values().take(excess).cloned().collect();
        if let Some(newest) = evicted.last() {
            let cursor = ref_id(&newest.r#ref).split('-').next();
            self.journal.evicted_through = cursor
                .and_then(|cursor| cursor.parse().ok())
                .expect("the journal writes every id itself");
        }
        row.r#ref = Some(self.r(ACTIVITY_KIND, &id, 1));
        row.occurred_at = row.occurred_at.or_else(|| ts(self.now));
        row.count = row.count.max(1);
        row.evicted_through = self.journal.evicted_through;
        self.journal.rows.insert(id.clone(), row.clone());
        self.emit(Change::Activity(row));
        for old in evicted {
            self.delete_activity(ref_id(&old.r#ref));
        }
        id
    }

    fn delete_activity(&mut self, id: &str) -> bool {
        let deleted = Change::Deleted(self.r(ACTIVITY_KIND, id, 1));
        let scope = self.scope_of(&deleted);
        let is_known = self.journal.rows.remove(id).is_some();
        if is_known {
            self.emit_with_scope(deleted, scope);
        }
        is_known
    }
}

impl Shared {
    pub(crate) fn get_activity(
        &self,
        request: v1::GetActivityRequest,
    ) -> Result<v1::ActivityJournal, ClientError> {
        let world = self.world.lock();
        let target = request.target.unwrap_or_default();
        let head = world.resolve_window(Some(&v1::Window {
            target: Some(target.clone()),
            ..Default::default()
        }))?;
        let names_entity = [&target.node_id, &target.turn_id, &target.entity_id]
            .into_iter()
            .any(|id| id.as_deref().is_some_and(|id| !id.is_empty()));
        let ids = [&target.project_id, &target.mission_id, &target.thread_id];
        let rows = world.journal.rows.values();
        Ok(v1::ActivityJournal {
            rows: rows
                .filter(|row| !names_entity && is_in_target(ids, &scope_of_row(row)))
                .cloned()
                .collect(),
            at: Some(world.cursor(head)),
            evicted_through: world.journal.evicted_through,
        })
    }
}

impl ShadowControls {
    /// Adds a journal row and returns its id. The host sets the id and the floor, and a missing time or count.
    pub fn record_activity(&self, row: v1::ActivityEvent) -> String {
        self.record_activity_keeping(row, MAX_ACTIVITY_ROWS)
    }

    /// Adds a row to a journal that has room for only `keep` rows, so the oldest ones are evicted with this write.
    pub fn record_activity_keeping(&self, row: v1::ActivityEvent, keep: usize) -> String {
        self.shared.world.lock().record_activity(row, keep)
    }

    /// Deletes one row without evicting it, as the removal of its import does.
    pub fn delete_activity(&self, id: &str) -> bool {
        self.shared.world.lock().delete_activity(id)
    }

    pub fn backup_activity(&self) -> ActivityBackup {
        let world = self.shared.world.lock();
        ActivityBackup {
            journal: world.journal.clone(),
            head: world.head,
        }
    }

    /// Restarts the host from `backup`, with the same stream epoch and its lower head, and writes `rows` before any
    /// client is back. Cursors are used again, ids are not. Returns the ids of `rows`.
    pub fn restore_activity(
        &self,
        backup: &ActivityBackup,
        rows: Vec<v1::ActivityEvent>,
    ) -> Vec<String> {
        let mut world = self.shared.world.lock();
        world.disconnect_clients();
        world.journal = backup.journal.clone();
        world.head = backup.head;
        world.log.retain(|logged| logged.cursor <= backup.head);
        world.log_floor = world.log_floor.min(backup.head);
        rows.into_iter()
            .map(|row| world.record_activity(row, MAX_ACTIVITY_ROWS))
            .collect()
    }

    /// Tells every client of the environment that the update status changed.
    pub fn invalidate_update_status(&self) {
        let mut world = self.shared.world.lock();
        let status = world.r("update_status", "", 0);
        world.emit(Change::Invalidated(status));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use akort_client_core::{AkortStore, DeviceScope, InterestSpec, StoreSnapshot};

    use super::*;
    use crate::ShadowBackend;
    use crate::atlas::{ENV_LOCAL, MISSION_LIVE};

    fn failure() -> v1::ActivityEvent {
        v1::ActivityEvent {
            kind: Some(v1::ActivityKind::AgentFailed as i32),
            severity: Some(v1::ActivitySeverity::Error as i32),
            audience: Some(v1::ActivityAudience::HostReaders as i32),
            mission_id: Some(MISSION_LIVE.to_owned()),
            ..Default::default()
        }
    }

    async fn until_shown(store: &AkortStore, ids: &[&String], loads: u64) -> Arc<StoreSnapshot> {
        let ids: Vec<String> = ids.iter().map(|id| (*id).clone()).collect();
        let shown = store.wait_for(move |snapshot| {
            snapshot.activity.loads == loads && snapshot.activity.rows.keys().eq(&ids)
        });
        let in_time = tokio::time::timeout(Duration::from_secs(10), shown).await;
        in_time.expect("the feed follows the journal").unwrap()
    }

    #[tokio::test]
    async fn a_store_follows_writes_evictions_deletions_and_a_restore() {
        let (backend, controls) = ShadowBackend::atlas();
        let first = controls.record_activity(failure());
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.into(),
            principal_id: "owner".into(),
            device_id: "dev".into(),
        };
        let store = AkortStore::new(Arc::new(backend), scope);
        store.open_interest(InterestSpec {
            interest_id: ACTIVITY_KIND.into(),
            collection: Collection::Activity,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
        store.start();
        until_shown(&store, &[&first], 1).await;

        let second = controls.record_activity(failure());
        let backup = controls.backup_activity();
        let third = controls.record_activity_keeping(failure(), 2);
        let snapshot = until_shown(&store, &[&second, &third], 1).await;
        assert!(snapshot.activity.evicted_through > 0);
        assert!(controls.delete_activity(&second));
        until_shown(&store, &[&third], 1).await;

        let after = controls.restore_activity(&backup, vec![failure()]);
        assert_eq!(after[0][..20], third[..20], "the cursor is used again");
        assert_ne!(after[0], third);
        let snapshot = until_shown(&store, &[&first, &second, &after[0]], 2).await;
        assert_eq!(snapshot.activity.evicted_through, 0);
    }
}
