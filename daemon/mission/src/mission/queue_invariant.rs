//! Test support: what has to hold for every queue, ending and wake after every committed transaction.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;
use akort_proto::v1::AgentState;

use super::child_results::MAX_OPEN_RESULTS;
use super::completion::rule;
use super::start_gate::{Start, start_waits};
use super::{AGENT_OUTBOX_KINDS, decode_claimed_intent, delivery, waves};
use crate::process::holders;
use crate::scheduler;
use crate::state::{AgentMeta, agent_state, ref_id};
use crate::storage::Tx;

/// Turns the check on for this test process.
pub(super) fn install() {
    crate::storage::commit_check::install(faults);
}

fn faults(tx: &Tx) -> BTreeSet<String> {
    let mut faults = idle_work(tx);
    faults.extend(lifecycle_faults(tx));
    match intents(tx) {
        Ok(intents) => faults.extend(misplaced_messages(tx, &intents)),
        Err(error) => {
            faults.insert(format!("the outbox cannot be read: {error}"));
        }
    }
    faults
}

/// I2, I3, I5 and I7 for every agent.
pub(super) fn lifecycle_faults(tx: &Tx) -> BTreeSet<String> {
    let mut faults = consumed_twice(tx);
    faults.extend(orphaned_leases(tx));
    faults.extend(orphaned_requests(tx));
    for (agent_id, meta) in &tx.internal_ref().agents {
        let Some(state) = tx.get::<v1::Agent>(agent_id).and_then(agent_state) else {
            continue;
        };
        if meta.explicit_stop && state != AgentState::Stopped {
            faults.insert(format!("{agent_id} is {state:?} and marked as stopped"));
        }
        if state == AgentState::Done {
            faults.extend(loud_done(tx, agent_id, meta));
        }
        faults.extend(misplaced_results(tx, agent_id, meta));
        if !rule::has_ended(tx, agent_id) && !meta.system_inbox.is_empty() {
            faults.extend(lost_wake(tx, agent_id, meta));
        }
    }
    faults
}

fn open_work(tx: &Tx, agent_id: &str) -> Result<bool, String> {
    crate::handoff::queued_work(tx, agent_id)
        .map_err(|error| format!("{agent_id}: its outbox cannot be read: {error:?}"))
}

/// I2: nothing waits to run an agent that is `Done`.
fn loud_done(tx: &Tx, agent_id: &str, meta: &AgentMeta) -> Option<String> {
    let work = match open_work(tx, agent_id) {
        Ok(open) => open || delivery::has_waiting_items(tx, agent_id),
        Err(fault) => return Some(fault),
    };
    (work || !meta.system_inbox.is_empty()).then(|| format!("{agent_id} is Done but has work"))
}

/// I3: an open result waits for a wave that has not fired, and is in no other place.
fn misplaced_results(tx: &Tx, agent_id: &str, meta: &AgentMeta) -> BTreeSet<String> {
    let mut faults = BTreeSet::new();
    let seqs: Vec<u64> = meta.open_results.iter().map(|result| result.seq).collect();
    if seqs.is_empty() {
        return faults;
    }
    if !waves::awaits_barrier(tx, agent_id) || seqs.len() >= MAX_OPEN_RESULTS {
        faults.insert(format!(
            "{agent_id} keeps results {seqs:?} nothing will deliver"
        ));
    }
    if !seqs.is_sorted_by(|a, b| a < b) || seqs.last() > Some(&meta.terminal_seq) {
        faults.insert(format!("{agent_id} has results out of order: {seqs:?}"));
    }
    let mut wave_metas = tx.internal_ref().wave_meta.values();
    let consumed = wave_metas.any(|wave| {
        let mut pairs = wave.consumed_results.iter();
        pairs.any(|(id, seq)| id == agent_id && seqs.contains(seq))
    });
    if consumed {
        faults.insert(format!(
            "{agent_id} has a result open and consumed: {seqs:?}"
        ));
    }
    faults
}

/// I3: no result is consumed by two barriers, or by one of them twice.
fn consumed_twice(tx: &Tx) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let wave_metas = tx.internal_ref().wave_meta.values();
    wave_metas
        .flat_map(|wave| &wave.consumed_results)
        .filter(|pair| !seen.insert(*pair))
        .map(|(agent_id, seq)| format!("result {seq} of {agent_id} was consumed twice"))
        .collect()
}

/// I5: no active lease and no waiter belongs to a known holder that may not have it.
fn orphaned_leases(tx: &Tx) -> BTreeSet<String> {
    let active = |lease: &&v1::Lease| lease.state != Some(v1::LeaseState::Revoking as i32);
    let leases = tx.rows::<v1::Lease>().values().filter(active);
    let waiters = tx.rows::<v1::Waiter>().values();
    let held = leases.map(|lease| (&lease.holder_id, lease.phase, "holds a lease"));
    let awaited = waiters.map(|waiter| (&waiter.holder_id, waiter.phase, "awaits a lease"));
    held.chain(awaited)
        .filter(|(holder_id, phase, _)| {
            // The lease of a done lane outlives the lane while its owner works; see `holders`.
            let agent_id = match tx.get::<v1::PlanNode>(holder_id) {
                Some(node) => node.owner.as_str(),
                None => holder_id.as_str(),
            };
            let known = tx.get::<v1::Agent>(agent_id).is_some();
            known
                && rule::has_ended(tx, agent_id)
                && holders::eligible(tx.state(), holder_id, *phase).is_err()
        })
        .map(|(holder_id, _, what)| format!("{holder_id} {what} and may not"))
        .collect()
}

/// I5: an ended agent asks nothing but a model approval, and nobody asks a `Failed` or `Stopped` one.
fn orphaned_requests(tx: &Tx) -> BTreeSet<String> {
    let state = |agent_id: &str| tx.get::<v1::Agent>(agent_id).and_then(agent_state);
    let mut faults = BTreeSet::new();
    let requests = tx.rows::<v1::OwnerRequest>().iter();
    for (id, request) in requests.filter(|(_, request)| request.resolution.is_none()) {
        let model_card = matches!(
            request.body,
            Some(v1::owner_request::Body::ModelApproval(_))
        );
        if !model_card && waves::is_terminal(state(&request.source_id)) {
            faults.insert(format!("request {id} is open but its asker has ended"));
        }
        let addressee = request.route_ref.as_ref();
        let addressee = addressee.filter(|route| route.kind == "agents");
        let dead = addressee.and_then(|route| state(&route.id));
        if matches!(dead, Some(AgentState::Failed | AgentState::Stopped)) {
            faults.insert(format!("request {id} is addressed to an agent that ended"));
        }
    }
    faults
}

/// I6 and I7: a live agent's inbox has something that delivers it, or a reason to wait; a held item is neither.
fn lost_wake(tx: &Tx, agent_id: &str, meta: &AgentMeta) -> Option<String> {
    match open_work(tx, agent_id) {
        Ok(false) if meta.wake_retry_at_ms.is_none() => {}
        Ok(_) => return None,
        Err(fault) => return Some(fault),
    }
    // An open request is one of the gate's reasons: closing the last one wakes the agent.
    match start_waits(tx, agent_id, Start::NextTurn) {
        Ok(Some(_)) => None,
        Ok(None) => Some(format!("{agent_id} has notices nothing will deliver")),
        Err(error) => Some(format!("{agent_id}: the start gate failed: {error:?}")),
    }
}

/// Startable work is never left idle: an agent with a waiting message has a reason to wait. Covers I1: a spawn's task
/// is such a message.
fn idle_work(tx: &Tx) -> BTreeSet<String> {
    let mut faults = BTreeSet::new();
    for agent_id in delivery::agents_with_waiting_items(tx) {
        match start_waits(tx, &agent_id, Start::NextTurn) {
            Ok(Some(_)) => faults.extend(idle_route(tx, &agent_id)),
            Ok(None) => {
                faults.insert(format!("{agent_id} has queued work and no reason to wait"));
            }
            Err(error) => {
                faults.insert(format!("{agent_id}: the start gate failed: {error:?}"));
            }
        }
    }
    faults
}

/// An approved route its account has room for is never left parked.
fn idle_route(tx: &Tx, agent_id: &str) -> Option<String> {
    match scheduler::held_route_fits(tx, agent_id) {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "{agent_id} has a parked route its account would take"
        )),
        Err(error) => Some(format!(
            "{agent_id}: its parked route cannot be judged: {error:?}"
        )),
    }
}

struct Intent {
    key: String,
    command_id: String,
    live: bool,
    promoted: Option<String>,
}

fn intents(tx: &Tx) -> Result<Vec<Intent>, rusqlite::Error> {
    let mut rows = tx.sql().prepare(
        "SELECT intent_key, payload, state != 'done' FROM outbox WHERE kind IN (?1, ?2, ?3, ?4)",
    )?;
    let rows = rows.query_map(rusqlite::params_from_iter(AGENT_OUTBOX_KINDS), |row| {
        Ok((row.get(0)?, row.get(1).unwrap_or_default(), row.get(2)?))
    })?;
    let mut intents = Vec::new();
    for row in rows {
        let (key, payload, live): (String, Vec<u8>, bool) = row?;
        // Rows a test wrote unreadable on purpose name no queue item.
        let Ok(intent) = decode_claimed_intent(key.clone(), 0, &payload) else {
            continue;
        };
        let settlement = intent.settlement();
        intents.push(Intent {
            key,
            command_id: settlement.command_id,
            live,
            promoted: settlement.promoted_item_id,
        });
    }
    Ok(intents)
}

/// A claimed item has exactly one live intent, and no live intent is without the item it claimed.
fn misplaced_messages(tx: &Tx, intents: &[Intent]) -> BTreeSet<String> {
    let mut live: BTreeMap<&str, Vec<&Intent>> = BTreeMap::new();
    for intent in intents.iter().filter(|intent| intent.live) {
        if let Some(item_id) = &intent.promoted {
            live.entry(item_id).or_default().push(intent);
        }
    }
    let mut faults = BTreeSet::new();
    for (item_id, carriers) in &live {
        if tx.get::<v1::QueueItem>(item_id).is_none() {
            let key = &carriers[0].key;
            faults.insert(format!(
                "live intent {key} carries {item_id}, which is gone"
            ));
        }
    }
    for item in tx.rows::<v1::QueueItem>().values() {
        let item_id = ref_id(&item.r#ref);
        let carriers = live.get(item_id.as_str()).map_or(&[][..], Vec::as_slice);
        if let Some(claim) = &item.claim_id {
            let named = |intent: &&&Intent| [&intent.key, &intent.command_id].contains(&claim);
            if carriers.len() != 1 || carriers.iter().filter(named).count() != 1 {
                let count = carriers.len();
                faults.insert(format!(
                    "{item_id} is claimed by {claim}; {count} live intents carry it"
                ));
            }
            continue;
        }
        if !carriers.is_empty() {
            faults.insert(format!(
                "a live intent carries {item_id}, which is not claimed"
            ));
        }
    }
    faults
}
