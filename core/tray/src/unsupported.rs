use crate::TrayState;
use crate::session::Session;

pub(crate) fn run(session: Session) {
    tracing::warn!(
        code = "tray_unsupported_system",
        "this system has no tray support; running without an icon"
    );
    session.set_state(TrayState::Unavailable);
}
