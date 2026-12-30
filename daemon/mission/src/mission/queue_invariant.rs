//! Test support: what has to hold for every queue after every committed transaction.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;

use super::queueing::Returned;
use super::start_gate::{Start, start_waits};
use super::{AGENT_OUTBOX_KINDS, ENVELOPE_RETURNED, decode_claimed_intent, delivery, envelope};
use crate::scheduler;
use crate::state::ref_id;
use crate::storage::Tx;

/// Turns the check on for this test process.
pub(super) fn install() {
    crate::storage::commit_check::install(faults);
}

fn faults(tx: &Tx) -> BTreeSet<String> {
    let mut faults = idle_work(tx);
    match intents(tx) {
        Ok(intents) => {
            faults.extend(misplaced_messages(tx, &intents));
            faults.extend(lost_replay(tx, &intents));
        }
        Err(error) => {
            faults.insert(format!("the outbox cannot be read: {error}"));
        }
    }
    faults
}

/// Startable work is never left idle: an agent with a waiting message has a reason to wait.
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

/// A session replays from what it was given or from a clear that stands, never from one that was undone.
fn lost_replay(tx: &Tx, intents: &[Intent]) -> BTreeSet<String> {
    let mut faults = BTreeSet::new();
    for intent in intents {
        let (Some(Returned::NeverTaken(_)), Some(undone)) = (intent.returned, intent.cleared)
        else {
            continue;
        };
        let agent_id = &intent.agent_id;
        let Some(agent) = tx.get::<v1::Agent>(agent_id) else {
            continue;
        };
        let handles = match crate::harness::session_store::list_for_agent(tx.sql(), agent_id) {
            Ok(handles) => handles,
            Err(error) => {
                faults.insert(format!("{agent_id}: its sessions cannot be read: {error}"));
                continue;
            }
        };
        // The position is free again, so a message delivered there later is a baseline of its own.
        let rows = tx
            .transcripts()
            .thread_range(&agent.thread_id, undone..=undone);
        let delivered = rows.is_ok_and(|rows| {
            rows.iter()
                .any(|row| matches!(row.body, Some(v1::transcript_item::Body::Text(_))))
        });
        let meta = tx.internal_ref().agents.get(agent_id);
        let stands = meta.is_some_and(|meta| meta.fresh_context_watermark == Some(undone));
        let at = Some(undone).and_then(|undone| i64::try_from(undone).ok());
        for handle in handles {
            let skips =
                Some(handle.last_delivered_ordinal) == at || handle.checkpoint().fresh == at;
            if skips && !delivered && !stands {
                let (key, account) = (&intent.key, &handle.key.account_key);
                faults.insert(format!(
                    "{agent_id} on {account} skips the history through #{undone}, a clear {key} took back"
                ));
            }
        }
    }
    faults
}

struct Intent {
    key: String,
    command_id: String,
    live: bool,
    promoted: Option<String>,
    draft: Option<v1::Ref>,
    message: Option<String>,
    returned: Option<Returned>,
    agent_id: String,
    cleared: Option<u64>,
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
        let returned = envelope::<Returned>(&payload, ENVELOPE_RETURNED);
        intents.push(Intent {
            returned,
            agent_id: settlement.agent_id.clone(),
            cleared: settlement
                .cleared_context
                .as_ref()
                .map(|cleared| cleared.watermark()),
            key,
            command_id: settlement.command_id,
            live,
            promoted: settlement.promoted_item_id,
            draft: settlement.draft.map(|(_, draft)| draft.message),
            message: settlement
                .result_ref
                .filter(|result| result.kind == "transcript")
                .map(|result| result.id),
        });
    }
    Ok(intents)
}

/// A message is in one place: queued with no transcript row, or claimed by exactly one live intent.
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
    for intent in intents {
        let Some(message) = &intent.message else {
            continue;
        };
        let proven = matches!(intent.returned, Some(Returned::NeverTaken(_)));
        if !proven && matches!(tx.transcripts().get(message), Ok(None)) {
            let key = &intent.key;
            faults.insert(format!(
                "{message} of {key} was undone without proof that it was never taken"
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
                "{item_id} is queued while a live intent carries it"
            ));
        }
        let shown = intents.iter().filter(|intent| {
            intent.returned != Some(Returned::Unknown)
                && (intent.promoted.as_ref() == Some(&item_id)
                    || intent.draft.is_some() && intent.draft == item.message_ref)
        });
        for message in shown.filter_map(|intent| intent.message.as_ref()) {
            match tx.transcripts().get(message) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    faults.insert(format!(
                        "{item_id} is queued and in the transcript as {message}"
                    ));
                }
                Err(error) => {
                    faults.insert(format!("{message} cannot be read: {error}"));
                }
            }
        }
    }
    faults
}
