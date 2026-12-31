//! Command Center buttons that ask for a second click, and what takes the first one back.

use akort_ui_session::session::UnseenFailures;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Armed {
    /// Stop of this thread.
    Stop(String),
    /// Clear, which would drop these failures unseen.
    Clear(UnseenFailures),
}

/// Any press or key takes the armed button back; only a click that began with that press can still use it.
#[derive(Debug, Default)]
pub(crate) struct Arming {
    armed: Option<Armed>,
    pressed: Option<Armed>,
}

impl Arming {
    pub(crate) fn arm(&mut self, button: Armed) {
        self.armed = Some(button);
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
}
