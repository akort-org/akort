//! Command Center buttons that ask for a second click, and what takes the first one back.

use std::time::Instant;

use akort_client::StoreSnapshot;
use akort_ui_session::session::{STOP_WAITS, StopRefused, StopTarget, UnseenFailures};
use gpui::App;

/// Names one first click, so that its deadline cannot end a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirstClick(u64);

/// Calls `expire` with `click` when the time for the second click on Stop is over.
pub(crate) fn when_stop_expires<T: 'static>(
    click: T,
    cx: &App,
    expire: impl FnOnce(T, &mut App) + 'static,
) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(STOP_WAITS).await;
        cx.update(|cx| expire(click, cx));
    })
    .detach();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Armed {
    /// Stop of the work that this first click was meant for.
    Stop(StopTarget),
    /// Clear, which would drop these failures unseen.
    Clear(UnseenFailures),
}

/// What a click on Stop does.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub(crate) enum StopClick {
    /// The first click; hand it to `when_stop_expires`.
    Armed(FirstClick),
    /// The second click: stop what the first one was meant for.
    Confirmed(StopTarget),
    /// The second click came too late; Stop is back at its first step.
    Outdated,
    /// Nothing is armed; the owner is told why.
    Refused(StopRefused),
}

/// Any press or key, also a modifier alone, takes the armed button back; only a click that began with that press can still use it.
#[derive(Debug, Default)]
pub(crate) struct Arming {
    armed: Option<Armed>,
    pressed: Option<Armed>,
    clicks: u64,
}

impl Arming {
    pub(crate) fn arm(&mut self, button: Armed) -> FirstClick {
        self.armed = Some(button);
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
        matches!(self.shown(), Some(Armed::Stop(target)) if target.mission_id() == thread)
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

    /// What the first click armed, when the click being handled is the second one on Stop of `thread`.
    fn confirmed_stop(&mut self, thread: &str) -> Option<StopTarget> {
        match self.pressed.take() {
            Some(Armed::Stop(target)) if target.mission_id() == thread => Some(target),
            other => {
                self.pressed = other;
                None
            }
        }
    }

    /// Handles a click on Stop of `thread` as `shown` on screen; `now` is the executor's time.
    pub(crate) fn click_stop(
        &mut self,
        thread: &str,
        shown: &StoreSnapshot,
        now: Instant,
    ) -> StopClick {
        if let Some(target) = self.confirmed_stop(thread) {
            // Whether newer work was started there is for the host to decide.
            return if target.is_waiting(now) {
                StopClick::Confirmed(target)
            } else {
                StopClick::Outdated
            };
        }
        match StopTarget::arm(thread, shown, now) {
            Ok(target) => StopClick::Armed(self.arm(Armed::Stop(target))),
            Err(refused) => StopClick::Refused(refused),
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
mod tests;
