//! One tab's rows and when they may be fetched again; no I/O, so the rules are testable alone.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::AbortHandle;

/// Shortest wait between a settled fetch and the next one a snapshot change may start.
pub(super) const REFETCH_GAP: Duration = Duration::from_secs(2);

/// The last known outcome. A background refetch leaves it alone, so an error stays up until a fetch succeeds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::views) enum Load {
    #[default]
    NotLoaded,
    Loading,
    Loaded,
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::views) enum Due {
    Fetch,
    /// A change is waiting for the gap to pass.
    After(Duration),
    Nothing,
}

pub(in crate::views) struct Slot<T> {
    pub(in crate::views) mission_id: String,
    pub(in crate::views) load: Load,
    /// Rows of the last successful fetch for `mission_id`.
    pub(in crate::views) rows: Option<Arc<T>>,
    /// The action in flight, by its caller-chosen key.
    pub(in crate::views) busy: Option<String>,
    pub(in crate::views) action_error: Option<String>,
    /// One wake-up timer at a time.
    pub(in crate::views) waking: bool,
    /// Refetch every gap even without a change, while the host works on something it emits no event for.
    pub(in crate::views) polling: bool,
    revision: u64,
    seq: u64,
    in_flight: bool,
    abort: Option<AbortHandle>,
    settled_at: Option<Instant>,
    forced: bool,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self {
            mission_id: String::new(),
            load: Load::NotLoaded,
            rows: None,
            busy: None,
            action_error: None,
            waking: false,
            polling: false,
            revision: 0,
            seq: 0,
            in_flight: false,
            abort: None,
            settled_at: None,
            forced: false,
        }
    }
}

impl<T> Slot<T> {
    /// Moves to `mission_id`, dropping the previous mission's rows and its fetch.
    pub(in crate::views) fn show(&mut self, mission_id: &str) {
        if self.mission_id == mission_id {
            return;
        }
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        self.mission_id = mission_id.to_owned();
        self.load = Load::NotLoaded;
        self.rows = None;
        self.action_error = None;
        self.polling = false;
        self.in_flight = false;
        self.seq += 1;
    }

    pub(in crate::views) fn due(&self, revision: u64, now: Instant) -> Due {
        if self.in_flight {
            return Due::Nothing;
        }
        if self.forced || self.load == Load::NotLoaded {
            return Due::Fetch;
        }
        if revision == self.revision && !self.polling {
            return Due::Nothing;
        }
        let waited = self
            .settled_at
            .map_or(REFETCH_GAP, |at| now.saturating_duration_since(at));
        match REFETCH_GAP.checked_sub(waited) {
            Some(left) if !left.is_zero() => Due::After(left),
            _ => Due::Fetch,
        }
    }

    /// Marks a fetch started and returns the ticket its result must carry.
    pub(in crate::views) fn begin(&mut self, revision: u64) -> u64 {
        self.seq += 1;
        self.revision = revision;
        self.forced = false;
        self.in_flight = true;
        if self.load == Load::NotLoaded {
            self.load = Load::Loading;
        }
        self.seq
    }

    pub(in crate::views) fn running(&mut self, abort: AbortHandle) {
        self.abort = Some(abort);
    }

    /// Records a result; false when its ticket is from a mission no longer shown.
    pub(in crate::views) fn settle(
        &mut self,
        ticket: u64,
        result: Result<T, String>,
        now: Instant,
    ) -> bool {
        if ticket != self.seq {
            return false;
        }
        self.in_flight = false;
        self.abort = None;
        self.settled_at = Some(now);
        match result {
            Ok(rows) => {
                self.rows = Some(Arc::new(rows));
                self.load = Load::Loaded;
            }
            Err(message) => self.load = Load::Failed(message),
        }
        true
    }

    /// Makes the next look fetch at once, or right after the fetch in flight, which may predate the change.
    pub(in crate::views) fn force(&mut self) {
        self.forced = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(rows: u8, at: Instant) -> Slot<u8> {
        let mut slot = Slot::default();
        slot.show("m1");
        let ticket = slot.begin(1);
        assert!(slot.settle(ticket, Ok(rows), at));
        slot
    }

    #[test]
    fn changes_refetch_one_at_a_time_after_the_gap_and_never_miss_the_last() {
        let t0 = Instant::now();
        let mut slot = Slot::<u8>::default();
        slot.show("m1");
        assert_eq!(slot.due(1, t0), Due::Fetch);
        let ticket = slot.begin(1);
        assert_eq!(slot.due(2, t0 + REFETCH_GAP * 9), Due::Nothing);
        assert!(slot.settle(ticket, Ok(1), t0));

        assert_eq!(slot.due(1, t0 + REFETCH_GAP * 9), Due::Nothing);
        let half = REFETCH_GAP / 2;
        assert_eq!(slot.due(2, t0 + half), Due::After(REFETCH_GAP - half));
        assert_eq!(slot.due(2, t0 + REFETCH_GAP), Due::Fetch);
    }

    #[test]
    fn a_response_for_a_mission_no_longer_shown_is_dropped() {
        let t0 = Instant::now();
        let mut slot = loaded(1, t0);
        let stale = slot.begin(2);
        slot.show("m2");
        assert!(slot.rows.is_none());
        assert!(!slot.settle(stale, Ok(9), t0));
        assert_eq!(slot.load, Load::NotLoaded);

        let current = slot.begin(2);
        assert!(!slot.settle(stale, Ok(9), t0));
        assert!(slot.settle(current, Ok(2), t0));
        assert_eq!(slot.rows.as_deref(), Some(&2));
    }

    #[test]
    fn a_failed_refresh_keeps_rows_and_waits_for_a_retry_or_a_change() {
        let t0 = Instant::now();
        let mut slot = loaded(7, t0);
        let ticket = slot.begin(2);
        assert!(slot.settle(ticket, Err("down".into()), t0));
        assert_eq!(slot.rows.as_deref(), Some(&7));
        assert_eq!(slot.load, Load::Failed("down".into()));
        assert_eq!(slot.due(2, t0 + REFETCH_GAP * 9), Due::Nothing);

        slot.force();
        assert_eq!(slot.due(2, t0), Due::Fetch);
        slot.begin(2);
        assert_eq!(slot.load, Load::Failed("down".into()));
    }

    #[test]
    fn an_action_during_a_fetch_refetches_once_that_fetch_settles() {
        let t0 = Instant::now();
        let mut slot = loaded(1, t0);
        let ticket = slot.begin(2);
        slot.force();
        assert_eq!(slot.due(2, t0), Due::Nothing);
        assert!(slot.settle(ticket, Ok(2), t0));
        assert_eq!(slot.due(2, t0), Due::Fetch);
        slot.begin(2);
        assert_eq!(slot.due(2, t0), Due::Nothing);
    }

    #[test]
    fn polling_refetches_every_gap_until_it_is_turned_off() {
        let t0 = Instant::now();
        let mut slot = loaded(1, t0);
        slot.polling = true;
        assert_eq!(slot.due(1, t0), Due::After(REFETCH_GAP));
        assert_eq!(slot.due(1, t0 + REFETCH_GAP), Due::Fetch);
        slot.polling = false;
        assert_eq!(slot.due(1, t0 + REFETCH_GAP), Due::Nothing);
    }
}
