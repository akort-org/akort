//! Command Center buttons that ask for a second click, and what takes the first one back.

use std::time::Duration;

use akort_ui_session::session::UnseenFailures;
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
    use super::*;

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
}
