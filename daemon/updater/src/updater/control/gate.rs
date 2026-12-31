//! A point in the updater's work where a test can hold it.

use std::sync::Arc;

use tokio::sync::watch;

/// Holds whoever passes it while closed, and tells the test who arrived. Only tests install one.
#[doc(hidden)]
pub struct UpdaterGate {
    is_open: watch::Sender<bool>,
    arrivals: watch::Sender<usize>,
}

impl UpdaterGate {
    #[doc(hidden)]
    pub fn closed() -> Arc<Self> {
        Arc::new(Self {
            is_open: watch::Sender::new(false),
            arrivals: watch::Sender::new(0),
        })
    }

    #[doc(hidden)]
    pub fn open(&self) {
        self.is_open.send_replace(true);
    }

    /// Resolves once `count` passers have arrived, held or not; the test bounds the wait.
    #[doc(hidden)]
    pub async fn arrived(&self, count: usize) {
        let mut arrivals = self.arrivals.subscribe();
        let _ = arrivals.wait_for(|arrived| *arrived >= count).await;
    }

    /// Goes on at once without a gate.
    #[doc(hidden)]
    pub async fn pass(gate: Option<&Arc<Self>>) {
        let Some(gate) = gate else {
            return;
        };
        let mut is_open = gate.is_open.subscribe();
        gate.arrivals.send_modify(|arrived| *arrived += 1);
        let _ = is_open.wait_for(|is_open| *is_open).await;
    }
}
