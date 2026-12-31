//! What each launch attempt may use of its account, resolved at its first step and the same for all later ones.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::pool::{AccountStamp, LaunchTicket, SessionKey, UpstreamGrant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Access {
    pub(super) upstream: Option<Arc<UpstreamGrant>>,
    pub(super) account: Option<AccountStamp>,
}

type Kept = Mutex<BTreeMap<(usize, SessionKey), Access>>;

/// Keyed by the attempt's ticket and its session, and dropped with the ticket, so no key outlives its attempt here.
#[derive(Default)]
pub(super) struct Launches(Arc<Kept>);

impl Launches {
    pub(super) fn get(&self, ticket: &Arc<LaunchTicket>, key: &SessionKey) -> Option<Access> {
        self.0.lock().get(&(address(ticket), key.clone())).cloned()
    }

    /// Keeps `access` unless another step of the same attempt was faster; returns the one that counts.
    pub(super) fn keep(
        &self,
        ticket: &Arc<LaunchTicket>,
        key: &SessionKey,
        access: Access,
    ) -> Access {
        let (id, kept) = (address(ticket), Arc::clone(&self.0));
        // The closure holds the map, so no other map can get this name while the ticket lives.
        let name = format!("agent-sockets:{:p}", Arc::as_ptr(&self.0));
        // False means an earlier step already registered this release.
        let _registered = ticket.reserve(&name, move || {
            kept.lock().retain(|(ticket, _), _| *ticket != id);
        });
        self.0
            .lock()
            .entry((id, key.clone()))
            .or_insert(access)
            .clone()
    }

    #[cfg(all(test, unix))]
    pub(super) fn len(&self) -> usize {
        self.0.lock().len()
    }
}

/// Unique while the ticket lives; its entries are gone before the address can be used again.
fn address(ticket: &Arc<LaunchTicket>) -> usize {
    Arc::as_ptr(ticket) as usize
}
