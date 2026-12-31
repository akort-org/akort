//! A load that can never succeed stops and says why; any other one is tried again, later each time.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

use super::scripted::ScriptedClient;
use crate::outbox::DeviceScope;
use crate::store::{AkortStore, StoreSnapshot};
use crate::sync::{Collection, InterestPhase, InterestSpec};
use crate::{ClientError, PairingFailure, v1};

const WAVES: &str = "waves";
/// Paused time jumps over this, so a retry that should not happen would have happened by then.
const LONG: Duration = Duration::from_secs(600);

struct Host {
    /// When each load asked for its page.
    loads: Mutex<Vec<Instant>>,
    error: ClientError,
    /// How many loads fail before one succeeds.
    failures: usize,
}

impl Host {
    fn loads(&self) -> usize {
        self.loads.lock().len()
    }

    async fn until_loads(&self, count: usize) {
        let reached = async {
            while self.loads() < count {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let in_time = tokio::time::timeout(LONG, reached).await;
        assert!(in_time.is_ok(), "{} of {count} loads", self.loads());
    }
}

fn open(error: ClientError, failures: usize) -> (AkortStore, Arc<Host>) {
    let host = Arc::new(Host {
        loads: Mutex::default(),
        error,
        failures,
    });
    let asked = host.clone();
    let client = ScriptedClient(move |method: &str, _request: Vec<u8>| {
        if method != "list_waves" {
            return Ok(Vec::new());
        }
        let mut loads = asked.loads.lock();
        loads.push(Instant::now());
        if loads.len() <= asked.failures {
            return Err(asked.error.clone());
        }
        Ok(Vec::new())
    });
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    let store = AkortStore::new(Arc::new(client), scope);
    store.open_interest(spec());
    store.start();
    (store, host)
}

fn spec() -> InterestSpec {
    InterestSpec {
        interest_id: WAVES.into(),
        collection: Collection::Waves,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    }
}

fn phase(snapshot: &StoreSnapshot) -> InterestPhase {
    snapshot.interest(WAVES).unwrap().phase.clone()
}

async fn until(store: &AkortStore, pred: fn(&InterestPhase) -> bool) {
    let shown = store.wait_for(move |snapshot| pred(&phase(snapshot)));
    tokio::time::timeout(LONG, shown).await.unwrap().unwrap();
}

fn has_failed(phase: &InterestPhase) -> bool {
    matches!(phase, InterestPhase::Failed(_))
}

fn is_live(phase: &InterestPhase) -> bool {
    *phase == InterestPhase::Live
}

#[tokio::test(start_paused = true)]
async fn a_permanent_failure_is_shown_and_loads_once_per_session() {
    let error = ClientError::IncompatibleProtocol("waves are not served".into());
    let reason = InterestPhase::Failed(error.to_string().into());
    let (store, host) = open(error, 2);
    until(&store, has_failed).await;
    assert_eq!(phase(&store.snapshot()), reason);
    tokio::time::sleep(LONG).await;
    assert_eq!(host.loads(), 1);

    store.reconnect_now();
    tokio::time::sleep(LONG).await;
    assert_eq!(host.loads(), 2);
    assert_eq!(phase(&store.snapshot()), reason);

    store.reconnect_now();
    until(&store, is_live).await;
    assert_eq!(host.loads(), 3);
}

#[tokio::test(start_paused = true)]
async fn an_invalid_load_is_permanent_too() {
    let (store, host) = open(ClientError::InvalidArgument("bad filter".into()), 1);
    until(&store, has_failed).await;
    tokio::time::sleep(LONG).await;
    assert_eq!(host.loads(), 1);
}

#[test]
fn only_errors_a_repeat_cannot_change_are_permanent() {
    let text = String::new;
    for (error, is_permanent) in [
        (ClientError::Transport(text()), false),
        (ClientError::Closed, false),
        (ClientError::Unauthorized(text()), false),
        (ClientError::OwnerOnly(text()), true),
        (ClientError::IncompatibleProtocol(text()), true),
        (ClientError::InvalidArgument(text()), true),
        (ClientError::InvalidPageCut(text()), false),
        (ClientError::NotFound(text()), false),
        (ClientError::Conflict(text()), false),
        (ClientError::DeviceStorage(text()), false),
        (ClientError::SpkiPinMismatch, true),
        (ClientError::Pairing(PairingFailure::Expired), true),
    ] {
        assert_eq!(error.is_permanent(), is_permanent, "{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn opening_a_failed_interest_again_retries_it() {
    let error = ClientError::IncompatibleProtocol("waves are not served".into());
    let (store, host) = open(error, 1);
    until(&store, has_failed).await;
    store.open_interest(spec());
    until(&store, is_live).await;
    assert_eq!(host.loads(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_passing_failure_is_retried_later_each_time_until_it_loads() {
    let (store, host) = open(ClientError::Transport("busy".into()), 4);
    until(&store, is_live).await;
    let loads = host.loads.lock().clone();
    assert_eq!(loads.len(), 5);
    let waits: Vec<Duration> = loads.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(waits.is_sorted_by(|one, next| one < next), "{waits:?}");
    assert!(waits[3] >= Duration::from_secs(1), "{waits:?}");
}

#[tokio::test(start_paused = true)]
async fn a_waiting_retry_neither_restarts_a_newer_load_nor_keeps_the_store() {
    let (store, host) = open(ClientError::Transport("busy".into()), 3);
    host.until_loads(3).await;
    store.open_interest(spec());
    until(&store, is_live).await;
    let generation = store.snapshot().interest(WAVES).unwrap().generation;
    tokio::time::sleep(LONG).await;
    assert_eq!(host.loads(), 4);
    let now = store.snapshot().interest(WAVES).unwrap().generation;
    assert_eq!(now, generation);

    let (store, host) = open(ClientError::Transport("busy".into()), usize::MAX);
    host.until_loads(5).await;
    tokio::task::yield_now().await;
    let weak = Arc::downgrade(&store.inner);
    drop(store);
    assert!(weak.upgrade().is_none(), "only the caller held the store");
}
