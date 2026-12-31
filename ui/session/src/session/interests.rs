//! Store interests the main window opens, and waiting for them to go live.

use akort_client::shadow::atlas::MISSION_LIVE;
use akort_client::{AkortStore, InterestPhase, StoreSnapshot};

use super::DesktopSession;
use crate::v1;

const ACTIVITY: &str = "activity";

/// Store is live and the environment-wide interest has applied its snapshot.
pub fn settled(snapshot: &StoreSnapshot) -> bool {
    snapshot.connection == akort_client::ConnectionState::Live
        && interest_live(snapshot, "environment")
}

fn interest_live(snapshot: &StoreSnapshot, interest_id: &str) -> bool {
    interest_live_at_least(snapshot, interest_id, 0)
}

pub(super) fn interest_live_at_least(
    snapshot: &StoreSnapshot,
    interest_id: &str,
    min_gen: u64,
) -> bool {
    snapshot.interest(interest_id).is_some_and(|i| {
        i.generation >= min_gen
            && i.phase == akort_client::InterestPhase::Live
            && i.applied_cursor.is_some()
    })
}

pub(super) fn open_mission_tree_interest(store: &AkortStore, mission_id: &str, root_id: &str) {
    use akort_client::{Collection, InterestSpec};
    store.open_interest(InterestSpec {
        interest_id: "tree".to_owned(),
        collection: Collection::Agents,
        target: v1::Target {
            mission_id: Some(mission_id.to_owned()),
            entity_id: Some(root_id.to_owned()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 200,
    });
}

/// Follows the Coordinator thread of whichever mission is open.
pub(super) const COORDINATOR_TRANSCRIPT: &str = "coordinator-transcript";
pub(super) const COORDINATOR_QUEUE: &str = "coordinator-queue";

pub(super) fn open_coordinator_thread_interests(store: &AkortStore, thread_id: &str) {
    use akort_client::{Collection, InterestSpec};
    for (interest_id, collection) in [
        (COORDINATOR_QUEUE, Collection::Queue),
        (COORDINATOR_TRANSCRIPT, Collection::Transcript),
    ] {
        store.open_interest(InterestSpec {
            interest_id: interest_id.to_owned(),
            collection,
            target: v1::Target {
                thread_id: Some(thread_id.to_owned()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 200,
        });
    }
}

pub(super) fn close_coordinator_thread_interests(store: &AkortStore) {
    store.close_interest(COORDINATOR_QUEUE);
    store.close_interest(COORDINATOR_TRANSCRIPT);
}

/// Opens fresh `tree`, `coordinator-queue` and `coordinator-transcript` interests for `mission_id` and waits until live.
pub async fn sync_mission_interests(
    store: &AkortStore,
    mission_id: &str,
) -> Result<(), akort_client::ClientError> {
    let snapshot = store.snapshot();
    let Some(mission) = snapshot.missions.get(mission_id).cloned() else {
        return Ok(());
    };
    open_mission_tree_interest(store, mission_id, &mission.root_id);
    let tree_gen = store
        .snapshot()
        .interest("tree")
        .map_or(0, |i| i.generation);
    let root_id = mission.root_id.clone();
    let snapshot = store
        .wait_for(move |s| {
            interest_live_at_least(s, "tree", tree_gen) && s.agents.contains_key(&root_id)
        })
        .await?;
    let Some(thread_id) = snapshot
        .agents
        .get(&mission.root_id)
        .map(|a| a.thread_id.clone())
    else {
        return Ok(());
    };
    open_coordinator_thread_interests(store, &thread_id);
    let snap = store.snapshot();
    let q_gen = snap
        .interest("coordinator-queue")
        .map_or(0, |i| i.generation);
    let t_gen = snap
        .interest("coordinator-transcript")
        .map_or(0, |i| i.generation);
    store
        .wait_for(move |s| {
            interest_live_at_least(s, "coordinator-queue", q_gen)
                && interest_live_at_least(s, "coordinator-transcript", t_gen)
        })
        .await?;
    Ok(())
}

pub(super) fn open_activity_interest(store: &AkortStore) {
    use akort_client::{Collection, InterestSpec};
    store.open_interest(InterestSpec {
        interest_id: ACTIVITY.to_owned(),
        collection: Collection::Activity,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    });
}

/// Any other failed load starts over by itself; this one waits for the next connection or for `reload_activity`.
fn activity_load_stopped(snapshot: &StoreSnapshot) -> bool {
    snapshot
        .interest(ACTIVITY)
        .is_none_or(|journal| matches!(journal.phase, InterestPhase::Failed(_)))
}

impl DesktopSession {
    /// Whether loading the journal has stopped, so that `reload_activity` would start it again.
    pub fn can_reload_activity(&self) -> bool {
        activity_load_stopped(&self.snapshot)
    }

    /// Loads the journal again after a permanent failure; does nothing while a load runs or is due.
    pub fn reload_activity(&self) -> bool {
        // The session's own snapshot may not show yet that an earlier click has started a load.
        let stopped = activity_load_stopped(&self.store.snapshot());
        if stopped {
            open_activity_interest(&self.store);
        }
        stopped
    }
}

/// Starts the store and opens the main window's interests in dependency order: environment, the
/// mission tree, then the Coordinator queue and transcript. Returns the active mission ID (empty when none).
pub async fn bootstrap_store(store: &AkortStore) -> Result<String, akort_client::ClientError> {
    store.open_environment_interest();
    open_activity_interest(store);
    store.start();
    let snapshot = store.wait_for(settled).await?;
    let Some(mission) = snapshot
        .missions
        .get(MISSION_LIVE)
        .or_else(|| snapshot.missions.values().next())
        .cloned()
    else {
        return Ok(String::new());
    };
    let mission_id = mission
        .r#ref
        .as_ref()
        .map_or(String::new(), |r| r.id.clone());
    sync_mission_interests(store, &mission_id).await?;
    Ok(mission_id)
}
