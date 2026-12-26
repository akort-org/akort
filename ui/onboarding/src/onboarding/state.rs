use akort_client::v1;
use parking_lot::Mutex;

use akort_ui_session::projects_cache;

const DEFAULT_START_MODE: v1::InteractionMode = v1::InteractionMode::Plan;

fn state() -> &'static Mutex<v1::InteractionMode> {
    thread_local! {
        static START_MODE: &'static Mutex<v1::InteractionMode> =
            Box::leak(Box::new(Mutex::new(DEFAULT_START_MODE)));
    }
    START_MODE.with(|mode| *mode)
}

/// The mode the Start step launches the first thread in.
pub(super) fn start_mode() -> v1::InteractionMode {
    *state().lock()
}

pub(super) fn set_start_mode(mode: v1::InteractionMode) {
    *state().lock() = mode;
}

pub fn reset_onboarding_ui_state() {
    set_start_mode(DEFAULT_START_MODE);
    projects_cache::reset();
}
