//! Test support: what has to hold for every queue after every committed transaction.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;
use prost::Message;
use rusqlite::OptionalExtension;

use super::start_gate::{Start, start_waits};
use super::{AGENT_OUTBOX_KINDS, decode_claimed_intent, delivery};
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
        Ok(intents) => faults.extend(misplaced_messages(tx, &intents)),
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

/// A message is queued or claimed by exactly one live intent, and what was delivered is no longer queued.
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
                "{item_id} is queued while a live intent carries it"
            ));
        }
        // It may have been promoted before, and still be in the transcript, only if that Send failed or went stale.
        let earlier = intents
            .iter()
            .filter(|intent| !intent.live && intent.promoted.as_ref() == Some(&item_id));
        for intent in earlier {
            let key = &intent.key;
            match last_receipt(tx, &intent.command_id) {
                Ok(Some(v1::ReceiptPhase::Failed)) => {}
                Ok(phase) => {
                    faults.insert(format!(
                        "{item_id} is queued again, but {key} ended {phase:?}"
                    ));
                }
                Err(error) => {
                    faults.insert(format!("the receipt of {key} cannot be read: {error}"));
                }
            }
        }
    }
    faults
}

/// How the command of an intent ended, from the event log: a promotion by the host has no stored receipt.
fn last_receipt(
    tx: &Tx,
    command_id: &str,
) -> Result<Option<v1::ReceiptPhase>, Box<dyn std::error::Error>> {
    let row: Option<(Vec<u8>, i64)> = tx
        .sql()
        .query_row(
            "SELECT body, codec FROM event_log WHERE aggregate_kind = 'receipts' AND aggregate_id = ?1
             ORDER BY cursor DESC LIMIT 1",
            [command_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((body, codec)) = row else {
        return Ok(None);
    };
    let event =
        v1::Event::decode(crate::storage::codec::decode(&command_id, codec, &body)?.as_ref())?;
    Ok(match event.change {
        Some(v1::event::Change::Receipt(receipt)) => {
            receipt.phase.map(v1::ReceiptPhase::try_from).transpose()?
        }
        _ => None,
    })
}
