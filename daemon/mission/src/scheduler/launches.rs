//! Launches in flight per account, the count `aimd_admits` holds against the congestion window.

use akort_proto::v1;

use super::aimd_grow;
use crate::state::PinLaunch;
use crate::storage::Tx;

fn open_launch(tx: &Tx, agent_id: &str) -> Option<PinLaunch> {
    let launch = tx.internal_ref().agents.get(agent_id)?.launch.clone();
    launch.filter(|launch| launch.open)
}

/// Recounted from the agents' own records, so a count left behind by a lost launch heals here.
fn recount(tx: &mut Tx, account_key: &str) {
    let open = tx
        .internal_ref()
        .agents
        .values()
        .filter_map(|meta| meta.launch.as_ref())
        .filter(|launch| launch.open && launch.account_key == account_key)
        .count();
    if let Some(meta) = tx.internal().accounts.get_mut(account_key) {
        meta.launches_in_window = u32::try_from(open).unwrap_or(u32::MAX);
    }
}

fn replace(tx: &mut Tx, agent_id: &str, launch: Option<PinLaunch>) {
    let next_account = launch.as_ref().map(|launch| launch.account_key.clone());
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return;
    };
    let previous = std::mem::replace(&mut meta.launch, launch);
    if let Some(previous) = previous
        && next_account.as_ref() != Some(&previous.account_key)
    {
        recount(tx, &previous.account_key);
    }
    if let Some(account_key) = next_account {
        recount(tx, &account_key);
    }
}

/// Charges the agent's pin to its account, once per pin generation.
pub(crate) fn debit(tx: &mut Tx, agent_id: &str) {
    let Some(pin) = tx.get::<v1::Pin>(agent_id) else {
        return;
    };
    let launch = PinLaunch {
        account_key: pin.account_key.clone(),
        pin_generation: pin.generation,
        open: true,
    };
    let charged = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.launch.as_ref())
        .is_some_and(|known| known.pin_generation == launch.pin_generation);
    if !charged {
        replace(tx, agent_id, Some(launch));
    }
}

/// A new pin is a launch at once only when work already runs on the agent; otherwise its first Send is.
pub(super) fn on_pin_installed(tx: &mut Tx, agent_id: &str) {
    let working = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| !meta.turn_settled);
    if working || open_launch(tx, agent_id).is_some() {
        debit(tx, agent_id);
    }
}

/// The launch's turn ended, or its pin is gone; the window itself does not grow.
pub(super) fn release(tx: &mut Tx, agent_id: &str) {
    if let Some(launch) = open_launch(tx, agent_id) {
        replace(
            tx,
            agent_id,
            Some(PinLaunch {
                open: false,
                ..launch
            }),
        );
    }
}

/// The launching Send never ran, so the pin's next one is charged again.
pub(crate) fn cancel(tx: &mut Tx, agent_id: &str) {
    replace(tx, agent_id, None);
}

/// A turn ended without a rate limit or outage: its launch is over and the account's window grows by one.
pub(super) fn on_turn_ended(tx: &mut Tx, agent_id: &str) {
    release(tx, agent_id);
    let Some(account_key) = tx
        .get::<v1::Pin>(agent_id)
        .map(|pin| pin.account_key.clone())
    else {
        return;
    };
    if let Some(meta) = tx.internal().accounts.get_mut(&account_key) {
        aimd_grow(meta);
    }
    recount(tx, &account_key);
}
