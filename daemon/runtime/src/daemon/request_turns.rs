// SPDX-License-Identifier: AGPL-3.0-only
//! Lets commands that share one request id run one after the other, from their admission to their receipt.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::OwnedMutexGuard;

type Lock = Arc<tokio::sync::Mutex<()>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RequestKey {
    pub principal: String,
    pub device: String,
    pub request_id: String,
}

/// Holds a lock only for requests that run or wait.
#[derive(Clone, Default)]
pub(crate) struct RequestTurns(Arc<Mutex<HashMap<RequestKey, Lock>>>);

/// One request's turn, or its place in the queue until `held` is set; dropping it lets the next one run.
pub(crate) struct RequestTurn {
    turns: RequestTurns,
    key: RequestKey,
    lock: Option<Lock>,
    held: Option<OwnedMutexGuard<()>>,
}

impl RequestTurns {
    /// Waits until no other request with `key` runs.
    pub(crate) async fn take(&self, key: RequestKey) -> RequestTurn {
        let lock = Arc::clone(self.0.lock().entry(key.clone()).or_default());
        // Made before the wait, so a request that gives up waiting leaves no key behind.
        let mut turn = RequestTurn {
            turns: self.clone(),
            key,
            lock: Some(Arc::clone(&lock)),
            held: None,
        };
        turn.held = Some(lock.lock_owned().await);
        turn
    }
}

impl Drop for RequestTurn {
    fn drop(&mut self) {
        let mut locks = self.turns.0.lock();
        self.held = None;
        self.lock = None;
        // Every other request with this key holds its own handle, which it got under `locks`.
        if locks
            .get(&self.key)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use super::*;

    fn key(request_id: &str) -> RequestKey {
        RequestKey {
            principal: "owner".into(),
            device: "desk".into(),
            request_id: request_id.into(),
        }
    }

    #[tokio::test]
    async fn one_request_id_waits_for_its_turn_and_leaves_no_key_behind() {
        let turns = RequestTurns::default();
        let first = turns.take(key("a")).await;
        let other = turns.take(key("b")).await;
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut second = Box::pin(turns.take(key("a")));
            assert!(second.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(turns.0.lock().len(), 2, "a wait that ended keeps the first");

        let mut second = Box::pin(turns.take(key("a")));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        drop(first);
        let Poll::Ready(second) = second.as_mut().poll(&mut cx) else {
            panic!("the turn is free");
        };
        drop(other);
        assert_eq!(turns.0.lock().len(), 1);
        drop(second);
        assert!(turns.0.lock().is_empty());
    }
}
