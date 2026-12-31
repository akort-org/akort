//! Command Center buttons that ask for a second click, and what takes the first one back.

use std::time::{Duration, Instant};

use akort_client::StoreSnapshot;
use akort_ui_session::session::{DesktopSession, UnseenFailures};
use gpui::App;

/// How long the first click on Stop waits for the second; the work it was meant for may end and new work start.
pub(crate) const STOP_WAITS: Duration = Duration::from_secs(4);

/// Names one first click, so that its deadline cannot end a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirstClick(u64);

/// Calls `expire` with `click` when the time for the second click on Stop is over.
pub(crate) fn when_stop_expires(
    click: FirstClick,
    cx: &App,
    expire: impl FnOnce(FirstClick, &mut App) + 'static,
) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(STOP_WAITS).await;
        cx.update(|cx| expire(click, cx));
    })
    .detach();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Armed {
    /// Stop of this thread.
    Stop(String),
    /// Clear, which would drop these failures unseen.
    Clear(UnseenFailures),
}

/// What a click on Stop does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum StopClick {
    /// The first click; hand it to `when_stop_expires`.
    Armed(FirstClick),
    /// The second click, on the work of the first: stop it now.
    Confirmed,
    /// The second click came too late or the thread has changed; Stop is back at its first step.
    Outdated,
}

/// The work that the first click on Stop was meant for.
#[derive(Debug, Clone, Copy)]
struct StopTarget {
    /// The thread's revision, which rises with every change of its agents' counts.
    revision: Option<u64>,
    clicked_at: Instant,
}

fn revision_of(thread: &str, snapshot: &StoreSnapshot) -> Option<u64> {
    let mission = snapshot.missions.get(thread)?;
    mission.r#ref.as_ref().map(|r| r.revision)
}

/// Any press or key, also a modifier alone, takes the armed button back; only a click that began with that press can still use it.
#[derive(Debug, Default)]
pub(crate) struct Arming {
    armed: Option<Armed>,
    pressed: Option<Armed>,
    clicks: u64,
    target: Option<StopTarget>,
}

impl Arming {
    pub(crate) fn arm(&mut self, button: Armed) -> FirstClick {
        self.armed = Some(button);
        self.target = None;
        self.clicks += 1;
        FirstClick(self.clicks)
    }

    /// Takes `click` back if it is still the latest, also under a held mouse button; returns whether a button changes its look.
    pub(crate) fn expire(&mut self, click: FirstClick) -> bool {
        click.0 == self.clicks && self.disarm()
    }

    pub(crate) fn shown(&self) -> Option<&Armed> {
        self.armed.as_ref().or(self.pressed.as_ref())
    }

    pub(crate) fn is_stop_shown(&self, thread: &str) -> bool {
        matches!(self.shown(), Some(Armed::Stop(id)) if id == thread)
    }

    pub(crate) fn press(&mut self) {
        self.pressed = self.armed.take();
    }

    /// Ends a press once its click has been handled; returns whether a button changes its look.
    pub(crate) fn release(&mut self) -> bool {
        self.pressed.take().is_some()
    }

    /// Returns whether a button changes its look.
    pub(crate) fn disarm(&mut self) -> bool {
        self.armed.take().is_some() | self.release()
    }

    /// Whether the click being handled is the second one on Stop of `thread`.
    pub(crate) fn confirms_stop(&mut self, thread: &str) -> bool {
        let is_second = matches!(&self.pressed, Some(Armed::Stop(id)) if id == thread);
        is_second && self.release()
    }

    /// Handles a click on Stop of `thread`; `now` is the executor's time.
    pub(crate) fn click_stop(
        &mut self,
        thread: &str,
        session: &DesktopSession,
        now: Instant,
    ) -> StopClick {
        // The store can be ahead of what the session shows.
        self.click_stop_at(thread, &session.snapshot, &session.store.snapshot(), now)
    }

    fn click_stop_at(
        &mut self,
        thread: &str,
        shown: &StoreSnapshot,
        current: &StoreSnapshot,
        now: Instant,
    ) -> StopClick {
        if !self.confirms_stop(thread) {
            let click = self.arm(Armed::Stop(thread.to_owned()));
            self.target = Some(StopTarget {
                revision: revision_of(thread, shown),
                clicked_at: now,
            });
            return StopClick::Armed(click);
        }
        let is_same_work = self.target.take().is_some_and(|target| {
            target.revision.is_some()
                && target.revision == revision_of(thread, current)
                && now.saturating_duration_since(target.clicked_at) < STOP_WAITS
        });
        if is_same_work {
            StopClick::Confirmed
        } else {
            StopClick::Outdated
        }
    }

    /// The failures that the click being handled was asked about.
    pub(crate) fn confirmed_clear(&mut self) -> Option<UnseenFailures> {
        match self.pressed.take() {
            Some(Armed::Clear(unseen)) => Some(unseen),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::v1;

    fn click_stop(arming: &mut Arming, thread: &str) -> bool {
        arming.press();
        let confirmed = arming.confirms_stop(thread);
        if !confirmed {
            arming.arm(Armed::Stop(thread.to_owned()));
        }
        arming.release();
        confirmed
    }

    #[test]
    fn stop_needs_two_clicks_in_a_row_on_the_same_thread() {
        let mut arming = Arming::default();
        assert!(!click_stop(&mut arming, "a"));
        assert!(arming.is_stop_shown("a"));
        assert!(!click_stop(&mut arming, "b"), "another thread");
        assert!(!arming.is_stop_shown("a"));
        assert!(click_stop(&mut arming, "b"));
        assert_eq!(arming.shown(), None);
    }

    #[test]
    fn another_click_or_a_key_takes_the_first_click_back() {
        let mut arming = Arming::default();
        click_stop(&mut arming, "a");
        arming.press();
        assert!(arming.is_stop_shown("a"), "until the click is handled");
        assert!(arming.release());
        assert!(!click_stop(&mut arming, "a"));
        assert!(arming.disarm());
        assert!(!arming.disarm());
        assert!(!click_stop(&mut arming, "a"));
    }

    #[test]
    fn the_first_click_expires_also_while_the_button_is_held_down() {
        let mut arming = Arming::default();
        let first = arming.arm(Armed::Stop("a".to_owned()));
        arming.press();
        assert!(arming.expire(first));
        assert!(!arming.confirms_stop("a"));

        let second = arming.arm(Armed::Stop("a".to_owned()));
        assert!(!arming.expire(first), "a later click has its own time");
        assert!(arming.is_stop_shown("a"));
        assert!(arming.expire(second));
        assert!(!arming.expire(second));
    }

    fn snapshot(revision: u64) -> StoreSnapshot {
        let mission = v1::Mission {
            r#ref: Some(v1::Ref {
                revision,
                ..Default::default()
            }),
            ..Default::default()
        };
        StoreSnapshot {
            missions: Arc::new([("a".to_owned(), mission)].into_iter().collect()),
            ..Default::default()
        }
    }

    /// Clicks Stop twice, the second time `after` the first with the store at `current`.
    fn second_click(after: Duration, current: &StoreSnapshot) -> StopClick {
        let (mut arming, start, shown) = (Arming::default(), Instant::now(), snapshot(7));
        arming.press();
        let first = arming.click_stop_at("a", &shown, &shown, start);
        assert!(matches!(first, StopClick::Armed(_)));
        arming.release();
        arming.press();
        let second = arming.click_stop_at("a", &shown, current, start + after);
        assert_eq!(arming.shown(), None, "one more click only arms");
        second
    }

    #[test]
    fn the_second_click_stops_only_the_work_of_the_first() {
        let soon = Duration::from_secs(1);
        assert_eq!(second_click(soon, &snapshot(7)), StopClick::Confirmed);
        assert_eq!(second_click(soon, &snapshot(8)), StopClick::Outdated);
        let gone = StoreSnapshot::default();
        assert_eq!(second_click(soon, &gone), StopClick::Outdated);
    }

    #[test]
    fn a_late_second_click_stops_nothing_even_if_the_timer_is_later() {
        let same = snapshot(7);
        let in_time = STOP_WAITS - Duration::from_millis(1);
        assert_eq!(second_click(in_time, &same), StopClick::Confirmed);
        assert_eq!(second_click(STOP_WAITS, &same), StopClick::Outdated);
    }
}
